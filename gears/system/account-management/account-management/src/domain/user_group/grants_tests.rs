#![allow(clippy::expect_used)]

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::Barrier;
use tokio_util::sync::CancellationToken;
use toolkit_macros::domain_model;
use uuid::Uuid;

use super::GrantMode::{Disabled, Required};
use super::{
    AssignmentCheck, GrantMode, GrantModeError, GrantModeRecord, GrantModeRepo, GroupRef,
    StoredGrantMode, demand_stored_mode, settle_mode,
};
use crate::domain::error::DomainError;

const TENANT: Uuid = Uuid::from_u128(0xA);
const OTHER_TENANT: Uuid = Uuid::from_u128(0xB);

// The stored modes.
const DISABLED: StoredGrantMode = StoredGrantMode::Disabled;
const REQUIRED: StoredGrantMode = StoredGrantMode::Required;
const CLOSING: StoredGrantMode = StoredGrantMode::Closing;

/// The operations of the store.
#[domain_model]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
    Load,
    StoreFirst,
    /// The first change, the second one, and so on.
    Change(usize),
    GroupsAfter,
}

/// What other processes store around one write of this one.
#[domain_model]
#[derive(Default)]
struct Others {
    before: Vec<StoredGrantMode>,
    /// Before this process reads the mode again.
    after: Vec<StoredGrantMode>,
}

/// The stored mode and groups in memory.
#[domain_model]
struct Store {
    record: Mutex<Option<GrantModeRecord>>,
    /// Every mode that anybody has stored since the start of the test.
    history: Mutex<Vec<StoredGrantMode>>,
    groups: Vec<GroupRef>,
    page: usize,
    /// One entry for each write of this process, in order.
    others: Mutex<VecDeque<Others>>,
    changes: AtomicUsize,
    /// The operation that the database does not carry out.
    broken: Option<Operation>,
    /// The operation that never ends.
    hanging: Option<Operation>,
    /// The start is cancelled when the database gets this operation.
    cancelled_at: Option<(Operation, CancellationToken)>,
}

impl Store {
    fn with(mode: Option<StoredGrantMode>) -> Self {
        Self {
            record: Mutex::new(mode.map(|mode| GrantModeRecord { mode, revision: 1 })),
            history: Mutex::default(),
            groups: Vec::new(),
            page: 2,
            others: Mutex::default(),
            changes: AtomicUsize::default(),
            broken: None,
            hanging: None,
            cancelled_at: None,
        }
    }

    /// With [`five_groups`].
    fn with_groups(mode: Option<StoredGrantMode>) -> Self {
        Self {
            groups: five_groups(),
            ..Self::with(mode)
        }
    }

    fn let_others_write(self, others: impl IntoIterator<Item = Others>) -> Self {
        Self {
            others: Mutex::new(others.into_iter().collect()),
            ..self
        }
    }

    fn stored(&self) -> Option<StoredGrantMode> {
        let record = *self.record.lock().expect("lock");
        record.map(|record| record.mode)
    }

    fn history(&self) -> Vec<StoredGrantMode> {
        self.history.lock().expect("lock").clone()
    }

    /// Store `mode` as any process would.
    fn put(&self, mode: StoredGrantMode) -> GrantModeRecord {
        let mut stored = self.record.lock().expect("lock");
        let revision = stored.map_or(0, |record| record.revision) + 1;
        let record = GrantModeRecord { mode, revision };
        *stored = Some(record);
        self.history.lock().expect("lock").push(mode);
        record
    }

    /// Let this process write between the writes of the others.
    fn write<T>(&self, write: impl FnOnce() -> T) -> T {
        let others = self.others.lock().expect("lock").pop_front();
        let Others { before, after } = others.unwrap_or_default();
        for mode in before {
            self.put(mode);
        }
        let written = write();
        for mode in after {
            self.put(mode);
        }
        written
    }

