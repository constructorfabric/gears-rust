//! `RgTenantOwnershipService` integration tests.
//!
//! `ResourceGroupTenantOwnership::has_blocking_groups` answers whether a tenant
//! still owns a group that keeps it from being deleted, without `AuthZ`
//! enforcement. Every test drives the service over a **deny-all** enforcer: a
//! scoped path would be rejected, so an answer proves the read never consulted
//! `AuthZ`. Group types are published to the shared test registry, which serves
//! the platform reads too, with their trait values resolved as the real
//! registry resolves them (base defaults included).

mod common;

use std::sync::Arc;

use uuid::Uuid;

use resource_group::domain::tenant_ownership_service::RgTenantOwnershipService;
use resource_group::infra::storage::group_repo::GroupRepository;
use resource_group::infra::types_registry::PlatformTenantDeletionTypes;
use resource_group_sdk::ResourceGroupTenantOwnership;
use toolkit_security::PlatformSecurityContext;
use types_registry_sdk::testing_platform::{Call, Fault, MockTypesRegistry};

use common::{CreateTypeRequest, ResourceGroupType};

/// A root group type, published with `traits` added to its trait values.
fn root_type(suffix: &str, traits: &serde_json::Value) -> ResourceGroupType {
    common::publish_type_with_traits(
        CreateTypeRequest {
            code: format!(
                "{}x.test.{}.i{}.v1~",
                toolkit_gts::gts_id!("cf.core.rg.group.v2~"),
                suffix,
                Uuid::now_v7().as_simple()
            ),
            can_be_root: true,
            allowed_parent_types: vec![],
            allowed_membership_types: vec![],
            metadata_schema: None,
        },
        traits,
    )
}

/// A root group type whose groups do not block tenant deletion.
fn exempt_type(suffix: &str) -> ResourceGroupType {
    root_type(
        suffix,
        &serde_json::json!({ "blocks_tenant_deletion": false }),
    )
}

/// Ownership service over the shared registry, whose `GroupService` denies
/// every scoped call.
fn ownership_service(
    db: Arc<toolkit_db::legacy::DBProvider<toolkit_db::DbError>>,
) -> RgTenantOwnershipService<GroupRepository> {
    RgTenantOwnershipService::new(
        Arc::new(common::make_group_service_deny(db)),
        Arc::new(PlatformTenantDeletionTypes::new(common::types_registry())),
    )
}

async fn has_blocking_groups(
    service: &RgTenantOwnershipService<GroupRepository>,
    tenant: Uuid,
) -> Result<bool, toolkit_canonical_errors::CanonicalError> {
    service
        .has_blocking_groups(&PlatformSecurityContext::outbound_marker(), tenant)
        .await
}

/// A tenant with no group owns nothing that blocks its deletion.
#[tokio::test]
async fn a_tenant_without_groups_has_no_blocking_group() {
    let db = common::test_db().await;
    let service = ownership_service(db);
    assert!(
        !has_blocking_groups(&service, Uuid::now_v7())
            .await
            .expect("answer")
    );
}

/// A type that says nothing about tenant deletion takes the base default,
/// blocking; one that sets `true` blocks too.
#[tokio::test]
async fn a_group_of_a_type_without_the_exemption_blocks() {
    let db = common::test_db().await;
    let group_svc = common::make_group_service(db.clone());
    let service = ownership_service(db);

    for (suffix, traits) in [
        ("toplain", serde_json::json!({})),
        (
            "toblock",
            serde_json::json!({ "blocks_tenant_deletion": true }),
        ),
    ] {
        let group_type = root_type(suffix, &traits);
        let tenant = Uuid::now_v7();
        common::create_root_group(
            &group_svc,
            &common::make_ctx(tenant),
            &group_type.code,
            "Blocking",
            tenant,
        )
        .await;
        assert!(
            has_blocking_groups(&service, tenant).await.expect("answer"),
            "{suffix}: a group of a blocking type keeps its tenant"
        );
    }
}

/// Groups of an exempt type alone do not block; one more group of a blocking
/// type does, and another tenant's groups never count.
#[tokio::test]
async fn only_groups_of_blocking_types_count_and_only_the_tenants_own() {
    let db = common::test_db().await;
    let group_svc = common::make_group_service(db.clone());
    let service = ownership_service(db);

    let exempt = exempt_type("toexempt");
    let blocking = root_type("toblocking", &serde_json::json!({}));
    let tenant = Uuid::now_v7();
    let ctx = common::make_ctx(tenant);
    for name in ["First", "Second"] {
        common::create_root_group(&group_svc, &ctx, &exempt.code, name, tenant).await;
    }
    let foreign_tenant = Uuid::now_v7();
    common::create_root_group(
        &group_svc,
        &common::make_ctx(foreign_tenant),
        &blocking.code,
        "Foreign",
        foreign_tenant,
    )
    .await;

    assert!(
        !has_blocking_groups(&service, tenant).await.expect("answer"),
        "only exempt groups, and another tenant's blocking one"
    );

    common::create_root_group(&group_svc, &ctx, &blocking.code, "Blocking", tenant).await;
    assert!(
        has_blocking_groups(&service, tenant).await.expect("answer"),
        "one blocking group among exempt ones"
    );
}

/// An exempt type that the registry has since deleted no longer exempts: its
/// groups block, as for any type the registry does not resolve as active.
#[tokio::test]
async fn a_group_of_a_deleted_exempt_type_blocks() {
    let db = common::test_db().await;
    let group_svc = common::make_group_service(db.clone());
    let service = ownership_service(db);

    let exempt = exempt_type("todeleted");
    let tenant = Uuid::now_v7();
    common::create_root_group(
        &group_svc,
        &common::make_ctx(tenant),
        &exempt.code,
        "Orphan",
        tenant,
    )
    .await;
    assert!(!has_blocking_groups(&service, tenant).await.expect("answer"));

    common::delete_published_type(&exempt.code);
    assert!(
        has_blocking_groups(&service, tenant).await.expect("answer"),
        "a deleted type's exemption is not honoured"
    );
}

/// A registry that cannot answer fails the read: the caller refuses the
/// deletion instead of guessing that nothing blocks.
#[tokio::test]
async fn an_unavailable_registry_fails_the_read() {
    let db = common::test_db().await;
    let group_svc = common::make_group_service(db.clone());
    let exempt = exempt_type("todown");
    let tenant = Uuid::now_v7();
    common::create_root_group(
        &group_svc,
        &common::make_ctx(tenant),
        &exempt.code,
        "Exempt",
        tenant,
    )
    .await;

    let registry = MockTypesRegistry::new();
    registry.inject(Fault::on(Call::BatchGet).fail(
        toolkit_canonical_errors::CanonicalError::internal("types registry unavailable").create(),
    ));
    let service = RgTenantOwnershipService::new(
        Arc::new(common::make_group_service_deny(db)),
        Arc::new(PlatformTenantDeletionTypes::new(Arc::new(registry))),
    );
    has_blocking_groups(&service, tenant)
        .await
        .expect_err("no answer without the registry");
}
