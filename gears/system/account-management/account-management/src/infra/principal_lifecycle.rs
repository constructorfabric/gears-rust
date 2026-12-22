//! Production [`PrincipalLifecycleNotifier`]: discovers the registered
//! principal-lifecycle hooks and delivers an event to each.
//!
//! Discovery mirrors plugin resolution elsewhere in AM (see
//! [`crate::infra::idp::lazy`]) with one difference: there is no vendor
//! selection. Every `PluginV1<PrincipalLifecycleHookSpecV1>` instance in the
//! types registry is a hook, and each one receives each event through the
//! scoped `ClientHub` client registered under its instance id.
//!
//! Hooks are resolved on every delivery through
//! [`crate::infra::hook_discovery`], never cached.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use account_management_sdk::{
    PrincipalLifecycleEvent, PrincipalLifecycleHookError, PrincipalLifecycleHookSpecV1,
    PrincipalLifecycleHookV1,
};
use async_trait::async_trait;
use futures::FutureExt;
use toolkit::ClientHub;
use toolkit_security::SecurityContext;
use types_registry_sdk::PlatformTypesRegistryApi;

use crate::domain::metrics::{AM_DEPENDENCY_HEALTH, MetricKind, emit_metric};
use crate::domain::principal_lifecycle::PrincipalLifecycleNotifier;
use crate::infra::hook_discovery::{DiscoveryFailure, discover_hooks};

/// Budget for the registry listing that discovers the hooks.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// Budget for one hook's handling of one event. A hook that needs longer
/// (a large purge) is cancelled and fails as retryable; the retry carries
/// on from wherever the cancelled attempt left its state, since hooks are
/// idempotent and cancellation-safe.
const HOOK_TIMEOUT: Duration = Duration::from_secs(30);

/// Label value of the `target` dimension on [`AM_DEPENDENCY_HEALTH`].
const METRIC_TARGET: &str = "principal_lifecycle_hook";

/// Discovers hooks through the types registry and `ClientHub` and delivers
/// events to them. See the module docs.
pub struct HookDispatcher {
    hub: Arc<ClientHub>,
    registry: Arc<dyn PlatformTypesRegistryApi>,
}

impl HookDispatcher {
    #[must_use]
    pub fn new(hub: Arc<ClientHub>, registry: Arc<dyn PlatformTypesRegistryApi>) -> Self {
        Self { hub, registry }
    }

    /// Every registered hook (see [`discover_hooks`]), its failure mapped onto
    /// the hook error: a terminal discovery failure is a 500 on a user delete,
    /// a retryable one a 503.
    async fn resolve(
        &self,
    ) -> Result<Vec<(String, Arc<dyn PrincipalLifecycleHookV1>)>, PrincipalLifecycleHookError> {
        discover_hooks::<PrincipalLifecycleHookSpecV1, dyn PrincipalLifecycleHookV1>(
            &self.hub,
            self.registry.as_ref(),
            DISCOVERY_TIMEOUT,
        )
        .await
        .map_err(|failure| match failure {
            DiscoveryFailure::Retryable(detail) => retryable(detail),
            DiscoveryFailure::Terminal(detail) => terminal(detail),
        })
    }
}