    async fn carry_out(&self, operation: Operation) -> Result<(), DomainError> {
        if let Some((at, cancel)) = &self.cancelled_at
            && *at == operation
        {
            cancel.cancel();
            // Whoever gives up on a cancel does so now.
            tokio::task::yield_now().await;
        }
        if self.hanging == Some(operation) {
            std::future::pending::<()>().await;
        }
        if self.broken == Some(operation) {
            return Err(DomainError::service_unavailable("no database"));
        }
        Ok(())
    }
}

#[async_trait]
impl GrantModeRepo for Store {
    async fn load(&self) -> Result<Option<GrantModeRecord>, DomainError> {
        self.carry_out(Operation::Load).await?;
        Ok(*self.record.lock().expect("lock"))
    }

    async fn store_first(&self, mode: StoredGrantMode) -> Result<GrantModeRecord, DomainError> {
        self.carry_out(Operation::StoreFirst).await?;
        Ok(self.write(|| {
            let stored = *self.record.lock().expect("lock");
            stored.unwrap_or_else(|| self.put(mode))
        }))
    }

    async fn change(
        &self,
        from: GrantModeRecord,
        to: StoredGrantMode,
    ) -> Result<Option<GrantModeRecord>, DomainError> {
        let number = self.changes.fetch_add(1, Ordering::SeqCst) + 1;
        self.carry_out(Operation::Change(number)).await?;
        Ok(self.write(|| {
            let expected = *self.record.lock().expect("lock") == Some(from);
            expected.then(|| self.put(to))
        }))
    }

    async fn groups_after(&self, after: Option<Uuid>) -> Result<Vec<GroupRef>, DomainError> {
        self.carry_out(Operation::GroupsAfter).await?;
        let mut groups = self.groups.clone();
        groups.sort_unstable_by_key(|group| group.group_id);
        Ok(groups
            .into_iter()
            .filter(|group| after.is_none_or(|last| group.group_id > last))
            .take(self.page)
            .collect())
    }
}

/// Answers for each group. A group without an answer here is one that the guard
/// cannot decide about.
#[domain_model]
struct Guard<'a> {
    store: &'a Store,
    answers: HashMap<Uuid, bool>,
    /// Each group with the mode that was stored when the guard was asked.
    asked: Mutex<Vec<(GroupRef, Option<StoredGrantMode>)>>,
}

impl<'a> Guard<'a> {
    fn answering(store: &'a Store, answers: impl IntoIterator<Item = (GroupRef, bool)>) -> Self {
        Self {
            store,
            answers: answers
                .into_iter()
                .map(|(group, answer)| (group.group_id, answer))
                .collect(),
            asked: Mutex::default(),
        }
    }

    /// No group has an assignment.
    fn clear(store: &'a Store) -> Self {
        Self::answering(store, five_groups().into_iter().map(|group| (group, false)))
    }

    /// Only this group has one.
    fn finding(store: &'a Store, assigned: GroupRef) -> Self {
        let answers = five_groups().into_iter();
        Self::answering(store, answers.map(|group| (group, group == assigned)))
    }

    fn asked(&self) -> Vec<(GroupRef, Option<StoredGrantMode>)> {
        self.asked.lock().expect("lock").clone()
    }
}

#[async_trait]
impl AssignmentCheck for Guard<'_> {
    async fn has_assignment(&self, tenant_id: Uuid, group_id: Uuid) -> Result<bool, DomainError> {
        let group = GroupRef {
            tenant_id,
            group_id,
        };
        let mode = self.store.stored();
        self.asked.lock().expect("lock").push((group, mode));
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

/// Every group of [`five_groups`] asked about once while `closing` was stored.
fn each_while_closing() -> Vec<(GroupRef, Option<StoredGrantMode>)> {
    let groups = five_groups().into_iter();
    groups.map(|group| (group, Some(CLOSING))).collect()
}

fn no_guard() -> Result<&'static dyn AssignmentCheck, String> {
    Err("no guard is published".to_owned())
}

