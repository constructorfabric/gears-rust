//! Products calls shared by resolution, assessment and admission. Only assessment
//! can report a failed lookup as a line verdict and continue with independent rows.

use super::{reference_registry, reference_ticker, reference_work::definite_refusal};
use crate::api::rest::authoring::support::registry_unavailable;
use bss_products_sdk::models::{Sku, SkuVersion};
use futures_util::{StreamExt, stream};
use std::{collections::BTreeMap, time::Duration};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;
use uuid::Uuid;

/// Bound the number of detached registry tasks competing for connections.
const IN_FLIGHT: usize = 4;

type Answers<K, T> = BTreeMap<K, Result<T, CanonicalError>>;
pub(super) type VersionReads = Answers<(time::Date, Uuid), Option<SkuVersion>>;

enum Mode {
    Admission,
    Assessment { remaining: Duration },
}

/// A single call's wait allowance and the first shared outage it observed.
pub(super) struct Products {
    mode: Mode,
    down: Option<CanonicalError>,
}

impl Products {
    pub(super) fn assessment(remaining: Duration) -> Self {
        Self {
            mode: Mode::Assessment { remaining },
            down: None,
        }
    }

    pub(super) fn admission() -> Self {
        Self {
            mode: Mode::Admission,
            down: None,
        }
    }

    /// Charge only time awaiting Products. Local SQL, projection and PDP calls
    /// between reads cannot spend this allowance. Concurrent waits count once.
    async fn read<T>(
        &mut self,
        request: impl Future<Output = Result<T, CanonicalError>>,
    ) -> Result<T, CanonicalError> {
        if let Some(error) = &self.down {
            return Err(error.clone());
        }
        let Mode::Assessment { remaining } = &mut self.mode else {
            return request.await;
        };
        if !remaining.is_zero() {
            let start = tokio::time::Instant::now();
            let result = tokio::time::timeout(*remaining, request).await;
            *remaining = remaining.saturating_sub(start.elapsed());
            if let Ok(answer) = result {
                return answer;
            }
        }
        tracing::warn!(
            detail = "PRODUCTS_BUDGET_EXHAUSTED",
            "Products wait budget exhausted"
        );
        let error = CanonicalError::service_unavailable()
            .with_detail("PRODUCTS_BUDGET_EXHAUSTED: assessment exhausted its Products wait budget")
            .create();
        self.down = Some(error.clone());
        Err(error)
    }

    /// Keep row faults local. A caller denial must fail the request even if
    /// another line in the same batch was answered successfully.
    fn failure(&mut self, error: CanonicalError) -> Result<CanonicalError, CanonicalError> {
        if matches!(self.mode, Mode::Admission) || denies_caller(&error) {
            return Err(error);
        }
        if matches!(error.status_code(), 429 | 503 | 504)
            || (error.status_code() == 409 && !definite_refusal(&error))
        {
            self.down.get_or_insert_with(|| error.clone());
        }
        Ok(error)
    }

    /// Preserve key order and stop polling the stream after a shared outage.
    /// Dropping it also cancels the registry's in-flight read handles.
    async fn many<K: Copy + Ord, T, F: Future<Output = Result<T, CanonicalError>>>(
        &mut self,
        keys: &[K],
        request: impl Fn(K) -> F,
    ) -> Result<Answers<K, T>, CanonicalError> {
        let width = match self.mode {
            Mode::Admission => 1,
            Mode::Assessment { .. } => IN_FLIGHT,
        };
        let reads = stream::iter(keys.iter().copied())
            .map(request)
            .buffered(width);
        tokio::pin!(reads);
        let mut answers = BTreeMap::new();
        for &key in keys {
            let result = self
                .read(async {
                    reads.next().await.unwrap_or_else(|| {
                        Err(CanonicalError::internal("missing Products result").create())
                    })
                })
                .await;
            answers.insert(
                key,
                match result {
                    Ok(row) => Ok(row),
                    Err(error) => Err(self.failure(error)?),
                },
            );
        }
        Ok(answers)
    }

