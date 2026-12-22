//! Tenant-lifecycle hook contract.
//!
//! Account Management refuses to soft-delete a tenant that still owns
//! something (`TENANT_HAS_RESOURCES`), and must clean up whatever is left
//! behind when the tenant is hard-deleted after its retention window. What
//! "owns something" means is gear-specific: AM itself only knows about the
//! tenant's groups in Resource Group, while a gear such as a
//! resource-management gear knows which of its own records are still live.
//!
//! A gear that keeps state on a tenant's behalf implements
//! [`TenantLifecycleHookV1`], publishes a
//! [`TenantLifecycleHookSpecV1`](crate::gts::TenantLifecycleHookSpecV1)
//! plugin instance to the types registry, and registers the implementation in
//! `ClientHub` as a scoped client keyed by that instance id
//! (`toolkit::plugins::bind_plugin_instances` does both steps).
//!
//! AM resolves every registered hook each time it asks, and asks them all;
//! there is no vendor selection and the priority is ignored. Resolution
//! happens at call time, never at AM's init, so the relative init order of AM
//! and the hook's gear does not matter. A registered instance whose client is
//! not bound yet fails the call as retryable rather than being skipped.
//!
//! # The two questions
//!
//! * [`TenantLifecycleHookV1::find_blocker`], before a soft delete: does the
//!   tenant still own something of this gear that must go first? Any hook
//!   that reports a blocker refuses the delete, and so does AM's own check
//!   over the tenant's resource groups, which always runs as well.
//! * [`TenantLifecycleHookV1::cleanup_tenant`], during the hard delete: remove
//!   the gear's leftovers for a tenant that is being hard-deleted (not a
//!   name erasure, which is
//!   [`crate::PrincipalLifecycleEvent::TenantErased`]). Every hook is
//!   called, a failing one does not stop the others, and AM keeps the tenant
//!   row until all succeed.
//!
//! AM calls the hooks concurrently, each under its own time limit, so a slow
//! hook cannot use up the time of the others. A hook therefore MUST NOT depend
//! on another hook's answer or cleanup, nor on the order hooks are called in.
//!
//! # No caller identity, on purpose
//!
//! Neither method takes a `SecurityContext`. The answer to "does tenant T
//! still own anything?" must be the same whoever asks: a check that runs with
//! the deleting caller's visibility lets a caller who cannot see a tenant's
//! resources delete the tenant out from under them, and blocks a caller who
//! can. The hard delete has no caller at all, and its cleanup must not depend
//! on how a deployment's PDP treats a deleted tenant. A hook therefore answers
//! from the full, unscoped view of its own data.
//!
//! The answer says what kind of thing blocks the delete
//! ([`TenantDeletionBlocker`]), and AM shows that description to the deleting
//! caller in the `TENANT_HAS_RESOURCES` violation, so they know what to look
//! for. It MUST NOT identify a specific object (no id, name or status) or
//! carry its contents: deleting a tenant and reading what it owns are
//! separate permissions, and a caller allowed the first may lack the second.
//! A hook that wants operators to see the exact blocker logs it.

use async_trait::async_trait;
use uuid::Uuid;

/// What keeps a tenant from being soft-deleted, as reported by
/// [`TenantLifecycleHookV1::find_blocker`].
///
/// A hook reports one blocker even when the tenant owns several: the caller
/// removes it and asks again.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TenantDeletionBlocker {
    /// Short human-readable description of the kind of thing the tenant still
    /// owns, for example `a live resource remains`. Shown to the deleting
    /// caller, so it follows the disclosure rule in the module docs.
    pub description: String,
}

impl TenantDeletionBlocker {
    /// A blocker described by `description`.
    #[must_use]
    pub fn new(description: impl Into<String>) -> Self {
        Self {
            description: description.into(),
        }
    }
}

/// Why a tenant-lifecycle hook call did not produce an answer.
///
/// AM maps the variants onto its own lifecycle: during the soft-delete
/// precondition both variants surface as a retryable `service_unavailable`
/// (the delete is refused, nothing is written); during the hard-delete
/// cleanup [`Self::Retryable`] defers the tenant to the next retention tick
/// and [`Self::Terminal`] parks it for an operator. AM logs each `detail` and
/// never returns it to the deleting caller, who gets a fixed message, so a
/// detail may name the hook's own records.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TenantLifecycleHookError {
    /// Transient failure (storage or dependency outage, timeout); calling
    /// again later may succeed.
    #[error("tenant-lifecycle hook failed transiently: {detail}")]
    Retryable {
        /// Human-readable diagnostic, safe to log.
        detail: String,
    },
    /// The hook cannot complete the call for this tenant, and retrying will
    /// not change that without operator intervention (for example something
    /// the cleanup must remove is in a state the hook cannot delete). Work
    /// that may still settle by itself, such as an operation in flight, is
    /// [`Self::Retryable`] instead: parking the tenant would need a manual
    /// edit to undo even after the work settles.
    #[error("tenant-lifecycle hook cannot proceed: {detail}")]
    Terminal {
        /// Human-readable diagnostic, safe to log.
        detail: String,
    },
}

impl TenantLifecycleHookError {
    /// Stable, snake-case metric-label form of this variant.
    #[must_use]
    pub const fn as_metric_label(&self) -> &'static str {
        match self {
            Self::Retryable { .. } => "retryable",
            Self::Terminal { .. } => "terminal",
        }
    }
}

/// A gear's answers to AM's tenant-lifecycle questions.
///
/// Implementations MUST answer from their own data with full (unscoped)
/// visibility — see the module docs for why no caller identity is passed.
#[async_trait]
pub trait TenantLifecycleHookV1: Send + Sync + 'static {
    /// What `tenant_id` still owns of this gear that must be removed before
    /// the tenant may be soft-deleted, or `None` when it owns nothing that
    /// blocks deletion.
    ///
    /// Implementations SHOULD count work that is still in flight (for
    /// example a resource whose delete was requested but has not yet been
    /// confirmed by its provider) as owned, so a tenant is never deleted
    /// while a provider object may still exist. A gear whose state is only
    /// bookkeeping it removes in [`Self::cleanup_tenant`] returns `None`.
    ///
    /// # Errors
    ///
    /// [`TenantLifecycleHookError`] when the answer cannot be determined;
    /// AM then refuses the delete with a retryable error rather than
    /// guessing.
    async fn find_blocker(
        &self,
        tenant_id: Uuid,
    ) -> Result<Option<TenantDeletionBlocker>, TenantLifecycleHookError>;

    /// Remove the gear's leftovers for a tenant that AM is hard-deleting.
    ///
    /// Called once per retention tick for a tenant whose retention window has
    /// elapsed, before AM removes the tenant row and every user in it. The
    /// tenant is already in the `Deleted` state. The call MUST be idempotent:
    /// a lost claim or a failure of another hook re-runs it, so "already
    /// gone" is success. It MUST also tolerate cancellation: AM bounds the
    /// call with a time budget and drops it mid-flight when the budget runs
    /// out, then calls again on a later tick.
    ///
    /// # Errors
    ///
    /// [`TenantLifecycleHookError::Retryable`] defers the tenant to the next
    /// tick; [`TenantLifecycleHookError::Terminal`] parks it until an
    /// operator intervenes. Either way the tenant row is kept.
    async fn cleanup_tenant(&self, tenant_id: Uuid) -> Result<(), TenantLifecycleHookError>;
}
