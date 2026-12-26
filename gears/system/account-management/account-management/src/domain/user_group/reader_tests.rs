#![allow(clippy::expect_used)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use identity_resolver_sdk::{PlatformUserGroupReadApi, TenantId, UserGroupId, UserId, UserRef};
use toolkit_canonical_errors::CanonicalError;
use toolkit_macros::domain_model;
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use uuid::Uuid;

use super::{MembershipReadRepo, UserGroupReader};
use crate::domain::error::DomainError;
use crate::domain::ports::metrics::{
    DependencyMetricsPort, DependencyOp, DependencyOutcome, DependencyTarget, NoopMetrics,
};
use crate::domain::user_group::grants::{GrantAuthority, GrantMode, StoredGrantMode};
use crate::domain::user_group::membership::model::MAX_GROUPS_PER_USER;
use crate::domain::user_group::model::UserGroupState;

const TENANT: Uuid = Uuid::from_u128(0x7e4a_0000_0000_0001);
const USER: Uuid = Uuid::from_u128(0xa11c_e000_0000_0002);
const GROUP: Uuid = Uuid::from_u128(0x6409_0000_0000_0003);
const LIMIT: Duration = Duration::from_millis(250);

/// How the database treats a question.
#[domain_model]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Database {
    #[default]
    Answers,
    /// It cannot be reached.
    Down,
    /// It answers with something that cannot be decoded.
    Broken,
    Hangs,
}

/// The tenant, the user or the group, and the limit.
type Question = (Uuid, Uuid, Option<u64>);

#[domain_model]
#[derive(Default)]
struct Store {
    database: Database,
    groups: Vec<Uuid>,
    mode: Option<StoredGrantMode>,
    group: Option<UserGroupState>,
    asked: Mutex<Vec<Question>>,
}

impl Store {
    async fn take(&self, question: Question) -> Result<(), DomainError> {
        self.asked.lock().expect("lock").push(question);
        match self.database {
            Database::Answers => Ok(()),
            Database::Down => Err(DomainError::service_unavailable("no database")),
            Database::Broken => Err(DomainError::internal("a value that nobody knows")),
            Database::Hangs => std::future::pending().await,
        }
    }

    fn asked(&self) -> Vec<Question> {
        self.asked.lock().expect("lock").clone()
    }
}

#[async_trait]
impl MembershipReadRepo for Store {
    async fn group_ids(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
        limit: u64,
    ) -> Result<Vec<Uuid>, DomainError> {
        self.take((tenant_id, user_id, Some(limit))).await?;
        let limit = usize::try_from(limit).expect("a small limit");
        Ok(self.groups.iter().copied().take(limit).collect())
    }

    async fn principal(
        &self,
        tenant_id: Uuid,
        group_id: Uuid,
    ) -> Result<(Option<StoredGrantMode>, Option<UserGroupState>), DomainError> {
        self.take((tenant_id, group_id, None)).await?;
        Ok((self.mode, self.group))
    }
}

/// The mode of the process. Nobody asks it about a role here.
#[domain_model]
struct Process {
    mode: GrantMode,
    ready: bool,
    questions: AtomicUsize,
}

#[async_trait]
impl GrantAuthority for Process {
    fn mode(&self) -> GrantMode {
        self.mode
    }

    fn demand_accepted(&self) -> Result<(), DomainError> {
        self.ready
            .then_some(())
            .ok_or_else(|| DomainError::service_unavailable("not yet"))
    }