/// A start that nobody cancels.
async fn settle(
    configured: GrantMode,
    modes: &dyn GrantModeRepo,
    guard: Result<&dyn AssignmentCheck, String>,
) -> Result<(), GrantModeError> {
    settle_mode(configured, modes, guard, &CancellationToken::new()).await
}

/// Start with `disabled` where the check cannot succeed.
async fn refused_switch(store: &Store, guard: &Guard<'_>) -> GrantModeError {
    settle(Disabled, store, Ok(guard))
        .await
        .expect_err("the start is refused")
}

// ── one process ──────────────────────────────────────────────────────

#[tokio::test]
async fn the_first_start_stores_the_configured_mode() {
    for (mode, stored) in [(Required, REQUIRED), (Disabled, DISABLED)] {
        let store = Store::with(None);

        settle(mode, &store, no_guard()).await.expect("start");

        assert_eq!(store.history(), [stored]);
    }
}

#[tokio::test]
async fn an_unchanged_mode_needs_no_guard() {
    for (mode, stored) in [(Required, REQUIRED), (Disabled, DISABLED)] {
        let store = Store::with_groups(Some(stored));

        settle(mode, &store, no_guard()).await.expect("start");

        assert!(store.history().is_empty());
    }
}

/// Also after a process that died while it was switching grants off.
#[tokio::test]
async fn grants_can_be_switched_on_without_a_question() {
    for stored in [None, Some(DISABLED), Some(CLOSING)] {
        let store = Store::with_groups(stored);
        let guard = Guard::answering(&store, []);

        settle(Required, &store, Ok(&guard)).await.expect("start");

        assert_eq!(store.history(), [REQUIRED], "{stored:?}");
        assert!(guard.asked().is_empty(), "{stored:?}");
    }
}

/// `closing` comes first, so that no answer of the guard can get old. A
/// database with groups and no mode can have assignments too, and `closing` can
/// be left from a process that died.
#[tokio::test]
async fn grants_are_switched_off_after_a_check_of_every_group_while_closing() {
    for (stored, history) in [
        (Some(REQUIRED), vec![CLOSING, DISABLED]),
        (None, vec![CLOSING, DISABLED]),
        (Some(CLOSING), vec![DISABLED]),
    ] {
        let store = Store::with_groups(stored);
        let guard = Guard::clear(&store);

        settle(Disabled, &store, Ok(&guard)).await.expect("start");

        assert_eq!(store.history(), history, "{stored:?}");
        assert_eq!(
            guard.asked(),
            each_while_closing(),
            "{stored:?}: each group once, on all pages"
        );
    }
}

#[tokio::test]
async fn an_assignment_on_the_last_page_brings_grants_back() {
    let last = five_groups()[4];
    for (stored, history) in [
        (Some(REQUIRED), vec![CLOSING, REQUIRED]),
        (None, vec![CLOSING, REQUIRED]),
        (Some(CLOSING), vec![REQUIRED]),
    ] {
        let store = Store::with_groups(stored);

        let err = refused_switch(&store, &Guard::finding(&store, last)).await;

        let GrantModeError::AssignmentLeft {
            tenant_id,
            group_id,
        } = err
        else {
            panic!("expected AssignmentLeft, got {err:?}");
        };
        assert_eq!((tenant_id, group_id), (last.tenant_id, last.group_id));
        assert_eq!(store.history(), history, "{stored:?}");
    }
}

#[tokio::test]
async fn a_guard_without_an_answer_brings_grants_back() {
    let store = Store::with_groups(Some(REQUIRED));
    let silent_about = five_groups()[2];
    let others = five_groups().into_iter();
    let others = others.filter(|group| *group != silent_about);
    let guard = Guard::answering(&store, others.map(|group| (group, false)));

    let err = refused_switch(&store, &guard).await;

    assert!(
        matches!(err, GrantModeError::NoAnswer { group_id, .. } if group_id == silent_about.group_id),
        "got {err:?}"
    );
    assert_eq!(store.history(), [CLOSING, REQUIRED]);
}

