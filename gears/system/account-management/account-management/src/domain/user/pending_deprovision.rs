//! Storage port for the deletions of users.
//!
//! The provider and AM cannot delete a user in one step, and the answer of the
//! provider can get lost. So a deletion has a record, and the record has a
//! [`DeletionPhase`]:
//!
//! 1. `UserService::delete_user` confirms that the user is in the tenant of the
//!    request, records an attempt ([`PendingDeprovisionRepo::begin`]) and only
//!    then asks the provider to delete the user. Afterwards nobody could tell
//!    "already gone" from "never in this tenant": both are a plain 404 of a
//!    dedicated realm.
//! 2. When the provider has said that the user is gone, the links of the user
//!    to user groups are removed ([`PendingDeprovisionRepo::confirmed`]).
//! 3. When the Resource Group cleanup and the principal-lifecycle hooks of
//!    other gears have succeeded, the deletion is over
//!    ([`PendingDeprovisionRepo::completed`]).
//!
//! A deletion that stops on the way is finished by a repeated request, or by
//! the sweep in [`crate::domain::user::retirement`]. The user cannot be added
//! to a group while there is a record, whatever its phase is.

use std::time::Duration;

use async_trait::async_trait;
use time::OffsetDateTime;
use toolkit_macros::domain_model;
use uuid::Uuid;

use crate::domain::after_commit::AfterCommit;
use crate::domain::error::DomainError;
use crate::domain::user_group::audit::RequestedBy;
use crate::domain::user_group::membership::model::ADMISSION_LIFETIME;

/// How long a deletion must stand still before the sweep goes on with it, and
/// how long the record of a finished one stays after its confirmation.
///
/// A point read settles a deletion with an unknown outcome. So no request of
/// the last attempt may be on its way to the provider any more. AM sets no
/// limit of its own for that. The Keycloak plugin limits each HTTP request: by
/// default 5 s (`keycloak.http_request_timeout_ms`), at most 3 repetitions and
/// at most 5 s before each of them (`keycloak.http_retry_policy`), which is
/// 35 s. A deletion takes five requests, with a token among them, and so ends
/// within three minutes. A deployment that raises these settings a lot loses
/// the distance. Nothing gets lost then either: a late success still removes
/// the links, see [`PendingDeprovisionRepo::confirmed`].
///
/// An addition to a group can commit [`ADMISSION_LIFETIME`] after it has seen
/// that there is no record. The record must outlive it.
pub const SETTLE_AFTER: Duration = Duration::from_mins(5);

const _: () = assert!(ADMISSION_LIFETIME.whole_seconds() < SETTLE_AFTER.as_secs().cast_signed());

/// How far a deletion has come.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeletionPhase {
    /// The provider was asked to delete the user, and its answer is not known.
    /// Every record of a release without phases is one of these.
    Pending,
    /// The user is gone and the links are removed. The Resource Group cleanup
    /// or a hook is missing.
    Confirmed,
    /// Nothing is left to do. The record only outlives the additions that began
    /// before the deletion.
    Completed,
}

impl DeletionPhase {
    pub const ALL: [Self; 3] = [Self::Pending, Self::Confirmed, Self::Completed];

    /// The `SMALLINT` encoding of the `pending_user_deprovisions.state` column.
    #[must_use]
    pub const fn as_smallint(self) -> i16 {
        match self {
            Self::Pending => 0,
            Self::Confirmed => 1,
            Self::Completed => 2,
        }
    }

    /// Decode `pending_user_deprovisions.state`. `None` for an unknown value.
    #[must_use]
    pub fn from_smallint(value: i16) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|phase| phase.as_smallint() == value)
    }

    /// The label of the metrics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Confirmed => "confirmed",
            Self::Completed => "completed",
        }
    }
}

/// One attempt to delete a user. It has a type of its own, because it stands beside the
/// ids of the tenant and of the user.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttemptId(pub Uuid);

impl AttemptId {
    /// The id of a new attempt.
    #[must_use]
    pub fn issue() -> Self {
        Self(Uuid::new_v4())
    }
}

/// The record of a deletion.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingDeletion {
    pub tenant_id: Uuid,
    pub user_id: Uuid,
    pub phase: DeletionPhase,
    /// The last attempt. `None` for a record of a release without attempts, and
    /// for a confirmation that found no record.
    pub attempt_id: Option<AttemptId>,
    /// Who has made the last attempt. The audit names them also when the sweep goes
    /// on with the deletion. `None` for a record of a release that does not store it.
    pub requested_by: Option<RequestedBy>,
    /// When the first attempt began.
    pub created_at: OffsetDateTime,
    /// The last progress, or the last time that the sweep failed.
    pub updated_at: OffsetDateTime,
    /// When it was first known that the user is gone. `None` while the deletion is
    /// [`DeletionPhase::Pending`].
    pub confirmed_at: Option<OffsetDateTime>,
}

/// What [`PendingDeprovisionRepo::confirmed`] has found.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirmation {
    /// The user is gone. The Resource Group cleanup and the hooks follow.
    CleanupFollows,
    /// The deletion is [`DeletionPhase::Completed`]: another request or the
    /// sweep has finished it. The Resource Group cleanup and the hooks have run
    /// and must not run again.
    CompletedBefore,
}

