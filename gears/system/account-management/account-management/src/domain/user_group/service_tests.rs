#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use account_management_sdk::{
    CreateUserGroupRequest, TENANT_RESOURCE_TYPE, USER_GROUP_RESOURCE_TYPE, UpdateUserGroupRequest,
    UserGroup, UserGroupWriteOptions,
};
use authz_resolver_sdk::constraints::{
    Constraint, InPredicate, InTenantSubtreePredicate, Predicate,
};
use tokio_util::sync::CancellationToken;
use toolkit_macros::domain_model;
use toolkit_odata::{CursorV1, ODataQuery, SortDir, ast};
use toolkit_security::{
    AccessScope, InTenantSubtreeScopeFilter, ScopeConstraint, ScopeFilter, ScopeValue,
    SecurityContext, pep_properties,
};
use uuid::Uuid;

use super::{UserGroupService, pep, sweep, tenant_scope};
use crate::domain::error::DomainError;
use crate::domain::tenant::model::TenantStatus;
use crate::domain::tenant::test_support::FakeTenantRepo;
use crate::domain::user_group::audit::{AuditLine, Operation};
use crate::domain::user_group::model::GroupName;
use crate::domain::user_group::replay::{KeyedOperation, RequestKey, StoredAnswer, Written};
use crate::domain::user_group::repo::ChangeRecord;
use crate::domain::user_group::test_support::{
    FakeUserGroupRepo, Policy, RepoCall, all_of, group_is, owner_in, seed_tenant,
};
use crate::test_support::event_lines::{contains_all, event_lines, only_event_line};

const TENANT: Uuid = Uuid::from_u128(0xA);
const OTHER_TENANT: Uuid = Uuid::from_u128(0xB);
const CALLER: Uuid = Uuid::from_u128(0xCAFE);

/// The service over in-memory repositories. `TENANT` and `OTHER_TENANT` are
/// active, and the policy lets the caller see both.
#[domain_model]
struct Fixture {
    service: Arc<UserGroupService>,
    policy: Arc<Policy>,
    tenants: Arc<FakeTenantRepo>,
    groups: Arc<FakeUserGroupRepo>,
}

fn fixture() -> Fixture {
    fixture_with(&["create", "read", "list", "update"], 200)
}

