//! The first step of every compensation that removes the `IdP` part of a
//! tenant: the row is claimed.
//!
//! An error of `activate_tenant` does not say that the tenant is not active.
//! The COMMIT can reach the database and only its answer gets lost. So a
//! compensation never starts from the error. It claims the row, then it calls
//! the `IdP`, then it deletes the row. A claimed row cannot be activated, and
//! an active row cannot be claimed.
//!
//! The reaper can remove the row while `provision_tenant` still runs. The saga
//! then puts it back, claimed, and goes on from there: while the claim holds, the
//! row keeps the id from everybody else, and the reaper finds the row if the
//! saga does not finish.
//!
//! When the `IdP` does not say how the provisioning ended, the saga calls it no
//! more. It only makes sure that the row is there for the reaper
//! ([`keep_for_reaper`]).

use std::time::Duration;

use serde_json::Value;
use time::OffsetDateTime;
use tokio::time::{Instant, timeout, timeout_at};
use toolkit_macros::domain_model;
use toolkit_security::AccessScope;
use tracing::warn;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::tenant::model::{TenantModel, TenantStatus};
use crate::domain::tenant::repo::TenantRepo;
use crate::domain::tenant::service::check_idp_metadata_size;

/// How long a saga gives [`claim_for_compensation`], [`claim_or_put_back`],
/// [`keep_for_reaper`] and [`release_claim`].
/// The reaper needs a moment for its `IdP` call and the delete, and so does an
/// activation whose COMMIT is on its way. A transaction of a broken connection
/// can hold the row much longer. A claim counts from the moment when it was
/// sent, so this is short beside the time that a claim lasts.
pub const PATIENCE: Duration = Duration::from_secs(5);

/// How long an `IdP` call may run on the claim of a row. A claim counts for 10
/// minutes (`RETENTION_CLAIM_TTL` of the storage). Then another worker can take
/// it over and create the tenant again, and a late call would hit the new one.
pub const CLAIM_USE: Duration = Duration::from_mins(8);

/// The time between two looks at that row.
const PAUSE: Duration = Duration::from_millis(500);

/// What [`claim_for_compensation`] or [`claim_or_put_back`] has found.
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
    /// The row of the caller is gone: another worker has removed it. Another
    /// request may be creating the tenant again with the same id.
    ///
    /// That does not say that the `IdP` has nothing. The reaper removes a row
    /// when the `IdP` does not know the tenant, and a provisioning that still
    /// runs can finish after that. Without a row there is no claim, so the
    /// caller must not call the `IdP`. A saga whose provisioning has finished
    /// uses [`claim_or_put_back`], which gives this answer only when the row
    /// could not be put back.
    Gone,
    /// Another worker holds the row, it is parked for an operator, or somebody
    /// has changed the tenant since. It is not for the caller to undo. The
    /// worker can have had its answer from the `IdP` already, as for
    /// [`Self::Gone`].
    Held,
}

/// [`CompensationClaim::Held`] in a log line.
pub const NOT_FREE: &str = "held by another worker, parked, or changed since";

/// Claim the row that the caller knows as `row`, or say why it cannot be
/// claimed.
///
/// A claim that is given up after `patience` can still be stored; the reaper
/// then takes the row when that claim is old.
///
/// # Errors
///
/// The error of the repository, or no answer in time. Then nobody knows what
/// became of the tenant, and the caller must leave its `IdP` part alone.
pub async fn claim_for_compensation<R: TenantRepo>(
    repo: &R,
    row: &TenantModel,
    patience: Duration,
) -> Result<CompensationClaim, DomainError> {
    let claim = timeout(patience, claim_once(repo, row)).await;
    claim.unwrap_or_else(|_| Err(no_answer("claim")))
}

async fn claim_once<R: TenantRepo>(
    repo: &R,
    row: &TenantModel,
) -> Result<CompensationClaim, DomainError> {
    let scope = AccessScope::allow_all();
    let worker_id = Uuid::new_v4();
    let now = OffsetDateTime::now_utc();
    if repo
        .claim_provisioning(&scope, row.id, row.created_at, worker_id, now)
        .await?
    {
        return Ok(CompensationClaim::Claimed(worker_id));
    }
    Ok(match repo.find_by_id(&scope, row.id).await? {
        Some(found) if found.status == TenantStatus::Active => CompensationClaim::Active(found),
        Some(found) if found.created_at == row.created_at => CompensationClaim::Held,
        _ => CompensationClaim::Gone,
    })
}

