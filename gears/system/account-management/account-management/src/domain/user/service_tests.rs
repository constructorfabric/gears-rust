//! Unit tests for [`UserService`].
//!
//! Every test wires the service against [`FakeTenantRepo`] +
//! [`FakeIdpUserProvisioner`]. Pins:
//!
//! * Guard ordering: tenant existence + Active precondition runs
//!   BEFORE any `IdP` call, so a non-existent / non-Active tenant
//!   surfaces as `NotFound` / `Validation` and `idp_call_count == 0`.
//! * Error mapping: `Unavailable` -> [`DomainError::IdpUnavailable`],
//!   `UnsupportedOperation` -> [`DomainError::UnsupportedOperation`],
//!   `Rejected` -> [`DomainError::Validation`] -- per the
//!   `feature-errors-observability` envelope mapping.
//! * Idempotency: every `Ok(())` from the plugin surfaces as
//!   `Ok(())` from the service (plugins map vendor "user does not
//!   exist" responses to `Ok(())` themselves); `Unavailable` stays a 503
//!   and `UnsupportedOperation` passes through unchanged. The record of a
//!   deletion and the steps after the `IdP` are in `retirement_tests`.
//! * `list_users` filter: `$filter=id eq <uuid>` returns 0 or 1 results. An
//!   empty page is no proof that the user is absent; `get_user` gives that.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::missing_panics_doc,
    reason = "test helpers"
)]

use std::sync::Arc;
use toolkit_gts::gts_id;

use account_management_sdk::{
    IdpNewUser, IdpUser, IdpUserFilterField, IdpUserOperationFailure, IdpUserPagination,
    IdpUserPatch, ListUsersQuery,
};
use serde_json::json;
use time::OffsetDateTime;
use toolkit_security::SecurityContext;
use types_registry_sdk::testing_platform::{MockTypesRegistry, Seed};
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::tenant::model::{TenantModel, TenantStatus};
use crate::domain::tenant::test_support::{FakeTenantRepo, mock_enforcer};
use crate::domain::user::service::{OUTCOME_UNKNOWN, UserService};
use crate::domain::user::test_support::{
    FakeIdpUserProvisioner, FakePendingDeprovisions, FakeUserOutcome,
};

const USER_SCHEMA: &str = gts_id!("cf.core.am.user.v1~");

#[tokio::test]
async fn mandatory_tenant_type_read_preserves_caller_refusals_before_user_creation() {
    use crate::infra::types_registry::test_helpers::{at_the_boundary, refusals};
    use types_registry_sdk::testing_platform::{Call, Fault};

    for (refusal, status) in refusals() {
        let tenants = Arc::new(FakeTenantRepo::new());
        let tenant_id = Uuid::from_u128(0x1);
        seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
        let registry = Arc::new(registry_with_test_tenant_type());
        seed_user_schema(&registry);
        registry.inject(Fault::on(Call::BatchResolve).fail(refusal));
        let idp = Arc::new(FakeIdpUserProvisioner::new());
        let service = UserService::new(
            tenants,
            idp.clone(),
            registry.clone(),
            mock_enforcer(),
            no_deletions(),
        );

        let error = service
            .create_user(&ctx(), tenant_id, payload("alice"))
            .await
            .expect_err("the caller cannot resolve the tenant type");

        assert_eq!(at_the_boundary(error).1, Some(status));
        assert_eq!(idp.create_call_count(), 0);
        assert_eq!(registry.platform_calls(Call::BatchResolve), 0);
    }
}

/// Canonical chained `tenant_type` every seeded tenant carries. The
/// matching Type Schema is pre-registered in [`make_service`]'s
/// `MockTypesRegistry` so `UserService::resolve_active_tenant`
/// can resolve the typed `GtsTypeId` via
/// `resolve_type_id` (mandatory after the IdP-metadata
/// isolation refactor — a missing schema now surfaces as
/// `ServiceUnavailable` instead of `Option::None`). Tests that need
/// a specific failure shape override the registry stub.
const TEST_TENANT_TYPE_ID: &str = gts_id!("cf.core.am.tenant_type.v1~cf.core.am.customer.v1~");

fn test_tenant_type_uuid() -> Uuid {
    gts::GtsId::try_new(TEST_TENANT_TYPE_ID)
        .expect("hardcoded chain is valid")
        .to_uuid()
}

/// A registry holding [`TEST_TENANT_TYPE_ID`]. `resolve_active_tenant`
/// only reads the identifier, so the content does not affect any tests.
pub(super) fn registry_with_test_tenant_type() -> MockTypesRegistry {
    let registry = MockTypesRegistry::new();
    registry.seed(TEST_TENANT_TYPE_ID, json!({ "type": "object" }));
    registry
}

// ---- helpers -------------------------------------------------------

fn fixed_now() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_700_000_000).expect("epoch")
}

/// Subject tenant id used by every service-test `ctx()`. The
/// `mock_enforcer` returns an `InTenantSubtree` predicate rooted at
/// this id, and `seed_tenant` materialises closure rows
/// `(subject_root, tenant, barrier = 0)` so the PEP-derived scope
/// resolves to a non-empty visible set on the `FakeTenantRepo`.
const fn ctx_subject_root() -> Uuid {
    Uuid::from_u128(0xCAFE_BABE)
}

pub(super) fn ctx() -> SecurityContext {
    // The seeded `subject_tenant_id` matches `ctx_subject_root()` so
    // closure-row seeding in `seed_tenant` keeps every test tenant
    // visible under the compiled PEP scope. Tests asserting on the
    // PEP-deny path build a different ctx via `ctx_for(...)`.
    SecurityContext::builder()
        .subject_id(Uuid::from_u128(0xCAFE))
        .subject_tenant_id(ctx_subject_root())
        .build()
        .expect("ctx")
}

fn ctx_for(root: Uuid) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::from_u128(0xCAFE))
        .subject_tenant_id(root)
        .build()
        .expect("ctx")
}

fn seed_user_schema(registry: &MockTypesRegistry) {
    registry.seed(
        USER_SCHEMA,
        <account_management_sdk::gts::UserV1 as gts::GtsSchema>::gts_schema_with_refs(),
    );
}

/// The records of a service of its own.
fn no_deletions() -> Arc<FakePendingDeprovisions> {
    Arc::new(FakePendingDeprovisions::default())
}

fn make_service(tenants: Arc<FakeTenantRepo>, idp: Arc<FakeIdpUserProvisioner>) -> UserService {
    make_service_with_deletions(tenants, idp, no_deletions())
}

fn make_service_with_deletions(
    tenants: Arc<FakeTenantRepo>,
    idp: Arc<FakeIdpUserProvisioner>,
    deletions: Arc<FakePendingDeprovisions>,
) -> UserService {
    // Only the mandatory tenant type is needed; User command validation is local.
    UserService::new(
        tenants,
        idp,
        Arc::new(registry_with_test_tenant_type()),
        mock_enforcer(),
        deletions,
    )
}

pub(super) fn seed_tenant(
    fake: &FakeTenantRepo,
    id: Uuid,
    parent_id: Option<Uuid>,
    status: TenantStatus,
    name: &str,
) {
    let now = fixed_now();
    let depth = u32::from(parent_id.is_some());
    fake.insert_tenant_raw(TenantModel {
        id,
        parent_id,
        name: name.to_owned(),
        status,
        self_managed: false,
        tenant_type_uuid: test_tenant_type_uuid(),
        depth,
        created_at: now,
        updated_at: now,
        deleted_at: None,
    });
    // Mirror metadata service tests: closure rows the
    // `MockAuthZResolver`-derived `InTenantSubtree` predicate
    // consults via `FakeTenantRepo::visible_ids_for`. Without
    // these every PEP-derived scope would resolve to an empty
    // visible set and every tenant lookup would surface as
    // `NotFound`.
    let subject_root = ctx_subject_root();
    fake.seed_closure(subject_root, id, 0, status);
    if subject_root != id {
        fake.seed_closure(id, id, 0, status);
    }
}

fn payload(username: &str) -> IdpNewUser {
    IdpNewUser::new(username.to_owned())
        .with_email(format!("{username}@example.com"))
        .with_display_name(username.to_owned())
}

fn pagination() -> IdpUserPagination {
    IdpUserPagination::new(50, None).expect("top=50 is valid")
}

// ---- create_user -----------------------------------------------

#[tokio::test]
async fn create_user_happy_path_returns_projection() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x1);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");

    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let pinned_id = Uuid::from_u128(0xABCD);
    idp.set_create_projection(
        IdpUser::new(pinned_id, "alice")
            .with_email("alice@example.com")
            .with_display_name("Alice"),
    );
    let svc = make_service(tenants, idp.clone());

    let projection = svc
        .create_user(&ctx(), tenant_id, payload("alice"))
        .await
        .expect("happy path provision");

    assert_eq!(
        projection.id, pinned_id,
        "service forwards the provider-assigned IdP id verbatim"
    );
    assert_eq!(idp.create_call_count(), 1);
    let calls = idp.create_calls_snapshot();
    assert_eq!(calls[0].0, tenant_id, "tenant scope is forwarded");
    assert_eq!(calls[0].1, "alice");
}

/// A tenant whose type was deleted keeps its identifier: the request
/// read resolves the tombstone and the `IdP` is called as usual.
#[tokio::test]
async fn create_user_under_a_tenant_of_a_deleted_type_resolves_its_type() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x1);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let types_registry = Arc::new(MockTypesRegistry::new());
    types_registry
        .seed_entity(Seed::new(TEST_TENANT_TYPE_ID, json!({ "type": "object" })).deleted());
    seed_user_schema(&types_registry);
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    idp.set_create_projection(IdpUser::new(Uuid::from_u128(0xABCD), "alice"));
    let svc = UserService::new(
        tenants,
        idp.clone(),
        types_registry,
        mock_enforcer(),
        no_deletions(),
    );

    svc.create_user(&ctx(), tenant_id, payload("alice"))
        .await
        .expect("a deleted tenant type still resolves");

    assert_eq!(idp.create_call_count(), 1);
}

