//! Production [`MembershipGuardDispatcher`]: consults the membership guards
//! published by the gears of this process.
//!
//! The guard set is fixed at start-up, and nothing is looked up per change:
//!
//! * RG's `init` takes the guard instance ids from the instances the gears of
//!   this process published through `gts_publication(...)`
//!   ([`toolkit::GearCtx::admitted_plugin_instance_ids`]). The runtime admits
//!   those before any application `init`, and the set comes from the binary
//!   and its configuration, so it neither depends on nor can be changed by
//!   what the types registry lists later.
//! * RG's `post_init` resolves each id to the guard its gear bound in
//!   `ClientHub` as the scoped client of the instance
//!   ([`PublishedMembershipGuards::resolve`]). It runs after every
//!   application `init`, so a guard whose gear initializes after RG is bound
//!   by then. A published guard without a client fails start-up: a guard
//!   that cannot be consulted would be an unchecked grant.
//!
//! A guard must therefore run in RG's process; one published or bound
//! anywhere else is never consulted.
//!
//! Each change is put to every guard concurrently, each under
//! [`GUARD_TIMEOUT`], so a check takes at most one budget however many
//! guards there are. The outcome is that of the first guard, in instance-id
//! order, that does not admit: its refusal (403), its inability to decide or
//! timeout (503) or its panic (500). With no guard published the change is
//! admitted. Every guard's answer is counted
//! ([`RgMetricsPort::membership_guard_outcome`]), whether it decided or not.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::join_all;
use resource_group_sdk::{MembershipChange, MembershipGuardError, MembershipGuardV1};
use toolkit::ClientHub;
use toolkit::client_hub::ClientScope;
use toolkit::plugins::{ContainedFailure, call_contained};
use toolkit_security::SecurityContext;
use types_registry_sdk::GtsInstanceId;

use crate::domain::error::DomainError;
use crate::domain::membership_guard::MembershipGuardDispatcher;
use crate::domain::metrics::{GuardOutcome, NoopMetrics, RgMetricsPort};

/// Budget for one guard's decision on one change. A guard that needs longer
/// is cancelled and the change fails as unavailable (retryable). Guards run
/// concurrently, so this is also the budget of the whole check.
pub(crate) const GUARD_TIMEOUT: Duration = Duration::from_secs(10);

/// The membership guards published in this process. See the module docs.
pub struct PublishedMembershipGuards {
    /// Instance ids of the published guards, sorted and deduplicated.
    ids: Vec<GtsInstanceId>,
    /// The guards, in the order of `ids`; set once by [`Self::resolve`].
    guards: OnceLock<Guards>,
    /// Where each guard's answer is counted. Records nothing by default.
    metrics: Arc<dyn RgMetricsPort>,
}

impl PublishedMembershipGuards {
    /// The guards with instance ids `ids`, to be resolved by
    /// [`Self::resolve`] once their gears have bound them.
    #[must_use]
    pub fn new(ids: impl IntoIterator<Item = GtsInstanceId>) -> Self {
        let mut ids: Vec<GtsInstanceId> = ids.into_iter().collect();
        ids.sort_unstable_by(|a, b| a.as_ref().cmp(b.as_ref()));
        ids.dedup();
        Self {
            ids,
            guards: OnceLock::new(),
            metrics: Arc::new(NoopMetrics),
        }
    }

    /// Count every guard's answer in `metrics`.
    #[must_use]
    pub fn with_metrics(mut self, metrics: Arc<dyn RgMetricsPort>) -> Self {
        self.metrics = metrics;
        self
    }

    /// Instance ids of the guards, sorted.
    #[must_use]
    pub fn ids(&self) -> &[GtsInstanceId] {
        &self.ids
    }

    /// Look up every guard's scoped client in `hub`, once.
    ///
    /// # Errors
    ///
    /// When a guard has no scoped client (its gear published the instance
    /// but did not bind it, or runs in another process), or when the guards
    /// were already resolved.
    pub fn resolve(&self, hub: &ClientHub) -> anyhow::Result<()> {
        let guards = self
            .ids
            .iter()
            .map(|id| {
                hub.try_get_scoped::<dyn MembershipGuardV1>(&ClientScope::gts_id(id.as_ref()))
                    .map(|guard| (id.clone(), guard))
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "membership guard {id} is published but has no scoped client in this \
                             process; its gear must bind it in `init`"
                        )
                    })
            })
            .collect::<anyhow::Result<Guards>>()?;
        self.guards
            .set(guards)
            .map_err(|_| anyhow::anyhow!("membership guards are already resolved"))
    }
}

