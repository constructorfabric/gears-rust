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
use toolkit::api::canonical_prelude::CanonicalError;
use toolkit_macros::domain_model;
use toolkit_security::{SecurityContext, pep_properties};
use types_registry_sdk::testing_platform::{Call, Fault, MockTypesRegistry};
use uuid::Uuid;

use super::{DirectoryService, hide_tenant};
use crate::domain::error::DomainError;
use crate::domain::tenant::model::TenantStatus;
use crate::domain::tenant::test_support::FakeTenantRepo;
use crate::domain::user::point_read::UserPointRead;
use crate::domain::user::viewer::{Failure, FailureKind};
use crate::domain::user_group::test_support::{
    FakeUserGroupRepo, Policy, RepoCall, TENANT_TYPE, all_of, group_is, owner_in, seed_tenant,
};

const TENANT: Uuid = Uuid::from_u128(0xA);
/// Is active too.
const OTHER: Uuid = Uuid::from_u128(0xB);
const SUSPENDED: Uuid = Uuid::from_u128(0xC);
const NO_TENANT: Uuid = Uuid::from_u128(0xD);
/// How long the read of a user takes.
const READ: Duration = Duration::from_millis(100);
/// How long a question may take.
const LIMIT: Duration = Duration::from_secs(4);
/// Every right that the directory asks for.
const EVERYTHING: &[&str] = &["list", "read", "tenant_verify"];
/// A part of every name and of every text of the provider.
const SECRET: &str = "secret";

/// What the provider does with the read of one id.
#[domain_model]
#[derive(Clone)]
enum Answer {
    /// It returns this record after [`READ`].
    User(IdpUser),
    /// It fails at once.
    Fails(IdpUserOperationFailure),
    /// It takes the request and never answers.
    Never,
}

/// An identity provider without a listing. Each tenant has the same users: those
/// with an answer.
#[domain_model]
#[derive(Default)]
struct Provider {
    answers: HashMap<Uuid, Answer>,
    /// The tenant and the user of each read.
    read: Mutex<Vec<(Uuid, Uuid)>>,
    running: AtomicUsize,
    most: AtomicUsize,
}

impl Provider {
    /// Has users with the ids 1 to `count`.
    fn with_users(count: u128) -> Self {
        let users = ids(count)
            .into_iter()
            .map(|id| (id, Answer::User(user(id))));
        Self {
            answers: users.collect(),
            ..Self::default()
        }
    }

    fn answering(mut self, id: u128, answer: Answer) -> Self {
        self.answers.insert(Uuid::from_u128(id), answer);
        self
    }

    fn without(mut self, id: u128) -> Self {
        self.answers.remove(&Uuid::from_u128(id));
        self
    }

    fn reads(&self) -> Vec<(Uuid, Uuid)> {
        self.read.lock().unwrap().clone()
    }
}