/// Mirror of [`create_user_happy_path_returns_projection`] with
/// the `gts.cf.core.am.user.v1~` user-projection schema actually
/// registered in the types registry. Pins that the service-layer
/// happy path traverses the registered-schema validator without
/// short-circuiting to the unknown-schema arm. Closes deep-review
/// #20.
#[tokio::test]
async fn create_user_happy_path_with_registered_user_schema_returns_projection() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x1);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");

    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let pinned_id = Uuid::from_u128(0xABCE);
    idp.set_create_projection(
        IdpUser::new(pinned_id, "alice")
            .with_email("alice@example.com")
            .with_display_name("Alice"),
    );
    let registry = Arc::new(registry_with_test_tenant_type());
    seed_user_schema(&registry);
    let svc = UserService::new(
        tenants,
        idp.clone(),
        registry,
        mock_enforcer(),
        no_deletions(),
    );

    let projection = svc
        .create_user(&ctx(), tenant_id, payload("alice"))
        .await
        .expect("happy path provision with registered user schema");

    assert_eq!(
        projection.id, pinned_id,
        "service forwards the provider-assigned IdP id verbatim"
    );
    assert_eq!(
        idp.create_call_count(),
        1,
        "registered resource metadata does not replace the command contract"
    );
}

/// Fixed command validation does not depend on the User resource catalogue.
#[tokio::test]
async fn create_user_validation_does_not_require_a_user_resource_schema() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x1);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let user_id = Uuid::from_u128(0xABCF);
    idp.set_create_projection(IdpUser::new(user_id, "alice"));
    let svc = make_service(tenants, idp.clone());
    let result = svc
        .create_user(&ctx(), tenant_id, payload("alice"))
        .await
        .expect("a valid command needs no User resource schema");
    assert_eq!(result.id, user_id);
    assert_eq!(idp.create_call_count(), 1);
}

#[tokio::test]
async fn invalid_email_is_rejected_locally_without_a_user_resource_schema() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x1);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let svc = make_service(tenants, idp.clone());
    let error = svc
        .create_user(
            &ctx(),
            tenant_id,
            IdpNewUser::new("alice").with_email("not-an-email"),
        )
        .await
        .expect_err("invalid DTO");
    assert!(matches!(error, DomainError::Validation { .. }), "{error:?}");
    assert_eq!(idp.create_call_count(), 0);
}

#[tokio::test]
async fn update_user_validation_does_not_require_a_user_resource_schema() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x1);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let user_id = Uuid::from_u128(0xABCF);
    idp.set_update_projection(IdpUser::new(user_id, "alice"));
    let svc = make_service(tenants, idp.clone());
    svc.update_user(
        &ctx(),
        tenant_id,
        user_id,
        IdpUserPatch::new()
            .with_first_name(None)
            .with_last_name(None)
            .with_email(None),
    )
    .await
    .expect("a clear-only command needs no User resource schema");
    assert_eq!(idp.update_call_count(), 1);
}

#[tokio::test]
async fn given_and_family_name_bounds_precede_create_and_update_provider_calls() {
    for first_name in [true, false] {
        for invalid in [String::new(), "x".repeat(256)] {
            let tenants = Arc::new(FakeTenantRepo::new());
            let tenant_id = Uuid::from_u128(0x1);
            seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
            let idp = Arc::new(FakeIdpUserProvisioner::new());
            let svc = make_service(tenants, idp.clone());
            let mut create = payload("alice");
            let mut patch = IdpUserPatch::new();
            if first_name {
                create.first_name = Some(invalid.clone());
                patch.first_name = Some(Some(invalid));
            } else {
                create.last_name = Some(invalid.clone());
                patch.last_name = Some(Some(invalid));
            }
            let error = svc
                .create_user(&ctx(), tenant_id, create)
                .await
                .expect_err("profile bound");
            assert!(matches!(error, DomainError::Validation { .. }), "{error:?}");
            let error = svc
                .update_user(&ctx(), tenant_id, Uuid::from_u128(0xABC), patch)
                .await
                .expect_err("set-value profile bound");
            assert!(matches!(error, DomainError::Validation { .. }), "{error:?}");
            assert_eq!(idp.create_call_count(), 0);
            assert_eq!(idp.update_call_count(), 0);
        }
    }
}

#[tokio::test]
async fn create_user_rejects_unknown_tenant_with_not_found_no_idp_call() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let svc = make_service(tenants, idp.clone());

    let unknown = Uuid::from_u128(0x2);
    let err = svc
        .create_user(&ctx(), unknown, payload("alice"))
        .await
        .expect_err("unknown tenant must reject");

    match err {
        DomainError::NotFound { resource, .. } => {
            assert_eq!(resource, unknown.to_string());
        }
        other => panic!("expected NotFound, got {other:?}"),
    }
    assert_eq!(
        idp.create_call_count(),
        0,
        "tenant guard runs before any IdP call"
    );
}

/// Cross-tenant denial coverage on the user-side public seam. The
/// tenant exists but the caller's `AccessScope` is narrowed to a
/// foreign tenant — the `resolve_active_tenant` lookup forwards
/// the caller scope and surfaces the seeded tenant as `NotFound`.
/// An internal actor that holds a `create_user` capability
/// cannot probe tenant existence by submitting requests against
/// tenants outside its scope. Closes deep-review #8 user-side
/// coverage.
#[tokio::test]
async fn create_user_under_restricted_scope_collapses_to_not_found_no_idp_call() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x1);
    let foreign = Uuid::from_u128(0x99);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");

    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let svc = make_service(tenants, idp.clone());

    let restricted = ctx_for(foreign);
    let err = svc
        .create_user(&restricted, tenant_id, payload("alice"))
        .await
        .expect_err("out-of-scope caller must not see the tenant");
    match err {
        DomainError::NotFound { resource, .. } => {
            assert_eq!(resource, tenant_id.to_string());
        }
        other => panic!("expected NotFound, got {other:?}"),
    }
    assert_eq!(
        idp.create_call_count(),
        0,
        "scope guard runs before any IdP call"
    );
}

#[tokio::test]
async fn create_user_rejects_suspended_tenant_no_idp_call() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x10);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Suspended, "frozen");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let svc = make_service(tenants, idp.clone());

    let err = svc
        .create_user(&ctx(), tenant_id, payload("alice"))
        .await
        .expect_err("suspended tenant must reject");

    match err {
        DomainError::TenantNotActive { status, .. } => {
            assert_eq!(status, TenantStatus::Suspended);
        }
        other => panic!("expected TenantNotActive, got {other:?}"),
    }
    assert_eq!(idp.create_call_count(), 0);
}

#[tokio::test]
async fn create_user_rejects_provisioning_tenant_no_idp_call() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x11);
    seed_tenant(
        &tenants,
        tenant_id,
        None,
        TenantStatus::Provisioning,
        "mid-saga",
    );
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let svc = make_service(tenants, idp.clone());

    let err = svc
        .create_user(&ctx(), tenant_id, payload("alice"))
        .await
        .expect_err("provisioning tenant must reject");

    assert!(matches!(err, DomainError::TenantNotActive { .. }));
    assert_eq!(idp.create_call_count(), 0);
}

#[tokio::test]
async fn create_user_idp_unavailable_maps_to_idp_unavailable() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x20);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    idp.set_create_outcome(FakeUserOutcome::Unavailable);
    let svc = make_service(tenants, idp);

    let err = svc
        .create_user(&ctx(), tenant_id, payload("alice"))
        .await
        .expect_err("unavailable must err");

    assert!(matches!(err, DomainError::IdpUnavailable { .. }));
}

#[tokio::test]
async fn create_user_idp_unsupported_maps_to_unsupported_operation() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x21);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    idp.set_create_outcome(FakeUserOutcome::Unsupported);
    let svc = make_service(tenants, idp);

    let err = svc
        .create_user(&ctx(), tenant_id, payload("alice"))
        .await
        .expect_err("unsupported must err");

    assert!(matches!(err, DomainError::UnsupportedOperation { .. }));
}

#[tokio::test]
async fn create_user_idp_rejects_payload_maps_to_validation() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x22);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    idp.set_create_outcome(FakeUserOutcome::RejectPayload);
    let svc = make_service(tenants, idp);

    let err = svc
        .create_user(&ctx(), tenant_id, payload("alice"))
        .await
        .expect_err("rejected payload must err");

    assert!(matches!(err, DomainError::Validation { .. }));
}

// ---- delete_user ---------------------------------------------

/// Make `user_id` a user of the tenant the fake `IdP` is asked about, so
/// `delete_user`'s membership check finds it and the deletion proceeds.
fn seed_member(idp: &FakeIdpUserProvisioner, user_id: Uuid) {
    idp.set_list_items(vec![IdpUser::new(user_id, "member")]);
}

#[tokio::test]
async fn delete_user_happy_path_removed() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x30);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    seed_member(&idp, Uuid::from_u128(0xBEEF));
    let svc = make_service(tenants, idp.clone());

    let user_id = Uuid::from_u128(0xBEEF);
    svc.delete_user(&ctx(), tenant_id, user_id)
        .await
        .expect("happy path deprovision returns Ok");
    assert_eq!(idp.delete_call_count(), 1);
    let calls = idp.delete_calls_snapshot();
    assert_eq!(calls[0], (tenant_id, user_id));
    assert_eq!(idp.get_calls_snapshot(), vec![(tenant_id, user_id)]);
    assert_eq!(
        idp.list_call_count(),
        0,
        "a deletion never lists the tenant"
    );
}

#[tokio::test]
async fn delete_user_retry_remains_idempotent() {
    // AC #5: a subsequent retry of the same DELETE also returns 204.
    // The plugin contract folds removed-vs-absent into a single
    // `Ok(())` (plugin maps vendor 404 / 410 to `Ok(())` itself), so
    // back-to-back DELETE calls both surface as `Ok(())` to the
    // service. Pin the service-side guard that forwards each retry
    // to the plugin without short-circuiting.
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x34);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    seed_member(&idp, Uuid::from_u128(0xBEEF_BEEF));
    let svc = make_service(tenants, idp.clone());

    let user_id = Uuid::from_u128(0xBEEF_BEEF);

    svc.delete_user(&ctx(), tenant_id, user_id)
        .await
        .expect("first delete returns Ok(())");

    svc.delete_user(&ctx(), tenant_id, user_id)
        .await
        .expect("retry returns Ok(()) - idempotent contract");

    assert_eq!(
        idp.delete_call_count(),
        2,
        "service forwarded both retry attempts to the IdP"
    );
}

#[tokio::test]
async fn delete_user_idp_unavailable_does_not_become_idempotent_success() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x32);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    seed_member(&idp, Uuid::from_u128(0xDEAD));
    idp.set_delete_outcome(FakeUserOutcome::Unavailable);
    let svc = make_service(tenants, idp);

    let user_id = Uuid::from_u128(0xDEAD);
    let err = svc
        .delete_user(&ctx(), tenant_id, user_id)
        .await
        .expect_err("unavailable must NOT collapse to idempotent success");
    // As every outage of the provider a 503, with a text of its own: the user
    // may be gone.
    let DomainError::ServiceUnavailable { detail, .. } = &err else {
        panic!("expected ServiceUnavailable, got {err:?}");
    };
    assert_eq!(detail, OUTCOME_UNKNOWN);
}