#[async_trait]
impl MembershipGuardDispatcher for PublishedMembershipGuards {
    async fn check(
        &self,
        ctx: &SecurityContext,
        change: &MembershipChange,
    ) -> Result<(), DomainError> {
        if self.ids.is_empty() {
            return Ok(());
        }
        // Published guards not resolved yet: RG's `post_init` has not run, so
        // no guard can be consulted. Fail closed rather than admit.
        let Some(guards) = self.guards.get() else {
            return Err(unavailable(
                "membership guards are not resolved yet".to_owned(),
            ));
        };
        let verdicts = join_all(
            guards
                .iter()
                .map(|(_, guard)| consult(Arc::clone(guard), ctx, change)),
        )
        .await;
        // `MembershipChange` is non-exhaustive: a kind added later still
        // gets logged, just without these ids.
        let (tenant_id, group_id) = match change {
            MembershipChange::Add {
                tenant_id,
                group_id,
                ..
            } => (Some(*tenant_id), Some(*group_id)),
            _ => (None, None),
        };
        // Every guard was asked, so every answer is counted, before the
        // first one that does not admit is picked below.
        for ((gts_id, _), verdict) in guards.iter().zip(&verdicts) {
            self.metrics
                .membership_guard_outcome(gts_id.as_ref(), Verdict::outcome(verdict));
        }
        // Verdicts come back in the order of `guards`, i.e. instance-id order,
        // so the first that does not admit decides deterministically.
        for ((gts_id, _), verdict) in guards.iter().zip(verdicts) {
            match verdict {
                Ok(()) => {
                    tracing::debug!(
                        change = change.kind(),
                        guard = %gts_id,
                        "membership guard admitted the change"
                    );
                }
                Err(Verdict::Refused { reason, detail }) => {
                    tracing::warn!(
                        change = change.kind(),
                        guard = %gts_id,
                        ?group_id,
                        ?tenant_id,
                        %reason,
                        %detail,
                        "membership guard refused the change"
                    );
                    return Err(DomainError::membership_refused(reason, detail));
                }
                Err(Verdict::Unavailable(detail) | Verdict::TimedOut(detail)) => {
                    tracing::warn!(
                        change = change.kind(),
                        guard = %gts_id,
                        %detail,
                        "membership guard could not decide"
                    );
                    return Err(unavailable(format!("guard {gts_id}: {detail}")));
                }
                Err(Verdict::Broken) => {
                    tracing::error!(
                        change = change.kind(),
                        guard = %gts_id,
                        "membership guard panicked"
                    );
                    return Err(DomainError::InternalError);
                }
            }
        }
        Ok(())
    }
}

enum Verdict {
    Refused { reason: String, detail: String },
    Unavailable(String),
    TimedOut(String),
    Broken,
}

impl Verdict {
    /// The outcome a guard's answer is counted as.
    fn outcome(answer: &Result<(), Self>) -> GuardOutcome {
        match answer {
            Ok(()) => GuardOutcome::Admitted,
            Err(Self::Refused { .. }) => GuardOutcome::Refused,
            Err(Self::Unavailable(_)) => GuardOutcome::Unavailable,
            Err(Self::TimedOut(_)) => GuardOutcome::TimedOut,
            Err(Self::Broken) => GuardOutcome::Panicked,
        }
    }
}

/// Run one guard inline under [`GUARD_TIMEOUT`]. The future is polled here
/// rather than spawned, so it never outlives the check: on timeout or when
/// the caller goes away it is dropped. A panicking guard is contained.
async fn consult(
    guard: Arc<dyn MembershipGuardV1>,
    ctx: &SecurityContext,
    change: &MembershipChange,
) -> Result<(), Verdict> {
    match call_contained(GUARD_TIMEOUT, guard.check(ctx, change)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(MembershipGuardError::Refused { reason, detail })) => {
            Err(Verdict::Refused { reason, detail })
        }
        Ok(Err(MembershipGuardError::Unavailable { detail })) => Err(Verdict::Unavailable(detail)),
        // `MembershipGuardError` is non-exhaustive: a kind this build does
        // not know cannot be read as an admission.
        Ok(Err(other)) => Err(Verdict::Unavailable(other.to_string())),
        Err(ContainedFailure::Panicked) => Err(Verdict::Broken),
        Err(ContainedFailure::Elapsed) => Err(Verdict::TimedOut(format!(
            "no answer within {GUARD_TIMEOUT:?}; cancelled"
        ))),
    }
}

/// Every published guard with its instance id, in instance-id order.
type Guards = Vec<(GtsInstanceId, Arc<dyn MembershipGuardV1>)>;

fn unavailable(message: String) -> DomainError {
    DomainError::ServiceUnavailable {
        message,
        retry_after_seconds: None,
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "membership_guard_tests.rs"]
mod membership_guard_tests;