#[async_trait]
impl IdpPluginClient for Provider {
    async fn get_user(
        &self,
        _ctx: &SecurityContext,
        req: &IdpGetUserRequest,
    ) -> Result<IdpUser, IdpUserOperationFailure> {
        let read = (req.tenant_context.tenant_id, req.user_id);
        self.read.lock().unwrap().push(read);
        let running = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(running, Ordering::SeqCst);
        let answer = match self.answers.get(&req.user_id).cloned() {
            Some(Answer::User(user)) => {
                tokio::time::sleep(READ).await;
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

fn user(id: Uuid) -> IdpUser {
    IdpUser::new(id, format!("{SECRET} {id}"))
}

/// The text of a failure can contain anything, also the name of the user.
fn detail() -> String {
    format!("{SECRET} text")
}

fn unavailable() -> IdpUserOperationFailure {
    IdpUserOperationFailure::Unavailable { detail: detail() }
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

/// A policy as the platform has it: the id of a user is that of the tenant, so
/// that the scope covers the tenant itself.
fn policy_for(actions: &[&'static str], tenants: &[Uuid]) -> Arc<Policy> {
    let policy = Policy::granting(actions, tenants);
    let these = tenants.iter().map(|tenant| all_of(vec![group_is(*tenant)]));
    let owned = std::iter::once(all_of(vec![owner_in(tenants)]));
    *policy.constraints.lock().unwrap() = owned.chain(these).collect();
    policy
}

/// The directory with everything around it.
#[domain_model]
struct Fixture {
    service: DirectoryService,
    policy: Arc<Policy>,
    provider: Arc<Provider>,
    groups: Arc<FakeUserGroupRepo>,
    registry: Arc<MockTypesRegistry>,
}

fn fixture(policy: Arc<Policy>, provider: Provider) -> Fixture {
    let tenants = Arc::new(FakeTenantRepo::new());
    seed_tenant(&tenants, TENANT, TenantStatus::Active);
    seed_tenant(&tenants, OTHER, TenantStatus::Active);
    seed_tenant(&tenants, SUSPENDED, TenantStatus::Suspended);
    let registry = Arc::new(MockTypesRegistry::new());
    registry.seed(TENANT_TYPE, json!({ "type": "object" }));
    let (provider, groups) = (Arc::new(provider), Arc::new(FakeUserGroupRepo::default()));
    let users = UserPointRead::new(
        Arc::clone(&tenants) as _,
        Arc::clone(&provider) as _,
        Arc::clone(&registry) as _,
    );
    let groups_of_am = Arc::clone(&groups) as _;
    let service = DirectoryService::new(users, tenants, groups_of_am, policy.enforcer());
    Fixture {
        service,
        policy,
        provider,
        groups,
        registry,
    }
}

/// A viewer of [`TENANT`] who may do everything.
fn allowed(provider: Provider) -> Fixture {
    fixture(policy_for(EVERYTHING, &[TENANT]), provider)
}

/// Wait for a question that ends by itself. A test without this limit would hang and
/// not fail.
async fn ended<T>(question: impl Future<Output = T>) -> T {
    let ended = tokio::time::timeout(10 * LIMIT, question).await;
    ended.expect("a question has a time limit")
}

impl Fixture {
    async fn users(&self, count: u128) -> Result<BTreeSet<Uuid>, DomainError> {
        let found = ended(self.service.users(&ctx(), TENANT, ids(count))).await?;
        let known: BTreeSet<_> = found.iter().map(|user| user.id).collect();
        assert_eq!(known.len(), found.len(), "each user once");
        Ok(known)
    }

    async fn has_user(&self, id: u128) -> Result<bool, DomainError> {
        let (ctx, user_id) = (ctx(), Uuid::from_u128(id));
        ended(self.service.is_user_in_tenant(&ctx, TENANT, user_id)).await
    }

    /// The error of each of the three questions about this tenant.
    async fn errors(&self, tenant_id: Uuid) -> [(&'static str, DomainError); 3] {
        let (ctx, service, one) = (ctx(), &self.service, Uuid::from_u128(1));
        let users = ended(service.users(&ctx, tenant_id, ids(1))).await;
        let groups = ended(service.groups(&ctx, tenant_id, ids(1))).await;
        let in_tenant = ended(service.is_user_in_tenant(&ctx, tenant_id, one)).await;
        [
            ("get_users", users.expect_err("no users")),
            ("get_groups", groups.expect_err("no groups")),
            ("is_user_in_tenant", in_tenant.expect_err("no answer")),
        ]
    }

    fn assert_nothing_was_read(&self) {
        assert!(self.provider.reads().is_empty());
        assert!(self.groups.take_calls().is_empty());
    }
}

fn is_refusal(err: &DomainError) -> bool {
    matches!(err, DomainError::CrossTenantDenied { .. })
}

/// Whether waiting can help.
fn is_outage(err: &DomainError) -> bool {
    use DomainError::{IdpUnavailable, ServiceUnavailable};
    matches!(err, IdpUnavailable { .. } | ServiceUnavailable { .. })
}

// ── Users ────────────────────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn every_user_is_read_once_and_at_most_eight_at_a_time() {
    let f = allowed(Provider::with_users(100));
    let start = Instant::now();

    let found = f.users(100).await.expect("the users");

    assert_eq!(found, ids(100));
    let reads = f.provider.reads();
    assert_eq!(reads.len(), 100);
    let expected = ids(100).into_iter().map(|id| (TENANT, id)).collect();
    assert_eq!(BTreeSet::from_iter(reads), expected);
    assert_eq!(f.provider.most.load(Ordering::SeqCst), 8);
    assert_eq!(start.elapsed(), 13 * READ, "a free place is used at once");
}

#[tokio::test(start_paused = true)]
async fn a_user_whom_the_provider_does_not_know_is_left_out() {
    let f = allowed(Provider::with_users(20).without(3).without(20));

    let found = f.users(20).await.expect("the users");

    let mut expected = ids(20);
    expected.retain(|id| ![3, 20].contains(&id.as_u128()));
    assert_eq!(found, expected);
}

/// A user who is missing in the answer is one who is not there. So a read that
/// failed cannot be left out, and nobody waits for the others.
#[tokio::test(start_paused = true)]
async fn one_failed_read_fails_the_whole_question() {
    let another = IdpUser::new(Uuid::from_u128(0xBAD), SECRET);
    for (answer, waiting_helps) in [
        (Answer::Fails(unavailable()), true),
        (
            Answer::Fails(IdpUserOperationFailure::UnsupportedOperation { detail: detail() }),
            false,
        ),
        (
            Answer::Fails(IdpUserOperationFailure::InvalidRecord { detail: detail() }),
            false,
        ),
        (
            Answer::Fails(IdpUserOperationFailure::Rejected { detail: detail() }),
            false,
        ),
        (Answer::User(another), false),
    ] {
        let f = allowed(Provider::with_users(100).answering(5, answer));
        let start = Instant::now();

        let err = f.users(100).await.expect_err("no shortened answer");

        assert_eq!(is_outage(&err), waiting_helps, "{err:?}");
        assert!(!is_refusal(&err), "{err:?}");
        assert!(!format!("{err:?}").contains(SECRET), "{err:?}");
        assert!(start.elapsed() <= READ, "the other reads are dropped");
        // The other seven of the first round can end in the same moment.
        assert!(f.provider.reads().len() <= 8 + 7);
        let started = f.provider.reads().len();
        tokio::time::sleep(LIMIT).await;
        assert_eq!(f.provider.reads().len(), started, "no read comes later");

        let err = f.has_user(5).await.expect_err("nobody knows");
        assert_eq!(is_outage(&err), waiting_helps, "{err:?}");
    }
}

// ── The tenant of a user ─────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn only_the_not_found_of_the_provider_says_that_a_user_is_not_there() {
    let f = allowed(Provider::with_users(1));

    assert!(f.has_user(1).await.expect("an answer"));
    assert!(!f.has_user(2).await.expect("an answer"));

    let one = |id| (TENANT, Uuid::from_u128(id));
    assert_eq!(f.provider.reads(), [one(1), one(2)]);
}

/// The answer says whether a person exists. So the right to list users is not
/// enough, and the refusal comes before anybody looks for the user.
#[tokio::test(start_paused = true)]
async fn the_tenant_of_a_user_needs_a_right_of_its_own() {
    let all_but_this: Vec<_> = crate::domain::user::service::pep::actions::ALL
        .iter()
        .copied()
        .filter(|action| *action != "tenant_verify")
        .collect();
    let f = fixture(
        policy_for(&all_but_this, &[TENANT]),
        Provider::with_users(1),
    );

    for id in [1, 2] {
        let err = f.has_user(id).await.expect_err("no right");
        assert!(is_refusal(&err), "{err:?}");
    }
    f.assert_nothing_was_read();
    let asked = std::mem::take(&mut *f.policy.asked.lock().unwrap());
    assert_eq!(asked.len(), 2);
    for question in asked {
        assert_eq!(question.resource.resource_type, USER_RESOURCE_TYPE);
        assert_eq!(question.action.name, "tenant_verify");
        assert_eq!(question.resource.id, Some(TENANT));
    }

    // And it is enough.
    let f = fixture(
        policy_for(&["tenant_verify"], &[TENANT]),
        Provider::with_users(1),
    );
    assert!(f.has_user(1).await.expect("an answer"));
    let err = f.users(1).await.expect_err("no right to list users");
    assert!(is_refusal(&err), "{err:?}");
}

// ── Groups ───────────────────────────────────────────────────────────

#[tokio::test]
async fn the_scope_of_the_viewer_filters_the_groups_in_one_statement() {
    let f = allowed(Provider::default());
    let granted = f.groups.seed(TENANT, "Granted");
    let hidden = f.groups.seed(TENANT, "Hidden");
    let foreign = f.groups.seed(OTHER, "Foreign");
    let not_asked_for = f.groups.seed(TENANT, "Not asked for");
    *f.policy.constraints.lock().unwrap() = [granted, not_asked_for]
        .map(|group| all_of(vec![owner_in(&[TENANT, OTHER]), group_is(group)]))
        .to_vec();
    let asked_for = BTreeSet::from([granted, hidden, foreign, Uuid::from_u128(1)]);

    let found = f.service.groups(&ctx(), TENANT, asked_for.clone()).await;

    let found = found.expect("the groups");
    let names: Vec<_> = found.iter().map(|group| (group.id, &*group.name)).collect();
    assert_eq!(names, [(granted, "Granted")]);
    let calls = f.groups.take_calls();
    let [RepoCall::FindMany(read)] = calls.as_slice() else {
        panic!("one statement for all groups, got {calls:?}");
    };
    assert_eq!(*read, asked_for);
    // One question for all groups. Its answer is the scope.
    let asked = f.policy.asked.lock().unwrap();
    let [question] = asked.as_slice() else {
        panic!("one question to the policy, got {asked:?}");
    };
    assert_eq!(question.resource.resource_type, USER_GROUP_RESOURCE_TYPE);
    assert_eq!(question.action.name, "read");
    assert_eq!(question.resource.id, None);
    let owner = &question.resource.properties[pep_properties::OWNER_TENANT_ID];
    assert_eq!(*owner, json!(TENANT));
}

// ── Refusals ─────────────────────────────────────────────────────────

/// Otherwise the error, or an empty answer, would say which tenants there are.
#[tokio::test(start_paused = true)]
async fn every_tenant_without_an_answer_gives_the_same_refusal() {
    let nothing = policy_for(&[], &[TENANT]);
    let own_tenant = policy_for(EVERYTHING, &[TENANT]);
    let every_tenant = policy_for(EVERYTHING, &[TENANT, OTHER, SUSPENDED, NO_TENANT]);
    for (case, policy, tenant_id) in [
        ("no right", nothing, TENANT),
        ("a tenant of others", own_tenant.clone(), OTHER),
        ("an unknown tenant", own_tenant, NO_TENANT),
        ("an unknown one in scope", every_tenant.clone(), NO_TENANT),
        ("a suspended one in scope", every_tenant, SUSPENDED),
    ] {
        let f = fixture(policy, Provider::with_users(1));
        for (question, err) in f.errors(tenant_id).await {
            assert!(is_refusal(&err), "{case}, {question}: {err:?}");
        }
        f.assert_nothing_was_read();
    }
}

/// The registry is asked with the credential of the viewer. It can say that this
/// credential is not accepted, and that is no refusal of the operation.
#[tokio::test(start_paused = true)]
async fn a_refusal_of_the_types_registry_is_about_the_viewer() {
    let expired = CanonicalError::unauthenticated()
        .with_reason("EXPIRED")
        .create();
    let forbidden = DomainError::CrossTenantDenied { cause: None }.into();
    for (refusal, about_the_credential) in [(expired, true), (forbidden, false)] {
        let f = allowed(Provider::with_users(1));
        let fault = Fault::on(Call::BatchResolve).fail(refusal);
        f.registry.inject(fault);

        let users = f.users(1).await.expect_err("the registry refuses");
        let in_tenant = f.has_user(1).await.expect_err("the registry refuses");

        for err in [users, in_tenant] {
            let not_accepted = matches!(
                err,
                DomainError::RegistryRefusedCaller(CanonicalError::Unauthenticated { .. })
            );
            assert_eq!(not_accepted, about_the_credential, "{err:?}");
            assert_eq!(is_refusal(&err), !about_the_credential, "{err:?}");
        }
        f.assert_nothing_was_read();
    }
}

// ── Outages ──────────────────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn an_outage_is_no_refusal() {
    let f = allowed(Provider::with_users(1));
    f.policy.down.store(true, Ordering::SeqCst);
    for (question, err) in f.errors(TENANT).await {
        assert!(is_outage(&err), "the policy, {question}: {err:?}");
    }
    f.assert_nothing_was_read();

    let f = allowed(Provider::with_users(1));
    let down = CanonicalError::service_unavailable().create();
    f.registry.inject(Fault::on(Call::BatchResolve).fail(down));
    let users = f.users(1).await.expect_err("no registry");
    let in_tenant = f.has_user(1).await.expect_err("no registry");
    assert!(is_outage(&users) && is_outage(&in_tenant));

    let f = allowed(Provider::with_users(1));
    f.groups.down.store(true, Ordering::SeqCst);
    let groups = f.service.groups(&ctx(), TENANT, ids(1)).await;
    let err = groups.expect_err("no database");
    assert!(is_outage(&err), "{err:?}");
}

/// The policy is part of the limit too. The resolver gives up a second later.
#[tokio::test(start_paused = true)]
async fn a_question_ends_after_four_seconds() {
    let f = allowed(Provider::with_users(20).answering(3, Answer::Never));
    let start = Instant::now();
    let users = f.users(20).await.expect_err("no shortened answer");
    assert_eq!(start.elapsed(), LIMIT);
    let start = Instant::now();
    let in_tenant = f.has_user(3).await.expect_err("nobody knows");
    assert_eq!(start.elapsed(), LIMIT);
    assert!(is_outage(&users) && is_outage(&in_tenant));

    let f = allowed(Provider::with_users(1));
    *f.policy.hangs_about.lock().unwrap() = vec![USER_RESOURCE_TYPE, USER_GROUP_RESOURCE_TYPE];
    let start = Instant::now();
    for (question, err) in f.errors(TENANT).await {
        assert!(is_outage(&err), "{question}: {err:?}");
    }
    assert_eq!(start.elapsed(), 3 * LIMIT);
    f.assert_nothing_was_read();
}

// ── The log ──────────────────────────────────────────────────────────

/// The operator sees which question failed and why, and nothing about a user. It is an
/// error when waiting does not help. That a viewer has no right is nothing to report.
#[tracing_test::traced_test]
#[tokio::test(start_paused = true)]
async fn a_failed_question_leaves_one_line_without_a_user() {
    let ask_all = async |f: &Fixture, users: u128| {
        f.users(users).await.ok();
        f.service.groups(&ctx(), TENANT, ids(2)).await.ok();
        f.has_user(3).await.ok();
    };
    let another = IdpUser::new(Uuid::from_u128(0xBAD), SECRET);
    let mut expected = Vec::new();
    for (answer, failure) in [
        (Answer::User(user(Uuid::from_u128(3))), None),
        (Answer::User(another), Some("another_record")),
        (Answer::Fails(unavailable()), Some("unavailable")),
        (Answer::Never, Some("budget")),
    ] {
        let f = allowed(Provider::with_users(20).answering(3, answer));
        ask_all(&f, 20).await;
        let questions = [("get_users", 20), ("is_user_in_tenant", 1)];
        let lines = questions.map(|(question, asked)| (question, asked, failure));
        expected.extend(lines);
    }
    let down = allowed(Provider::default());
    down.policy.down.store(true, Ordering::SeqCst);
    ask_all(&down, 20).await;
    let without_groups = allowed(Provider::default());
    without_groups.groups.down.store(true, Ordering::SeqCst);
    ask_all(&without_groups, 20).await;
    let refused = fixture(policy_for(&[], &[TENANT]), Provider::default());
    ask_all(&refused, 20).await;
    expected.extend([
        ("get_users", 20, Some("policy")),
        ("get_groups", 2, Some("policy")),
        ("is_user_in_tenant", 1, Some("policy")),
        ("get_groups", 2, Some("database")),
    ]);
    let expected: Vec<_> = expected
        .into_iter()
        .filter_map(|(question, asked, failure)| Some((question, asked, failure?)))
        .collect();

    logs_assert(|lines| {
        let written: Vec<_> = lines
            .iter()
            .filter(|line| line.contains(" WARN ") || line.contains(" ERROR "))
            .collect();
        if written.len() != expected.len() {
            return Err(format!("{} lines expected: {written:#?}", expected.len()));
        }
        for (line, (question, asked, failure)) in written.iter().zip(&expected) {
            let level = if *failure == "another_record" {
                " ERROR "
            } else {
                " WARN "
            };
            let parts = [
                level.to_owned(),
                format!("question=\"{question}\""),
                format!("asked={asked} "),
                format!("failure=\"{failure}\""),
                format!("tenant_id={TENANT}"),
            ];
            if let Some(part) = parts.iter().find(|part| !line.contains(*part)) {
                return Err(format!("no {part} in: {line}"));
            }
            // The reason only says that there was no decision. The text of the policy
            // service can name the viewer, so the line has only the kind.
            if line.contains("caused_by=\"Internal\"") != (*failure == "policy") {
                return Err(format!("another cause in: {line}"));
            }
        }
        let tenant = TENANT.to_string();
        let personal = [SECRET, "00000000-0000-0000-0000-0000000000", "no rule for"];
        let leak = lines.iter().find(|line| {
            let line = line.replace(&tenant, "");
            personal.iter().any(|text| line.contains(text))
        });
        leak.map_or(Ok(()), |line| Err(format!("about a user: {line}")))
    });
}

/// Only what is known about the tenant is hidden. The same error of another step would
/// be a defect, and somebody has to see it.
#[test]
fn a_failure_of_another_step_is_not_hidden() {
    let not_found = || DomainError::NotFound {
        detail: "no such row".to_owned(),
        resource: "a row".to_owned(),
    };
    for (kind, is_hidden) in [
        (FailureKind::Tenant, true),
        (FailureKind::Policy, false),
        (FailureKind::Database, false),
    ] {
        let failure = hide_tenant(Failure::because(kind)(not_found()));

        assert_eq!(failure.kind, kind);
        let hidden = matches!(*failure.error, DomainError::CrossTenantDenied { .. });
        assert_eq!(hidden, is_hidden, "{kind:?}");
    }
}
