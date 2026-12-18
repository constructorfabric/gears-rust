//! Calls every registered [`TenantLifecycleHookV1`] for the tenant-delete
//! precondition and the hard-delete cleanup.
//!
//! Hooks are found through [`crate::infra::hook_discovery`] on every call,
//! never cached, so a hook whose gear initializes after AM is picked up, and
//! there is no vendor selection: every instance of
//! [`TenantLifecycleHookSpecV1`] is asked.
//!
//! The hooks run concurrently, each under its own timeout, after a discovery
//! step with a timeout of its own. A slow or hung hook therefore costs only its
//! own answer: it cannot use up the time of the hooks after it, which would
//! otherwise be cancelled on every attempt and keep the tenant from ever
//! finishing its deletion. Each call is bounded by the discovery timeout plus
//! one hook timeout, however many hooks there are.
//!
//! A hook that cannot be reached is never read as "owns nothing" or "cleaned
//! up": a soft-delete then fails with a retryable `service_unavailable`, and
//! the hard-delete is deferred to the next retention tick.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use account_management_sdk::{
    TenantLifecycleHookError, TenantLifecycleHookSpecV1, TenantLifecycleHookV1,
};
use async_trait::async_trait;
use futures::FutureExt;
use futures::future::join_all;
use toolkit::ClientHub;
use tracing::{error, info, warn};
use types_registry_sdk::PlatformTypesRegistryApi;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::metrics::{AM_DEPENDENCY_HEALTH, MetricKind, emit_metric};
use crate::domain::tenant::hooks::{HookError, TenantHardDeleteHook};
use crate::domain::tenant::resource_checker::ResourceOwnershipChecker;
use crate::infra::hook_discovery::{DiscoveryFailure, discover_hooks};

/// Time one hook has to answer the soft-delete ownership question, and the
/// time discovery has before the hooks are asked. A soft-delete waits on both,
/// so a hung registry or hook must surface as a retryable 503 rather than a
/// stuck request.
const FIND_BLOCKER_TIMEOUT: Duration = Duration::from_secs(5);

/// Time discovery has before the hard-delete cleanup starts.
const CLEANUP_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// Time one hook has to clean up a tenant. A hook that needs longer is
/// cancelled and the tenant is retried next tick; the hook carries on from
/// wherever it left its state, since cleanup is idempotent and
/// cancellation-safe. Kept well inside the retention claim lease, which must
/// also cover AM's own user-group cleanup that runs before these hooks.
const HOOK_CLEANUP_TIMEOUT: Duration = Duration::from_secs(60);

/// Public 503 details for the soft-delete ownership check. Hooks are other
/// gears' code, and their failure text, like the discovery diagnostics, is
/// only safe to log (see [`TenantLifecycleHookError`]): it can name a hook
/// instance or the gear's own records, which the deleting caller may not be
/// allowed to read. So the caller gets one of these fixed strings and the
/// detail goes to the log.
const UNAVAILABLE_DETAIL: &str = "tenant-lifecycle hooks unavailable";
/// See [`UNAVAILABLE_DETAIL`].
const FAILED_DETAIL: &str = "tenant-lifecycle hook failed";
/// See [`UNAVAILABLE_DETAIL`].
const TIMEOUT_DETAIL: &str = "tenant-lifecycle hooks: timeout exceeded";

/// `target` label on the `am.dependency_health` counter for these hooks.
const METRIC_TARGET: &str = "tenant_lifecycle_hook";

/// The registered tenant-lifecycle hooks, used both as a soft-delete
/// [`ResourceOwnershipChecker`] and (through [`Self::cleanup_hook`]) as a
/// hard-delete hook.
pub struct TenantLifecycleDispatcher {
    hub: Arc<ClientHub>,
    registry: Arc<dyn PlatformTypesRegistryApi>,
    find_blocker_timeout: Duration,
    cleanup_discovery_timeout: Duration,
    hook_cleanup_timeout: Duration,
}

impl std::fmt::Debug for TenantLifecycleDispatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantLifecycleDispatcher")
            .finish_non_exhaustive()
    }
}

impl TenantLifecycleDispatcher {
    /// Construct the dispatcher. No catalogue access happens here — every
    /// question or cleanup discovers the hooks anew.
    #[must_use]
    pub fn new(hub: Arc<ClientHub>, registry: Arc<dyn PlatformTypesRegistryApi>) -> Self {
        Self {
            hub,
            registry,
            find_blocker_timeout: FIND_BLOCKER_TIMEOUT,
            cleanup_discovery_timeout: CLEANUP_DISCOVERY_TIMEOUT,
            hook_cleanup_timeout: HOOK_CLEANUP_TIMEOUT,
        }
    }

