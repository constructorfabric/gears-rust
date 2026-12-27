//! The rules of an addition: whether a user can join a group now.
//!
//! They are functions of what is stored. The adapter reads that in one transaction
//! and asks here. At the commit it holds the write row of the tenant, so the answer
//! still holds when it writes.

use time::OffsetDateTime;
use toolkit_macros::domain_model;

use crate::domain::error::{DomainError, UserGroupConflictReason};
use crate::domain::user_group::grants::{GrantMode, StoredGrantMode};
use crate::domain::user_group::membership::model::AdmissionSnapshot;
use crate::domain::user_group::model::UserGroupModel;

/// What the snapshot and the commit of an addition both look at.
#[domain_model]
#[derive(Debug, Clone)]
pub struct Eligibility {
    pub group: UserGroupModel,
    /// Whether a deletion of the user is recorded, in any phase.
    pub user_is_being_deleted: bool,
    pub stored_mode: Option<StoredGrantMode>,
}

/// Why the rules refuse an addition.
#[domain_model]
#[derive(Debug)]
pub enum Refusal {
    /// The error for the caller of the request.
    Error(DomainError),
    /// This mode is stored, and it is not the one of the process. It is a matter for
    /// the operator too, so whoever has asked passes it on to
    /// [`refuse_other_mode`](crate::domain::user_group::grants::refuse_other_mode).
    OtherMode(Option<StoredGrantMode>),
}

impl From<DomainError> for Refusal {
    fn from(err: DomainError) -> Self {
        Self::Error(err)
    }
}

impl Eligibility {
    /// Whether the user can become a member at all. `process` is the grant mode of
    /// this process.
    ///
    /// # Errors
    ///
    /// The first of these that is true:
    ///
    /// * [`DomainError::UserGroupConflict`] when the group or the user is being
    ///   deleted.
    /// * [`Refusal::OtherMode`] when another grant mode is stored, or none.
    pub fn demand(&self, process: GrantMode) -> Result<(), Refusal> {
        self.group.refuse_deleting()?;
        if self.user_is_being_deleted {
            return Err(DomainError::UserGroupConflict {
                reason: UserGroupConflictReason::UserDeletionPending,
                detail: "the user is being deleted".to_owned(),
            }
            .into());
        }
        if self.stored_mode != Some(process.into()) {
            return Err(Refusal::OtherMode(self.stored_mode));
        }
        Ok(())
    }
}

/// Where the user stands at the commit.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// The user is in the group already.
    Member,
    /// The user is not in it, and is in this number of groups of the tenant, whether
    /// or not the caller can see them.
    NoMember { groups: u64 },
}

/// What the commit of an addition finds.
#[domain_model]
#[derive(Debug, Clone)]
pub struct AdditionFacts {
    pub eligibility: Eligibility,
    /// Whether the user was removed from the group by a write after the snapshot.
    pub removed_since: bool,
    /// The time of the database. It must be read after the deletion of the user and
    /// the removal were looked for. The records of both go without a turn of their
    /// own, each at a time when this addition is past its deadline. With the time from
    /// before, a record that goes in between would be missed.
    pub now: OffsetDateTime,
    pub standing: Standing,
}

/// What the commit of an addition has to do.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Addition {
    StoreLink,
    /// The link is there. That is no change.
    Nothing,
}

impl AdditionFacts {
    /// Whether `snapshot`, which the identity provider and the grant authority have
    /// said yes to, is still true, and whether there is room for the user. `max` is
    /// the most groups of one user.
    ///
    /// # Errors
    ///
    /// The first of these that is true:
    ///
    /// * The errors of [`Eligibility::demand`].
    /// * [`DomainError::UserGroupConflict`] with `GROUP_CHANGED` when the user was
    ///   removed since, the deadline has passed or a deletion of the group has begun
    ///   since and was not carried out.
    /// * [`DomainError::UserGroupMembershipQuotaExceeded`] for a user who is in `max`
    ///   groups. A user who is in this one already is not counted.
    pub fn decide(
        &self,
        process: GrantMode,
        snapshot: &AdmissionSnapshot,
        max: u32,
    ) -> Result<Addition, Refusal> {
        self.eligibility.demand(process)?;
        let group = &self.eligibility.group;
        if self.removed_since
            || self.now > snapshot.deadline
            || group.membership_revision != snapshot.membership_revision
        {
            return Err(out_of_date(group).into());
        }
        match self.standing {
            Standing::Member => Ok(Addition::Nothing),
            Standing::NoMember { groups } if groups >= u64::from(max) => {
                Err(DomainError::UserGroupMembershipQuotaExceeded { max }.into())
            }
            Standing::NoMember { .. } => Ok(Addition::StoreLink),
        }
    }
}

fn out_of_date(group: &UserGroupModel) -> DomainError {
    DomainError::UserGroupConflict {
        reason: UserGroupConflictReason::GroupChanged,
        detail: format!(
            "while the new member was checked, the same user was removed from user group {} \
             or a deletion of the group began, or the checks took too long. Nothing was changed, \
             and the request can be sent again with the same `Idempotency-Key`",
            group.id
        ),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "admission_tests.rs"]
mod admission_tests;