    async fn admit_addition(
        &self,
        _: &SecurityContext,
        _: Uuid,
        _: Uuid,
        _: Uuid,
    ) -> Result<(), DomainError> {
        self.questions.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn blocks_deletion(&self, _: Uuid, _: Uuid) -> Result<bool, DomainError> {
        self.questions.fetch_add(1, Ordering::SeqCst);
        Ok(false)
    }
}

/// A process that is ready.
fn process(mode: GrantMode) -> Arc<Process> {
    Arc::new(Process {
        mode,
        ready: true,
        questions: AtomicUsize::default(),
    })
}

fn reader(store: &Arc<Store>, process: &Arc<Process>) -> UserGroupReader {
    counting_reader(store, process, Arc::new(NoopMetrics))
}

fn counting_reader(
    store: &Arc<Store>,
    process: &Arc<Process>,
    metrics: Arc<dyn DependencyMetricsPort>,
) -> UserGroupReader {
    let (store, process) = (Arc::clone(store), Arc::clone(process));
    UserGroupReader::new(store, process, LIMIT, metrics)
}

async fn groups_of(reader: &UserGroupReader) -> Result<Vec<UserGroupId>, CanonicalError> {
    let user = UserRef::new(TenantId(TENANT), UserId(USER));
    let ctx = PlatformSecurityContext::outbound_marker();
    reader.get_direct_group_ids(&ctx, user).await
}

async fn can_get_a_role(reader: &UserGroupReader) -> Result<bool, CanonicalError> {
    let ctx = PlatformSecurityContext::outbound_marker();
    reader
        .validate_group_principal(&ctx, TenantId(TENANT), UserGroupId(GROUP))
        .await
}

/// `Ok` for an error with this status that names nobody.
#[track_caller]
fn assert_error<T: std::fmt::Debug>(answer: Result<T, CanonicalError>, status: u16) {
    let err = answer.expect_err("no answer");
    assert_eq!(err.status_code(), status, "{err:?}");
    let text = format!("{err} {err:?}");
    for id in [TENANT, USER, GROUP] {
        assert!(!text.contains(&id.to_string()), "{text}");
    }
}

fn store_with(groups: u32) -> Arc<Store> {
    Arc::new(Store {
        groups: (1..=u128::from(groups)).map(Uuid::from_u128).collect(),
        ..Store::default()
    })
}

// ── the groups of a user ─────────────────────────────────────────────

#[tokio::test]
async fn the_groups_of_a_user_are_read_with_both_ids_and_one_row_more_than_the_ceiling() {
    let process = process(GrantMode::Disabled);
    for groups in [0, 3, MAX_GROUPS_PER_USER] {
        let store = store_with(groups);

        let answer = groups_of(&reader(&store, &process)).await.expect("groups");

        let expected = store.groups.iter().copied().map(UserGroupId);
        assert!(answer.into_iter().eq(expected), "{groups}");
        assert_eq!(store.asked(), [(TENANT, USER, Some(10_001))]);
    }
    assert_eq!(process.questions.load(Ordering::SeqCst), 0);
}

/// A shortened set would take away rights, or give them where a rule denies.
#[tracing_test::traced_test]
#[tokio::test]
async fn one_group_more_than_the_ceiling_is_an_error() {
    let store = store_with(MAX_GROUPS_PER_USER + 1);

    let answer = groups_of(&reader(&store, &process(GrantMode::Disabled))).await;

    assert_error(answer, 500);
    logs_assert(|lines| {
        let errors: Vec<_> = lines.iter().filter(|line| line.contains("ERROR")).collect();
        match errors.as_slice() {
            [line]
                if line.contains(&TENANT.to_string())
                    && line.contains("10000")
                    && !line.contains(&USER.to_string()) =>
            {
                Ok(())
            }
            other => Err(format!("expected one line with the tenant, got {other:?}")),
        }
    });
}

// ── the check of a group ─────────────────────────────────────────────

/// Every state of the group.
const GROUPS: [Option<UserGroupState>; 3] = [
    Some(UserGroupState::Active),
    Some(UserGroupState::Deleting),
    None,
];

async fn check(
    mode: GrantMode,
    stored: Option<StoredGrantMode>,
    group: Option<UserGroupState>,
) -> Result<bool, CanonicalError> {
    let store = Arc::new(Store {
        mode: stored,
        group,
        ..Store::default()
    });
    let process = process(mode);
    let answer = can_get_a_role(&reader(&store, &process)).await;
    assert_eq!(store.asked(), [(TENANT, GROUP, None)]);
    assert_eq!(process.questions.load(Ordering::SeqCst), 0);
    answer
}

#[tokio::test]
async fn only_an_active_group_can_get_a_role() {
    for (group, expected) in GROUPS.into_iter().zip([true, false, false]) {
        let stored = Some(StoredGrantMode::Required);
        let answer = check(GrantMode::Required, stored, group).await;
        assert_eq!(answer.expect("an answer"), expected, "{group:?}");
    }
}

#[tokio::test]
async fn without_group_grants_no_group_can_get_a_role() {
    for group in GROUPS {
        let stored = Some(StoredGrantMode::Disabled);
        let answer = check(GrantMode::Disabled, stored, group).await;
        assert!(!answer.expect("an answer"), "{group:?}");
    }
}

/// `closing` is the mode of no process. A no would be wrong too: the authority
/// removes the reservation then, although the switch can still be called off.
#[tokio::test]
async fn there_is_no_answer_while_another_mode_is_stored() {
    use StoredGrantMode::{Closing, Disabled, Required};
    for (mode, others) in [
        (GrantMode::Required, [Some(Closing), Some(Disabled), None]),
        (GrantMode::Disabled, [Some(Closing), Some(Required), None]),
    ] {
        for stored in others {
            for group in GROUPS {
                assert_error(check(mode, stored, group).await, 503);
            }
        }
    }
}

/// The operator has to find out which replica runs with which setting.
#[tracing_test::traced_test]
#[tokio::test]
async fn another_mode_is_logged_with_the_tenant_and_without_the_group() {
    let stored = Some(StoredGrantMode::Closing);

    let answer = check(GrantMode::Required, stored, GROUPS[0]).await;

    assert_error(answer, 503);
    logs_assert(|lines| {
        let errors: Vec<_> = lines.iter().filter(|line| line.contains("ERROR")).collect();
        match errors.as_slice() {
            [line]
                if line.contains("process=required")
                    && line.contains("stored=closing")
                    && line.contains(&TENANT.to_string())
                    && !line.contains(&GROUP.to_string()) =>
            {
                Ok(())
            }
            other => Err(format!("expected one line with both modes, got {other:?}")),
        }
    });
}

// ── no answer ────────────────────────────────────────────────────────

fn failing(database: Database) -> Arc<Store> {
    Arc::new(Store {
        database,
        mode: Some(StoredGrantMode::Required),
        ..Store::default()
    })
}

#[tokio::test]
async fn a_failure_of_the_database_is_no_empty_set_and_no_refusal() {
    for (database, status) in [(Database::Down, 503), (Database::Broken, 500)] {
        let store = failing(database);
        let reader = reader(&store, &process(GrantMode::Required));

        assert_error(groups_of(&reader).await, status);
        assert_error(can_get_a_role(&reader).await, status);

        assert_eq!(store.asked().len(), 2, "one question each");
    }
}

#[tokio::test(start_paused = true)]
async fn a_database_that_does_not_answer_in_time_is_unavailable() {
    let reader = reader(&failing(Database::Hangs), &process(GrantMode::Required));
    for _ in 0..2 {
        let begin = tokio::time::Instant::now();
        assert_error(groups_of(&reader).await, 503);
        assert_eq!(begin.elapsed().as_millis(), LIMIT.as_millis());

        let begin = tokio::time::Instant::now();
        assert_error(can_get_a_role(&reader).await, 503);
        assert_eq!(begin.elapsed().as_millis(), LIMIT.as_millis());
    }
}

/// The startup has not compared the modes yet, or it has found that they
/// differ.
#[tokio::test]
async fn nothing_is_answered_before_the_grant_mode_is_accepted() {
    let store = store_with(3);
    let starting = Arc::new(Process {
        mode: GrantMode::Required,
        ready: false,
        questions: AtomicUsize::default(),
    });
    let reader = reader(&store, &starting);

    assert_error(groups_of(&reader).await, 503);
    assert_error(can_get_a_role(&reader).await, 503);

    assert!(store.asked().is_empty());
}

// ── what an operator sees ────────────────────────────────────────────

/// The labels of every question that was counted.
#[domain_model]
#[derive(Default)]
struct Counted(Mutex<Vec<[&'static str; 3]>>);

impl DependencyMetricsPort for Counted {
    fn dependency_health(
        &self,
        op: DependencyOp,
        target: DependencyTarget,
        outcome: Option<DependencyOutcome>,
    ) {
        let outcome = outcome.expect("an outcome").as_str();
        let labels = [target.as_str(), op.as_str(), outcome];
        self.0.lock().expect("lock").push(labels);
    }
}

/// Also the ones that are refused before the database is asked.
#[tokio::test(start_paused = true)]
async fn every_question_is_counted_with_its_outcome() {
    let working = Store {
        mode: Some(StoredGrantMode::Required),
        ..Store::default()
    };
    let too_many = Store {
        groups: store_with(MAX_GROUPS_PER_USER + 1).groups.clone(),
        mode: Some(StoredGrantMode::Closing),
        ..Store::default()
    };
    let starting = Process {
        mode: GrantMode::Required,
        ready: false,
        questions: AtomicUsize::default(),
    };
    let ready = || process(GrantMode::Required);
    for (store, process, groups, principal) in [
        (Arc::new(working), ready(), "answered", "answered"),
        (Arc::new(too_many), ready(), "inconsistent", "unavailable"),
        (
            failing(Database::Down),
            ready(),
            "unavailable",
            "unavailable",
        ),
        (
            failing(Database::Broken),
            ready(),
            "inconsistent",
            "inconsistent",
        ),
        (failing(Database::Hangs), ready(), "timeout", "timeout"),
        (
            store_with(3),
            Arc::new(starting),
            "unavailable",
            "unavailable",
        ),
    ] {
        let counted = Arc::new(Counted::default());
        let reader = counting_reader(&store, &process, Arc::clone(&counted) as _);

        drop(groups_of(&reader).await);
        drop(can_get_a_role(&reader).await);

        let expected = [
            ["user_group_reader", "get_direct_group_ids", groups],
            ["user_group_reader", "validate_group_principal", principal],
        ];
        assert_eq!(*counted.0.lock().expect("lock"), expected);
    }
}

/// The caller gets the same status for every outage.
#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn a_timeout_is_logged_with_the_question_and_the_limit() {
    let reader = reader(&failing(Database::Hangs), &process(GrantMode::Required));

    groups_of(&reader).await.expect_err("no answer");
    can_get_a_role(&reader).await.expect_err("no answer");

    logs_assert(|lines| {
        let warnings = lines.iter().filter(|line| line.contains("WARN"));
        let warnings: Vec<_> = warnings.collect();
        let questions = ["get_direct_group_ids", "validate_group_principal"];
        let complete = warnings.len() == questions.len()
            && warnings.iter().zip(questions).all(|(line, question)| {
                line.contains(question)
                    && line.contains("limit_ms=250")
                    && !line.contains(&USER.to_string())
            });
        complete
            .then_some(())
            .ok_or_else(|| format!("got {warnings:?}"))
    });
}