#[tokio::test]
async fn delete_user_unsupported_passes_through() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x33);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    seed_member(&idp, Uuid::from_u128(0xBEEF));
    idp.set_delete_outcome(FakeUserOutcome::Unsupported);
    let svc = make_service(tenants, idp);

    let err = svc
        .delete_user(&ctx(), tenant_id, Uuid::from_u128(0xBEEF))
        .await
        .expect_err("unsupported must surface unchanged");
    assert!(matches!(err, DomainError::UnsupportedOperation { .. }));
}

#[tokio::test]
async fn delete_user_rejects_unknown_tenant_no_idp_call() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let svc = make_service(tenants, idp.clone());

    let unknown = Uuid::from_u128(0x40);
    let err = svc
        .delete_user(&ctx(), unknown, Uuid::from_u128(0xBEEF))
        .await
        .expect_err("unknown tenant must reject");
    assert!(matches!(err, DomainError::NotFound { .. }));
    assert_eq!(idp.delete_call_count(), 0);
}

// ---- update_user ---------------------------------------------

/// A patch that sets `email` to a valid value — the minimal non-empty
/// patch that passes GTS validation against the registered user schema.
fn email_patch(email: &str) -> IdpUserPatch {
    IdpUserPatch::new().with_email(Some(email.to_owned()))
}

#[tokio::test]
async fn update_user_happy_path_returns_projection() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x50);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let pinned_id = Uuid::from_u128(0xF00D);
    idp.set_update_projection(IdpUser::new(pinned_id, "alice").with_email("new@example.com"));
    let svc = make_service(tenants, idp.clone());

    let projection = svc
        .update_user(&ctx(), tenant_id, pinned_id, email_patch("new@example.com"))
        .await
        .expect("happy path update");

    assert_eq!(projection.id, pinned_id);
    assert_eq!(projection.email.as_deref(), Some("new@example.com"));
    assert_eq!(idp.update_call_count(), 1);
    assert_eq!(idp.update_calls_snapshot()[0], (tenant_id, pinned_id));
}

#[tokio::test]
async fn update_user_empty_patch_rejected_no_idp_call() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x51);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let svc = make_service(tenants, idp.clone());

    let err = svc
        .update_user(&ctx(), tenant_id, Uuid::from_u128(0x1), IdpUserPatch::new())
        .await
        .expect_err("empty patch must reject");
    assert!(matches!(err, DomainError::Validation { .. }));
    assert_eq!(idp.update_call_count(), 0, "empty patch issues no IdP call");
}

#[tokio::test]
async fn update_user_rejects_unknown_tenant_no_idp_call() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let svc = make_service(tenants, idp.clone());

    let unknown = Uuid::from_u128(0x52);
    let err = svc
        .update_user(
            &ctx(),
            unknown,
            Uuid::from_u128(0x1),
            email_patch("x@example.com"),
        )
        .await
        .expect_err("unknown tenant must reject");
    assert!(matches!(err, DomainError::NotFound { .. }));
    assert_eq!(idp.update_call_count(), 0);
}

#[tokio::test]
async fn update_user_rejects_suspended_tenant_no_idp_call() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x53);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Suspended, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let svc = make_service(tenants, idp.clone());

    let err = svc
        .update_user(
            &ctx(),
            tenant_id,
            Uuid::from_u128(0x1),
            email_patch("x@example.com"),
        )
        .await
        .expect_err("non-Active tenant must reject");
    assert!(matches!(err, DomainError::TenantNotActive { .. }));
    assert_eq!(idp.update_call_count(), 0);
}

#[tokio::test]
async fn update_user_username_whitespace_rejected_no_idp_call() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x54);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let svc = make_service(tenants, idp.clone());

    let patch = IdpUserPatch::new().with_username("   ");
    let err = svc
        .update_user(&ctx(), tenant_id, Uuid::from_u128(0x1), patch)
        .await
        .expect_err("all-whitespace username must reject");
    assert!(matches!(err, DomainError::Validation { .. }));
    assert_eq!(idp.update_call_count(), 0);
}

#[tokio::test]
async fn update_user_maps_unavailable_unsupported_rejected_and_not_found() {
    for (outcome, want) in [
        (FakeUserOutcome::Unavailable, "unavailable"),
        (FakeUserOutcome::Unsupported, "unsupported"),
        (FakeUserOutcome::RejectPayload, "rejected"),
        (FakeUserOutcome::NotFound, "not_found"),
    ] {
        let tenants = Arc::new(FakeTenantRepo::new());
        let tenant_id = Uuid::from_u128(0x55);
        seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
        let idp = Arc::new(FakeIdpUserProvisioner::new());
        idp.set_update_outcome(outcome);
        let svc = make_service(tenants, idp);

        let err = svc
            .update_user(
                &ctx(),
                tenant_id,
                Uuid::from_u128(0x1),
                email_patch("x@example.com"),
            )
            .await
            .expect_err("failure outcome must surface");
        match want {
            "unavailable" => assert!(matches!(err, DomainError::IdpUnavailable { .. })),
            "unsupported" => assert!(matches!(err, DomainError::UnsupportedOperation { .. })),
            "rejected" => assert!(matches!(err, DomainError::Validation { .. })),
            "not_found" => assert!(
                matches!(err, DomainError::UserNotFound { .. }),
                "NotFound must map to UserNotFound (404), got {err:?}"
            ),
            _ => unreachable!(),
        }
    }
}

// ---- list_users ---------------------------------------------------

#[tokio::test]
async fn list_users_happy_path_returns_page_through_idp() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x50);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    idp.set_list_items(vec![
        IdpUser::new(Uuid::from_u128(0xA1), "alice"),
        IdpUser::new(Uuid::from_u128(0xA2), "bob"),
    ]);
    let svc = make_service(tenants, idp);

    let page = svc
        .list_users(&ctx(), tenant_id, ListUsersQuery::new(pagination()))
        .await
        .expect("happy path list");
    assert_eq!(page.items.len(), 2);
    assert_eq!(
        page.page_info.next_cursor, None,
        "two items fit in top=50 so the listing is exhausted in one page"
    );
}

#[tokio::test]
async fn list_users_id_eq_filter_returns_one_or_empty() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x51);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let target = Uuid::from_u128(0xA1);
    let other = Uuid::from_u128(0xA2);
    idp.set_list_items(vec![
        IdpUser::new(target, "alice"),
        IdpUser::new(other, "bob"),
    ]);
    let svc = make_service(tenants, idp);

    let hit = svc
        .list_users(&ctx(), tenant_id, ListUsersQuery::with_id(target))
        .await
        .expect("filter by existing user id");
    assert_eq!(hit.items.len(), 1, "single-user id eq filter returns 1 row");
    assert_eq!(hit.items[0].id, target);

    let absent = Uuid::from_u128(0xDEAD);
    let miss = svc
        .list_users(&ctx(), tenant_id, ListUsersQuery::with_id(absent))
        .await
        .expect("filter by absent user id is success-with-empty-list");
    assert!(
        miss.items.is_empty(),
        "absent user id must surface as empty list, NOT NotFound"
    );
}

#[tokio::test]
async fn list_users_idp_unavailable_does_not_serve_stale_page() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x52);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    idp.set_list_outcome(FakeUserOutcome::Unavailable);
    let svc = make_service(tenants, idp);

    let err = svc
        .list_users(&ctx(), tenant_id, ListUsersQuery::new(pagination()))
        .await
        .expect_err("unavailable must err");
    assert!(matches!(err, DomainError::IdpUnavailable { .. }));
}

#[tokio::test]
async fn list_users_rejects_unknown_tenant_no_idp_call() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let svc = make_service(tenants, idp.clone());

    let unknown = Uuid::from_u128(0x53);
    let err = svc
        .list_users(&ctx(), unknown, ListUsersQuery::new(pagination()))
        .await
        .expect_err("unknown tenant must reject");
    assert!(matches!(err, DomainError::NotFound { .. }));
    assert_eq!(idp.list_call_count(), 0);
}

#[tokio::test]
async fn list_users_rejects_deleted_tenant_no_idp_call() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x54);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Deleted, "gone");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let svc = make_service(tenants, idp.clone());

    let err = svc
        .list_users(&ctx(), tenant_id, ListUsersQuery::new(pagination()))
        .await
        .expect_err("deleted tenant must reject");
    assert!(matches!(err, DomainError::TenantNotActive { .. }));
    assert_eq!(idp.list_call_count(), 0);
}

// ---- get_user ------------------------------------------------------

#[tokio::test]
async fn get_user_happy_path_returns_user() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x55);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let target = Uuid::from_u128(0xB1);
    idp.set_list_items(vec![IdpUser::new(target, "alice")]);
    let svc = make_service(tenants, idp.clone());

    let user = svc
        .get_user(&ctx(), tenant_id, target)
        .await
        .expect("get_user returns the matching user");
    assert_eq!(user.id, target);
    assert_eq!(user.username, "alice");
    assert_eq!(idp.get_calls_snapshot(), vec![(tenant_id, target)]);
    assert_eq!(idp.list_call_count(), 0, "one user never lists the tenant");
}

/// A provider without the point read is reported as such. Falling back to
/// a listing would make one read cost as much as the whole tenant.
#[tokio::test]
async fn get_user_unsupported_by_the_provider_does_not_fall_back_to_a_listing() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x58);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let target = Uuid::from_u128(0xB3);
    idp.set_list_items(vec![IdpUser::new(target, "alice")]);
    idp.set_get_failure(IdpUserOperationFailure::UnsupportedOperation {
        detail: "no point read".into(),
    });
    let svc = make_service(tenants, idp.clone());

    let err = svc
        .get_user(&ctx(), tenant_id, target)
        .await
        .expect_err("unsupported must surface unchanged");
    assert!(
        matches!(err, DomainError::UnsupportedOperation { .. }),
        "{err:?}"
    );
    assert_eq!(idp.list_call_count(), 0);
}