/// Without a guard nothing can be found out, so nothing is begun. For a stored
/// mode that holds also without a group: only the authority knows that nothing
/// is left.
#[tokio::test]
async fn grants_cannot_be_switched_off_without_a_guard() {
    for store in [
        Store::with(Some(REQUIRED)),
        Store::with(Some(CLOSING)),
        Store::with_groups(None),
    ] {
        let before = store.stored();

        let err = settle(Disabled, &store, no_guard())
            .await
            .expect_err("no guard");

        assert!(
            err.to_string().contains("no guard is published"),
            "the reason is named: {err}"
        );
        assert_eq!(store.stored(), before);
        assert!(store.history().is_empty(), "{before:?}");
    }
}

#[tokio::test]
async fn at_most_eight_groups_are_asked_about_at_the_same_time() {
    /// Answers only when eight questions wait for it.
    #[domain_model]
    struct InEights {
        together: Barrier,
        running: AtomicUsize,
        most: AtomicUsize,
    }

    #[async_trait]
    impl AssignmentCheck for InEights {
        async fn has_assignment(&self, _: Uuid, _: Uuid) -> Result<bool, DomainError> {
            let running = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(running, Ordering::SeqCst);
            self.together.wait().await;
            self.running.fetch_sub(1, Ordering::SeqCst);
            Ok(false)
        }
    }

    let groups = (1..=16).map(|n| GroupRef {
        tenant_id: TENANT,
        group_id: Uuid::from_u128(n),
    });
    let store = Store {
        groups: groups.collect(),
        page: 500,
        ..Store::with(Some(REQUIRED))
    };
    let guard = InEights {
        together: Barrier::new(8),
        running: AtomicUsize::default(),
        most: AtomicUsize::default(),
    };

    let settled = settle(Disabled, &store, Ok(&guard));
    let settled = tokio::time::timeout(Duration::from_secs(20), settled).await;

    settled.expect("eight at a time").expect("start");
    assert_eq!(guard.most.load(Ordering::SeqCst), 8);
}

/// The check of many groups takes time, and somebody waits for the start.
#[tracing_test::traced_test]
#[tokio::test]
async fn the_check_reports_its_progress_after_each_page() {
    let store = Store::with_groups(Some(REQUIRED));

    settle(Disabled, &store, Ok(&Guard::clear(&store)))
        .await
        .expect("start");

    logs_assert(|lines| {
        let progress: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("no role assignment"))
            .filter_map(|line| line.split("groups=").nth(1))
            .collect();
        if progress == ["2", "4", "5"] {
            Ok(())
        } else {
            Err(format!("got {progress:?}"))
        }
    });
}

// ── several processes at once ────────────────────────────────────────

/// What a process that loses a race ends with: how it is configured, what it
/// reads first, what the others do around its writes, and the mode that is left.
type Race = (
    GrantMode,
    Option<StoredGrantMode>,
    Vec<Others>,
    StoredGrantMode,
);

/// Others who write before the first write of this process.
fn before(modes: &[StoredGrantMode]) -> Others {
    Others {
        before: modes.to_vec(),
        ..Others::default()
    }
}