    /// Override the time limits (tests only): `find_blocker` for the
    /// ownership question, `cleanup` for both cleanup discovery and each
    /// hook's cleanup.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_timeouts(mut self, find_blocker: Duration, cleanup: Duration) -> Self {
        self.find_blocker_timeout = find_blocker;
        self.cleanup_discovery_timeout = cleanup;
        self.hook_cleanup_timeout = cleanup;
        self
    }

    /// Every registered hook, discovered within `timeout`.
    async fn hooks(
        &self,
        timeout: Duration,
    ) -> Result<Vec<(String, Arc<dyn TenantLifecycleHookV1>)>, DiscoveryFailure> {
        discover_hooks::<TenantLifecycleHookSpecV1, dyn TenantLifecycleHookV1>(
            &self.hub,
            self.registry.as_ref(),
            timeout,
        )
        .await
        .inspect_err(|failure| {
            warn!(
                target: "am.tenant_lifecycle",
                error = %failure,
                "tenant-lifecycle hooks could not be resolved; will retry on next call"
            );
        })
    }

    /// Build the hard-delete hook that asks every tenant-lifecycle hook to
    /// clean up a tenant.
    ///
    /// The hooks run concurrently, each under its own timeout, so every hook
    /// runs whatever the others do; the strongest failure wins. `Retryable`
    /// hook failures, an unreachable hook, a hook exceeding its timeout and
    /// any discovery failure defer the tenant to the next retention tick; a
    /// hook's `Terminal` failure or panic parks it for an operator.
    ///
    /// A broken hook instance is deferred, not parked, although retrying alone
    /// cannot fix it: it is a fault of the deployment, not of this tenant, and
    /// fails discovery for every tenant alike. Parking would stamp every due
    /// tenant, each needing a manual reset once the registration is fixed;
    /// deferring lets the sweep recover by itself. It is logged at `error` and
    /// counted as `discovery_broken` so it can drive an alert.
    #[must_use]
    pub fn cleanup_hook(self: &Arc<Self>) -> TenantHardDeleteHook {
        let this = Arc::clone(self);
        Arc::new(move |tenant_id: Uuid| {
            let this = Arc::clone(&this);
            async move { this.cleanup(tenant_id).await }.boxed()
        })
    }

    /// Run one hook's cleanup under its own timeout, contain its panic, and
    /// record and log the outcome.
    async fn cleanup_one(
        &self,
        gts_id: &str,
        hook: Arc<dyn TenantLifecycleHookV1>,
        tenant_id: Uuid,
    ) -> Result<(), HookError> {
        let call = AssertUnwindSafe(hook.cleanup_tenant(tenant_id)).catch_unwind();
        let outcome = match tokio::time::timeout(self.hook_cleanup_timeout, call).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(failure))) => Err(match failure {
                TenantLifecycleHookError::Terminal { detail } => HookError::Terminal {
                    detail: format!("{gts_id}: {detail}"),
                },
                // `Retryable` and any variant added later: deferring is the
                // safe default, the tenant row stays either way.
                other => HookError::Retryable {
                    detail: format!("{gts_id}: {other}"),
                },
            }),
            // A panic is most likely a deterministic bug the next tick would
            // hit again, so it needs an operator.
            Ok(Err(_panic)) => Err(HookError::Terminal {
                detail: format!("{gts_id}: hook panicked"),
            }),
            Err(_elapsed) => Err(HookError::Retryable {
                detail: format!(
                    "{gts_id}: cleanup of tenant {tenant_id} exceeded its timeout of {}s; \
                     retrying on next retention tick",
                    self.hook_cleanup_timeout.as_secs()
                ),
            }),
        };
        match &outcome {
            Ok(()) => {
                record("cleanup_tenant", "success");
                info!(
                    target: "am.tenant_lifecycle",
                    %tenant_id,
                    hook = %gts_id,
                    "tenant-lifecycle hook cleanup completed"
                );
            }
            Err(err) => {
                record("cleanup_tenant", hook_error_label(err));
                warn!(
                    target: "am.tenant_lifecycle",
                    %tenant_id,
                    hook = %gts_id,
                    error = ?err,
                    "tenant-lifecycle hook cleanup failed"
                );
            }
        }
        outcome
    }

    /// Body of [`Self::cleanup_hook`].
    async fn cleanup(&self, tenant_id: Uuid) -> Result<(), HookError> {
        let hooks = self
            .hooks(self.cleanup_discovery_timeout)
            .await
            .map_err(|failure| match failure {
                DiscoveryFailure::Retryable(detail) => {
                    record("cleanup_tenant", "discovery_failed");
                    HookError::Retryable { detail }
                }
                // Deferred, not parked: see `cleanup_hook`.
                DiscoveryFailure::Terminal(detail) => {
                    record("cleanup_tenant", "discovery_broken");
                    error!(
                        target: "am.tenant_lifecycle",
                        %tenant_id,
                        error = %detail,
                        "a tenant-lifecycle hook registration is broken; every hard delete \
                         waits until it is fixed"
                    );
                    HookError::Retryable { detail }
                }
            })?;
        // Concurrently, each under its own timeout: one slow or failing hook
        // must not starve the others, and every hook runs again on the next
        // attempt anyway.
        let outcomes = join_all(
            hooks
                .iter()
                .map(|(gts_id, hook)| self.cleanup_one(gts_id, Arc::clone(hook), tenant_id)),
        )
        .await;
        let mut worst: Option<HookError> = None;
        for err in outcomes.into_iter().filter_map(Result::err) {
            worst = Some(match worst {
                Some(prev @ HookError::Terminal { .. }) => prev,
                _ => err,
            });
        }
        worst.map_or(Ok(()), Err)
    }
}