#[async_trait]
impl PrincipalLifecycleNotifier for HookDispatcher {
    async fn notify(
        &self,
        ctx: &SecurityContext,
        event: &PrincipalLifecycleEvent,
    ) -> Result<(), PrincipalLifecycleHookError> {
        let hooks = match self.resolve().await {
            Ok(hooks) => hooks,
            Err(err) => {
                record(event, "discovery_failed");
                tracing::warn!(
                    target: "am.principal_lifecycle",
                    event = event.kind(),
                    tenant_id = %event.tenant_id(),
                    error = %err,
                    "principal-lifecycle hooks could not be resolved"
                );
                return Err(err);
            }
        };

        let mut worst: Option<PrincipalLifecycleHookError> = None;
        for (gts_id, hook) in hooks {
            let outcome = deliver(hook, ctx, event).await;
            match &outcome {
                Ok(()) => {
                    record(event, "ok");
                    tracing::debug!(
                        target: "am.principal_lifecycle",
                        event = event.kind(),
                        tenant_id = %event.tenant_id(),
                        hook = %gts_id,
                        "principal-lifecycle hook handled event"
                    );
                }
                Err(err) => {
                    record(event, outcome_label(err));
                    tracing::warn!(
                        target: "am.principal_lifecycle",
                        event = event.kind(),
                        tenant_id = %event.tenant_id(),
                        hook = %gts_id,
                        error = %err,
                        "principal-lifecycle hook failed"
                    );
                }
            }
            // Keep going: one failing hook must not starve the others, and
            // every hook sees the event again on retry anyway.
            if let Err(err) = outcome {
                worst = Some(match worst {
                    Some(prev @ PrincipalLifecycleHookError::Terminal { .. }) => prev,
                    _ => err,
                });
            }
        }
        worst.map_or(Ok(()), Err)
    }
}

/// Run one hook inline, under [`HOOK_TIMEOUT`].
///
/// The hook's future is polled here rather than spawned, so it never
/// outlives the delivery: when the timeout fires, or the caller itself is
/// dropped (a client gone mid-request, AM shutting down), the future is
/// dropped and the hook stops at its current await point. A spawned task
/// would keep running detached instead, and every retry or retention tick
/// could start another copy beside it — work no caller's concurrency
/// limit would bound. The SDK contract makes hooks cancellation-safe for
/// exactly this reason.
///
/// `catch_unwind` contains a panicking hook: it surfaces as a terminal
/// failure of that hook instead of unwinding through AM — which, on the
/// retention pipeline, would take down AM's background tasks with it.
async fn deliver(
    hook: Arc<dyn PrincipalLifecycleHookV1>,
    ctx: &SecurityContext,
    event: &PrincipalLifecycleEvent,
) -> Result<(), PrincipalLifecycleHookError> {
    // `AssertUnwindSafe`: after a panic AM touches nothing the hook may
    // have left half-updated; it only reports the failure. The hook's own
    // state is the hook's concern, as with any panic it raises.
    let call = AssertUnwindSafe(hook.on_event(ctx, event)).catch_unwind();
    match tokio::time::timeout(HOOK_TIMEOUT, call).await {
        Ok(Ok(result)) => result,
        Ok(Err(_panic)) => Err(PrincipalLifecycleHookError::Terminal {
            detail: "hook panicked".to_owned(),
        }),
        // The hook's future was dropped with the timeout, so it is no
        // longer running.
        Err(_elapsed) => Err(retryable(format!(
            "hook gave no answer within {HOOK_TIMEOUT:?} and was cancelled"
        ))),
    }
}

fn retryable(detail: String) -> PrincipalLifecycleHookError {
    PrincipalLifecycleHookError::Retryable { detail }
}

fn terminal(detail: String) -> PrincipalLifecycleHookError {
    PrincipalLifecycleHookError::Terminal { detail }
}

/// Metric label for a hook failure.
fn outcome_label(err: &PrincipalLifecycleHookError) -> &'static str {
    match err {
        PrincipalLifecycleHookError::Terminal { .. } => "terminal",
        _ => "retryable",
    }
}

/// One [`AM_DEPENDENCY_HEALTH`] sample per hook delivery or failed discovery.
fn record(event: &PrincipalLifecycleEvent, outcome: &str) {
    emit_metric(
        AM_DEPENDENCY_HEALTH,
        MetricKind::Counter,
        &[
            ("target", METRIC_TARGET),
            ("op", event.kind()),
            ("outcome", outcome),
        ],
    );
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "principal_lifecycle_tests.rs"]
mod principal_lifecycle_tests;