#[tokio::test]
async fn a_process_that_finds_another_mode_after_its_write_does_not_start() {
    let races: [Race; 8] = [
        // Both start for the first time, and the other one was faster.
        (Required, None, vec![before(&[DISABLED])], DISABLED),
        (Required, None, vec![before(&[CLOSING])], CLOSING),
        (Disabled, None, vec![before(&[REQUIRED])], REQUIRED),
        // The other one was faster with the same change, and a third one has
        // changed the mode since.
        (
            Required,
            Some(DISABLED),
            vec![Others {
                before: vec![REQUIRED],
                after: vec![CLOSING],
            }],
            CLOSING,
        ),
        (
            Disabled,
            Some(REQUIRED),
            vec![Others {
                before: vec![CLOSING],
                after: vec![REQUIRED],
            }],
            REQUIRED,
        ),
        // `required` came back during the check.
        (
            Disabled,
            Some(REQUIRED),
            vec![Others::default(), before(&[REQUIRED])],
            REQUIRED,
        ),
        (Disabled, Some(CLOSING), vec![before(&[REQUIRED])], REQUIRED),
        // It came back, and somebody has begun to switch grants off again. An
        // assignment in between would not be in the answers of this check.
        (
            Disabled,
            Some(CLOSING),
            vec![before(&[REQUIRED, CLOSING])],
            CLOSING,
        ),
    ];
    for (number, (configured, stored, others, left)) in races.into_iter().enumerate() {
        let store = Store::with(stored).let_others_write(others);

        let err = settle(configured, &store, Ok(&Guard::clear(&store)))
            .await
            .expect_err("another mode is stored");

        assert!(
            matches!(err, GrantModeError::Overtaken),
            "race {number}: got {err:?}"
        );
        assert_eq!(store.stored(), Some(left), "race {number}");
    }
}

/// Replicas with one configuration start at the same moment. All but one of
/// them lose the write and find the mode that they wanted to store.
#[tokio::test]
async fn a_replica_that_was_overtaken_with_its_own_mode_starts() {
    for (configured, stored, others) in [
        (Required, None, vec![before(&[REQUIRED])]),
        (Required, Some(DISABLED), vec![before(&[REQUIRED])]),
        (Required, Some(CLOSING), vec![before(&[REQUIRED])]),
        (Disabled, None, vec![before(&[DISABLED])]),
        // The other one has made the whole check before this one begins, or
        // while this one makes its own.
        (Disabled, Some(REQUIRED), vec![before(&[CLOSING, DISABLED])]),
        (
            Disabled,
            Some(REQUIRED),
            vec![before(&[CLOSING]), before(&[DISABLED])],
        ),
        (
            Disabled,
            Some(REQUIRED),
            vec![Others::default(), before(&[DISABLED])],
        ),
        (Disabled, Some(CLOSING), vec![before(&[DISABLED])]),
    ] {
        let store = Store::with(stored).let_others_write(others);

        settle(configured, &store, Ok(&Guard::clear(&store)))
            .await
            .expect("start");

        assert_eq!(store.stored(), Some(configured.into()));
    }
}

/// The others can switch grants off only with their own check. This one goes on
/// with its own when it finds `closing`.
#[tokio::test]
async fn an_overtaken_replica_makes_its_own_check() {
    for stored in [Some(REQUIRED), None] {
        let store = Store::with_groups(stored).let_others_write([before(&[CLOSING])]);
        let guard = Guard::finding(&store, five_groups()[4]);

        let err = refused_switch(&store, &guard).await;

        assert!(
            matches!(err, GrantModeError::AssignmentLeft { .. }),
            "got {err:?}"
        );
        assert_eq!(guard.asked(), each_while_closing());
        assert_eq!(store.history(), [CLOSING, REQUIRED]);
    }
}

/// The way back is a change like every other one. If somebody was faster, that
/// mode stays, and this process does not start all the same.
#[tokio::test]
async fn a_failed_check_leaves_the_mode_of_a_faster_process() {
    for faster in [vec![REQUIRED], vec![DISABLED], vec![REQUIRED, CLOSING]] {
        let store = Store::with_groups(Some(REQUIRED))
            .let_others_write([Others::default(), before(&faster)]);

        let err = refused_switch(&store, &Guard::finding(&store, five_groups()[0])).await;

        assert!(
            matches!(err, GrantModeError::AssignmentLeft { .. }),
            "got {err:?}"
        );
        assert_eq!(store.stored(), faster.last().copied());
        assert_eq!(store.history(), [vec![CLOSING], faster].concat());
    }
}

