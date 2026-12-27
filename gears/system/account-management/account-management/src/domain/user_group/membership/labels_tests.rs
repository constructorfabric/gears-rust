#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use account_management_sdk::{
    IdpGetUserRequest, IdpPluginClient, IdpUser, IdpUserOperationFailure, USER_GROUP_RESOURCE_TYPE,
    USER_RESOURCE_TYPE,
};
use async_trait::async_trait;
use serde_json::json;
use tokio::time::Instant;
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;
use types_registry_sdk::testing_platform::MockTypesRegistry;
use uuid::Uuid;

use super::{deadline_of_page, read_group_names, read_users};
use crate::domain::error::DomainError;
use crate::domain::tenant::model::TenantStatus;
use crate::domain::tenant::test_support::FakeTenantRepo;
use crate::domain::user::point_read::UserPointRead;
use crate::domain::user::viewer::FailureKind;
use crate::domain::user_group::test_support::{
    FakeUserGroupRepo, Policy, RepoCall, TENANT_TYPE, all_of, group_is, owner_in, seed_tenant,
};

const TENANT: Uuid = Uuid::from_u128(0xA);
const OTHER_TENANT: Uuid = Uuid::from_u128(0xB);
/// How long the read of a user takes.
const READ: Duration = Duration::from_millis(100);
/// How long the names of one page may take.
const BUDGET: Duration = Duration::from_secs(2);

/// What the provider does with the read of one id.
#[domain_model]
#[derive(Clone)]
enum Answer {
    /// It returns the user after some time.
    User(IdpUser, Duration),
    /// It fails at once.
    Fails(IdpUserOperationFailure),
    /// It takes the request and never answers.
    Never,
}

/// An identity provider that counts the reads that run at the same time. It has
/// no user with an id that is not listed.
#[domain_model]
#[derive(Default)]
struct Directory {
    answers: HashMap<Uuid, Answer>,
    read: Mutex<Vec<Uuid>>,
    running: AtomicUsize,
    most: AtomicUsize,
}

impl Directory {
    /// Has users with the ids 1 to `count`, each with its own name.
    fn with_users(count: u128) -> Self {
        let mut directory = Self::default();
        for id in ids(count) {
            let user = IdpUser::new(id, format!("user {id}"));
            directory.answers.insert(id, Answer::User(user, READ));
        }
        directory
    }

    fn answering(mut self, id: u128, answer: Answer) -> Self {
        self.answers.insert(Uuid::from_u128(id), answer);
        self
    }

    fn reads(&self) -> Vec<Uuid> {
        self.read.lock().unwrap().clone()
    }
}

#[async_trait]
impl IdpPluginClient for Directory {
    async fn get_user(
        &self,
        _ctx: &SecurityContext,
        req: &IdpGetUserRequest,
    ) -> Result<IdpUser, IdpUserOperationFailure> {
        self.read.lock().unwrap().push(req.user_id);
        let running = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(running, Ordering::SeqCst);
        let answer = match self.answers.get(&req.user_id).cloned() {
            Some(Answer::User(user, takes)) => {
                tokio::time::sleep(takes).await;
                Ok(user)
            }
            Some(Answer::Fails(failure)) => Err(failure),
            Some(Answer::Never) => std::future::pending().await,
            None => Err(IdpUserOperationFailure::NotFound { detail: detail() }),
        };
        self.running.fetch_sub(1, Ordering::SeqCst);
        answer
    }
}

/// The text of a failure can contain anything, also the name of the user.
fn detail() -> String {
    "secret text".to_owned()
}

fn unavailable() -> IdpUserOperationFailure {
    IdpUserOperationFailure::Unavailable { detail: detail() }
}

fn unsupported() -> IdpUserOperationFailure {
    IdpUserOperationFailure::UnsupportedOperation { detail: detail() }
}

fn invalid_record() -> IdpUserOperationFailure {
    IdpUserOperationFailure::InvalidRecord { detail: detail() }
}

fn ids(count: u128) -> BTreeSet<Uuid> {
    (1..=count).map(Uuid::from_u128).collect()
}