/// One hook's answer to the soft-delete ownership question.
enum Answer {
    /// Owns nothing that blocks.
    Clear,
    /// Reports what blocks the delete.
    Blocked(String),
    /// Failed or panicked; the reason is already logged.
    Failed,
    /// Gave no answer within its timeout; already logged.
    TimedOut,
}

impl TenantLifecycleDispatcher {
    /// Ask one hook under its own timeout, contain its panic, and record and
    /// log the outcome.
    async fn ask_one(
        &self,
        gts_id: &str,
        hook: Arc<dyn TenantLifecycleHookV1>,
        tenant_id: Uuid,
    ) -> Answer {
        let call = AssertUnwindSafe(hook.find_blocker(tenant_id)).catch_unwind();
        let (answer, outcome) = match tokio::time::timeout(self.find_blocker_timeout, call).await {
            Ok(Ok(Ok(None))) => (Answer::Clear, "success"),
            Ok(Ok(Ok(Some(blocker)))) => (Answer::Blocked(blocker.description), "success"),
            Ok(Ok(Err(failure))) => {
                unanswered(tenant_id, gts_id, &failure.to_string());
                (Answer::Failed, failure.as_metric_label())
            }
            Ok(Err(_panic)) => {
                unanswered(tenant_id, gts_id, "hook panicked");
                (Answer::Failed, "panic")
            }
            Err(_elapsed) => {
                unanswered(tenant_id, gts_id, "no answer in time");
                (Answer::TimedOut, "timeout")
            }
        };
        record("find_blocker", outcome);
        answer
    }
}

/// Log why a hook gave no answer to the soft-delete ownership check. The
/// reason is only safe to log (see [`UNAVAILABLE_DETAIL`]).
fn unanswered(tenant_id: Uuid, gts_id: &str, reason: &str) {
    warn!(
        target: "am.tenant_lifecycle",
        %tenant_id,
        hook = %gts_id,
        reason,
        "tenant-lifecycle hook did not answer the soft-delete ownership check"
    );
}

#[async_trait]
impl ResourceOwnershipChecker for TenantLifecycleDispatcher {
    /// Asks every hook concurrently, each under its own timeout. A blocker
    /// refuses the delete even when another hook failed, since the delete is
    /// refused either way; when several hooks report one, the first in
    /// instance-id order is shown, so the answer is deterministic. Without a
    /// blocker, any hook that failed or timed out makes the answer unknown.
    async fn find_blocker(&self, tenant_id: Uuid) -> Result<Option<String>, DomainError> {
        // `hooks` has already logged why discovery failed.
        let hooks = self.hooks(self.find_blocker_timeout).await.map_err(|_| {
            record("find_blocker", "discovery_failed");
            DomainError::service_unavailable(UNAVAILABLE_DETAIL)
        })?;
        // `join_all` keeps the input order, which is instance-id order.
        let answers = join_all(
            hooks
                .iter()
                .map(|(gts_id, hook)| self.ask_one(gts_id, Arc::clone(hook), tenant_id)),
        )
        .await;
        let mut failed = false;
        let mut timed_out = false;
        for answer in answers {
            match answer {
                Answer::Blocked(description) => return Ok(Some(description)),
                Answer::Clear => {}
                Answer::Failed => failed = true,
                Answer::TimedOut => timed_out = true,
            }
        }
        if failed {
            Err(DomainError::service_unavailable(FAILED_DETAIL))
        } else if timed_out {
            Err(DomainError::service_unavailable(TIMEOUT_DETAIL))
        } else {
            Ok(None)
        }
    }
}

/// Metric label for a hard-delete hook failure.
const fn hook_error_label(err: &HookError) -> &'static str {
    match err {
        HookError::Retryable { .. } => "retryable",
        HookError::Terminal { .. } => "terminal",
    }
}

/// Emit one outcome on the shared dependency-health counter.
fn record(op: &'static str, outcome: &'static str) {
    emit_metric(
        AM_DEPENDENCY_HEALTH,
        MetricKind::Counter,
        &[("target", METRIC_TARGET), ("op", op), ("outcome", outcome)],
    );
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "tenant_lifecycle_tests.rs"]
mod tenant_lifecycle_tests;
