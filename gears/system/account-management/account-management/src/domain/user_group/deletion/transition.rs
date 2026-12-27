//! The rules of a group deletion: what each of its two transactions does with the
//! group.
//!
//! They are functions of what is stored. The adapter reads that under the write row
//! of the tenant and asks here, so the answer still holds when it writes.

use toolkit_macros::domain_model;

use super::model::{Attempt, DeletionOutcome, GroupDeletion};
use crate::domain::error::DomainError;
use crate::domain::user_group::grants::{GrantMode, StoredGrantMode};
use crate::domain::user_group::model::{UserGroupModel, UserGroupState};

/// What a step of a deletion changes in the row of the group.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupChange {
    pub state: UserGroupState,
    pub version: i64,
    pub membership_revision: i64,
}

/// What the first transaction has to do.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Beginning {
    /// Change the group and store its deletion.
    Start(GroupChange),
    /// Nothing. The request belongs to this deletion.
    Join(GroupDeletion),
}

/// Begin to delete `group`. `running` is its deletion that is not over.
///
/// The group gets a new version and a new membership revision. So every edit and
/// every addition that was checked before is out of date, also if the group stays.
///
/// # Errors
///
/// [`DomainError::UserGroupPreconditionFailed`] when the group does not have
/// `expected_version`. The beginning of a deletion changes the version, so a second
/// request has read the group since.
pub fn begin(
    group: &UserGroupModel,
    expected_version: i64,
    running: Option<GroupDeletion>,
) -> Result<Beginning, DomainError> {
    group.demand_version(expected_version)?;
    if let Some(running) = running {
        return Ok(Beginning::Join(running));
    }
    Ok(Beginning::Start(GroupChange {
        state: UserGroupState::Deleting,
        version: group.version + 1,
        membership_revision: group.membership_revision + 1,
    }))
}

/// What the second transaction finds.
#[domain_model]
#[derive(Debug, Clone)]
pub struct EndingFacts {
    pub deletion: GroupDeletion,
    pub stored_mode: Option<StoredGrantMode>,
    /// `None` when the group is not there.
    pub group: Option<UserGroupModel>,
}

/// What the second transaction has to do.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    /// Change nothing. This is what came of the attempt.
    Nothing(Attempt),
    /// The group has a role and stays.
    Keep(GroupChange),
    /// Delete the group with its links.
    Delete,
}

impl EndingFacts {
    /// End the deletion with `outcome`, which the process has found out in the grant
    /// mode `process`.
    ///
    /// A deletion that is over keeps its outcome. While another mode is stored, what
    /// the process has found out counts for nothing. A group that stays has a new
    /// version. Its membership revision has changed at the beginning already.
    ///
    /// # Errors
    ///
    /// [`DomainError::Internal`] when the group is not there or is not being deleted
    /// although its deletion is not over. The stored data contradict each other then,
    /// and every later attempt finds the same.
    pub fn decide(
        &self,
        process: GrantMode,
        outcome: DeletionOutcome,
    ) -> Result<Ending, DomainError> {
        let Self {
            deletion,
            stored_mode,
            group,
        } = self;
        if let Some(outcome) = deletion.outcome {
            return Ok(Ending::Nothing(Attempt::Ended {
                outcome,
                by_this_attempt: false,
            }));
        }
        if *stored_mode != Some(process.into()) {
            return Ok(Ending::Nothing(Attempt::OtherMode(*stored_mode)));
        }
        let Some(group) = group else {
            return Err(contradiction(deletion, "is not there any more"));
        };
        if group.state != UserGroupState::Deleting {
            return Err(contradiction(deletion, "is not being deleted"));
        }
        Ok(match outcome {
            DeletionOutcome::Blocked => Ending::Keep(GroupChange {
                state: UserGroupState::Active,
                version: group.version + 1,
                membership_revision: group.membership_revision,
            }),
            DeletionOutcome::Deleted => Ending::Delete,
        })
    }
}

fn contradiction(deletion: &GroupDeletion, state: &str) -> DomainError {
    DomainError::internal(format!(
        "user group {} {state}, but its deletion {} is not over",
        deletion.group_id, deletion.operation_id
    ))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "transition_tests.rs"]
mod transition_tests;