    /// All dated reads run as Pricing, so a refusal of that actor is an
    /// integration failure. An unknown SKU has no version on the requested day.
    pub(super) async fn versions(
        &mut self,
        hub: &toolkit::ClientHub,
        tenant: Uuid,
        keys: &[(time::Date, Uuid)],
    ) -> Result<VersionReads, CanonicalError> {
        if keys.is_empty() {
            return Ok(BTreeMap::new());
        }
        let registry = match reference_registry::resolve(hub) {
            Ok(registry) => registry,
            Err(error) if matches!(self.mode, Mode::Admission) => {
                return Err(registry_unavailable(&error));
            }
            Err(error) => {
                let error = self.failure(error)?;
                return Ok(keys.iter().map(|key| (*key, Err(error.clone()))).collect());
            }
        };
        let actor = reference_ticker::system_actor(tenant)?;
        let registry = registry.as_ref();
        let actor = &actor;
        self.many(keys, |(day, sku)| async move {
            match registry.sku_version_as_of(actor, tenant, sku, day).await {
                Err(error) if error.status_code() == 404 => Ok(None),
                answer => answer,
            }
        })
        .await
        .map_err(|error| {
            if denies_caller(&error) {
                tracing::error!(%tenant, %error, "Products refused Pricing's system actor");
                CanonicalError::internal("Pricing could not read SKU versions").create()
            } else if matches!(self.mode, Mode::Admission) && !definite_refusal(&error) {
                registry_unavailable(&error)
            } else {
                error
            }
        })
    }

    /// Read live SKUs as the caller. A batch decoding error does not identify
    /// the bad row, so look up just the unanswered keys under the same budget.
    pub(super) async fn live(
        &mut self,
        hub: &toolkit::ClientHub,
        ctx: &SecurityContext,
        tenant: Uuid,
        wanted: &[Uuid],
    ) -> Result<Answers<Uuid, Sku>, CanonicalError> {
        let mut live = BTreeMap::new();
        if wanted.is_empty() {
            return Ok(live);
        }
        if let Some(down) = &self.down {
            return Ok(wanted.iter().map(|id| (*id, Err(down.clone()))).collect());
        }
        let registry = match reference_registry::resolve(hub) {
            Ok(registry) => registry,
            Err(error) => {
                let error = self.failure(error)?;
                return Ok(wanted.iter().map(|id| (*id, Err(error.clone()))).collect());
            }
        };
        match self
            .read(registry.skus_for_write(ctx, tenant, wanted))
            .await
        {
            Ok(found) => live.extend(found.into_iter().map(|sku| (sku.id, Ok(sku)))),
            Err(error) => {
                let error = self.failure(error)?;
                if self.down.is_none() {
                    tracing::warn!(%tenant, %error, count = wanted.len(), "Products batch failed, retrying individual SKUs");
                }
            }
        }
        let missing: Vec<_> = wanted
            .iter()
            .copied()
            .filter(|id| !live.contains_key(id))
            .collect();
        live.extend(
            self.many(&missing, |id| registry.sku_for_write(ctx, tenant, id))
                .await?,
        );
        Ok(live)
    }
}

pub(super) fn denies_caller(error: &CanonicalError) -> bool {
    matches!(error.status_code(), 401 | 403)
}

#[cfg(test)]
mod tests {
    use super::{Duration, Products};
    use toolkit_canonical_errors::CanonicalError;

    #[tokio::test(start_paused = true)]
    async fn only_products_waits_consume_the_shared_allowance() {
        let budget = Duration::from_secs(1);
        let mut products = Products::assessment(budget);
        tokio::time::advance(budget).await;
        let slow = async {
            tokio::time::sleep(budget / 2).await;
            Ok(())
        };
        assert!(products.read(slow).await.is_ok());
        tokio::time::advance(budget).await;
        let start = tokio::time::Instant::now();
        let blocked = std::future::pending::<Result<(), CanonicalError>>();
        assert!(products.read(blocked).await.is_err());
        assert_eq!(start.elapsed(), budget / 2);
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_reads_stop_at_the_first_window_on_outage() -> Result<(), CanonicalError> {
        let mut products = Products::assessment(Duration::from_secs(1));
        let started = std::cell::Cell::new(0);
        let keys: Vec<_> = (0..super::IN_FLIGHT * 3).collect();
        let answers = products
            .many(&keys, |_| async {
                started.set(started.get() + 1);
                tokio::time::sleep(Duration::from_millis(10)).await;
                Err::<(), _>(CanonicalError::service_unavailable().create())
            })
            .await?;
        assert_eq!(started.get(), super::IN_FLIGHT);
        assert_eq!(answers.len(), keys.len());
        assert!(answers.values().all(Result::is_err));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn an_outage_stops_reads_even_with_time_to_spare() {
        let mut products = Products::assessment(Duration::from_secs(1));
        assert!(
            products
                .failure(CanonicalError::internal("bad SKU").create())
                .is_ok()
        );
        assert!(products.read(async { Ok(()) }).await.is_ok());
        assert!(
            products
                .failure(CanonicalError::service_unavailable().create())
                .is_ok()
        );
        assert!(products.read(async { Ok(()) }).await.is_err());
    }
}