/// A provider that answers with somebody else's record breaks its
/// contract. Neither the record nor "not found" may reach the caller.
#[tokio::test]
async fn get_user_rejects_a_record_with_another_id() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x59);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    idp.set_get_projection(IdpUser::new(Uuid::from_u128(0xBAD), "mallory"));
    let svc = make_service(tenants, idp);

    let err = svc
        .get_user(&ctx(), tenant_id, Uuid::from_u128(0xB4))
        .await
        .expect_err("another user's record must not be returned");
    assert!(matches!(err, DomainError::Internal { .. }), "{err:?}");
}

/// The provider does not write whose record it is, so AM does: somebody has to find
/// the record and correct it.
#[tracing_test::traced_test]
#[tokio::test]
async fn get_user_with_an_invalid_record_is_not_reported_as_absent() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x5A);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    idp.set_get_failure(IdpUserOperationFailure::InvalidRecord {
        detail: "no tenant binding".into(),
    });
    let svc = make_service(tenants, idp);
    let user_id = Uuid::from_u128(0xB5);

    let err = svc
        .get_user(&ctx(), tenant_id, user_id)
        .await
        .expect_err("a broken record is an error");

    let DomainError::Internal { diagnostic, .. } = &err else {
        panic!("{err:?}");
    };
    logs_assert(|lines| {
        let of_the_idp = lines.iter().filter(|line| line.contains("digest"));
        let [line] = of_the_idp.collect::<Vec<_>>()[..] else {
            return Err(format!("not one line: {lines:?}"));
        };
        let whose = [
            "ERROR".to_owned(),
            "am.user.audit".to_owned(),
            format!("tenant_id={tenant_id}"),
            format!("user_id={user_id}"),
        ];
        match whose.iter().find(|part| !line.contains(*part)) {
            None => Ok(()),
            Some(part) => Err(format!("no `{part}` in: {line}")),
        }
    });
    // Neither has the text of the provider, and both have its digest.
    assert!(diagnostic.contains("digest=0x"), "{diagnostic}");
    assert!(!diagnostic.contains("tenant binding"), "{diagnostic}");
    assert!(!logs_contain("tenant binding"));
}

#[tokio::test]
async fn get_user_absent_user_id_collapses_to_not_found() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x56);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    // No users configured -- the point read answers `NotFound`.
    let svc = make_service(tenants, idp);

    let absent = Uuid::from_u128(0xBEEF);
    let err = svc
        .get_user(&ctx(), tenant_id, absent)
        .await
        .expect_err("absent user surfaces as UserNotFound (not empty page)");
    match err {
        DomainError::UserNotFound { resource, .. } => {
            assert_eq!(resource, absent.to_string());
        }
        other => panic!("expected UserNotFound, got {other:?}"),
    }
}

#[tokio::test]
async fn get_user_rejects_unknown_tenant_no_idp_call() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let svc = make_service(tenants, idp.clone());

    let unknown_tenant = Uuid::from_u128(0x57);
    let err = svc
        .get_user(&ctx(), unknown_tenant, Uuid::from_u128(0xB2))
        .await
        .expect_err("unknown tenant must reject before IdP call");
    assert!(matches!(err, DomainError::NotFound { .. }));
    assert_eq!(
        idp.get_call_count(),
        0,
        "tenant guard runs before the IdP plugin call"
    );
}

#[tokio::test]
async fn list_users_with_id_eq_filter_and_cursor_rejects_validation_no_idp_call() {
    // `$filter = id eq <uuid>` asks for at most one row. A
    // continuation cursor would let the provider step past that row
    // and answer with an empty page although it lists the user. The
    // service guard rejects this combination at the AM boundary so
    // the misuse surfaces as HTTP 400 instead of a wrong answer.
    use toolkit_odata::filter::{FilterNode, FilterOp, ODataValue};

    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x55);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let svc = make_service(tenants, idp.clone());

    let user_id = Uuid::from_u128(0xA1);
    let with_cursor = IdpUserPagination::new(1, Some("opaque-continuation".to_owned()))
        .expect("top=1 + cursor is structurally valid pagination");
    // Build the typed filter directly (NOT via `ListUsersQuery::with_id`)
    // so we preserve the cursor under test.
    let err = svc
        .list_users(
            &ctx(),
            tenant_id,
            ListUsersQuery::new(with_cursor).with_filter(FilterNode::binary(
                IdpUserFilterField::Id,
                FilterOp::Eq,
                ODataValue::Uuid(user_id),
            )),
        )
        .await
        .expect_err("id eq filter + cursor must reject at the AM boundary");
    match err {
        DomainError::Validation { detail } => {
            assert!(
                detail.contains("cursor MUST be absent"),
                "validation detail MUST name the offending invariant; got: {detail}"
            );
        }
        other => panic!("expected Validation, got {other:?}"),
    }
    assert_eq!(
        idp.list_call_count(),
        0,
        "AM-side guard MUST short-circuit before any IdP call"
    );
}

#[tokio::test]
async fn list_users_with_id_eq_filter_and_no_cursor_passes_through() {
    // Happy-path counterpart to the rejection test: `cursor = None`
    // is the valid combo with an `id eq <uuid>` filter and must reach
    // the IdP.
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x56);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let svc = make_service(tenants, idp.clone());

    let user_id = Uuid::from_u128(0xA2);
    let _ = svc
        .list_users(&ctx(), tenant_id, ListUsersQuery::with_id(user_id))
        .await
        .expect("id eq filter + cursor=None must reach the IdP");
    assert_eq!(idp.list_call_count(), 1);
}

#[tokio::test]
async fn list_users_with_id_eq_filter_and_top_gt_one_rejects_validation_no_idp_call() {
    // An `id eq <uuid>` filter matches at most one row, so it
    // requires `top = 1`; an oversized `top` would forward
    // to a vendor that ignores the filter, returning up to `top`
    // unrelated rows, and surface the caller-side bug as `Internal`
    // (HTTP 500) downstream instead of catching it at the AM seam.
    use toolkit_odata::filter::{FilterNode, FilterOp, ODataValue};

    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x57);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let svc = make_service(tenants, idp.clone());

    let user_id = Uuid::from_u128(0xA3);
    // Build the typed filter directly (NOT via `ListUsersQuery::with_id`)
    // so we preserve top>1 under test.
    let err = svc
        .list_users(
            &ctx(),
            tenant_id,
            ListUsersQuery::new(pagination()).with_filter(FilterNode::binary(
                IdpUserFilterField::Id,
                FilterOp::Eq,
                ODataValue::Uuid(user_id),
            )),
        )
        .await
        .expect_err("id eq filter + top>1 must reject at the AM boundary");
    match err {
        DomainError::Validation { detail } => assert!(
            detail.contains("top MUST be 1"),
            "validation detail MUST name the offending invariant; got: {detail}"
        ),
        other => panic!("expected Validation, got {other:?}"),
    }
    assert_eq!(idp.list_call_count(), 0, "must not reach the IdP");
}

#[tokio::test]
async fn list_users_with_username_eq_filter_reaches_plugin_with_filter_node() {
    use toolkit_odata::filter::{FilterNode, FilterOp, ODataValue};

    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x60);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let alice_id = Uuid::from_u128(0xA1);
    idp.set_list_items(vec![
        IdpUser::new(alice_id, "alice"),
        IdpUser::new(Uuid::from_u128(0xA2), "bob"),
    ]);
    let svc = make_service(tenants, idp.clone());

    let q = ListUsersQuery::new(pagination()).with_filter(FilterNode::binary(
        IdpUserFilterField::Username,
        FilterOp::Eq,
        ODataValue::String("alice".into()),
    ));
    let page = svc.list_users(&ctx(), tenant_id, q).await.expect("ok");
    assert_eq!(
        page.items.len(),
        1,
        "fake filter walker must apply username eq"
    );
    assert_eq!(page.items[0].id, alice_id);

    // The plugin SPI must observe the typed filter exactly as we built it.
    let recorded = idp.list_calls_snapshot();
    let last = recorded.last().expect("plugin was invoked");
    assert!(matches!(
        last.filter.as_ref(),
        Some(FilterNode::Binary {
            field: IdpUserFilterField::Username,
            op: FilterOp::Eq,
            ..
        })
    ));
}

#[tokio::test]
async fn list_users_default_order_is_username_asc_id_asc_after_tiebreaker_injection() {
    use toolkit_odata::SortDir;

    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x61);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let svc = make_service(tenants, idp.clone());

    svc.list_users(&ctx(), tenant_id, ListUsersQuery::new(pagination()))
        .await
        .expect("default-order call must reach the plugin");

    let recorded = idp.list_calls_snapshot();
    let last = recorded.last().expect("plugin was invoked");
    let order = last
        .order
        .as_ref()
        .expect("default order MUST be forwarded");
    // `OrderKey` does not derive `PartialEq`, so we project to a
    // comparable tuple shape before asserting.
    let actual: Vec<(&str, SortDir)> = order.0.iter().map(|k| (k.field.as_str(), k.dir)).collect();
    assert_eq!(
        actual,
        vec![("username", SortDir::Asc), ("id", SortDir::Asc)],
        "service MUST inject default `username ASC, id ASC` when caller passes no order"
    );
}

#[tokio::test]
async fn list_users_caller_order_gets_id_tiebreaker_appended() {
    use toolkit_odata::{ODataOrderBy, OrderKey, SortDir};

    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x62);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let svc = make_service(tenants, idp.clone());

    let caller_order = ODataOrderBy(vec![OrderKey {
        field: "last_name".into(),
        dir: SortDir::Asc,
    }]);
    let q = ListUsersQuery::new(pagination()).with_order(caller_order);
    svc.list_users(&ctx(), tenant_id, q).await.expect("ok");

    let recorded = idp.list_calls_snapshot();
    let last = recorded.last().expect("plugin was invoked");
    let order = last.order.as_ref().expect("order forwarded");
    let actual: Vec<(&str, SortDir)> = order.0.iter().map(|k| (k.field.as_str(), k.dir)).collect();
    assert_eq!(
        actual,
        vec![("last_name", SortDir::Asc), ("id", SortDir::Asc)],
        "service MUST append `id ASC` even when caller supplies $orderby"
    );
}