fn ctx() -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::from_u128(0xCAFE))
        .subject_tenant_id(TENANT)
        .build()
        .expect("ctx")
}

/// A policy for users as the platform has it: the id of the resource is the
/// tenant.
fn users_of(actions: &[&'static str], tenant_id: Uuid) -> Arc<Policy> {
    let policy = Policy::granting(actions, &[tenant_id]);
    *policy.constraints.lock().unwrap() = vec![
        all_of(vec![owner_in(&[tenant_id])]),
        all_of(vec![group_is(tenant_id)]),
    ];
    policy
}

/// The names of the users that a caller with this policy gets, by id.
async fn names(
    directory: &Arc<Directory>,
    policy: &Arc<Policy>,
    user_ids: BTreeSet<Uuid>,
) -> HashMap<Uuid, String> {
    let registry = MockTypesRegistry::new();
    registry.seed(TENANT_TYPE, json!({ "type": "object" }));
    names_with(registry, directory, policy, user_ids).await
}

async fn names_with(
    registry: MockTypesRegistry,
    directory: &Arc<Directory>,
    policy: &Arc<Policy>,
    user_ids: BTreeSet<Uuid>,
) -> HashMap<Uuid, String> {
    let tenants = Arc::new(FakeTenantRepo::new());
    seed_tenant(&tenants, TENANT, TenantStatus::Active);
    let users = UserPointRead::new(tenants, Arc::clone(directory) as _, Arc::new(registry));
    let enforcer = policy.enforcer();
    let deadline = deadline_of_page();
    read_users(&users, &enforcer, &ctx(), TENANT, user_ids, deadline)
        .await
        .into_iter()
        .map(|(id, user)| {
            assert_eq!(id, user.id);
            (id, user.username)
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn every_user_is_read_once_and_at_most_eight_at_a_time() {
    let directory = Arc::new(Directory::with_users(100));
    let start = Instant::now();

    let names = names(&directory, &users_of(&["list"], TENANT), ids(100)).await;

    assert_eq!(names.len(), 100);
    assert_eq!(
        names[&Uuid::from_u128(7)],
        format!("user {}", Uuid::from_u128(7))
    );
    let reads = directory.reads();
    assert_eq!((reads.len(), BTreeSet::from_iter(reads)), (100, ids(100)));
    assert_eq!(directory.most.load(Ordering::SeqCst), 8);
    assert_eq!(start.elapsed(), 13 * READ, "a free place is used at once");
}

/// The names of the groups that a caller with this policy gets, by id.
async fn group_names(
    groups: &FakeUserGroupRepo,
    policy: &Arc<Policy>,
    group_ids: BTreeSet<Uuid>,
) -> HashMap<Uuid, String> {
    let (enforcer, deadline) = (policy.enforcer(), deadline_of_page());
    read_group_names(groups, &enforcer, &ctx(), TENANT, group_ids, deadline).await
}

/// The names of a page with everything allowed, and the time it took.
async fn names_of_page(directory: &Arc<Directory>, count: u128) -> (BTreeSet<Uuid>, Duration) {
    let start = Instant::now();
    let policy = users_of(&["list"], TENANT);
    let names = names(directory, &policy, ids(count));
    let names = tokio::time::timeout(Duration::from_mins(1), names).await;
    let names = names.expect("the names do not take a minute");
    (names.into_keys().collect(), start.elapsed())
}

#[tokio::test(start_paused = true)]
async fn a_provider_that_never_answers_costs_only_the_budget() {
    let mut directory = Directory::default();
    for id in 1..=100 {
        directory = directory.answering(id, Answer::Never);
    }
    let directory = Arc::new(directory);

    let (names, took) = names_of_page(&directory, 100).await;

    assert!(names.is_empty());
    assert_eq!(took, BUDGET);
    assert_eq!(directory.reads().len(), 8);
}

#[tokio::test(start_paused = true)]
async fn the_names_that_were_read_within_the_budget_are_kept() {
    // One user that hangs does not take the names of the others.
    let directory = Arc::new(Directory::with_users(20).answering(3, Answer::Never));
    let (names, took) = names_of_page(&directory, 20).await;
    let mut expected = ids(20);
    expected.remove(&Uuid::from_u128(3));
    assert_eq!((names, took), (expected, BUDGET));

    // A slow provider: three rounds of eight reads fit in.
    let slow = Duration::from_millis(600);
    let mut directory = Directory::default();
    for id in 1..=100 {
        let user = IdpUser::new(Uuid::from_u128(id), "slow");
        directory = directory.answering(id, Answer::User(user, slow));
    }
    let (names, took) = names_of_page(&Arc::new(directory), 100).await;
    assert_eq!((names, took), (ids(24), BUDGET));
}

/// The question to the policy is part of the budget, for the users and for the
/// groups.
#[tokio::test(start_paused = true)]
async fn a_policy_that_never_answers_costs_only_the_budget() {
    let limit = Duration::from_mins(1);
    let policy = users_of(&["list", "read"], TENANT);
    *policy.hangs_about.lock().unwrap() = vec![USER_RESOURCE_TYPE, USER_GROUP_RESOURCE_TYPE];
    let directory = Arc::new(Directory::with_users(3));
    let groups = FakeUserGroupRepo::default();
    let group = groups.seed(TENANT, "Admins");

    let start = Instant::now();
    let users = tokio::time::timeout(limit, names(&directory, &policy, ids(3))).await;
    assert!(users.expect("no minute").is_empty());
    assert_eq!(start.elapsed(), BUDGET, "the names of the users");
    assert!(directory.reads().is_empty());

    let start = Instant::now();
    let names = group_names(&groups, &policy, BTreeSet::from([group]));
    let names = tokio::time::timeout(limit, names).await;
    assert!(names.expect("no minute").is_empty());
    assert_eq!(start.elapsed(), BUDGET, "the names of the groups");
    assert!(groups.take_calls().is_empty());
}

/// The provider says about itself that a read cannot succeed now, so the other
/// reads would only cost time. The ones that have started may still answer.
#[tokio::test(start_paused = true)]
async fn an_unavailable_provider_and_one_without_the_read_are_not_asked_again() {
    for failure in [unavailable(), unsupported()] {
        let directory = Directory::with_users(100).answering(5, Answer::Fails(failure.clone()));
        let directory = Arc::new(directory);

        let (names, took) = names_of_page(&directory, 100).await;

        assert_eq!(directory.reads().len(), 8, "{failure}");
        let mut expected = ids(8);
        expected.remove(&Uuid::from_u128(5));
        assert_eq!((names, took), (expected, READ), "{failure}");
    }
}

#[tokio::test(start_paused = true)]
async fn one_bad_or_absent_record_costs_only_its_own_name() {
    let another = IdpUser::new(Uuid::from_u128(0xBAD), "another user");
    let rejected = IdpUserOperationFailure::Rejected { detail: detail() };
    let mut directory = Directory::with_users(30)
        .answering(2, Answer::Fails(invalid_record()))
        .answering(3, Answer::User(another, READ))
        .answering(4, Answer::Fails(rejected));
    directory.answers.remove(&Uuid::from_u128(5));
    let directory = Arc::new(directory);

    let (names, _) = names_of_page(&directory, 30).await;

    let mut expected = ids(30);
    expected.retain(|id| !(2..=5).contains(&id.as_u128()));
    assert_eq!(names, expected);
    assert_eq!(directory.reads().len(), 30);
}

/// Whether the warnings and errors are exactly these lines: whose names are
/// missing, how many, and why.
fn check_lines(lines: &[&str], expected: &[(&str, usize, &str)]) -> Result<(), String> {
    let written: Vec<_> = lines
        .iter()
        .filter(|line| line.contains(" WARN ") || line.contains(" ERROR "))
        // What the lookup of a tenant writes about itself.
        .filter(|line| !line.contains("am.tenant.resolve"))
        .collect();
    if written.len() != expected.len() {
        return Err(format!("{} lines expected: {written:?}", expected.len()));
    }
    for (line, (names_of, missing, failure)) in written.iter().zip(expected) {
        let parts = [
            format!("the names of some {names_of} "),
            format!("missing={missing} "),
            format!("failure=\"{failure}\""),
            format!("tenant_id={TENANT}"),
        ];
        if let Some(part) = parts.iter().find(|part| !line.contains(*part)) {
            return Err(format!("no {part} in: {line}"));
        }
    }
    Ok(())
}

/// The page has no names and succeeds all the same, so nobody else would report the
/// reason. "Internal error" is none.
#[tracing_test::traced_test]
#[test]
fn the_line_about_missing_names_has_the_diagnostic_of_an_internal_error() {
    let err = DomainError::internal("user_groups.state out-of-domain value: 7");

    super::report_missing(super::GROUPS, TENANT, 2, FailureKind::Database, Some(&err));

    assert!(logs_contain("out-of-domain value: 7"));
}

/// A page writes at most one line about its names, whatever happened. The line
/// has a number and a kind, and nothing that belongs to a user.
#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn a_page_without_some_names_leaves_one_line() {
    let everybody_known = Directory::with_users(20);
    let mut one_absent = Directory::with_users(20);
    one_absent.answers.remove(&Uuid::from_u128(5));
    let broken = Directory::with_users(20)
        .answering(2, Answer::Fails(invalid_record()))
        .answering(3, Answer::Fails(invalid_record()));
    let another = IdpUser::new(Uuid::from_u128(0xBAD), "another user");
    let another = Directory::with_users(20).answering(2, Answer::User(another, READ));
    // The first eight reads start. Seven of them succeed.
    let down = Directory::with_users(20).answering(2, Answer::Fails(unavailable()));
    let old = Directory::with_users(20).answering(2, Answer::Fails(unsupported()));
    let hanging = Directory::with_users(20).answering(2, Answer::Never);
    // Both happen. What ended the reads is said, and not the record.
    let mixed = Directory::with_users(20)
        .answering(2, Answer::Fails(invalid_record()))
        .answering(3, Answer::Fails(unavailable()));

    let mut expected = Vec::new();
    for (directory, line) in [
        (everybody_known, None),
        (one_absent, None),
        (broken, Some((2, "invalid_record"))),
        (another, Some((1, "another_record"))),
        (down, Some((13, "unavailable"))),
        (old, Some((13, "unsupported_operation"))),
        (hanging, Some((1, "budget"))),
        // The free place of the bad record was used before the failure came.
        (mixed, Some((13, "unavailable"))),
    ] {
        names_of_page(&Arc::new(directory), 20).await;
        expected.extend(line.map(|(missing, failure)| ("users", missing, failure)));
    }

    logs_assert(|lines| check_lines(lines, &expected));
    logs_assert(|lines| {
        let personal = [
            "secret text",
            "another user",
            "00000000-0000-0000-0000-0000000000",
        ];
        let tenant = TENANT.to_string();
        let leak = lines.iter().find(|line| {
            let line = line.replace(&tenant, "");
            personal.iter().any(|text| line.contains(text))
        });
        leak.map_or(Ok(()), |line| Err(format!("about a user: {line}")))
    });
}

/// Also when it ends before the first name is read. That the caller has no right
/// to the names is nothing to report.
#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn a_page_without_any_names_leaves_one_line() {
    let directory = Arc::new(Directory::with_users(3));
    let groups = FakeUserGroupRepo::default();
    let two_groups = BTreeSet::from([groups.seed(TENANT, "A"), groups.seed(TENANT, "B")]);
    let allowed = || users_of(&["list", "read"], TENANT);
    let (denied, down, hanging) = (users_of(&[], TENANT), allowed(), allowed());
    down.down.store(true, Ordering::SeqCst);
    *hanging.hangs_about.lock().unwrap() = vec![USER_RESOURCE_TYPE, USER_GROUP_RESOURCE_TYPE];

    for policy in [denied, down, hanging] {
        assert!(names(&directory, &policy, ids(3)).await.is_empty());
        let names = group_names(&groups, &policy, two_groups.clone()).await;
        assert!(names.is_empty());
    }
    // The registry does not know the type of the tenant.
    let registry = MockTypesRegistry::new();
    let names = names_with(registry, &directory, &allowed(), ids(3)).await;
    assert!(names.is_empty());
    groups.down.store(true, Ordering::SeqCst);
    let names = group_names(&groups, &allowed(), two_groups).await;
    assert!(names.is_empty());

    let expected = [
        ("users", 3, "policy"),
        ("user groups", 2, "policy"),
        ("users", 3, "budget"),
        ("user groups", 2, "budget"),
        ("users", 3, "tenant"),
        ("user groups", 2, "database"),
    ];
    logs_assert(|lines| check_lines(lines, &expected));
}

#[tokio::test(start_paused = true)]
async fn no_user_is_read_without_the_right_to_list_users_in_the_tenant() {
    let directory = Arc::new(Directory::with_users(3));
    let down = users_of(&["list"], TENANT);
    down.down.store(true, Ordering::SeqCst);

    for (case, policy) in [
        ("another action", users_of(&["read"], TENANT)),
        ("another tenant", users_of(&["list"], OTHER_TENANT)),
        ("no answer", down),
    ] {
        let names = names(&directory, &policy, ids(3)).await;

        assert!(names.is_empty(), "{case}");
        assert!(directory.reads().is_empty(), "{case}");
        let asked = policy.asked.lock().unwrap();
        let [question] = asked.as_slice() else {
            panic!("{case}: {asked:?}");
        };
        // The question that a read of the user itself asks.
        assert_eq!(question.resource.resource_type, USER_RESOURCE_TYPE);
        assert_eq!(question.action.name, "list");
        assert_eq!(question.resource.id, Some(TENANT));
    }
}

#[tokio::test]
async fn nobody_is_asked_about_an_empty_page() {
    let directory = Arc::new(Directory::default());
    let policy = users_of(&["list", "read"], TENANT);
    let groups = FakeUserGroupRepo::default();

    let names = names(&directory, &policy, BTreeSet::new()).await;
    let group_names = group_names(&groups, &policy, BTreeSet::new()).await;

    assert!(names.is_empty() && group_names.is_empty());
    assert!(policy.asked.lock().unwrap().is_empty());
    assert!(groups.take_calls().is_empty());
}

#[tokio::test]
async fn the_names_of_groups_need_the_right_to_read_each_group() {
    let groups = FakeUserGroupRepo::default();
    let granted = groups.seed(TENANT, "Granted");
    let hidden = groups.seed(TENANT, "Hidden");
    let policy = Policy::granting(&["read"], &[TENANT]);
    *policy.constraints.lock().unwrap() =
        vec![all_of(vec![owner_in(&[TENANT]), group_is(granted)])];
    let asked_for = BTreeSet::from([granted, hidden]);

    let names = group_names(&groups, &policy, asked_for.clone()).await;

    assert_eq!(names, HashMap::from([(granted, "Granted".to_owned())]));
    let asked = policy.asked.lock().unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].resource.resource_type, USER_GROUP_RESOURCE_TYPE);
    assert_eq!(asked[0].action.name, "read");
    let calls = groups.take_calls();
    let [RepoCall::FindMany(ids)] = calls.as_slice() else {
        panic!("one statement for all groups, got {calls:?}");
    };
    assert_eq!(*ids, asked_for);
}

#[tokio::test]
async fn no_group_is_read_without_the_right_to_read_groups() {
    let groups = FakeUserGroupRepo::default();
    let group = groups.seed(TENANT, "Admins");
    let down = Policy::granting(&["read"], &[TENANT]);
    down.down.store(true, Ordering::SeqCst);

    for policy in [Policy::granting(&["list"], &[TENANT]), down] {
        let asked_for = BTreeSet::from([group]);
        let names = group_names(&groups, &policy, asked_for).await;
        assert!(names.is_empty());
        assert!(groups.take_calls().is_empty());
    }
}
