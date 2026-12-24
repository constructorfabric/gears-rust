//! Lazy resolution permits pricing to boot before Products registers its owner-bound client.
//!
//! Approval subjects read SKUs inside a transaction (D-408, D-402). Products opens its
//! own database connection, which toolkit-db refuses on a task already in a transaction
//! (`ConnRequestedInsideTx`). Run reads on a separate task and cancel them when the caller
//! drops the request. Writes happen between transactions (D-401) and stay on the caller's task.
use bss_products_sdk::{
    PricingReferenceRegistry, ReferenceRegistryV1,
    models::{ReferenceKind, ReferenceState, ReservationReceipt, Sku, SkuVersion},
};
use std::sync::Arc;
use tokio_util::task::AbortOnDropHandle;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;
use uuid::Uuid;
/// Resolve on each use; absence never gets cached as a permanent startup failure.
/// # Errors
/// Returns 503 `REGISTRY_UNAVAILABLE` when Products has not registered pricing's key.
pub fn resolve(hub: &toolkit::ClientHub) -> Result<Arc<dyn ReferenceRegistryV1>, CanonicalError> {
    hub.get::<PricingReferenceRegistry>()
        .map(|key| Arc::new(Detached(key.0.clone())) as Arc<dyn ReferenceRegistryV1>)
        .map_err(|_| {
            CanonicalError::service_unavailable()
                .with_detail("REGISTRY_UNAVAILABLE: Products reference registry is unavailable")
                .create()
        })
}
/// The registry with its reads on their own task (see the module docs).
struct Detached(Arc<dyn ReferenceRegistryV1>);
/// A plain join handle detaches on drop. Tie the read to the caller's lifetime so
/// a basket timeout also cancels any in-flight Products work.
async fn read_on_task<T: Send + 'static>(
    read: impl Future<Output = Result<T, CanonicalError>> + Send + 'static,
) -> Result<T, CanonicalError> {
    AbortOnDropHandle::new(tokio::spawn(read))
        .await
        .map_err(|e| unfinished(&e))?
}

/// A panicking row read is an internal fault. Cancellation leaves availability unknown.
fn unfinished(error: &tokio::task::JoinError) -> CanonicalError {
    if error.is_panic() {
        tracing::error!("bss-pricing: Products registry read panicked");
        return CanonicalError::internal("Products registry read panicked").create();
    }
    tracing::warn!(%error, "bss-pricing: a Products registry read did not finish");
    CanonicalError::service_unavailable()
        .with_detail("REGISTRY_UNAVAILABLE: Products reference registry is unavailable")
        .create()
}
#[async_trait::async_trait]
impl ReferenceRegistryV1 for Detached {
    async fn reserve(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        sku: Uuid,
        kind: ReferenceKind,
        ref_id: Uuid,
    ) -> Result<ReservationReceipt, CanonicalError> {
        self.0.reserve(ctx, tenant, sku, kind, ref_id).await
    }
    async fn confirm(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        id: Uuid,
    ) -> Result<(), CanonicalError> {
        self.0.confirm(ctx, tenant, id).await
    }
    async fn release(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        id: Uuid,
    ) -> Result<(), CanonicalError> {
        self.0.release(ctx, tenant, id).await
    }
    async fn states(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        ids: &[Uuid],
    ) -> Result<Vec<(Uuid, ReferenceState)>, CanonicalError> {
        let (inner, ctx, ids) = (self.0.clone(), ctx.clone(), ids.to_vec());
        read_on_task(async move { inner.states(&ctx, tenant, &ids).await }).await
    }
    async fn sku_for_write(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        id: Uuid,
    ) -> Result<Sku, CanonicalError> {
        let (inner, ctx) = (self.0.clone(), ctx.clone());
        read_on_task(async move { inner.sku_for_write(&ctx, tenant, id).await }).await
    }
    async fn skus_for_write(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        ids: &[Uuid],
    ) -> Result<Vec<Sku>, CanonicalError> {
        let (inner, ctx, ids) = (self.0.clone(), ctx.clone(), ids.to_vec());
        read_on_task(async move { inner.skus_for_write(&ctx, tenant, &ids).await }).await
    }
    async fn sku_version_as_of(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        id: Uuid,
        date: time::Date,
    ) -> Result<Option<SkuVersion>, CanonicalError> {
        let (inner, ctx) = (self.0.clone(), ctx.clone());
        read_on_task(async move { inner.sku_version_as_of(&ctx, tenant, id, date).await }).await
    }
}

#[cfg(test)]
mod tests {
    use super::read_on_task;
    use std::time::Duration;

    #[tokio::test]
    #[allow(clippy::panic, reason = "exercise a panicking registry implementation")]
    async fn a_panicking_row_is_not_a_registry_outage() {
        let result = read_on_task::<()>(async { panic!("bad row") }).await;
        assert!(matches!(result, Err(error) if error.status_code() == 500));
    }

    #[tokio::test(start_paused = true)]
    async fn timing_out_a_read_drops_the_products_future() {
        let (sender, receiver) = tokio::sync::oneshot::channel::<()>();
        let read = read_on_task(async move {
            std::future::pending::<()>().await;
            drop(sender);
            Ok(())
        });
        let budget = Duration::from_millis(10);
        assert!(tokio::time::timeout(budget, read).await.is_err());
        // Tokio processes cancellation asynchronously. The channel closes only
        // when the task releases the captured sender.
        assert!(matches!(
            tokio::time::timeout(budget, receiver).await,
            Ok(Err(_))
        ));
    }
}