#[tokio::test]
async fn create_user_rejects_oversized_username_no_idp_call() {
    // AM-side cap of 255 characters fires before the IdP round-trip
    // so the provider never sees megabyte-scale identifiers. This
    // guard is the load-bearing fallback when the GTS user schema
    // is not yet registered (no DB CHECK exists for users).
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x60);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let svc = make_service(tenants, idp.clone());

    let oversized = "a".repeat(256);
    // Username-only payload: leave `email` / `display_name` unset
    // so the oversized-profile-field guard cannot fire first and
    // mask the username-specific cap.
    let p = IdpNewUser::new(oversized);
    let err = svc
        .create_user(&ctx(), tenant_id, p)
        .await
        .expect_err("256-char username must reject");
    match err {
        DomainError::Validation { detail } => assert!(
            detail.contains("username") && detail.contains("255 characters"),
            "validation detail MUST name the username cap; got: {detail}"
        ),
        other => panic!("expected Validation, got {other:?}"),
    }
    assert_eq!(idp.create_call_count(), 0, "must not reach the IdP");
}

#[tokio::test]
async fn create_user_rejects_whitespace_only_username_no_idp_call() {
    // `"   "` passes the schema's `minLength: 1` but is semantically
    // empty for a login identifier — caught explicitly at the AM
    // service layer so two callers writing `"alice"` and
    // `"  alice  "` cannot create one or two users depending on
    // vendor whitespace semantics.
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x61);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let svc = make_service(tenants, idp.clone());

    // Username-only payload: leave the optional profile fields unset
    // so a sibling guard cannot fire first and mask the username-
    // specific "all-whitespace" check.
    let p = IdpNewUser::new("   ");
    let err = svc
        .create_user(&ctx(), tenant_id, p)
        .await
        .expect_err("whitespace-only username must reject");
    match err {
        DomainError::Validation { detail } => assert!(
            detail.contains("all-whitespace"),
            "validation detail MUST name the offending invariant; got: {detail}"
        ),
        other => panic!("expected Validation, got {other:?}"),
    }
    assert_eq!(idp.create_call_count(), 0, "must not reach the IdP");
}

/// Pins the plugin-contract guard on `create_user`: a provider
/// returning `Uuid::nil()` as the IdP-issued user id is a contract
/// violation that MUST surface as `Internal` rather than be
/// forwarded into `am.events` / downstream membership writes.
/// Closes deep-review #2.
#[tokio::test]
async fn create_user_rejects_nil_projection_id_from_plugin() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x84);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    idp.set_create_projection(IdpUser::new(Uuid::nil(), "alice"));
    let svc = make_service(tenants, idp.clone());

    let err = svc
        .create_user(&ctx(), tenant_id, payload("alice"))
        .await
        .expect_err("nil projection id MUST surface as Internal");
    match err {
        DomainError::Internal { diagnostic, .. } => assert!(
            diagnostic.contains("Uuid::nil()") && diagnostic.contains("plugin contract violation"),
            "Internal diagnostic MUST name the contract violation; got: {diagnostic}"
        ),
        other => panic!("expected Internal, got {other:?}"),
    }
    assert_eq!(
        idp.create_call_count(),
        1,
        "IdP was called once; the guard fires on the response, not before"
    );
}

/// Pins the metadata round-trip on every user-ops call:
/// `UserService::resolve_active_tenant` MUST load
/// `tenant_idp_metadata` via `TenantRepo::find_idp_metadata` and
/// forward it verbatim into `TenantContext::metadata` on each `IdP`
/// method (`create_user`, `delete_user`, `list_users`, `get_user`).
/// Closes deep-review #1 — without this seam, a regression dropping
/// the metadata-load step would pass every existing test (all of
/// which seed `idp_metadata = None`).
#[tokio::test]
async fn user_ops_forward_tenant_idp_metadata_into_tenant_context_on_every_call() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x70);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let plugin_blob = json!({"realm": "acme-prod", "vendor_token": "opaque-blob-1"});
    tenants.seed_idp_metadata(tenant_id, Some(plugin_blob.clone()));

    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let user_id = Uuid::from_u128(0x00C0_FFEE);
    idp.set_create_projection(IdpUser::new(user_id, "alice"));
    idp.set_list_items(vec![IdpUser::new(user_id, "alice")]);
    let svc = make_service(tenants, idp.clone());

    svc.create_user(&ctx(), tenant_id, payload("alice"))
        .await
        .expect("provision happy path");
    svc.delete_user(&ctx(), tenant_id, user_id)
        .await
        .expect("deprovision happy path");
    svc.list_users(&ctx(), tenant_id, ListUsersQuery::new(pagination()))
        .await
        .expect("list happy path");
    svc.get_user(&ctx(), tenant_id, user_id)
        .await
        .expect("get happy path");

    let expected = vec![Some(plugin_blob)];
    assert_eq!(
        idp.create_metadata_snapshots(),
        expected,
        "create_user MUST forward tenant_idp_metadata blob on the IdP call"
    );
    assert_eq!(
        idp.delete_metadata_snapshots(),
        expected,
        "delete_user MUST forward tenant_idp_metadata blob on the IdP call"
    );
    assert_eq!(
        idp.list_metadata_snapshots(),
        expected,
        "list_users MUST forward tenant_idp_metadata blob on the IdP call"
    );
    // Two point reads reach the IdP: `delete_user`'s membership check, then
    // `get_user` itself. Both must carry the blob.
    assert_eq!(
        idp.get_metadata_snapshots(),
        vec![expected[0].clone(), expected[0].clone()],
        "delete_user's membership check and get_user MUST forward \
         tenant_idp_metadata blob on the IdP call"
    );
}

#[tokio::test]
async fn create_user_rejects_oversized_profile_fields_no_idp_call() {
    // Defence-in-depth caps on `email`, `display_name` run AFTER
    // tenant guard but BEFORE GTS round-trip / IdP call so
    // megabyte-scale optional fields don't reach the provider when
    // the GTS user schema is not registered.
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x62);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let svc = make_service(tenants, idp.clone());

    let oversized = "a".repeat(256);

    let p_email = IdpNewUser::new("alice").with_email(oversized.clone());
    let err = svc
        .create_user(&ctx(), tenant_id, p_email)
        .await
        .expect_err("oversized email must reject");
    assert!(
        matches!(&err, DomainError::Validation { detail } if detail.contains("email")),
        "expected Validation naming email; got: {err:?}"
    );

    let p_display = IdpNewUser::new("alice").with_display_name(oversized);
    let err = svc
        .create_user(&ctx(), tenant_id, p_display)
        .await
        .expect_err("oversized display_name must reject");
    assert!(
        matches!(&err, DomainError::Validation { detail } if detail.contains("display_name")),
        "expected Validation naming display_name; got: {err:?}"
    );

    assert_eq!(idp.create_call_count(), 0, "no IdP call on any reject path");
}

// ---- delete_user → RG user-group membership cleanup ----------
//
// Tests the post-IdP-success cleanup of RG user-group memberships
// referencing the deprovisioned user. Cleanup is a two-step pipeline:
//
//   1. `list_groups($filter = tenant_id eq T AND type eq
//      USER_GROUP_RG_TYPE_CODE)` — drain all pages.
//   2. Remove the AM user type family in each group.
//      `NotFound` is idempotent success.
//
// The cleanup short-circuits when the service is constructed without
// `with_rg_membership_cleanup`; the tests below wire a minimal fake
// RG client around `list_groups` + `remove_resource_memberships`.

pub(super) mod cleanup {
    use super::*;
    use account_management_sdk::gts::{USER_GROUP_RG_TYPE_CODE, USER_RESOURCE_TYPE};
    use async_trait::async_trait;
    use resource_group_sdk::{
        CreateGroupRequest, GroupHierarchy, ResourceGroup, ResourceGroupClient,
        ResourceGroupMembership, ResourceGroupWithDepth, UpdateGroupRequest,
    };
    use std::sync::Mutex;
    use toolkit_canonical_errors::{CanonicalError, resource_error};
    use toolkit_odata::{ODataQuery, Page, PageInfo};
    use toolkit_security::SecurityContext;

    use crate::domain::user::pending_deprovision::{AttemptId, PendingDeprovisionRepo as _};
    use crate::domain::user::test_support::{FakeUserOutcome, Steps};

    // The RG trait boundary is `CanonicalError` (ADR 0005); synthesize the
    // canonical `NotFound` the real RG ladder emits so the user-cleanup
    // path's `.map_err(ResourceGroupError::from)` idempotent dispatch is
    // exercised as in prod.
    #[resource_error(gts_id!("cf.core.resource_group.group.v1~"))]
    struct RgErr;

    /// What Resource Group answers when its policy forbids the call.
    pub(in crate::domain::user) fn rg_denied() -> CanonicalError {
        RgErr::permission_denied()
            .with_reason("ACCESS_DENIED")
            .create()
    }

    /// What Resource Group answers to a call that it cannot read.
    pub(in crate::domain::user) fn rg_invalid() -> CanonicalError {
        RgErr::invalid_argument()
            .with_format("no such type")
            .create()
    }

    fn rg_not_found(code: &str) -> CanonicalError {
        RgErr::not_found(format!("'{code}' not found"))
            .with_resource(code)
            .create()
    }

    // -- minimal RG fake focused on list_groups + remove_resource_memberships --

    enum ListBehaviour {
        Pages(Vec<Page<ResourceGroup>>),
        /// This group, however often it is asked.
        Always(ResourceGroup),
        Error(CanonicalError),
    }

    enum RemoveBehaviour {
        Ok,
        NotFound,
        Error(CanonicalError),
    }

    pub(in crate::domain::user) struct FakeMembershipRgClient {
        list_behaviour: Mutex<ListBehaviour>,
        remove_behaviour: Mutex<RemoveBehaviour>,
        removed: Mutex<Vec<(Uuid, String, String)>>,
        list_calls: Mutex<u32>,
        steps: Arc<Steps>,
    }

    impl FakeMembershipRgClient {
        /// One full page returning the given user-group rows.
        fn with_groups(rows: Vec<ResourceGroup>) -> Self {
            let page = Page {
                items: rows,
                page_info: PageInfo {
                    next_cursor: None,
                    prev_cursor: None,
                    limit: 100,
                },
            };
            Self {
                list_behaviour: Mutex::new(ListBehaviour::Pages(vec![page])),
                remove_behaviour: Mutex::new(RemoveBehaviour::Ok),
                removed: Mutex::new(Vec::new()),
                list_calls: Mutex::new(0),
                steps: Arc::default(),
            }
        }

        /// Multiple pages chained via `next_cursor` tokens — exercises
        /// the cursor-advancement branch in `list_tenant_user_groups`.
        fn with_paged_groups(pages: Vec<Page<ResourceGroup>>) -> Self {
            Self {
                list_behaviour: Mutex::new(ListBehaviour::Pages(pages)),
                remove_behaviour: Mutex::new(RemoveBehaviour::Ok),
                removed: Mutex::new(Vec::new()),
                list_calls: Mutex::new(0),
                steps: Arc::default(),
            }
        }