/// How many deletions are recorded.
#[domain_model]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeletionBacklog {
    pub pending: u64,
    pub confirmed: u64,
    pub completed: u64,
    /// When the oldest deletion that is not completed began.
    pub oldest_unfinished: Option<OffsetDateTime>,
}

/// The records of user deletions, keyed by `(tenant_id, user_id)`.
///
/// Every change of a record and every write to the user groups of the tenant
/// take turns. A change that nobody can make at the moment fails with
/// [`DomainError::Aborted`] when database contention outlasts the retries, and
/// with [`DomainError::ServiceUnavailable`] when too many changes are waiting, in
/// the tenant or in the process, or the database is not available. It can be repeated.
/// After [`DomainError::outcome_unknown`] nobody knows whether it was made, and a
/// repetition does no harm either.
///
/// Only [`Self::begin`] needs an active tenant. What was started is finished in
/// a suspended tenant too.
#[async_trait]
pub trait PendingDeprovisionRepo: Send + Sync {
    /// Record that `attempt` is about to delete the user, in the place of every
    /// earlier attempt and from any phase. An earlier confirmation is forgotten: the
    /// provider still has the user, or has another one with the same id. The record
    /// keeps `requested_by` for the audit.
    ///
    /// # Errors
    ///
    /// * [`DomainError::NotFound`] when the tenant does not exist.
    /// * [`DomainError::TenantNotActive`] when the tenant is not active.
    /// * The errors of every change, see the trait.
    ///
    /// After an error the caller must not ask the `IdP` to delete the user.
    async fn begin(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
        attempt: AttemptId,
        requested_by: &RequestedBy,
    ) -> Result<(), DomainError>;

    /// The record of the user.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be read.
    async fn find(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<Option<PendingDeletion>, DomainError>;

    /// The provider has refused `attempt` for good and deleted nothing. Remove
    /// the record if it is [`DeletionPhase::Pending`] and holds this attempt.
    /// `false` when it stays: a refusal says nothing about another attempt.
    ///
    /// # Errors
    ///
    /// The errors of every change, see the trait.
    async fn refused(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
        attempt: AttemptId,
    ) -> Result<bool, DomainError>;

    /// The user is gone. Remove its links to the user groups of the tenant and
    /// store [`DeletionPhase::Confirmed`], in one transaction with one audit
    /// event for each link. A record that is [`DeletionPhase::Completed`] stays
    /// as it is. `requested_by` is for these events, and `None` when nobody knows who
    /// has asked. The record keeps who has made the last attempt.
    ///
    /// It does not matter who has found out, which attempt the record holds and
    /// whether there is one: a user who is gone does not come back under the
    /// same id while a deletion runs. The time of the first confirmation since
    /// [`Self::begin`] is kept.
    ///
    /// `after_commit` is called when this call has confirmed the deletion, and
    /// not when it was confirmed or completed already.
    ///
    /// # Errors
    ///
    /// * [`DomainError::NotFound`] when the tenant does not exist.
    /// * The errors of every change, see the trait.
    async fn confirmed(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
        requested_by: Option<RequestedBy>,
        after_commit: AfterCommit,
    ) -> Result<Confirmation, DomainError>;

    /// The cleanup and every hook have succeeded. A record that is not
    /// [`DeletionPhase::Confirmed`] stays as it is, and the result is `false`.
    ///
    /// `after_commit` is called when this call has completed the record. A
    /// request and the sweep can come to the end of the same deletion. So only
    /// one of them is told, and writes that the user is gone.
    ///
    /// # Errors
    ///
    /// The errors of every change, see the trait.
    async fn completed(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
        after_commit: AfterCommit,
    ) -> Result<bool, DomainError>;

    /// Up to `limit` records in `phase` that nothing has happened to for
    /// `idle_for`, the oldest first. The records of deleted tenants are not
    /// among them. They go with their tenant.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be read.
    async fn unfinished(
        &self,
        phase: DeletionPhase,
        idle_for: Duration,
        limit: u64,
    ) -> Result<Vec<PendingDeletion>, DomainError>;

    /// The user of `row` still exists, so the deletion did not happen. Remove
    /// the record if nothing has happened to it since it was read. `false` when
    /// it stays.
    ///
    /// `after_commit` is called when this call has removed the record.
    ///
    /// # Errors
    ///
    /// The errors of every change, see the trait.
    async fn not_deleted(
        &self,
        row: &PendingDeletion,
        after_commit: AfterCommit,
    ) -> Result<bool, DomainError>;

    /// The sweep could not go on with `row`. Put it behind the other records if
    /// nothing has happened to it since it was read. This does not wait for the
    /// write row of the tenant, and changes nothing when somebody is changing the
    /// record at the moment.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be written.
    async fn postpone(&self, row: &PendingDeletion) -> Result<(), DomainError>;

    /// Remove up to `limit` records that are [`DeletionPhase::Completed`] and
    /// were confirmed at least [`SETTLE_AFTER`] ago. Returns their number.
    ///
    /// Unlike [`Self::unfinished`] it does not spare the records of deleted
    /// tenants, because nothing is left to do for them.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be written.
    async fn delete_expired(&self, limit: u64) -> Result<u64, DomainError>;

    /// Count the records of the tenants that are not deleted.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be read.
    async fn backlog(&self) -> Result<DeletionBacklog, DomainError>;
}
