#![allow(clippy::expect_used)]

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use toolkit_macros::domain_model;
use uuid::Uuid;

use super::GrantMode::{Disabled, Required};
use super::{AssignmentCheck, GrantMode, GrantModeError, GrantModeRepo, GroupRef, settle_mode};
use crate::domain::error::DomainError;

const TENANT: Uuid = Uuid::from_u128(0xA);
const OTHER_TENANT: Uuid = Uuid::from_u128(0xB);

/// The operations of the store.
#[domain_model]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
    Load,
    StoreFirst,
    Change,
    GroupsAfter,
}

/// The stored mode and groups in memory, two groups per page.
#[domain_model]
#[derive(Default)]
struct Store {
    mode: Mutex<Option<GrantMode>>,
    groups: Vec<GroupRef>,
    /// What another process stores between the read and the write of this one.
    overtaken_by: Option<GrantMode>,
    /// What a third process stores right after the write of this one.
    changed_again_to: Option<GrantMode>,
    /// The operation that the database does not carry out.
    broken: Option<Operation>,
}

impl Store {
    fn with(mode: Option<GrantMode>) -> Self {
        Self {
            mode: Mutex::new(mode),
            ..Self::default()
        }
    }

    fn stored(&self) -> Option<GrantMode> {
        *self.mode.lock().expect("lock")
    }

    fn let_another_process_write(&self, mode: Option<GrantMode>) {
        if mode.is_some() {
            *self.mode.lock().expect("lock") = mode;
        }
    }

    fn carry_out(&self, operation: Operation) -> Result<(), DomainError> {
        if self.broken == Some(operation) {
            return Err(DomainError::service_unavailable("no database"));
        }
        Ok(())
    }
}

#[async_trait]
impl GrantModeRepo for Store {
    async fn load(&self) -> Result<Option<GrantMode>, DomainError> {
        self.carry_out(Operation::Load)?;
        Ok(self.stored())
    }

    async fn store_first(&self, mode: GrantMode) -> Result<GrantMode, DomainError> {
        self.carry_out(Operation::StoreFirst)?;
        self.let_another_process_write(self.overtaken_by);
        Ok(*self.mode.lock().expect("lock").get_or_insert(mode))
    }

    async fn change(&self, from: GrantMode, to: GrantMode) -> Result<bool, DomainError> {
        self.carry_out(Operation::Change)?;
        self.let_another_process_write(self.overtaken_by);
        let expected = self.stored() == Some(from);
        if expected {
            *self.mode.lock().expect("lock") = Some(to);
        }
        self.let_another_process_write(self.changed_again_to);
        Ok(expected)
    }

    async fn groups_after(&self, after: Option<Uuid>) -> Result<Vec<GroupRef>, DomainError> {
        self.carry_out(Operation::GroupsAfter)?;
        let mut groups = self.groups.clone();
        groups.sort_unstable_by_key(|group| group.group_id);
        Ok(groups
            .into_iter()
            .filter(|group| after.is_none_or(|last| group.group_id > last))
            .take(2)
            .collect())
    }
}

/// Answers for each group and counts what it was asked. A group without an
/// answer here is one that the guard cannot decide about.
#[domain_model]
#[derive(Default)]
struct Guard {
    answers: HashMap<Uuid, bool>,
    asked: Mutex<Vec<GroupRef>>,
}

impl Guard {
    fn answering(answers: impl IntoIterator<Item = (GroupRef, bool)>) -> Self {
        Self {
            answers: answers
                .into_iter()
                .map(|(group, answer)| (group.group_id, answer))
                .collect(),
            asked: Mutex::default(),
        }
    }

    fn asked(&self) -> Vec<GroupRef> {
        self.asked.lock().expect("lock").clone()
    }
}

#[async_trait]
impl AssignmentCheck for Guard {
    async fn has_assignment(&self, tenant_id: Uuid, group_id: Uuid) -> Result<bool, DomainError> {
        self.asked.lock().expect("lock").push(GroupRef {
            tenant_id,
            group_id,
        });
        self.answers
            .get(&group_id)
            .copied()
            .ok_or_else(|| DomainError::service_unavailable("no answer"))
    }
}

/// Five groups in two tenants, in the order of their ids.
fn five_groups() -> Vec<GroupRef> {
    (1..=5_u128)
        .map(|n| GroupRef {
            tenant_id: if n % 2 == 0 { OTHER_TENANT } else { TENANT },
            group_id: Uuid::from_u128(n),
        })
        .collect()
}

fn no_guard() -> Result<&'static dyn AssignmentCheck, String> {
    Err("no guard is published".to_owned())
}

#[tokio::test]
async fn the_first_start_stores_the_configured_mode() {
    for mode in [Required, Disabled] {
        let store = Store::default();

        settle_mode(mode, &store, no_guard()).await.expect("start");

        assert_eq!(store.stored(), Some(mode));
    }
}

#[tokio::test]
async fn an_unchanged_mode_needs_no_guard() {
    for mode in [Required, Disabled] {
        let mut store = Store::with(Some(mode));
        store.groups = five_groups();

        settle_mode(mode, &store, no_guard()).await.expect("start");

        assert_eq!(store.stored(), Some(mode));
    }
}

#[tokio::test]
async fn grants_can_be_switched_on_without_a_question() {
    let mut store = Store::with(Some(Disabled));
    store.groups = five_groups();
    let guard = Guard::default();

    settle_mode(Required, &store, Ok(&guard))
        .await
        .expect("start");

    assert_eq!(store.stored(), Some(Required));
    assert!(guard.asked().is_empty());
}