        fn empty() -> Self {
            Self::with_groups(Vec::new())
        }

        /// One user group, whose removal of a member is a step.
        pub fn with_steps(tenant_id: Uuid, steps: Arc<Steps>) -> Self {
            let group = user_group(Uuid::from_u128(0x6E), tenant_id);
            Self {
                list_behaviour: Mutex::new(ListBehaviour::Always(group)),
                steps,
                ..Self::empty()
            }
        }

        fn with_remove_behaviour(mut self, behaviour: RemoveBehaviour) -> Self {
            self.remove_behaviour = Mutex::new(behaviour);
            self
        }

        fn with_list_error(error: CanonicalError) -> Self {
            Self {
                list_behaviour: Mutex::new(ListBehaviour::Error(error)),
                remove_behaviour: Mutex::new(RemoveBehaviour::Ok),
                removed: Mutex::new(Vec::new()),
                list_calls: Mutex::new(0),
                steps: Arc::default(),
            }
        }

        /// Fail every listing of the groups from now on.
        pub fn fail_listings(&self, error: CanonicalError) {
            *self.list_behaviour.lock().expect("lock") = ListBehaviour::Error(error);
        }

        /// Fail every removal of a member from now on.
        pub fn fail_removals(&self, error: CanonicalError) {
            *self.remove_behaviour.lock().expect("lock") = RemoveBehaviour::Error(error);
        }

        fn removed_snapshot(&self) -> Vec<(Uuid, String, String)> {
            self.removed.lock().expect("lock").clone()
        }

        fn list_call_count(&self) -> u32 {
            *self.list_calls.lock().expect("lock")
        }
    }

    #[async_trait]
    impl ResourceGroupClient for FakeMembershipRgClient {
        async fn list_groups(
            &self,
            _ctx: &SecurityContext,
            _query: &ODataQuery,
        ) -> Result<Page<ResourceGroup>, CanonicalError> {
            *self.list_calls.lock().expect("lock") += 1;
            let mut behaviour = self.list_behaviour.lock().expect("lock");
            match &mut *behaviour {
                ListBehaviour::Error(e) => Err(e.clone()),
                ListBehaviour::Pages(pages) => {
                    if pages.is_empty() {
                        return Ok(Page::empty(100));
                    }
                    Ok(pages.remove(0))
                }
                ListBehaviour::Always(group) => Ok(Page {
                    items: vec![group.clone()],
                    ..Page::empty(100)
                }),
            }
        }

        async fn remove_membership(
            &self,
            _ctx: &SecurityContext,
            _group_id: Uuid,
            _resource_type: &str,
            _resource_id: &str,
        ) -> Result<(), CanonicalError> {
            unreachable!("deprovision uses the stored AM user type family");
        }

        async fn remove_resource_memberships(
            &self,
            _ctx: &SecurityContext,
            group_id: Uuid,
            resource_type: &str,
            resource_id: &str,
        ) -> Result<(), CanonicalError> {
            self.removed.lock().expect("lock").push((
                group_id,
                resource_type.to_owned(),
                resource_id.to_owned(),
            ));
            if self.steps.run("resource_group", || ()).await.is_none() {
                return Err(CanonicalError::service_unavailable().create());
            }
            match &*self.remove_behaviour.lock().expect("lock") {
                RemoveBehaviour::Ok => Ok(()),
                RemoveBehaviour::NotFound => Err(rg_not_found("membership")),
                RemoveBehaviour::Error(e) => Err(e.clone()),
            }
        }

        // -- Unreachable: cleanup never calls these --

        async fn list_memberships(
            &self,
            _ctx: &SecurityContext,
            _query: &ODataQuery,
        ) -> Result<Page<ResourceGroupMembership>, CanonicalError> {
            unreachable!(
                "cleanup uses list_groups(tenant) + per-group remove, never list_memberships"
            )
        }
        async fn create_group(
            &self,
            _ctx: &SecurityContext,
            _request: CreateGroupRequest,
        ) -> Result<ResourceGroup, CanonicalError> {
            unreachable!()
        }
        async fn get_group(
            &self,
            _ctx: &SecurityContext,
            _id: Uuid,
        ) -> Result<ResourceGroup, CanonicalError> {
            unreachable!()
        }
        async fn update_group(
            &self,
            _ctx: &SecurityContext,
            _id: Uuid,
            _request: UpdateGroupRequest,
        ) -> Result<ResourceGroup, CanonicalError> {
            unreachable!()
        }
        async fn delete_group(
            &self,
            _ctx: &SecurityContext,
            _id: Uuid,
        ) -> Result<(), CanonicalError> {
            unreachable!()
        }
        async fn delete_group_cascade(
            &self,
            _ctx: &SecurityContext,
            _id: Uuid,
        ) -> Result<(), CanonicalError> {
            unreachable!()
        }
        async fn get_group_descendants(
            &self,
            _ctx: &SecurityContext,
            _group_id: Uuid,
            _query: &ODataQuery,
        ) -> Result<Page<ResourceGroupWithDepth>, CanonicalError> {
            unreachable!()
        }
        async fn get_group_ancestors(
            &self,
            _ctx: &SecurityContext,
            _group_id: Uuid,
            _query: &ODataQuery,
        ) -> Result<Page<ResourceGroupWithDepth>, CanonicalError> {
            unreachable!()
        }
        async fn add_membership(
            &self,
            _ctx: &SecurityContext,
            _group_id: Uuid,
            _resource_type: &str,
            _resource_id: &str,
        ) -> Result<ResourceGroupMembership, CanonicalError> {
            unreachable!()
        }
    }

    fn make_service_with_cleanup(
        tenants: Arc<FakeTenantRepo>,
        idp: Arc<FakeIdpUserProvisioner>,
        rg: Arc<FakeMembershipRgClient>,
    ) -> UserService {
        // Register the seeded tenants' `tenant_type_uuid` schema so
        // `resolve_active_tenant` (which now treats `tenant_type` as
        // mandatory) succeeds for `seed_tenant` rows. Mirrors the
        // sibling `make_service` / `make_service_with_user_schema`
        // helpers above — without this, every cleanup test that goes
        // through `delete_user` fails with the fixed
        // `ServiceUnavailable { detail: "tenant type resolution is temporarily
        // unavailable" }` before the RG-cleanup path ever runs.
        let types_registry = Arc::new(registry_with_test_tenant_type());
        let rg: Arc<dyn ResourceGroupClient + Send + Sync> = rg;
        UserService::new(
            tenants,
            idp,
            types_registry,
            mock_enforcer(),
            no_deletions(),
        )
        .with_rg_membership_cleanup(rg)
    }

    fn user_group(id: Uuid, tenant_id: Uuid) -> ResourceGroup {
        ResourceGroup {
            id,
            code: USER_GROUP_RG_TYPE_CODE.to_owned(),
            name: format!("ug-{id}"),
            hierarchy: GroupHierarchy {
                parent_id: None,
                tenant_id,
            },
            metadata: None,
        }
    }

    #[tokio::test]
    async fn cleanup_removes_membership_per_listed_group_on_removed_outcome() {
        let tenants = Arc::new(FakeTenantRepo::new());
        let tenant_id = Uuid::from_u128(0xC1);
        seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "t");
        let user_id = Uuid::from_u128(0xC2);
        let group_a = Uuid::from_u128(0xC3);
        let group_b = Uuid::from_u128(0xC4);

        let idp = Arc::new(FakeIdpUserProvisioner::new());
        seed_member(&idp, user_id);
        idp.set_delete_outcome(FakeUserOutcome::Ok);
        let rg = Arc::new(FakeMembershipRgClient::with_groups(vec![
            user_group(group_a, tenant_id),
            user_group(group_b, tenant_id),
        ]));
        let svc = make_service_with_cleanup(tenants, idp, Arc::clone(&rg));

        svc.delete_user(&ctx(), tenant_id, user_id)
            .await
            .expect("deprovision succeeds");