fn fixture_with(actions: &[&'static str], listing_max_top: u32) -> Fixture {
    fixture_enabled(actions, listing_max_top, true)
}

/// A deployment that does not use the user groups of AM.
fn fixture_off(actions: &[&'static str]) -> Fixture {
    fixture_enabled(actions, 200, false)
}

fn fixture_enabled(actions: &[&'static str], listing_max_top: u32, enabled: bool) -> Fixture {
    let policy = Policy::granting(actions, &[TENANT, OTHER_TENANT]);
    let enforcer = policy.enforcer();
    let tenants = Arc::new(FakeTenantRepo::new());
    for tenant in [TENANT, OTHER_TENANT] {
        seed_tenant(&tenants, tenant, TenantStatus::Active);
    }
    let groups = Arc::new(FakeUserGroupRepo::default());
    let service = UserGroupService::new(
        Arc::clone(&tenants) as _,
        Arc::clone(&groups) as _,
        enforcer,
        listing_max_top,
        enabled,
    );
    let service = Arc::new(service);
    Fixture {
        service,
        policy,
        tenants,
        groups,
    }
}

fn ctx_of(subject: Uuid) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(subject)
        .subject_tenant_id(TENANT)
        .build()
        .expect("ctx")
}

fn ctx() -> SecurityContext {
    ctx_of(CALLER)
}

fn rename(name: &str) -> UpdateUserGroupRequest {
    UpdateUserGroupRequest::new().with_name(name)
}

fn no_key() -> UserGroupWriteOptions {
    UserGroupWriteOptions::default()
}

fn with_key(key: &str) -> UserGroupWriteOptions {
    UserGroupWriteOptions::default().with_idempotency_key(key)
}

fn fresh(written: Written<UserGroup>) -> UserGroup {
    match written {
        Written::Fresh(group) => group,
        Written::Replayed(group) => panic!("the fake never replays: {group:?}"),
    }
}

impl Fixture {
    fn restrict(&self, constraints: Vec<Constraint>) {
        *self.policy.constraints.lock().unwrap() = constraints;
    }

    /// Call the operation that needs `action`.
    async fn call(&self, action: &str, tenant_id: Uuid, group_id: Uuid) -> Result<(), DomainError> {
        let ctx = ctx();
        match action {
            "create" => self
                .service
                .create(
                    &ctx,
                    tenant_id,
                    CreateUserGroupRequest::new("New"),
                    no_key(),
                )
                .await
                .map(drop),
            "read" => self.service.get(&ctx, tenant_id, group_id).await.map(drop),
            "list" => self
                .service
                .list(&ctx, tenant_id, ODataQuery::new())
                .await
                .map(drop),
            "update" => self
                .service
                .update(&ctx, tenant_id, group_id, 1, rename("Renamed"), no_key())
                .await
                .map(drop),
            other => panic!("no operation needs {other}"),
        }
    }
}

const OPERATIONS: [&str; 4] = ["create", "read", "list", "update"];

// ---- Authorization ----------------------------------------------------

#[tokio::test]
async fn each_operation_needs_its_own_permission_before_any_read() {
    for granted in pep::actions::ALL {
        let f = fixture_with(&[*granted], 200);
        let group = f.groups.seed(TENANT, "Admins");
        for action in OPERATIONS {
            if action == *granted {
                f.call(action, TENANT, group)
                    .await
                    .unwrap_or_else(|err| panic!("{granted} allows {action}: {err:?}"));
                f.groups.take_calls();
                continue;
            }
            // The tenant does not exist, so a read of it before the policy
            // decision would answer `NotFound`.
            let err = f
                .call(action, Uuid::from_u128(0xDEAD), group)
                .await
                .expect_err("not granted");
            assert!(
                matches!(err, DomainError::CrossTenantDenied { .. }),
                "{granted} must not open {action}: {err:?}"
            );
            assert!(f.groups.take_calls().is_empty());
        }
    }
}

#[tokio::test]
async fn the_policy_is_asked_about_the_tenant_of_the_path_and_the_group() {
    let f = fixture();
    let group = f.groups.seed(OTHER_TENANT, "Admins");

    for action in OPERATIONS {
        f.call(action, OTHER_TENANT, group).await.expect(action);

        let asked = f.policy.asked.lock().unwrap().pop().expect("one question");
        assert_eq!(asked.action.name, action);
        assert_eq!(asked.resource.resource_type, USER_GROUP_RESOURCE_TYPE);
        assert_eq!(
            asked.resource.properties[pep_properties::OWNER_TENANT_ID],
            OTHER_TENANT.to_string()
        );
        let names_group = matches!(action, "read" | "update").then_some(group);
        assert_eq!(asked.resource.id, names_group, "{action}");
        assert_eq!(
            asked
                .resource
                .properties
                .get(pep_properties::RESOURCE_ID)
                .and_then(|id| id.as_str().map(ToOwned::to_owned)),
            names_group.map(|id| id.to_string()),
            "{action}"
        );
    }
}

// ---- Tenant -----------------------------------------------------------

#[tokio::test]
async fn a_tenant_outside_the_scope_is_not_found_whatever_its_state() {
    let hidden_active = Uuid::from_u128(0x10);
    let hidden_suspended = Uuid::from_u128(0x11);
    let unknown = Uuid::from_u128(0x12);
    let f = fixture();
    seed_tenant(&f.tenants, hidden_active, TenantStatus::Active);
    seed_tenant(&f.tenants, hidden_suspended, TenantStatus::Suspended);

    for tenant in [hidden_active, hidden_suspended, unknown] {
        let group = f.groups.seed(tenant, "Admins");
        for action in OPERATIONS {
            let err = f
                .call(action, tenant, group)
                .await
                .expect_err("the tenant is hidden");
            let DomainError::NotFound { detail, resource } = &err else {
                panic!("{action}: expected NotFound, got {err:?}");
            };
            assert_eq!(resource, &tenant.to_string());
            assert_eq!(detail, &format!("tenant {tenant} not found"));
            assert!(f.groups.take_calls().is_empty(), "{action}");
        }
    }
}

#[tokio::test]
async fn an_inactive_tenant_is_refused() {
    for status in [
        TenantStatus::Provisioning,
        TenantStatus::Suspended,
        TenantStatus::Deleted,
    ] {
        let f = fixture();
        seed_tenant(&f.tenants, TENANT, status);
        let group = f.groups.seed(TENANT, "Admins");
        for action in OPERATIONS {
            let err = f
                .call(action, TENANT, group)
                .await
                .expect_err("the tenant is not active");
            assert!(
                matches!(err, DomainError::TenantNotActive { .. }),
                "{action}: {err:?}"
            );
            assert!(f.groups.take_calls().is_empty(), "{action}");
        }
    }
}

// ---- Names and patches --------------------------------------------------

#[tokio::test]
async fn a_name_is_normalized_before_the_repository_sees_it() {
    let f = fixture();

    let created = f
        .service
        .create(
            &ctx(),
            TENANT,
            CreateUserGroupRequest::new("  Admins\t"),
            no_key(),
        )
        .await
        .map(fresh)
        .expect("create");
    let renamed = f
        .service
        .update(&ctx(), TENANT, created.id, 1, rename(" Owners "), no_key())
        .await
        .map(fresh)
        .expect("update");

    assert_eq!((created.name.as_str(), created.version), ("Admins", 1));
    assert_eq!((renamed.name.as_str(), renamed.version), ("Owners", 2));
    let calls = f.groups.take_calls();
    let [
        RepoCall::Create(new, _),
        RepoCall::Update(group_id, expected_version, patch, _),
    ] = calls.as_slice()
    else {
        panic!("unexpected calls: {calls:?}");
    };
    assert_eq!((new.tenant_id, new.name.as_str()), (TENANT, "Admins"));
    assert_eq!((*group_id, *expected_version), (created.id, 1));
    assert_eq!(patch.name.as_ref().map(GroupName::as_str), Some("Owners"));
}

#[tokio::test]
async fn a_bad_name_and_an_empty_patch_never_reach_the_repository() {
    let f = fixture();
    let group = f.groups.seed(TENANT, "Admins");

    let mut refusals = Vec::new();
    for bad in ["  ", "a\u{0}b", &"n".repeat(256)] {
        let create = CreateUserGroupRequest::new(bad);
        refusals.push(f.service.create(&ctx(), TENANT, create, no_key()).await);
        refusals.push(
            f.service
                .update(&ctx(), TENANT, group, 1, rename(bad), no_key())
                .await,
        );
    }
    let empty = UpdateUserGroupRequest::new();
    refusals.push(
        f.service
            .update(&ctx(), TENANT, group, 1, empty, no_key())
            .await,
    );

    for refusal in refusals {
        let err = refusal.expect_err("invalid input");
        assert!(matches!(err, DomainError::Validation { .. }), "{err:?}");
    }
    assert!(f.groups.take_calls().is_empty());
}

// ---- Scope --------------------------------------------------------------

#[tokio::test]
async fn a_scope_limited_to_one_group_reaches_that_group_and_no_other() {
    let f = fixture();
    let granted = f.groups.seed(TENANT, "Granted");
    let hidden = f.groups.seed(TENANT, "Hidden");
    f.restrict(vec![all_of(vec![owner_in(&[TENANT]), group_is(granted)])]);

    let found = f.service.get(&ctx(), TENANT, granted).await.expect("get");
    let page = f
        .service
        .list(&ctx(), TENANT, ODataQuery::new())
        .await
        .expect("list");
    f.service
        .update(&ctx(), TENANT, granted, 1, rename("Renamed"), no_key())
        .await
        .expect("update");

    assert_eq!(found.id, granted);
    let listed: Vec<_> = page.items.iter().map(|group| group.id).collect();
    assert_eq!(listed, [granted]);
    for refused in [
        f.service.get(&ctx(), TENANT, hidden).await.map(drop),
        f.service
            .update(&ctx(), TENANT, hidden, 1, rename("X"), no_key())
            .await
            .map(drop),
    ] {
        let err = refused.expect_err("the scope names another group");
        let DomainError::UserGroupNotFound { detail, resource } = &err else {
            panic!("expected UserGroupNotFound, got {err:?}");
        };
        assert_eq!(resource, &hidden.to_string());
        assert_eq!(detail, &format!("user group {hidden} not found"));
    }

    // The scope cannot cover a group that does not exist yet.
    f.groups.take_calls();
    let err = f
        .call("create", TENANT, granted)
        .await
        .expect_err("the scope names one group");
    let DomainError::NotFound { detail, resource } = &err else {
        panic!("expected NotFound, got {err:?}");
    };
    assert_eq!(resource, &TENANT.to_string());
    assert_eq!(detail, &format!("tenant {TENANT} not found"));
    assert!(f.groups.take_calls().is_empty());
}

#[tokio::test]
async fn a_group_filter_does_not_take_away_another_right_to_create() {
    let f = fixture();
    f.restrict(vec![
        all_of(vec![
            owner_in(&[OTHER_TENANT]),
            group_is(Uuid::from_u128(7)),
        ]),
        all_of(vec![owner_in(&[TENANT])]),
    ]);

    f.call("create", TENANT, Uuid::nil())
        .await
        .expect("the second constraint covers the whole tenant");
    f.groups.take_calls();
    let err = f
        .call("create", OTHER_TENANT, Uuid::nil())
        .await
        .expect_err("only one group of this tenant is granted");

    assert!(matches!(err, DomainError::NotFound { .. }), "{err:?}");
    assert!(f.groups.take_calls().is_empty());
}

/// The kind of the filter does not matter: any filter on the group names
/// groups that exist.
#[tokio::test]
async fn a_list_of_groups_in_the_scope_does_not_allow_a_create() {
    let f = fixture();
    let granted = [f.groups.seed(TENANT, "One"), f.groups.seed(TENANT, "Two")];
    let groups = InPredicate::new(pep_properties::RESOURCE_ID, granted);
    f.restrict(vec![all_of(vec![
        owner_in(&[TENANT]),
        Predicate::In(groups),
    ])]);

    let err = f
        .call("create", TENANT, Uuid::nil())
        .await
        .expect_err("the scope names two groups");

    assert!(matches!(err, DomainError::NotFound { .. }), "{err:?}");
    assert!(f.groups.take_calls().is_empty());
}

#[tokio::test]
async fn a_scope_without_a_tenant_filter_shows_no_tenant() {
    let f = fixture();
    let group = f.groups.seed(TENANT, "Admins");
    f.restrict(vec![all_of(vec![group_is(group)])]);

    let err = f
        .service
        .get(&ctx(), TENANT, group)
        .await
        .expect_err("the policy names no tenant");

    assert!(matches!(err, DomainError::NotFound { .. }), "{err:?}");
}

fn single(filters: Vec<ScopeFilter>) -> AccessScope {
    AccessScope::single(ScopeConstraint::new(filters))
}

#[test]
fn the_tenant_scope_keeps_the_owner_filters_and_drops_the_group_filters() {
    let subtree = |property: &str| {
        ScopeFilter::InTenantSubtree(InTenantSubtreeScopeFilter::with_descendant_status(
            property,
            TENANT,
            false,
            vec![ScopeValue::Int(1)],
        ))
    };
    let group = ScopeFilter::in_uuids(pep_properties::RESOURCE_ID, vec![Uuid::from_u128(1)]);
    for (owner, expected) in [
        (
            ScopeFilter::eq(pep_properties::OWNER_TENANT_ID, TENANT),
            ScopeFilter::eq(pep_properties::RESOURCE_ID, TENANT),
        ),
        (
            ScopeFilter::in_uuids(pep_properties::OWNER_TENANT_ID, vec![TENANT, OTHER_TENANT]),
            ScopeFilter::in_uuids(pep_properties::RESOURCE_ID, vec![TENANT, OTHER_TENANT]),
        ),
        (
            subtree(pep_properties::OWNER_TENANT_ID),
            subtree(pep_properties::RESOURCE_ID),
        ),
    ] {
        assert_eq!(
            tenant_scope(&single(vec![group.clone(), owner])),
            single(vec![expected])
        );
    }
}

#[test]
fn the_tenant_scope_fails_closed() {
    let owner = || ScopeFilter::eq(pep_properties::OWNER_TENANT_ID, TENANT);
    let group = || ScopeFilter::eq(pep_properties::RESOURCE_ID, Uuid::from_u128(1));

    assert!(tenant_scope(&AccessScope::allow_all()).is_unconstrained());
    for hidden in [
        AccessScope::deny_all(),
        single(vec![group()]),
        single(vec![owner(), ScopeFilter::eq("unknown", TENANT)]),
        single(vec![ScopeFilter::in_group_typed(
            pep_properties::OWNER_TENANT_ID,
            TENANT_RESOURCE_TYPE,
            vec![ScopeValue::Uuid(TENANT)],
        )]),
    ] {
        assert!(tenant_scope(&hidden).is_deny_all(), "{hidden:?}");
    }

    // One path without a tenant does not take away the other one.
    let mixed = AccessScope::from_constraints(vec![
        ScopeConstraint::new(vec![group()]),
        ScopeConstraint::new(vec![owner()]),
    ]);
    assert_eq!(
        tenant_scope(&mixed),
        single(vec![ScopeFilter::eq(pep_properties::RESOURCE_ID, TENANT)])
    );
}

// ---- Replay and audit ---------------------------------------------------

impl Fixture {
    /// The record that the repository got with the only write.
    fn recorded(&self) -> ChangeRecord {
        match self.groups.take_calls().as_slice() {
            [RepoCall::Create(_, record) | RepoCall::Update(_, _, _, record)] => record.clone(),
            other => panic!("expected one write, got {other:?}"),
        }
    }

    async fn created(&self, name: &str, options: UserGroupWriteOptions) -> ChangeRecord {
        self.service
            .create(&ctx(), TENANT, CreateUserGroupRequest::new(name), options)
            .await
            .expect("create");
        self.recorded()
    }

    /// Rename a new group that has version 1, so `version` must be 1.
    async fn renamed(&self, group: Uuid, name: &str) -> ChangeRecord {
        self.service
            .update(&ctx(), TENANT, group, 1, rename(name), with_key("k"))
            .await
            .expect("rename");
        self.recorded()
    }
}

#[tokio::test]
async fn a_key_identifies_the_request_by_operation_and_payload() {
    let f = fixture();
    let group = f.groups.seed(TENANT, "Admins");

    let created = f.created("Night shift", with_key("k")).await.key;
    let repeated = f.created("Night shift", with_key("k")).await.key;
    let other_body = f.created("Day shift", with_key("k")).await.key;
    let renamed = f.renamed(group, "Night shift").await.key;

    let created = created.expect("an identity");
    assert_eq!(created.key, "k");
    assert_eq!(repeated.as_ref(), Some(&created));
    assert_ne!(
        other_body.expect("an identity").payload_hash,
        created.payload_hash
    );
    let input = UpdateUserGroupRequest::new().with_name("Night shift");
    let operation = KeyedOperation::RenameGroup(group);
    let expected = RequestKey::new(operation, "k".to_owned(), &input, Some(1));
    assert_eq!(renamed, Some(expected.expect("a valid key")));
}

#[tokio::test]
async fn the_expected_version_is_a_part_of_the_payload() {
    let f = fixture();
    let group = f.groups.seed(TENANT, "Admins");
    let mut hashes = Vec::new();
    // Each rename adds one to the version.
    for version in [1, 2] {
        f.service
            .update(
                &ctx(),
                TENANT,
                group,
                version,
                rename("Owners"),
                with_key("k"),
            )
            .await
            .expect("rename");
        hashes.push(f.recorded().key.expect("an identity").payload_hash);
    }
    assert_ne!(hashes[0], hashes[1]);
}

#[tokio::test]
async fn a_request_without_a_key_has_no_identity() {
    let f = fixture();
    assert_eq!(f.created("Night shift", no_key()).await.key, None);
}

#[tokio::test]
async fn a_bad_key_is_refused_after_the_policy_and_before_the_repository() {
    let f = fixture();
    let create = |f: &Fixture| {
        let input = CreateUserGroupRequest::new("Night shift");
        let service = Arc::clone(&f.service);
        async move { service.create(&ctx(), TENANT, input, with_key("a b")).await }
    };

    let err = create(&f).await.expect_err("a space is not visible");
    assert!(matches!(err, DomainError::Validation { .. }), "{err:?}");
    assert!(f.groups.take_calls().is_empty());

    let denied = create(&fixture_with(&[], 200))
        .await
        .expect_err("no permission");
    assert!(
        matches!(denied, DomainError::CrossTenantDenied { .. }),
        "{denied:?}"
    );
}

/// The repository makes the event from this and from the ids that it writes.
#[tokio::test]
async fn the_record_of_a_change_names_the_caller() {
    let f = fixture();
    let group = f.groups.seed(TENANT, "Admins");

    let records = [
        f.created("Night shift", no_key()).await,
        f.renamed(group, "Owners").await,
    ];

    for (record, operation, token) in [
        (&records[0], Operation::CreateGroup, "user_group_create"),
        (&records[1], Operation::RenameGroup, "user_group_update"),
    ] {
        assert_eq!(record.requested_by, (&ctx()).into());
        let event = AuditLine::from(record.event(operation, OTHER_TENANT, group));
        assert_eq!(event.event_id, record.event_id);
        assert_eq!((&*event.operation, &*event.outcome), (token, "ok"));
        assert_eq!(
            (event.tenant_id, event.group_id),
            (OTHER_TENANT, Some(group))
        );
        assert_eq!((event.user_id, event.reason), (None, None));
        let actor = event.actor.expect("a caller");
        assert_eq!(
            (actor.subject_id, actor.subject_tenant_id),
            (CALLER, TENANT)
        );
    }
}

#[tracing_test::traced_test]
#[tokio::test]
async fn a_refused_change_leaves_one_line_with_the_reason_and_without_the_name() {
    let f = fixture();
    let group = f.groups.seed(TENANT, "Admins");
    // The outbox writes the line of a change after the commit, and a refused
    // read changes nothing: neither may leave a line here.
    f.created("Day shift", no_key()).await;
    f.call("read", TENANT, Uuid::nil())
        .await
        .expect_err("no such group");

    f.service
        .update(&ctx(), TENANT, group, 7, rename("Night shift"), no_key())
        .await
        .expect_err("a stale version");

    logs_assert(|lines| {
        contains_all(
            only_event_line(lines)?,
            [
                "event=\"user_group_update\"".to_owned(),
                "outcome=\"denied\"".to_owned(),
                "reason=\"PRECONDITION_FAILED\"".to_owned(),
                format!("subject_id={CALLER}"),
                format!(" tenant_id={TENANT}"),
                format!("group_id={group}"),
            ],
        )
    });
    assert!(!logs_contain("Night shift"));
}

/// If the change was made, its own line follows from the outbox. With the same id
/// somebody can see that both are about one request.
#[tracing_test::traced_test]
#[tokio::test]
async fn the_line_about_an_open_outcome_has_the_id_of_the_event() {
    let f = fixture();
    let group = f.groups.seed(TENANT, "Admins");
    f.groups.loses_answers.store(true, Ordering::SeqCst);

    let create = CreateUserGroupRequest::new("Night shift");
    let created = f.service.create(&ctx(), TENANT, create, no_key()).await;
    created.expect_err("no answer");
    let create = f.recorded().event_id;
    let renamed = f
        .service
        .update(&ctx(), TENANT, group, 1, rename("Owners"), no_key())
        .await;
    renamed.expect_err("no answer");
    let rename = f.recorded().event_id;

    logs_assert(|lines| {
        let lines = event_lines(lines);
        let [first, second] = lines[..] else {
            return Err(format!("two lines, got {lines:?}"));
        };
        for (line, id) in [(first, create), (second, rename)] {
            let id = format!("event_id={id}");
            contains_all(line, [&id, "reason=\"OUTCOME_UNKNOWN\""])?;
        }
        Ok(())
    });
}

#[tracing_test::traced_test]
#[tokio::test]
async fn a_caller_without_the_permission_leaves_a_line_too() {
    let f = fixture_with(&[], 200);

    f.call("create", TENANT, Uuid::nil())
        .await
        .expect_err("no permission");

    assert!(logs_contain("event=\"user_group_create\""));
    assert!(logs_contain("reason=\"CROSS_TENANT_DENIED\""));
}

// ---- User groups are off -------------------------------------------------

impl Fixture {
    async fn created_group(&self, name: &str) -> UserGroup {
        fresh(self.try_create(name, no_key()).await.expect("create"))
    }

    async fn try_create(
        &self,
        name: &str,
        options: UserGroupWriteOptions,
    ) -> Result<Written<UserGroup>, DomainError> {
        let input = CreateUserGroupRequest::new(name);
        self.service.create(&ctx(), TENANT, input, options).await
    }
}

#[tracing_test::traced_test]
#[tokio::test]
async fn no_group_is_created_while_user_groups_are_off() {
    let f = fixture_off(&["create"]);

    for options in [no_key(), with_key("k")] {
        let err = f.try_create("Admins", options).await.expect_err("off");
        assert!(matches!(err, DomainError::UserGroupsDisabled), "{err:?}");
    }

    let calls = f.groups.take_calls();
    assert!(
        matches!(
            calls.as_slice(),
            [RepoCall::FindAnswer(scope, request)] if request.key == "k"
                && scope.contains_uuid(pep_properties::OWNER_TENANT_ID, TENANT)
        ),
        "only the key is looked up, in the scope of the caller: {calls:?}"
    );
    assert!(logs_contain(
        "outcome=\"denied\" reason=\"USER_GROUPS_DISABLED\""
    ));
}

#[tokio::test]
async fn a_repeated_create_keeps_its_answer_while_user_groups_are_off() {
    let f = fixture_off(&["create"]);
    let group = fixture().created_group("Admins").await;
    *f.groups.answer.lock().unwrap() = Some(StoredAnswer::Group(group.clone()));

    let written = f.try_create("Admins", with_key("k")).await;

    assert_eq!(written.expect("answered"), Written::Replayed(group));
}

/// Whoever may not create a group does not learn that nobody can.
#[tokio::test]
async fn the_permission_and_the_tenant_come_before_the_switch() {
    let err = fixture_off(&["read"])
        .try_create("Admins", no_key())
        .await
        .expect_err("no permission");
    assert!(
        matches!(err, DomainError::CrossTenantDenied { .. }),
        "{err:?}"
    );

    let f = fixture_off(&["create"]);
    f.restrict(vec![all_of(vec![owner_in(&[OTHER_TENANT])])]);
    let err = f
        .try_create("Admins", no_key())
        .await
        .expect_err("a hidden tenant");
    assert!(matches!(err, DomainError::NotFound { .. }), "{err:?}");
}

#[tokio::test]
async fn existing_groups_stay_manageable_while_user_groups_are_off() {
    let f = fixture_off(&["read", "list", "update"]);
    let group = f.groups.seed(TENANT, "Admins");

    for action in ["read", "list", "update"] {
        f.call(action, TENANT, group)
            .await
            .unwrap_or_else(|err| panic!("{action}: {err:?}"));
    }
}

// ---- List ---------------------------------------------------------------

impl Fixture {
    async fn list(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        query: ODataQuery,
    ) -> Result<ODataQuery, DomainError> {
        self.service.list(ctx, tenant_id, query).await?;
        let calls = self.groups.take_calls();
        let [RepoCall::List(query)] = calls.as_slice() else {
            panic!("unexpected calls: {calls:?}");
        };
        Ok(query.clone())
    }

    /// The query as the repository gets it, for the default caller.
    async fn listed(&self, query: ODataQuery) -> ODataQuery {
        self.list(&ctx(), TENANT, query).await.expect("list")
    }
}

#[tokio::test]
async fn a_page_has_1_to_100_groups() {
    let f = fixture();
    for (asked, applied) in [(None, 50), (Some(1), 1), (Some(100), 100)] {
        let mut query = ODataQuery::new();
        query.limit = asked;
        assert_eq!(f.listed(query).await.limit, Some(applied), "{asked:?}");
    }
    for bad in [0, 101, u64::MAX] {
        let err = f
            .list(&ctx(), TENANT, ODataQuery::new().with_limit(bad))
            .await
            .expect_err("out of range");
        assert!(matches!(err, DomainError::Validation { .. }), "{err:?}");
        assert!(f.groups.take_calls().is_empty());
    }
}

#[tokio::test]
async fn the_deployment_can_lower_the_page_size() {
    let f = fixture_with(&["list"], 20);
    for asked in [None, Some(100)] {
        let mut query = ODataQuery::new();
        query.limit = asked;
        assert_eq!(f.listed(query).await.limit, Some(20), "{asked:?}");
    }
}

fn name_is(name: &str) -> ODataQuery {
    ODataQuery::new().with_filter(ast::Expr::Compare(
        Box::new(ast::Expr::Identifier("name".to_owned())),
        ast::CompareOperator::Eq,
        Box::new(ast::Expr::Value(ast::Value::String(name.to_owned()))),
    ))
}

/// A cursor as the repository issues it for a page of `query`.
fn cursor_of(query: &ODataQuery) -> CursorV1 {
    CursorV1 {
        k: vec!["Admins".to_owned(), Uuid::nil().to_string()],
        o: SortDir::Asc,
        s: "+name,+id".to_owned(),
        f: query.filter_hash.clone(),
        d: "fwd".to_owned(),
    }
}

#[tokio::test]
async fn a_cursor_continues_only_the_list_it_was_issued_for() {
    let f = fixture();
    let cursor = cursor_of(&f.listed(name_is("Admins")).await);
    let next = |query: ODataQuery| query.with_cursor(cursor.clone());

    // The next page gets the same fingerprint, so the walk can go on.
    let second = f.listed(next(name_is("Admins"))).await;
    assert_eq!(second.filter_hash, cursor.f);

    let mut refusals = vec![
        (
            "tenant",
            f.list(&ctx(), OTHER_TENANT, next(name_is("Admins"))).await,
        ),
        (
            "filter",
            f.list(&ctx(), TENANT, next(name_is("Owners"))).await,
        ),
        (
            "no filter",
            f.list(&ctx(), TENANT, next(ODataQuery::new())).await,
        ),
        (
            "caller",
            f.list(
                &ctx_of(Uuid::from_u128(0xBEEF)),
                TENANT,
                next(name_is("Admins")),
            )
            .await,
        ),
    ];
    let mut unbound = cursor.clone();
    unbound.f = None;
    refusals.push((
        "no fingerprint",
        f.list(&ctx(), TENANT, name_is("Admins").with_cursor(unbound))
            .await,
    ));
    f.restrict(vec![all_of(vec![owner_in(&[TENANT])])]);
    refusals.push((
        "visibility",
        f.list(&ctx(), TENANT, next(name_is("Admins"))).await,
    ));

    for (changed, refusal) in refusals {
        let err = refusal.expect_err(changed);
        let DomainError::Validation { detail } = &err else {
            panic!("{changed}: expected Validation, got {err:?}");
        };
        assert!(detail.contains("FILTER_MISMATCH"), "{changed}: {detail}");
    }
    assert!(f.groups.take_calls().is_empty());
}

/// A client can write its own keys into a cursor. `PostgreSQL` refuses a text with
/// U+0000, and that would be an error of the server.
#[tokio::test]
async fn a_cursor_with_a_key_that_cannot_be_stored_is_refused() {
    let f = fixture();
    let mut cursor = cursor_of(&f.listed(ODataQuery::new()).await);
    cursor.k[0] = "Ad\0mins".to_owned();

    let refused = f
        .list(&ctx(), TENANT, ODataQuery::new().with_cursor(cursor))
        .await;

    let err = refused.expect_err("no name has U+0000");
    let DomainError::Validation { detail } = &err else {
        panic!("expected Validation, got {err:?}");
    };
    assert!(detail.contains("INVALID_CURSOR"), "{detail}");
    assert!(f.groups.take_calls().is_empty());
}

#[tokio::test]
async fn a_cursor_survives_another_order_of_the_same_constraints() {
    let subtree = Predicate::InTenantSubtree(InTenantSubtreePredicate::new(
        pep_properties::OWNER_TENANT_ID,
        TENANT,
    ));
    let group = group_is(Uuid::from_u128(7));
    let f = fixture();
    f.restrict(vec![
        all_of(vec![owner_in(&[TENANT, OTHER_TENANT]), group.clone()]),
        all_of(vec![subtree.clone()]),
    ]);
    // `InTenantSubtree` needs the closure row of the tenant itself.
    f.tenants
        .seed_closure(TENANT, TENANT, 0, TenantStatus::Active);
    let cursor = cursor_of(&f.listed(ODataQuery::new()).await);

    f.restrict(vec![
        all_of(vec![subtree]),
        all_of(vec![group, owner_in(&[OTHER_TENANT, TENANT])]),
    ]);

    let second = f
        .listed(ODataQuery::new().with_cursor(cursor.clone()))
        .await;
    assert_eq!(second.filter_hash, cursor.f);
}

#[tokio::test]
async fn the_fingerprint_does_not_show_the_scope() {
    let f = fixture();
    let fingerprint = f
        .listed(ODataQuery::new())
        .await
        .filter_hash
        .expect("a fingerprint");
    for secret in [OTHER_TENANT, CALLER] {
        assert!(!fingerprint.contains(&secret.to_string()));
        assert!(!fingerprint.contains(&secret.simple().to_string()));
    }
}

// ---- Expired answers ------------------------------------------------------

/// The process stops. A sweep of 40 full batches must not hold it up.
#[tokio::test]
async fn a_sweep_stops_between_two_batches() {
    let stop = CancellationToken::new();
    let batches = AtomicUsize::new(0);
    let delete = |limit: u64| {
        batches.fetch_add(1, Ordering::SeqCst);
        stop.cancel();
        async move { Ok(limit) }
    };

    let deleted = sweep(&stop, delete).await.expect("sweep");
    assert_eq!((deleted, batches.load(Ordering::SeqCst)), (256, 1));

    let deleted = sweep(&stop, delete).await.expect("sweep");
    assert_eq!((deleted, batches.load(Ordering::SeqCst)), (0, 1), "none");
}

#[tokio::test]
async fn one_sweep_goes_on_until_a_batch_is_not_full_but_not_for_ever() {
    const BATCH: u64 = 256;
    const MOST: u64 = 40 * BATCH;
    for (expired, batches, left) in [
        (0, 1, 0),
        (BATCH - 1, 1, 0),
        (BATCH, 2, 0),
        (2 * BATCH + 1, 3, 0),
        (MOST + 1, 40, 1),
    ] {
        let f = fixture();
        *f.groups.expired.lock().unwrap() = expired;

        let deleted = f
            .service
            .delete_expired_operations(&CancellationToken::new())
            .await
            .expect("sweep");

        let calls = f.groups.take_calls();
        assert_eq!(
            (deleted, calls.len()),
            (expired - left, batches),
            "{expired}"
        );
        assert!(
            calls
                .iter()
                .all(|call| matches!(call, RepoCall::DeleteExpired(BATCH))),
            "{calls:?}"
        );
    }
}
