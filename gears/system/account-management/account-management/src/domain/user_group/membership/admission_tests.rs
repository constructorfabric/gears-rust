#![allow(clippy::expect_used)]

use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::{Addition, AdditionFacts, Eligibility, Refusal, Standing};
use crate::domain::error::DomainError;
use crate::domain::user_group::grants::GrantMode::{self, Required};
use crate::domain::user_group::grants::StoredGrantMode;
use crate::domain::user_group::membership::model::AdmissionSnapshot;
use crate::domain::user_group::model::{UserGroupModel, UserGroupState};

const GROUP: Uuid = Uuid::from_u128(0x1);
const MAX: u32 = 3;
const DEADLINE: OffsetDateTime = OffsetDateTime::UNIX_EPOCH;
const SNAPSHOT: AdmissionSnapshot = AdmissionSnapshot {
    membership_revision: 7,
    write_revision: 70,
    deadline: DEADLINE,
};

/// Everything is as it was at the snapshot, and there is room for one more group.
fn facts() -> AdditionFacts {
    AdditionFacts {
        eligibility: Eligibility {
            group: UserGroupModel {
                tenant_id: Uuid::from_u128(0xA),
                id: GROUP,
                name: "Night shift".to_owned(),
                state: UserGroupState::Active,
                version: 4,
                membership_revision: SNAPSHOT.membership_revision,
                created_at: DEADLINE,
                updated_at: DEADLINE,
            },
            user_is_being_deleted: false,
            stored_mode: Some(StoredGrantMode::Required),
        },
        removed_since: false,
        now: DEADLINE,
        standing: Standing::NoMember { groups: 2 },
    }
}

/// The facts with this difference.
fn but(change: impl FnOnce(&mut AdditionFacts)) -> AdditionFacts {
    let mut facts = facts();
    change(&mut facts);
    facts
}

fn decide(facts: &AdditionFacts) -> Result<Addition, Refusal> {
    facts.decide(Required, &SNAPSHOT, MAX)
}

#[track_caller]
fn assert_conflict(facts: &AdditionFacts, expected: &str) {
    match decide(facts) {
        Err(Refusal::Error(DomainError::UserGroupConflict { reason, .. }))
            if reason.as_wire() == expected => {}
        other => panic!("expected {expected}, got {other:?}"),
    }
}

/// The deadline itself is in time.
#[test]
fn a_link_is_stored_while_everything_is_as_it_was_checked() {
    assert_eq!(decide(&facts()).expect("allowed"), Addition::StoreLink);
    // The group was renamed. That changes nobody's rights.
    let renamed = but(|facts| facts.eligibility.group.version += 1);
    assert_eq!(decide(&renamed).expect("allowed"), Addition::StoreLink);
}

/// An addition is not made again by AM itself, because the removal was confirmed to
/// somebody.
#[test]
fn whatever_has_changed_since_the_snapshot_ends_the_addition() {
    for changed in [
        but(|facts| facts.removed_since = true),
        but(|facts| facts.now = DEADLINE + Duration::microseconds(1)),
        but(|facts| facts.eligibility.group.membership_revision += 1),
    ] {
        assert_conflict(&changed, "GROUP_CHANGED");
        // A link that is there does not help: the user can have lost it since.
        let member = AdditionFacts {
            standing: Standing::Member,
            ..changed
        };
        assert_conflict(&member, "GROUP_CHANGED");
    }
}

#[test]
fn nobody_joins_while_the_group_or_the_user_is_being_deleted() {
    let deleting = |facts: &mut AdditionFacts| {
        facts.eligibility.group.state = UserGroupState::Deleting;
    };
    assert_conflict(&but(deleting), "GROUP_DELETING");
    let user = |facts: &mut AdditionFacts| facts.eligibility.user_is_being_deleted = true;
    assert_conflict(&but(user), "USER_DELETION_PENDING");
}

#[test]
fn nobody_joins_while_another_mode_is_stored() {
    for (process, stored) in [
        (Required, Some(StoredGrantMode::Disabled)),
        (Required, Some(StoredGrantMode::Closing)),
        (Required, None),
        (GrantMode::Disabled, Some(StoredGrantMode::Required)),
        (GrantMode::Disabled, Some(StoredGrantMode::Closing)),
        (GrantMode::Disabled, None),
    ] {
        let facts = but(|facts| facts.eligibility.stored_mode = stored);

        let decided = facts.decide(process, &SNAPSHOT, MAX);

        assert!(
            matches!(decided, Err(Refusal::OtherMode(other)) if other == stored),
            "{process} and {stored:?}: {decided:?}"
        );
    }
    let disabled = but(|facts| facts.eligibility.stored_mode = Some(StoredGrantMode::Disabled));
    let decided = disabled.decide(GrantMode::Disabled, &SNAPSHOT, MAX);
    assert_eq!(decided.expect("both are the same"), Addition::StoreLink);
}

#[test]
fn a_user_joins_groups_up_to_the_limit() {
    let in_groups = |groups| but(|facts| facts.standing = Standing::NoMember { groups });

    assert_eq!(decide(&in_groups(2)).expect("room"), Addition::StoreLink);
    // The limit can have been lowered since.
    for full in [3, 4] {
        let decided = decide(&in_groups(full));
        assert!(
            matches!(
                decided,
                Err(Refusal::Error(
                    DomainError::UserGroupMembershipQuotaExceeded { max: MAX }
                ))
            ),
            "{full}: {decided:?}"
        );
    }
}

#[test]
fn a_member_stays_one_without_a_change() {
    let member = but(|facts| facts.standing = Standing::Member);
    assert_eq!(decide(&member).expect("a member"), Addition::Nothing);
}

/// A request that meets several of them gets the first one.
#[test]
fn the_reasons_have_an_order() {
    let mut everything = but(|facts| {
        facts.eligibility.group.state = UserGroupState::Deleting;
        facts.eligibility.user_is_being_deleted = true;
        facts.eligibility.stored_mode = None;
        facts.removed_since = true;
        facts.standing = Standing::NoMember { groups: 3 };
    });

    assert_conflict(&everything, "GROUP_DELETING");
    everything.eligibility.group.state = UserGroupState::Active;
    assert_conflict(&everything, "USER_DELETION_PENDING");
    everything.eligibility.user_is_being_deleted = false;
    let other_mode = decide(&everything);
    assert!(
        matches!(other_mode, Err(Refusal::OtherMode(None))),
        "{other_mode:?}"
    );
    everything.eligibility.stored_mode = Some(StoredGrantMode::Required);
    assert_conflict(&everything, "GROUP_CHANGED");
    everything.removed_since = false;
    let full = decide(&everything);
    assert!(
        matches!(
            full,
            Err(Refusal::Error(
                DomainError::UserGroupMembershipQuotaExceeded { .. }
            ))
        ),
        "{full:?}"
    );
}