        let removed = rg.removed_snapshot();
        assert_eq!(removed.len(), 2, "one remove_membership per listed group");
        let user_str = user_id.to_string();
        assert!(
            removed
                .iter()
                .all(|(_, t, r)| t == USER_RESOURCE_TYPE && r == &user_str),
            "every remove targets the deprovisioned user under USER_RESOURCE_TYPE"
        );
        let group_ids: std::collections::HashSet<Uuid> =
            removed.iter().map(|(g, _, _)| *g).collect();
        assert!(
            group_ids.contains(&group_a) && group_ids.contains(&group_b),
            "both listed groups received a remove call"
        );
    }

    #[tokio::test]
    async fn cleanup_with_no_user_groups_is_noop_success() {
        let tenants = Arc::new(FakeTenantRepo::new());
        let tenant_id = Uuid::from_u128(0xE1);
        seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "t");
        let user_id = Uuid::from_u128(0xE2);

        let idp = Arc::new(FakeIdpUserProvisioner::new());
        seed_member(&idp, user_id);
        idp.set_delete_outcome(FakeUserOutcome::Ok);
        let rg = Arc::new(FakeMembershipRgClient::empty());
        let svc = make_service_with_cleanup(tenants, idp, Arc::clone(&rg));

        svc.delete_user(&ctx(), tenant_id, user_id)
            .await
            .expect("zero-groups deprovision succeeds");

        assert_eq!(rg.list_call_count(), 1, "one list_groups round-trip");
        assert!(
            rg.removed_snapshot().is_empty(),
            "no groups listed; nothing removed"
        );
    }

    #[tokio::test]
    async fn cleanup_remove_not_found_is_idempotent_success() {
        // The user wasn't a member of the listed group (or a peer
        // cleanup tick already removed the row). RG returns
        // `NotFound` on remove; we treat as success.
        let tenants = Arc::new(FakeTenantRepo::new());
        let tenant_id = Uuid::from_u128(0xF1);
        seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "t");
        let user_id = Uuid::from_u128(0xF2);
        let group_a = Uuid::from_u128(0xF3);

        let idp = Arc::new(FakeIdpUserProvisioner::new());
        idp.set_delete_outcome(FakeUserOutcome::Ok);
        let rg = Arc::new(
            FakeMembershipRgClient::with_groups(vec![user_group(group_a, tenant_id)])
                .with_remove_behaviour(RemoveBehaviour::NotFound),
        );
        let svc = make_service_with_cleanup(tenants, idp, Arc::clone(&rg));

        svc.delete_user(&ctx(), tenant_id, user_id)
            .await
            .expect("remove NotFound treated as idempotent success");
    }

    #[tokio::test]
    async fn cleanup_list_transport_error_surfaces_service_unavailable() {
        let tenants = Arc::new(FakeTenantRepo::new());
        let tenant_id = Uuid::from_u128(0xA1);
        seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "t");
        let user_id = Uuid::from_u128(0xA2);

        let idp = Arc::new(FakeIdpUserProvisioner::new());
        seed_member(&idp, user_id);
        idp.set_delete_outcome(FakeUserOutcome::Ok);
        let rg = Arc::new(FakeMembershipRgClient::with_list_error(
            CanonicalError::internal("connection refused").create(),
        ));
        let svc = make_service_with_cleanup(tenants, idp, Arc::clone(&rg));

        let err = svc
            .delete_user(&ctx(), tenant_id, user_id)
            .await
            .expect_err("transport error must surface");
        assert!(
            matches!(err, DomainError::UserCleanupPending { .. }),
            "the user is deleted: {err:?}"
        );
    }

    #[tokio::test]
    async fn cleanup_drains_multi_page_group_list() {
        // Exercises the cursor-advancement branch in
        // `list_tenant_user_groups`: page 1 returns one group + a
        // `next_cursor` token; the loop decodes the cursor and
        // fetches page 2 (one more group, terminal `next_cursor`).
        // Both groups receive a `remove_membership` call.
        use toolkit_odata::{CursorV1, SortDir};

        let tenants = Arc::new(FakeTenantRepo::new());
        let tenant_id = Uuid::from_u128(0x1A1);
        seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "t");
        let user_id = Uuid::from_u128(0x1A2);
        let group_p1 = Uuid::from_u128(0x1A3);
        let group_p2 = Uuid::from_u128(0x1A4);

        let token = CursorV1 {
            k: vec!["id".to_owned()],
            o: SortDir::Asc,
            s: group_p1.to_string(),
            f: None,
            d: "fwd".to_owned(),
        }
        .encode()
        .expect("cursor encodes");

        let page1 = Page {
            items: vec![user_group(group_p1, tenant_id)],
            page_info: PageInfo {
                next_cursor: Some(token),
                prev_cursor: None,
                limit: 100,
            },
        };
        let page2 = Page {
            items: vec![user_group(group_p2, tenant_id)],
            page_info: PageInfo {
                next_cursor: None,
                prev_cursor: None,
                limit: 100,
            },
        };

        let idp = Arc::new(FakeIdpUserProvisioner::new());
        seed_member(&idp, user_id);
        idp.set_delete_outcome(FakeUserOutcome::Ok);
        let rg = Arc::new(FakeMembershipRgClient::with_paged_groups(vec![
            page1, page2,
        ]));
        let svc = make_service_with_cleanup(tenants, idp, Arc::clone(&rg));

        svc.delete_user(&ctx(), tenant_id, user_id)
            .await
            .expect("multi-page deprovision succeeds");

        assert_eq!(
            rg.list_call_count(),
            2,
            "two list_groups round-trips for two pages"
        );
        let removed_groups: std::collections::HashSet<Uuid> =
            rg.removed_snapshot().iter().map(|(g, _, _)| *g).collect();
        assert!(
            removed_groups.contains(&group_p1) && removed_groups.contains(&group_p2),
            "both pages' groups received a remove call"
        );
    }

    #[tokio::test]
    async fn cleanup_remove_transport_error_surfaces_service_unavailable() {
        // Symmetric coverage for the per-row remove path. Listing
        // succeeds, the remove step fails with a transport error;
        // the deprovision call surfaces `ServiceUnavailable` so the
        // caller's retry path re-enters the flow.
        let tenants = Arc::new(FakeTenantRepo::new());
        let tenant_id = Uuid::from_u128(0xB1);
        seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "t");
        let user_id = Uuid::from_u128(0xB2);
        let group_a = Uuid::from_u128(0xB3);

        let idp = Arc::new(FakeIdpUserProvisioner::new());
        seed_member(&idp, user_id);
        idp.set_delete_outcome(FakeUserOutcome::Ok);
        let rg = Arc::new(
            FakeMembershipRgClient::with_groups(vec![user_group(group_a, tenant_id)])
                .with_remove_behaviour(RemoveBehaviour::Error(
                    CanonicalError::internal("connection refused").create(),
                )),
        );
        let svc = make_service_with_cleanup(tenants, idp, Arc::clone(&rg));

        let err = svc
            .delete_user(&ctx(), tenant_id, user_id)
            .await
            .expect_err("remove transport error must surface");
        assert!(
            matches!(err, DomainError::UserCleanupPending { .. }),
            "the user is deleted: {err:?}"
        );
    }

    /// The provider refuses to delete a user it does not manage. That user
    /// still exists, so it keeps its group memberships and no other gear
    /// hears that it is gone.
    #[tokio::test]
    async fn a_refused_deletion_runs_no_cleanup_and_no_hook() {
        let tenant_id = Uuid::from_u128(0xB4);
        let user_id = Uuid::from_u128(0xB5);
        let idp = Arc::new(FakeIdpUserProvisioner::new());
        seed_member(&idp, user_id);
        idp.set_delete_outcome(FakeUserOutcome::RejectPayload);
        let lifecycle = RecordingLifecycle::answering(Ok(()));
        let rg = Arc::new(FakeMembershipRgClient::with_groups(vec![user_group(
            Uuid::from_u128(0xB6),
            tenant_id,
        )]));
        let svc = gated_service(
            tenant_id,
            Arc::clone(&idp),
            Arc::clone(&lifecycle),
            Arc::new(FakePendingDeprovisions::default()),
        )
        .with_rg_membership_cleanup(Arc::clone(&rg) as Arc<dyn ResourceGroupClient + Send + Sync>);

        let err = svc
            .delete_user(&ctx(), tenant_id, user_id)
            .await
            .expect_err("a refusal is not a deletion");

        assert!(matches!(err, DomainError::Validation { .. }), "{err:?}");
        assert_eq!(idp.delete_call_count(), 1);
        assert_eq!(rg.list_call_count(), 0, "no membership cleanup");
        assert!(rg.removed_snapshot().is_empty());
        assert_eq!(lifecycle.seen(), Vec::new(), "no hook");
    }

    /// An earlier attempt recorded the deletion, and the retry cannot learn
    /// whether the tenant still has the user. The record alone does not
    /// answer that: only "not found" lets the retry carry on.
    #[tokio::test]
    async fn a_recorded_deletion_does_not_replace_an_unanswered_membership_check() {
        type Expect = fn(&DomainError) -> bool;
        let tenant_id = Uuid::from_u128(0xB7);
        let user_id = Uuid::from_u128(0xB8);
        let idp = Arc::new(FakeIdpUserProvisioner::new());
        let lifecycle = RecordingLifecycle::answering(Ok(()));
        let pending = Arc::new(FakePendingDeprovisions::default());
        pending
            .begin(tenant_id, user_id, AttemptId::issue(), &(&ctx()).into())
            .await
            .expect("record the first attempt");
        let rg = Arc::new(FakeMembershipRgClient::with_groups(vec![user_group(
            Uuid::from_u128(0xB9),
            tenant_id,
        )]));
        let svc = gated_service(
            tenant_id,
            Arc::clone(&idp),
            Arc::clone(&lifecycle),
            Arc::clone(&pending),
        )
        .with_rg_membership_cleanup(Arc::clone(&rg) as Arc<dyn ResourceGroupClient + Send + Sync>);

        let failures: [(IdpUserOperationFailure, Expect); 2] = [
            (
                IdpUserOperationFailure::InvalidRecord {
                    detail: "no tenant binding".into(),
                },
                |err| matches!(err, DomainError::Internal { .. }),
            ),
            (
                IdpUserOperationFailure::Unavailable {
                    detail: "timeout".into(),
                },
                |err| matches!(err, DomainError::IdpUnavailable { .. }),
            ),
        ];
        for (failure, expected) in failures {
            idp.set_get_failure(failure);

            let err = svc
                .delete_user(&ctx(), tenant_id, user_id)
                .await
                .expect_err("the failed read surfaces");

            assert!(expected(&err), "{err:?}");
            assert!(
                pending.phase(tenant_id, user_id).is_some(),
                "the record stays"
            );
            assert_eq!(idp.delete_call_count(), 0, "no IdP delete");
            assert_eq!(rg.list_call_count(), 0, "no membership cleanup");
            assert_eq!(lifecycle.seen(), Vec::new(), "no hook");
        }
    }
}

// ---- who registry reads are made for --------------------------

/// Two callers through one shared service: the tenant guard's
/// `tenant_type` reads are made for
/// exactly the caller of each flow, and none reaches the platform API.
#[tokio::test]
async fn every_registry_read_names_the_requests_caller() {
    use crate::infra::types_registry::test_helpers::{CallerSpy, assert_only_caller, caller_in};

    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x70);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let user_id = Uuid::from_u128(0xF00D);
    idp.set_create_projection(IdpUser::new(user_id, "alice"));
    idp.set_update_projection(IdpUser::new(user_id, "alice"));
    idp.set_list_items(vec![IdpUser::new(user_id, "alice")]);
    let registry = Arc::new(registry_with_test_tenant_type());
    seed_user_schema(&registry);
    let spy = CallerSpy::for_requests(registry);
    let svc = UserService::new(tenants, idp, spy.clone(), mock_enforcer(), no_deletions());

    for n in [1, 2] {
        let ctx = caller_in(n, ctx_subject_root());
        svc.create_user(&ctx, tenant_id, payload("alice"))
            .await
            .expect("create");
        svc.update_user(&ctx, tenant_id, user_id, email_patch("new@example.com"))
            .await
            .expect("update");
        svc.list_users(&ctx, tenant_id, ListUsersQuery::new(pagination()))
            .await
            .expect("list");
        svc.get_user(&ctx, tenant_id, user_id).await.expect("get");
        svc.delete_user(&ctx, tenant_id, user_id)
            .await
            .expect("delete");
        // Every operation reads only the tenant type; DTO validation is local.
        assert_eq!(spy.callers().len(), 5);
        assert_only_caller(&spy.callers(), &ctx);
        spy.clear();
    }
    assert_eq!(spy.platform_reads(), 0);
}

// ---------------------------------------------------------------------
// Principal-lifecycle delivery on delete
// ---------------------------------------------------------------------

