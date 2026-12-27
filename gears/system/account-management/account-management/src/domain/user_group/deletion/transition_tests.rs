#![allow(clippy::expect_used)]

use time::OffsetDateTime;
use uuid::Uuid;

use super::{Beginning, Ending, EndingFacts, GroupChange, begin};
use crate::domain::error::DomainError;
use crate::domain::user_group::audit::AuditActor;
use crate::domain::user_group::deletion::model::DeletionOutcome::{self, Blocked, Deleted};
use crate::domain::user_group::deletion::model::{Attempt, GroupDeletion};
use crate::domain::user_group::grants::GrantMode;
use crate::domain::user_group::grants::StoredGrantMode::{self, Closing, Disabled, Required};
use crate::domain::user_group::model::{UserGroupModel, UserGroupState};

const TENANT: Uuid = Uuid::from_u128(0xA);
const GROUP: Uuid = Uuid::from_u128(0x1);
const OPERATION: Uuid = Uuid::from_u128(0x2);

/// Version 4 and membership revision 7.
fn group(state: UserGroupState) -> UserGroupModel {
    UserGroupModel {
        tenant_id: TENANT,
        id: GROUP,
        name: "Night shift".to_owned(),
        state,
        version: 4,
        membership_revision: 7,
        created_at: OffsetDateTime::UNIX_EPOCH,
        updated_at: OffsetDateTime::UNIX_EPOCH,
    }
}

/// Of this group, and not over.
fn deletion() -> GroupDeletion {
    GroupDeletion {
        operation_id: OPERATION,
        tenant_id: TENANT,
        group_id: GROUP,
        actor: AuditActor {
            subject_id: Uuid::from_u128(0xCAFE),
            subject_type: None,
            subject_tenant_id: TENANT,
        },
        correlation_id: None,
        outcome: None,
    }
}

// ---- The beginning ----------------------------------------------------------

/// The new revision ends the additions that are being checked, and the new version
/// ends the edits.
#[test]
fn a_deletion_starts_with_a_new_version_and_a_new_membership_revision() {
    let begun = begin(&group(UserGroupState::Active), 4, None).expect("it starts");

    let expected = GroupChange {
        state: UserGroupState::Deleting,
        version: 5,
        membership_revision: 8,
    };
    assert_eq!(begun, Beginning::Start(expected));
}

#[test]
fn a_group_is_deleted_once_at_a_time() {
    let running = Some(deletion());
    let begun = begin(&group(UserGroupState::Deleting), 4, running).expect("it runs");
    assert_eq!(begun, Beginning::Join(deletion()));
}

/// Also while a deletion runs: its beginning has changed the version.
#[test]
fn another_version_starts_nothing_and_finds_nothing() {
    for (state, running) in [
        (UserGroupState::Active, None),
        (UserGroupState::Deleting, Some(deletion())),
    ] {
        for expected_version in [3, 5] {
            let begun = begin(&group(state), expected_version, running.clone());
            assert!(
                matches!(begun, Err(DomainError::UserGroupPreconditionFailed { .. })),
                "{begun:?}"
            );
        }
    }
}

// ---- The end ----------------------------------------------------------------

fn facts(state: UserGroupState, stored_mode: Option<StoredGrantMode>) -> EndingFacts {
    EndingFacts {
        deletion: deletion(),
        stored_mode,
        group: Some(group(state)),
    }
}

fn decide(facts: &EndingFacts, outcome: DeletionOutcome) -> Ending {
    let ending = facts.decide(GrantMode::Required, outcome);
    ending.expect("a decision")
}

/// The membership revision has changed at the beginning already, and no addition can
/// have begun since.
#[test]
fn a_blocked_group_is_active_again_with_a_new_version() {
    let facts = facts(UserGroupState::Deleting, Some(Required));

    let expected = GroupChange {
        state: UserGroupState::Active,
        version: 5,
        membership_revision: 7,
    };
    assert_eq!(decide(&facts, Blocked), Ending::Keep(expected));
    assert_eq!(decide(&facts, Deleted), Ending::Delete);
}

/// The group is active, deleted or in a later deletion by then. None of that matters.
#[test]
fn a_deletion_that_is_over_keeps_its_outcome() {
    for before in [Blocked, Deleted] {
        for state in [UserGroupState::Active, UserGroupState::Deleting] {
            for stored_mode in [Some(Required), Some(Closing), None] {
                let mut over = facts(state, stored_mode);
                over.deletion.outcome = Some(before);
                let kept = Ending::Nothing(Attempt::Ended {
                    outcome: before,
                    by_this_attempt: false,
                });
                for later in [Blocked, Deleted] {
                    assert_eq!(decide(&over, later), kept);
                }
                over.group = None;
                assert_eq!(decide(&over, Deleted), kept);
            }
        }
    }
}

/// The process has asked nobody, or somebody who does not decide any more.
#[test]
fn an_outcome_counts_only_in_the_stored_mode() {
    for stored in [Some(Disabled), Some(Closing), None] {
        let deleting = facts(UserGroupState::Deleting, stored);
        // These two contradict their deletion. But this process has nothing to say about
        // it, and a sweep in the stored mode finds the same.
        let active = facts(UserGroupState::Active, stored);
        let gone = EndingFacts {
            group: None,
            ..deleting.clone()
        };
        for facts in [deleting, active, gone] {
            for outcome in [Blocked, Deleted] {
                let nothing = Ending::Nothing(Attempt::OtherMode(stored));
                assert_eq!(decide(&facts, outcome), nothing);
            }
        }
    }
    let facts = facts(UserGroupState::Deleting, Some(Disabled));
    let ending = facts.decide(GrantMode::Disabled, Deleted);
    assert_eq!(ending.expect("the same mode"), Ending::Delete);
}

#[test]
fn a_contradiction_in_the_store_ends_nothing_and_names_the_deletion() {
    let active = facts(UserGroupState::Active, Some(Required));
    let gone = EndingFacts {
        group: None,
        ..active.clone()
    };
    for (facts, state) in [
        (active, "is not being deleted"),
        (gone, "is not there any more"),
    ] {
        for outcome in [Blocked, Deleted] {
            let ending = facts.decide(GrantMode::Required, outcome);

            let Err(DomainError::Internal { diagnostic, .. }) = ending else {
                panic!("expected an internal error, got {ending:?}");
            };
            for part in [state, &GROUP.to_string(), &OPERATION.to_string()] {
                assert!(diagnostic.contains(part), "no {part} in: {diagnostic}");
            }
        }
    }
}
