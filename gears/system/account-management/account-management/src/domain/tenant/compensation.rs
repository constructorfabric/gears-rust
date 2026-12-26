//! The first step of every compensation that removes the `IdP` part of a
//! tenant: the row is claimed.
//!
//! An error of `activate_tenant` does not say that the tenant is not active.
//! The COMMIT can reach the database and only its answer gets lost. So a
//! compensation never starts from the error. It claims the row, then it calls
//! the `IdP`, then it deletes the row. A claimed row cannot be activated, and
//! an active row cannot be claimed.

use time::OffsetDateTime;
use toolkit_macros::domain_model;
use toolkit_security::AccessScope;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::tenant::model::{TenantModel, TenantStatus};
use crate::domain::tenant::repo::TenantRepo;

/// What [`claim_for_compensation`] has found.
#[domain_model]
#[derive(Debug)]
pub enum CompensationClaim {
    /// The tenant was not activated, and now it cannot be. The caller may call
    /// the `IdP`. It then deletes the row or releases the claim, both with this
    /// worker id.
    Claimed(Uuid),
    /// The tenant is active. Nothing may be undone. If the row of the caller
    /// is gone, this can be a tenant that another request has created again
    /// with the same id. `created_at` tells them apart.
    Active(TenantModel),
    /// The row is gone: another worker has removed it. That does not say that
    /// the `IdP` has nothing. The reaper removes a row when the `IdP` does not
    /// know the tenant, and a provisioning that still runs can finish after
    /// that. Without a row there is no claim, so the caller must not call the
    /// `IdP`. It can only tell the operator.
    Gone,
    /// Another worker holds the row, it is parked for an operator, or somebody
    /// has changed the tenant since. It is not for the caller to undo. The
    /// worker can have had its answer from the `IdP` already, as for
    /// [`Self::Gone`].
    Held,
}

/// [`CompensationClaim::Held`] in a log line.
pub const NOT_FREE: &str = "held by another worker, parked, or changed since";

/// Claim the row of `tenant_id`, or say why it cannot be claimed.
///
/// # Errors
///
/// The error of the repository. Then nobody knows what became of the tenant,
/// and the caller must leave its `IdP` part alone.
pub async fn claim_for_compensation<R: TenantRepo>(
    repo: &R,
    tenant_id: Uuid,
) -> Result<CompensationClaim, DomainError> {
    let scope = AccessScope::allow_all();
    let worker_id = Uuid::new_v4();
    let now = OffsetDateTime::now_utc();
    if repo
        .claim_provisioning(&scope, tenant_id, worker_id, now)
        .await?
    {
        return Ok(CompensationClaim::Claimed(worker_id));
    }
    Ok(match repo.find_by_id(&scope, tenant_id).await? {
        Some(row) if row.status == TenantStatus::Active => CompensationClaim::Active(row),
        Some(_) => CompensationClaim::Held,
        None => CompensationClaim::Gone,
    })
}