/// Notifier double: records each delivered event and answers with a fixed
/// result.
struct RecordingLifecycle {
    result: std::sync::Mutex<Result<(), account_management_sdk::PrincipalLifecycleHookError>>,
    seen: std::sync::Mutex<Vec<account_management_sdk::PrincipalLifecycleEvent>>,
}

impl RecordingLifecycle {
    fn answering(
        result: Result<(), account_management_sdk::PrincipalLifecycleHookError>,
    ) -> Arc<Self> {
        Arc::new(Self {
            result: std::sync::Mutex::new(result),
            seen: std::sync::Mutex::new(Vec::new()),
        })
    }

    /// Answer every later delivery with `result`.
    fn answer(&self, result: Result<(), account_management_sdk::PrincipalLifecycleHookError>) {
        *self.result.lock().expect("lock") = result;
    }

    fn seen(&self) -> Vec<account_management_sdk::PrincipalLifecycleEvent> {
        self.seen.lock().expect("lock").clone()
    }
}

#[async_trait::async_trait]
impl crate::domain::principal_lifecycle::PrincipalLifecycleNotifier for RecordingLifecycle {
    async fn notify(
        &self,
        _ctx: &SecurityContext,
        event: &account_management_sdk::PrincipalLifecycleEvent,
    ) -> Result<(), account_management_sdk::PrincipalLifecycleHookError> {
        self.seen.lock().expect("lock").push(event.clone());
        self.result.lock().expect("lock").clone()
    }
}

#[tokio::test]
async fn delete_user_delivers_user_deprovisioned_after_the_idp_removed_the_user() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x40);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    seed_member(&idp, Uuid::from_u128(0x4040));
    let lifecycle = RecordingLifecycle::answering(Ok(()));
    let svc = make_service(tenants, idp.clone()).with_principal_lifecycle(lifecycle.clone());
    let user_id = Uuid::from_u128(0x4040);

    svc.delete_user(&ctx(), tenant_id, user_id)
        .await
        .expect("delete succeeds");

    assert_eq!(idp.delete_call_count(), 1);
    assert_eq!(
        lifecycle.seen(),
        vec![
            account_management_sdk::PrincipalLifecycleEvent::UserDeprovisioned {
                tenant_id,
                user_id
            }
        ]
    );
}

#[tokio::test]
async fn delete_user_hook_failure_is_retryable_and_the_retry_redelivers() {
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x41);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    seed_member(&idp, Uuid::from_u128(0x4141));
    let lifecycle = RecordingLifecycle::answering(Err(
        account_management_sdk::PrincipalLifecycleHookError::Retryable {
            detail: "hook store down".to_owned(),
        },
    ));
    let svc = make_service(tenants, idp).with_principal_lifecycle(lifecycle.clone());
    let user_id = Uuid::from_u128(0x4141);

    for _ in 0..2 {
        let err = svc
            .delete_user(&ctx(), tenant_id, user_id)
            .await
            .expect_err("a failing hook fails the delete");
        assert!(
            matches!(err, DomainError::UserCleanupPending { .. }),
            "{err:?}"
        );
    }
    // The IdP delete is idempotent, so each retry reaches the hooks again.
    assert_eq!(lifecycle.seen().len(), 2);
}

#[tokio::test]
async fn delete_user_idp_failure_delivers_nothing() {
    // A user the IdP could not remove still exists: no hook may hear that
    // it is gone.
    let tenants = Arc::new(FakeTenantRepo::new());
    let tenant_id = Uuid::from_u128(0x42);
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    seed_member(&idp, Uuid::from_u128(0x4242));
    idp.set_delete_outcome(FakeUserOutcome::Unavailable);
    let lifecycle = RecordingLifecycle::answering(Ok(()));
    let svc = make_service(tenants, idp).with_principal_lifecycle(lifecycle.clone());

    svc.delete_user(&ctx(), tenant_id, Uuid::from_u128(0x4242))
        .await
        .expect_err("IdP failure surfaces");

    assert_eq!(lifecycle.seen(), Vec::new());
}

// ---------------------------------------------------------------------
// Membership gate and the record of unfinished deletions
// ---------------------------------------------------------------------

/// A service with a lifecycle notifier and a record of unfinished
/// deletions wired, over a fresh tenant `tenant_id`.
fn gated_service(
    tenant_id: Uuid,
    idp: Arc<FakeIdpUserProvisioner>,
    lifecycle: Arc<RecordingLifecycle>,
    pending: Arc<FakePendingDeprovisions>,
) -> UserService {
    let tenants = Arc::new(FakeTenantRepo::new());
    seed_tenant(&tenants, tenant_id, None, TenantStatus::Active, "acme");
    make_service_with_deletions(tenants, idp, pending).with_principal_lifecycle(lifecycle)
}

#[tokio::test]
async fn delete_user_of_another_tenant_is_a_silent_no_op() {
    // The caller administers `tenant_id`; the user is not in it (another
    // tenant's user, or one the IdP never had). The response must match a
    // real deletion, but nothing may happen: no IdP delete, and above all
    // no event telling other gears to drop a user that still exists.
    let tenant_id = Uuid::from_u128(0x50);
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    let lifecycle = RecordingLifecycle::answering(Ok(()));
    let pending = Arc::new(FakePendingDeprovisions::default());
    let svc = gated_service(tenant_id, idp.clone(), lifecycle.clone(), pending.clone());
    let stranger = Uuid::from_u128(0x5050);

    svc.delete_user(&ctx(), tenant_id, stranger)
        .await
        .expect("same Ok(()) as a real deletion");

    assert_eq!(idp.delete_call_count(), 0, "no IdP delete for a stranger");
    assert_eq!(lifecycle.seen(), Vec::new(), "no event for a stranger");
    assert!(pending.phase(tenant_id, stranger).is_none());
}

/// The membership check could not be answered: the user may well be in the
/// tenant. Reporting success, recording a deletion or telling other gears
/// to drop the user would all act on a guess.
#[tokio::test]
async fn an_unanswered_membership_check_fails_the_deletion_and_changes_nothing() {
    type Expect = fn(&DomainError) -> bool;
    let cases: [(IdpUserOperationFailure, Expect); 3] = [
        (
            IdpUserOperationFailure::InvalidRecord {
                detail: "no tenant binding".into(),
            },
            |err| matches!(err, DomainError::Internal { .. }),
        ),
        (
            IdpUserOperationFailure::Unavailable {
                detail: "timeout".into(),
            },
            |err| matches!(err, DomainError::IdpUnavailable { .. }),
        ),
        (
            IdpUserOperationFailure::UnsupportedOperation {
                detail: "no point read".into(),
            },
            |err| matches!(err, DomainError::UnsupportedOperation { .. }),
        ),
    ];
    for (failure, expected) in cases {
        let tenant_id = Uuid::from_u128(0x54);
        let user_id = Uuid::from_u128(0x5454);
        let idp = Arc::new(FakeIdpUserProvisioner::new());
        seed_member(&idp, user_id);
        idp.set_get_failure(failure);
        let lifecycle = RecordingLifecycle::answering(Ok(()));
        let pending = Arc::new(FakePendingDeprovisions::default());
        let svc = gated_service(tenant_id, idp.clone(), lifecycle.clone(), pending.clone());

        let err = svc
            .delete_user(&ctx(), tenant_id, user_id)
            .await
            .expect_err("an unanswered check must not look like a deletion");

        assert!(expected(&err), "{err:?}");
        assert_eq!(idp.delete_call_count(), 0);
        assert_eq!(idp.list_call_count(), 0);
        assert_eq!(lifecycle.seen(), Vec::new());
        assert!(pending.phase(tenant_id, user_id).is_none());
    }
}

#[tokio::test]
async fn a_retry_finishes_a_deletion_the_idp_already_carried_out() {
    // First attempt: the user is in the tenant, the IdP deletes it, then a
    // hook fails. The deletion stays recorded.
    let tenant_id = Uuid::from_u128(0x52);
    let user_id = Uuid::from_u128(0x5252);
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    seed_member(&idp, user_id);
    let lifecycle = RecordingLifecycle::answering(Err(
        account_management_sdk::PrincipalLifecycleHookError::Retryable {
            detail: "hook store down".to_owned(),
        },
    ));
    let pending = Arc::new(FakePendingDeprovisions::default());
    let svc = gated_service(tenant_id, idp.clone(), lifecycle.clone(), pending.clone());

    let err = svc
        .delete_user(&ctx(), tenant_id, user_id)
        .await
        .expect_err("the failing hook fails the delete");
    assert!(
        matches!(err, DomainError::UserCleanupPending { .. }),
        "{err:?}"
    );
    assert!(
        pending.phase(tenant_id, user_id).is_some(),
        "deletion still recorded"
    );

    // The IdP no longer has the user, and the hook has recovered. The
    // retry must still reach the hook, because the record says the
    // deletion is unfinished.
    idp.set_list_items(Vec::new());
    lifecycle.answer(Ok(()));

    svc.delete_user(&ctx(), tenant_id, user_id)
        .await
        .expect("the retry finishes the deletion");

    assert_eq!(
        lifecycle.seen(),
        vec![
            account_management_sdk::PrincipalLifecycleEvent::UserDeprovisioned {
                tenant_id,
                user_id
            };
            2
        ]
    );
    assert_eq!(
        idp.delete_call_count(),
        1,
        "the point read has shown that the user is gone"
    );

    // Once finished, a further DELETE is the stranger case again.
    svc.delete_user(&ctx(), tenant_id, user_id)
        .await
        .expect("Ok(())");
    assert_eq!(
        lifecycle.seen().len(),
        2,
        "no event after the deletion finished"
    );
}

#[tokio::test]
async fn an_idp_failure_keeps_the_deletion_recorded() {
    // The IdP could not delete the user, which therefore still exists: no
    // event, but the record stays so a retry carries on.
    let tenant_id = Uuid::from_u128(0x53);
    let user_id = Uuid::from_u128(0x5353);
    let idp = Arc::new(FakeIdpUserProvisioner::new());
    seed_member(&idp, user_id);
    idp.set_delete_outcome(FakeUserOutcome::Unavailable);
    let lifecycle = RecordingLifecycle::answering(Ok(()));
    let pending = Arc::new(FakePendingDeprovisions::default());
    let svc = gated_service(tenant_id, idp, lifecycle.clone(), pending.clone());

    svc.delete_user(&ctx(), tenant_id, user_id)
        .await
        .expect_err("IdP failure surfaces");

    assert_eq!(lifecycle.seen(), Vec::new());
    assert!(pending.phase(tenant_id, user_id).is_some());
}