// ── the start is cancelled ───────────────────────────────────────────

/// Cancels the start when it is asked, and gives no answer.
#[domain_model]
struct CancelsTheStart(CancellationToken);

#[async_trait]
impl AssignmentCheck for CancelsTheStart {
    async fn has_assignment(&self, _: Uuid, _: Uuid) -> Result<bool, DomainError> {
        self.0.cancel();
        std::future::pending().await
    }
}

/// Otherwise every replica would refuse additions until one of them starts
/// again.
#[tokio::test]
async fn a_start_that_is_cancelled_during_the_check_brings_grants_back() {
    for (stored, history) in [
        (Some(REQUIRED), vec![CLOSING, REQUIRED]),
        (Some(CLOSING), vec![REQUIRED]),
    ] {
        let store = Store::with_groups(stored);
        let cancel = CancellationToken::new();
        let guard = CancelsTheStart(cancel.clone());

        let err = settle_mode(Disabled, &store, Ok(&guard), &cancel)
            .await
            .expect_err("cancelled");

        assert!(matches!(err, GrantModeError::Cancelled), "got {err:?}");
        assert_eq!(store.history(), history, "{stored:?}");
    }
}

/// Nobody could tell whether a write that was given up has been carried out. So
/// it gets a moment to end, and then the way back can name what it stored.
#[tokio::test]
async fn a_start_that_is_cancelled_while_it_stores_closing_brings_grants_back() {
    let cancel = CancellationToken::new();
    let store = Store {
        cancelled_at: Some((Operation::Change(1), cancel.clone())),
        ..Store::with_groups(Some(REQUIRED))
    };
    let guard = Guard::clear(&store);

    let err = settle_mode(Disabled, &store, Ok(&guard), &cancel)
        .await
        .expect_err("cancelled");

    assert!(matches!(err, GrantModeError::Cancelled), "got {err:?}");
    assert_eq!(store.history(), [CLOSING, REQUIRED]);
    assert!(guard.asked().is_empty(), "no question after the cancel");
}

/// The check is complete, so the mode need not go back.
#[tokio::test]
async fn a_start_that_is_cancelled_after_the_check_leaves_the_new_mode() {
    let cancel = CancellationToken::new();
    let store = Store {
        cancelled_at: Some((Operation::Change(2), cancel.clone())),
        ..Store::with_groups(Some(REQUIRED))
    };

    settle_mode(Disabled, &store, Ok(&Guard::clear(&store)), &cancel)
        .await
        .expect("the change has ended");

    assert_eq!(store.history(), [CLOSING, DISABLED]);
}

/// The process is about to end, and a database that does not answer must not
/// hold it up.
#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn a_cancelled_start_does_not_wait_long_for_the_database() {
    let cancel = CancellationToken::new();
    let store = Store {
        hanging: Some(Operation::Change(2)),
        ..Store::with_groups(Some(REQUIRED))
    };
    let begin = tokio::time::Instant::now();

    let err = settle_mode(
        Disabled,
        &store,
        Ok(&CancelsTheStart(cancel.clone())),
        &cancel,
    )
    .await
    .expect_err("cancelled");

    assert!(matches!(err, GrantModeError::Cancelled), "got {err:?}");
    assert!(begin.elapsed() <= Duration::from_secs(5));
    assert_eq!(store.stored(), Some(CLOSING));
    assert!(logs_contain("may still be `closing`"));
}