#[tokio::test]
async fn grants_can_be_switched_off_after_every_group_was_checked() {
    let mut store = Store::with(Some(Required));
    store.groups = five_groups();
    let guard = Guard::answering(five_groups().into_iter().map(|group| (group, false)));

    settle_mode(Disabled, &store, Ok(&guard))
        .await
        .expect("start");

    assert_eq!(store.stored(), Some(Disabled));
    assert_eq!(
        guard.asked(),
        five_groups(),
        "each group once, on all pages"
    );
}

#[tokio::test]
async fn an_assignment_on_the_last_page_keeps_grants_on() {
    let mut store = Store::with(Some(Required));
    store.groups = five_groups();
    let last = five_groups()[4];
    let guard = Guard::answering(
        five_groups()
            .into_iter()
            .map(|group| (group, group == last)),
    );

    let err = settle_mode(Disabled, &store, Ok(&guard))
        .await
        .expect_err("an assignment is left");

    let GrantModeError::AssignmentLeft {
        tenant_id,
        group_id,
    } = err
    else {
        panic!("expected AssignmentLeft, got {err:?}");
    };
    assert_eq!((tenant_id, group_id), (last.tenant_id, last.group_id));
    assert_eq!(store.stored(), Some(Required));
}

#[tokio::test]
async fn a_guard_without_an_answer_keeps_grants_on() {
    let mut store = Store::with(Some(Required));
    store.groups = five_groups();
    let silent_about = five_groups()[2];
    let guard = Guard::answering(
        five_groups()
            .into_iter()
            .filter(|group| *group != silent_about)
            .map(|group| (group, false)),
    );

    let err = settle_mode(Disabled, &store, Ok(&guard))
        .await
        .expect_err("no complete answer");

    assert!(
        matches!(err, GrantModeError::NoAnswer { group_id, .. } if group_id == silent_about.group_id),
        "got {err:?}"
    );
    assert_eq!(store.stored(), Some(Required));
}

/// Also without a group: only the authority knows that nothing is left.
#[tokio::test]
async fn grants_cannot_be_switched_off_without_a_guard() {
    let store = Store::with(Some(Required));

    let err = settle_mode(Disabled, &store, no_guard())
        .await
        .expect_err("no guard");

    assert!(
        err.to_string().contains("no guard is published"),
        "the reason is named: {err}"
    );
    assert_eq!(store.stored(), Some(Required));
}

#[tokio::test]
async fn a_process_that_finds_another_mode_after_its_write_does_not_start() {
    for (configured, store, left) in [
        // Both start for the first time, and the other one was faster.
        (
            Required,
            Store {
                overtaken_by: Some(Disabled),
                ..Store::default()
            },
            Disabled,
        ),
        (
            Disabled,
            Store {
                overtaken_by: Some(Required),
                ..Store::default()
            },
            Required,
        ),
        // The other one was faster with the same change, and a third one has
        // changed the mode back since.
        (
            Required,
            Store {
                overtaken_by: Some(Required),
                changed_again_to: Some(Disabled),
                ..Store::with(Some(Disabled))
            },
            Disabled,
        ),
        (
            Disabled,
            Store {
                overtaken_by: Some(Disabled),
                changed_again_to: Some(Required),
                ..Store::with(Some(Required))
            },
            Required,
        ),
    ] {
        let err = settle_mode(configured, &store, Ok(&Guard::default()))
            .await
            .expect_err("another mode is stored");

        assert!(matches!(err, GrantModeError::Overtaken), "got {err:?}");
        assert_eq!(store.stored(), Some(left));
    }
}

/// Replicas with one configuration start at the same moment. All but one of
/// them lose the write and find the mode that they wanted to store.
#[tokio::test]
async fn a_replica_that_was_overtaken_with_its_own_mode_starts() {
    for mode in [Required, Disabled] {
        let other = if mode == Required { Disabled } else { Required };
        for stored in [None, Some(other)] {
            let store = Store {
                overtaken_by: Some(mode),
                ..Store::with(stored)
            };

            settle_mode(mode, &store, Ok(&Guard::default()))
                .await
                .expect("start");

            assert_eq!(store.stored(), Some(mode));
        }
    }
}

/// Being overtaken does not replace the check of this process.
#[tokio::test]
async fn an_overtaken_replica_has_made_its_own_check_before() {
    let assigned = five_groups()[0];
    let store = Store {
        groups: vec![assigned],
        overtaken_by: Some(Disabled),
        ..Store::with(Some(Required))
    };
    let guard = Guard::answering([(assigned, true)]);

    let err = settle_mode(Disabled, &store, Ok(&guard))
        .await
        .expect_err("an assignment is left");

    assert!(
        matches!(err, GrantModeError::AssignmentLeft { .. }),
        "got {err:?}"
    );
}

#[tokio::test]
async fn a_store_that_fails_stops_the_start() {
    for (broken, stored, configured) in [
        (Operation::Load, Some(Disabled), Disabled),
        (Operation::StoreFirst, None, Required),
        (Operation::Change, Some(Disabled), Required),
        (Operation::GroupsAfter, Some(Required), Disabled),
    ] {
        let store = Store {
            broken: Some(broken),
            ..Store::with(stored)
        };

        let err = settle_mode(configured, &store, Ok(&Guard::default()))
            .await
            .expect_err("no database");

        assert!(
            matches!(err, GrantModeError::Store(_)),
            "{broken:?}: {err:?}"
        );
        assert_eq!(store.stored(), stored, "{broken:?}");
    }
}

#[test]
fn a_mode_keeps_its_column_value() {
    for (mode, value) in [(Disabled, 0), (Required, 1)] {
        assert_eq!(mode.as_smallint(), value);
        assert_eq!(GrantMode::from_smallint(value), Some(mode));
    }
    assert_eq!(GrantMode::from_smallint(2), None);
}
