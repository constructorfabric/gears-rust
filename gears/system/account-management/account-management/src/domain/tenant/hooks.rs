//! Cascade-hook contract for the hard-delete pipeline.
//!
//! Sibling AM features (future 2.6 user-groups, 2.7 tenant-metadata) own
//! rows keyed by `tenant_id` and MUST clean them up before AM deletes
//! the tenant itself. They register a [`TenantHardDeleteHook`] via
//! [`crate::AccountManagementGear::register_hard_delete_hook`] at
//! startup; the hard-delete pipeline invokes every hook (in registration
//! order) before the `IdP` deprovision call and before the final DB
//! teardown.
//!
//! Registration order is execution order, not a dependency order: a failing
//! hook does not stop the hooks after it. The pipeline runs them all and
//! acts on the strongest failure (`Terminal` over `Retryable`), so a later
//! hook MUST NOT rely on an earlier one having succeeded. Every hook re-runs
//! on the next attempt, so every hook MUST be idempotent.
//!
//! Failure semantics are explicit. Any failure stops the attempt before the
//! `IdP` deprovision and the tenant-row deletion; what else happens depends
//! on the strongest failure:
//!
//! * [`HookError::Retryable`], when no hook returns `Terminal`: the pipeline
//!   only releases its retention claim, and the next tick retries the
//!   tenant.
//! * [`HookError::Terminal`] parks the tenant: the pipeline stamps
//!   `terminal_failure_at` on its row and emits a structured audit record,
//!   and the retention scan skips stamped rows, so later ticks do NOT
//!   retry it. It wins over `Retryable` when hooks disagree, and a
//!   panicking hook counts as `Terminal`. An operator must fix the cause
//!   and clear `terminal_failure_at` for the tenant to be picked up again.
//!   Use it only for failures retrying cannot fix.

use std::sync::Arc;

use futures::future::BoxFuture;
use toolkit_macros::domain_model;
use uuid::Uuid;

/// Outcome returned by a cascade hook.
#[domain_model]
#[derive(Debug, Clone)]
pub enum HookError {
    /// Transient — the pipeline defers the tenant to the next tick.
    Retryable { detail: String },
    /// Terminal — operator intervention required. The pipeline parks the
    /// tenant (see the module docs) and emits an audit record.
    Terminal { detail: String },
}

/// Signature of a cascade hook. Hooks are `Fn(Uuid) -> BoxFuture` so
/// callers can construct closures that capture their own state cheaply.
///
/// Hooks run **outside** any DB transaction (per DESIGN §3.5 hard-delete
/// flow); they MAY open their own transactions internally. They MUST NOT
/// open a transaction that holds `tenants` locks at exit — the pipeline
/// opens its own transaction immediately after the hooks complete.
pub type TenantHardDeleteHook =
    Arc<dyn Fn(Uuid) -> BoxFuture<'static, Result<(), HookError>> + Send + Sync>;