/// `closing` is stored by the first change, which can still be carried out
/// although nobody waits for it, and stays if the second one is not. Then no
/// replica adds a member any more, and this process stores nothing else.
#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn a_cancelled_start_that_gives_up_on_closing_says_what_may_be_stored() {
    for (change, history) in [(1, vec![]), (2, vec![CLOSING])] {
        let cancel = CancellationToken::new();
        let store = Store {
            hanging: Some(Operation::Change(change)),
            cancelled_at: Some((Operation::Change(change), cancel.clone())),
            ..Store::with_groups(Some(REQUIRED))
        };

        let err = settle_mode(Disabled, &store, Ok(&Guard::clear(&store)), &cancel)
            .await
            .expect_err("cancelled");

        assert!(matches!(err, GrantModeError::Cancelled), "got {err:?}");
        assert_eq!(store.history(), history);
    }
    logs_assert(|lines| {
        let warnings: Vec<_> = lines.iter().filter(|line| line.contains("WARN")).collect();
        let complete = warnings.len() == 2
            && warnings
                .iter()
                .all(|line| line.contains("`closing` may be stored") && line.contains("restart"));
        complete
            .then_some(())
            .ok_or_else(|| format!("expected a warning for each change, got {warnings:?}"))
    });
}

/// A write without an answer can have been carried out, as one that was given up.
/// Whoever reads only that the database was down would not look at the mode.
#[tracing_test::traced_test]
#[tokio::test]
async fn a_write_without_an_answer_says_what_may_be_stored() {
    for (configured, stored, broken, possible) in [
        (
            Disabled,
            REQUIRED,
            Operation::Change(1),
            "`closing` may be stored",
        ),
        (
            Disabled,
            REQUIRED,
            Operation::Change(2),
            "`closing` may be stored",
        ),
        (
            Required,
            DISABLED,
            Operation::Change(1),
            "`required` may be stored",
        ),
    ] {
        let store = Store {
            broken: Some(broken),
            ..Store::with_groups(Some(stored))
        };

        let err = settle(configured, &store, Ok(&Guard::clear(&store)))
            .await
            .expect_err("the database is down");

        assert!(matches!(err, GrantModeError::Write(_)), "got {err:?}");
        assert!(logs_contain(possible), "{configured} {broken:?}");
    }
    logs_assert(
        |lines| match lines.iter().filter(|line| line.contains("WARN")).count() {
            3 => Ok(()),
            n => Err(format!("{n} warnings: {lines:?}")),
        },
    );
}

/// Nothing was asked to change.
#[tracing_test::traced_test]
#[tokio::test]
async fn a_mode_that_cannot_be_read_leaves_no_doubt_about_a_change() {
    let store = Store {
        broken: Some(Operation::Load),
        ..Store::with_groups(Some(REQUIRED))
    };

    for configured in [Disabled, Required] {
        let err = settle(configured, &store, Ok(&Guard::clear(&store)))
            .await
            .expect_err("the database is down");

        assert!(matches!(err, GrantModeError::Store(_)), "got {err:?}");
    }
    assert!(!logs_contain("may be stored"));
}

/// The start of a replica with `disabled` stops the ones with `required`, and the
/// other way round.
#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn a_cancelled_start_that_gives_up_on_required_says_so() {
    let cancel = CancellationToken::new();
    let store = Store {
        hanging: Some(Operation::Change(1)),
        cancelled_at: Some((Operation::Change(1), cancel.clone())),
        ..Store::with_groups(Some(DISABLED))
    };

    let err = settle_mode(Required, &store, no_guard(), &cancel)
        .await
        .expect_err("cancelled");

    assert!(matches!(err, GrantModeError::Cancelled), "got {err:?}");
    assert!(logs_contain("`required` may be stored"));
}

/// The start fails with this text, and nobody else has the reason.
#[test]
fn an_error_of_the_store_keeps_its_diagnostic() {
    let unknown = || DomainError::internal("user_group_grant_mode.mode out-of-domain value: 3");
    for err in [
        GrantModeError::from(unknown()),
        GrantModeError::Write(unknown()),
    ] {
        let text = err.to_string();
        assert!(text.contains("out-of-domain value: 3"), "{text}");
    }
}