/// [`claim_for_compensation`] for a saga whose `provision_tenant` has
/// finished, so that the `IdP` part exists and nobody else may know of it.
///
/// * If the row is gone, it is put back with the claim of the caller
///   ([`TenantRepo::put_back_provisioning`]), and the answer is
///   [`CompensationClaim::Claimed`].
/// * If another worker holds the row, or another request has the id, this looks
///   again until `patience` is over. The reaper can have had its answer from
///   the `IdP` before the provisioning finished. When it lets go of the row,
///   the caller can remove the part.
///
/// A row that cannot be put back because of an error of the repository is tried
/// again as well, and is [`CompensationClaim::Gone`] in the end.
///
/// `patience` limits the calls of the repository too, the insert as well as the
/// claim.
///
/// # Errors
///
/// As [`claim_for_compensation`].
pub async fn claim_or_put_back<R: TenantRepo>(
    repo: &R,
    provisioned: &TenantModel,
    idp_metadata: Option<&Value>,
    patience: Duration,
) -> Result<CompensationClaim, DomainError> {
    // A blob over the cap is not stored, here as in the saga.
    let idp_metadata =
        idp_metadata.filter(|blob| check_idp_metadata_size("compensation", Some(blob)).is_ok());
    let end = Instant::now() + patience;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        let claim = claim_for_compensation(repo, provisioned, left).await?;
        match claim {
            CompensationClaim::Claimed(_) | CompensationClaim::Active(_) => return Ok(claim),
            CompensationClaim::Gone => {
                let worker_id = Uuid::new_v4();
                let now = OffsetDateTime::now_utc();
                let scope = AccessScope::allow_all();
                let stored =
                    repo.put_back_provisioning(&scope, provisioned, idp_metadata, worker_id, now);
                let stored = timeout_at(end, stored).await;
                match stored.unwrap_or_else(|_| Err(no_answer("insert"))) {
                    Ok(true) => return Ok(CompensationClaim::Claimed(worker_id)),
                    Ok(false) => {}
                    // If only the answer was lost, the next look finds the row
                    // held, and the reaper takes it when the claim is old.
                    Err(err) => warn!(
                        target: "am.tenant.saga",
                        tenant_id = %provisioned.id,
                        error = %err,
                        "compensation: the row that the reaper has removed was not put back"
                    ),
                }
            }
            CompensationClaim::Held => {}
        }
        if Instant::now() + PAUSE >= end {
            return Ok(claim);
        }
        tokio::time::sleep(PAUSE).await;
    }
}

/// Whether the reaper can have been at `row`, or will be there soon: the row has
/// at least half of the provisioning timeout behind it. The other half is what
/// the clocks of two replicas may differ by, and the time that an `IdP` which is
/// still at work has left before the reaper asks it.
#[must_use]
pub fn reaper_is_near(row: &TenantModel, provisioning_timeout: Duration) -> bool {
    OffsetDateTime::now_utc() - row.created_at >= provisioning_timeout / 2
}

/// Make sure that the reaper finds the row of a provisioning when nobody knows
/// how it ended, so that the reaper removes what the `IdP` may have. For a row
/// that the reaper can have been at ([`reaper_is_near`]); a younger one is there
/// and needs nothing.
///
/// The reaper can have asked the `IdP` while the provisioning still ran. That
/// the `IdP` did not know the tenant then says nothing about the end. So this
/// claims the row, waits for a worker that holds it and puts a removed row back,
/// as [`claim_or_put_back`] does.
///
/// The caller must neither release the claim nor call the `IdP`. The `IdP` can
/// still be at work, and without the claim the reaper would ask it at once. The
/// reaper takes the row when the claim is old.
///
/// After any answer but [`CompensationClaim::Claimed`] an `IdP` part can remain
/// that nothing in AM points to.
///
/// # Errors
///
/// The error of the repository, or no answer in time. This tries again until
/// `patience` is over: nobody has tried to activate the tenant, so an error
/// leaves no question open that a second look does not answer.
pub async fn keep_for_reaper<R: TenantRepo>(
    repo: &R,
    row: &TenantModel,
    patience: Duration,
) -> Result<CompensationClaim, DomainError> {
    let end = Instant::now() + patience;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        let kept = claim_or_put_back(repo, row, None, left).await;
        if kept.is_ok() || Instant::now() + PAUSE >= end {
            return kept;
        }
        tokio::time::sleep(PAUSE).await;
    }
}

/// Give back a row that the caller has claimed and did not delete, so that the
/// reaper finds it as early as an unclaimed one.
///
/// This waits for [`PATIENCE`], whatever deadline the caller has. After an
/// `IdP` call that has used up the deadline nothing would be left for the
/// release, and the row would stay claimed for no reason.
///
/// # Errors
///
/// The error of the repository, or no answer in time. The reaper then takes the
/// row when the claim is old.
pub async fn release_claim<R: TenantRepo>(
    repo: &R,
    tenant_id: Uuid,
    worker_id: Uuid,
) -> Result<(), DomainError> {
    let scope = AccessScope::allow_all();
    let release = repo.clear_retention_claim(&scope, tenant_id, worker_id);
    let release = timeout(PATIENCE, release).await;
    release.unwrap_or_else(|_| Err(no_answer("release")))
}

fn no_answer(to: &str) -> DomainError {
    DomainError::service_unavailable(format!(
        "the database has not answered the {to} of the row in time"
    ))
}
