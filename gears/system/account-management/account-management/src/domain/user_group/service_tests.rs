#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use account_management_sdk::{
    CreateUserGroupRequest, TENANT_RESOURCE_TYPE, USER_GROUP_RESOURCE_TYPE, UpdateUserGroupRequest,
};
use async_trait::async_trait;
use authz_resolver_sdk::constraints::{
    Constraint, EqPredicate, InPredicate, InTenantSubtreePredicate, Predicate,
};
use authz_resolver_sdk::models::{
    Capability, EvaluationRequest, EvaluationResponse, EvaluationResponseContext,
};
use authz_resolver_sdk::{AuthZResolverApi, PolicyEnforcer};
use time::OffsetDateTime;
use toolkit::api::canonical_prelude::CanonicalError;
use toolkit_macros::domain_model;
use toolkit_odata::{CursorV1, ODataQuery, SortDir, ast};
use toolkit_security::{
    AccessScope, InTenantSubtreeScopeFilter, PlatformSecurityContext, ScopeConstraint, ScopeFilter,
    ScopeValue, SecurityContext, pep_properties,
};
use uuid::Uuid;

use super::{UserGroupService, pep, tenant_scope};
use crate::domain::error::DomainError;
use crate::domain::tenant::model::{TenantModel, TenantStatus};
use crate::domain::tenant::test_support::FakeTenantRepo;
use crate::domain::user_group::test_support::{FakeUserGroupRepo, RepoCall};

const TENANT: Uuid = Uuid::from_u128(0xA);
const OTHER_TENANT: Uuid = Uuid::from_u128(0xB);
const CALLER: Uuid = Uuid::from_u128(0xCAFE);

/// Grants the listed actions with the same constraints and records what it is
/// asked.
#[domain_model]
struct Policy {
    actions: Vec<&'static str>,
    constraints: Mutex<Vec<Constraint>>,
    asked: Mutex<Vec<EvaluationRequest>>,
}

#[async_trait]
impl AuthZResolverApi for Policy {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        let decision = self.actions.contains(&request.action.name.as_str());
        self.asked.lock().unwrap().push(request);
        Ok(EvaluationResponse {
            decision,
            context: EvaluationResponseContext {
                constraints: if decision {
                    self.constraints.lock().unwrap().clone()
                } else {
                    Vec::new()
                },
                deny_reason: None,
            },
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

fn all_of(predicates: Vec<Predicate>) -> Constraint {
    Constraint { predicates }
}

fn owner_in(tenants: &[Uuid]) -> Predicate {
    Predicate::In(InPredicate::new(
        pep_properties::OWNER_TENANT_ID,
        tenants.iter().copied(),
    ))
}

fn group_is(group_id: Uuid) -> Predicate {
    Predicate::Eq(EqPredicate::new(pep_properties::RESOURCE_ID, group_id))
}

/// The service over in-memory repositories. `TENANT` and `OTHER_TENANT` are
/// active, and the policy lets the caller see both.
#[domain_model]
struct Fixture {
    service: UserGroupService,
    policy: Arc<Policy>,
    tenants: Arc<FakeTenantRepo>,
    groups: Arc<FakeUserGroupRepo>,
}

fn fixture() -> Fixture {
    fixture_with(&["create", "read", "list", "update"], 200)
}

fn fixture_with(actions: &[&'static str], listing_max_top: u32) -> Fixture {
    let policy = Arc::new(Policy {
        actions: actions.to_vec(),
        constraints: Mutex::new(vec![all_of(vec![owner_in(&[TENANT, OTHER_TENANT])])]),
        asked: Mutex::default(),
    });
    let enforcer = PolicyEnforcer::new(Arc::clone(&policy) as Arc<dyn AuthZResolverApi>)
        .with_capabilities(vec![Capability::TenantHierarchy]);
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
    );
    Fixture {
        service,
        policy,
        tenants,
        groups,
    }
}

fn seed_tenant(tenants: &FakeTenantRepo, id: Uuid, status: TenantStatus) {
    tenants.insert_tenant_raw(TenantModel {
        id,
        parent_id: None,
        name: "tenant".to_owned(),
        status,
        self_managed: false,
        tenant_type_uuid: Uuid::nil(),
        depth: 0,
        created_at: OffsetDateTime::UNIX_EPOCH,
        updated_at: OffsetDateTime::UNIX_EPOCH,
        deleted_at: None,
    });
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
                .create(&ctx, tenant_id, CreateUserGroupRequest::new("New"))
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
                .update(&ctx, tenant_id, group_id, 1, rename("Renamed"))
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
                matches!(err, DomainError::Validation { .. }),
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
        .create(&ctx(), TENANT, CreateUserGroupRequest::new("  Admins\t"))
        .await
        .expect("create");
    let renamed = f
        .service
        .update(&ctx(), TENANT, created.id, 1, rename(" Owners "))
        .await
        .expect("update");

    assert_eq!((created.name.as_str(), created.version), ("Admins", 1));
    assert_eq!((renamed.name.as_str(), renamed.version), ("Owners", 2));
    let calls = f.groups.take_calls();
    let [
        RepoCall::Create(new),
        RepoCall::Update(group_id, expected_version, patch),
    ] = calls.as_slice()
    else {
        panic!("unexpected calls: {calls:?}");
    };
    assert_eq!((new.tenant_id, new.name.as_str()), (TENANT, "Admins"));
    assert_eq!((*group_id, *expected_version), (created.id, 1));
    assert_eq!(patch.name.as_deref(), Some("Owners"));
}

#[tokio::test]
async fn a_bad_name_and_an_empty_patch_never_reach_the_repository() {
    let f = fixture();
    let group = f.groups.seed(TENANT, "Admins");

    let mut refusals = Vec::new();
    for bad in ["  ", "a\u{0}b", &"n".repeat(256)] {
        let create = CreateUserGroupRequest::new(bad);
        refusals.push(f.service.create(&ctx(), TENANT, create).await);
        refusals.push(
            f.service
                .update(&ctx(), TENANT, group, 1, rename(bad))
                .await,
        );
    }
    let empty = UpdateUserGroupRequest::new();
    refusals.push(f.service.update(&ctx(), TENANT, group, 1, empty).await);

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
        .update(&ctx(), TENANT, granted, 1, rename("Renamed"))
        .await
        .expect("update");

    assert_eq!(found.id, granted);
    let listed: Vec<_> = page.items.iter().map(|group| group.id).collect();
    assert_eq!(listed, [granted]);
    for refused in [
        f.service.get(&ctx(), TENANT, hidden).await,
        f.service
            .update(&ctx(), TENANT, hidden, 1, rename("X"))
            .await,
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