// ── another mode is stored ───────────────────────────────────────────

/// The log line for a process that is configured with `required`.
#[tracing_test::traced_test]
#[test]
fn a_switch_in_progress_is_not_to_be_disturbed_by_a_restart() {
    for stored in [Some(CLOSING), Some(DISABLED), None] {
        demand_stored_mode(Required, stored, TENANT).expect_err("another mode");
    }

    logs_assert(|lines| {
        let errors: Vec<_> = lines.iter().filter(|line| line.contains("ERROR")).collect();
        let [closing, others @ ..] = errors.as_slice() else {
            return Err("no line".to_owned());
        };
        let wait = closing.contains("a switch to `disabled` is in progress")
            && closing.contains("only if no replica is starting");
        let act = |line: &&&str| {
            line.contains("Restart one replica with the wanted") && !line.contains("in progress")
        };
        if wait && others.len() == 2 && others.iter().all(act) {
            Ok(())
        } else {
            Err(format!("got {errors:?}"))
        }
    });
}

// ── the store fails ──────────────────────────────────────────────────

#[tokio::test]
async fn a_store_that_fails_stops_the_start() {
    for (broken, stored, configured, left) in [
        (Operation::Load, Some(DISABLED), Disabled, Some(DISABLED)),
        (Operation::StoreFirst, None, Required, None),
        (
            Operation::Change(1),
            Some(DISABLED),
            Required,
            Some(DISABLED),
        ),
        (
            Operation::Change(1),
            Some(REQUIRED),
            Disabled,
            Some(REQUIRED),
        ),
        // No complete check, so the mode goes back.
        (
            Operation::GroupsAfter,
            Some(REQUIRED),
            Disabled,
            Some(REQUIRED),
        ),
        // The next start settles it.
        (
            Operation::Change(2),
            Some(REQUIRED),
            Disabled,
            Some(CLOSING),
        ),
    ] {
        let store = Store {
            broken: Some(broken),
            ..Store::with(stored)
        };

        let err = settle(configured, &store, Ok(&Guard::clear(&store)))
            .await
            .expect_err("no database");

        let reads = matches!(broken, Operation::Load | Operation::GroupsAfter);
        let expected = if reads {
            matches!(err, GrantModeError::Store(_))
        } else {
            matches!(err, GrantModeError::Write(_))
        };
        assert!(expected, "{broken:?}: {err:?}");
        assert_eq!(store.stored(), left, "{broken:?}");
    }
}

/// The operator must learn why the start failed, and that nobody can be added.
#[tracing_test::traced_test]
#[tokio::test]
async fn a_way_back_that_fails_does_not_hide_the_reason() {
    let store = Store {
        broken: Some(Operation::Change(2)),
        ..Store::with_groups(Some(REQUIRED))
    };

    let err = refused_switch(&store, &Guard::finding(&store, five_groups()[0])).await;

    assert!(
        matches!(err, GrantModeError::AssignmentLeft { .. }),
        "got {err:?}"
    );
    assert_eq!(store.stored(), Some(CLOSING));
    logs_assert(|lines| {
        let told = lines
            .iter()
            .any(|line| line.contains("ERROR") && line.contains("may still be `closing`"));
        told.then_some(()).ok_or_else(|| "no line".to_owned())
    });
}

#[test]
fn a_mode_keeps_its_column_value() {
    for (mode, value) in [(DISABLED, 0), (REQUIRED, 1), (CLOSING, 2)] {
        assert_eq!(mode.as_smallint(), value);
        assert_eq!(StoredGrantMode::from_smallint(value), Some(mode));
    }
    assert_eq!(StoredGrantMode::from_smallint(3), None);
    assert_eq!(StoredGrantMode::from(Required), REQUIRED);
    assert_eq!(StoredGrantMode::from(Disabled), DISABLED);
}
