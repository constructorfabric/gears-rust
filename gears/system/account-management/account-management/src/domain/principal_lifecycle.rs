//! Delivery of principal-lifecycle events to the hooks other gears register.
//!
//! The contract hooks implement lives in the SDK
//! ([`account_management_sdk::principal_lifecycle`]); this module is AM's
//! side of it: the [`PrincipalLifecycleNotifier`] port the domain calls, and
//! the mapping of hook failures onto AM's own error shapes, on the request
//! path and in the hard-delete pipeline (which delivers `TenantErased` again
//! for an erased tenant). A tenant's hard delete itself reaches other gears
//! through the tenant-lifecycle hooks instead
//! ([`crate::infra::tenant_lifecycle`]). The production notifier, which
//! discovers hooks through the types registry and `ClientHub`, is
//! [`crate::infra::principal_lifecycle::HookDispatcher`].

use account_management_sdk::{PrincipalLifecycleEvent, PrincipalLifecycleHookError};
use async_trait::async_trait;
use toolkit_security::SecurityContext;

use crate::domain::error::DomainError;
use crate::domain::tenant::hooks::HookError;

/// Delivers one event to every registered principal-lifecycle hook.
#[async_trait]
pub trait PrincipalLifecycleNotifier: Send + Sync {
    /// Deliver `event` to every registered hook, continuing past a failing
    /// hook so the others still run, and return the most severe failure.
    /// `Ok(())` when there is no hook to deliver to.
    ///
    /// # Errors
    ///
    /// [`PrincipalLifecycleHookError::Terminal`] if any hook failed
    /// terminally, otherwise [`PrincipalLifecycleHookError::Retryable`] if any
    /// hook — or the discovery of the hooks themselves — failed.
    async fn notify(
        &self,
        ctx: &SecurityContext,
        event: &PrincipalLifecycleEvent,
    ) -> Result<(), PrincipalLifecycleHookError>;
}

/// Map a delivery failure onto the error a request-path operation returns:
/// retryable becomes 503 so the client retries the whole operation (which is
/// idempotent end to end), terminal becomes 500. The deletion of a user wraps both in
/// [`DomainError::UserCleanupPending`], because the user is deleted by then.
///
/// A hook's own text can name its backend and repeat that backend's error
/// body, so the 503, whose detail reaches the client, carries a fixed
/// detail; the dispatcher logs the hook's text with the hook and the tenant
/// under `am.principal_lifecycle`. A 500's diagnostic never reaches the
/// client.
pub(crate) fn into_domain_error(
    event: &PrincipalLifecycleEvent,
    err: PrincipalLifecycleHookError,
) -> DomainError {
    match err {
        PrincipalLifecycleHookError::Terminal { detail } => DomainError::internal(format!(
            "principal-lifecycle hook failed terminally on {}: {detail}",
            event.kind()
        )),
        // `Retryable` plus any future (`#[non_exhaustive]`) variant: a
        // retry is the safe default, it re-delivers to every hook.
        _ => DomainError::service_unavailable(format!(
            "principal-lifecycle hook unavailable on {}",
            event.kind()
        )),
    }
}

/// Map a delivery failure inside the hard-delete pipeline (the
/// `TenantErased` it delivers again for an erased tenant) onto the
/// cascade-hook outcome: terminal parks the tenant, anything else defers it
/// to the next retention tick.
pub(crate) fn into_hook_error(err: PrincipalLifecycleHookError) -> HookError {
    match err {
        PrincipalLifecycleHookError::Terminal { detail } => HookError::Terminal {
            detail: format!("principal-lifecycle hook: {detail}"),
        },
        other => HookError::Retryable {
            detail: format!("principal-lifecycle hook: {other}"),
        },
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "principal_lifecycle_tests.rs"]
mod principal_lifecycle_tests;
