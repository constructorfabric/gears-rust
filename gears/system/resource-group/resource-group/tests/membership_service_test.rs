// Created: 2026-04-16 by Constructor Tech
// @cpt-dod:cpt-cf-resource-group-dod-testing-membership:p1
#![allow(clippy::expect_used, clippy::doc_markdown)]
//! Membership service integration tests (Phase 4).
//!
//! Tests the MembershipService domain logic: add/remove lifecycle,
//! allowed_membership_types validation, tenant compatibility, and duplicate detection.

mod common;

use common::{create_root_type, make_ctx, make_group_service, make_membership_service, test_db};
use toolkit_odata::ODataQuery;
use uuid::Uuid;

use common::CreateTypeRequest;
use resource_group::domain::error::DomainError;
use resource_group::infra::storage::entity::resource_group_membership::{
    Column as MbrColumn, Entity as MbrEntity,
};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use toolkit_db::secure::SecureEntityExt;
use toolkit_gts::{GTS_ID_PREFIX, gts_id};
use toolkit_security::AccessScope;

/// Helper: create a root type that allows the given membership type paths.
async fn create_type_with_memberships(
    type_svc: &common::TestTypes,
    suffix: &str,
    memberships: &[&str],
) -> common::ResourceGroupType {
    let code = format!(
        "{GTS_ID_PREFIX}cf.core.rg.group.v2~x.test.{}.i{}.v1~",
        suffix,
        Uuid::now_v7().as_simple()
    );
    type_svc
        .create_type_unscoped(CreateTypeRequest {
            code,
            can_be_root: true,
            allowed_parent_types: vec![],
            allowed_membership_types: memberships.iter().map(|s| (*s).to_owned()).collect(),
            metadata_schema: None,
        })
        .await
        .expect("create type with memberships")
}

// TC-MBR-01: Add membership happy path
#[tokio::test]
async fn membership_add_happy_path() {
    let db = test_db().await;
    let type_svc = common::make_type_service(db.clone());
    let group_svc = make_group_service(db.clone());
    let mbr_svc = make_membership_service(db.clone());

    let tenant = Uuid::now_v7();
    let ctx = make_ctx(tenant);

    // Create a member resource type first (must be registered)
    let member_type = create_root_type(&type_svc, "mbr").await;
    // Create a group type that allows membership of the member type
    let grp_type = create_type_with_memberships(&type_svc, "grp", &[&member_type.code]).await;

    let group = common::create_root_group(&group_svc, &ctx, &grp_type.code, "G1", tenant).await;

    let result = mbr_svc
        .add_membership(&ctx, group.id, &member_type.code, "res-001")
        .await
        .expect("add membership should succeed");

    assert_eq!(result.group_id, group.id);
    assert_eq!(result.resource_type, member_type.code);
    assert_eq!(result.resource_id, "res-001");

    // Direct DB assertion: row exists with correct composite key
    let conn = db.conn().expect("db conn");
    let scope = AccessScope::allow_all();
    let rows = MbrEntity::find()
        .filter(MbrColumn::GroupId.eq(group.id))
        .filter(MbrColumn::ResourceId.eq("res-001"))
        .secure()
        .scope_with(&scope)
        .all(&conn)
        .await
        .expect("query membership table");
    assert_eq!(rows.len(), 1, "expected exactly 1 membership row");
    assert_eq!(rows[0].group_id, group.id);
    assert_eq!(rows[0].resource_id, "res-001");
}

// TC-MBR-02: Add to nonexistent group
#[tokio::test]
async fn membership_add_nonexistent_group() {
    let db = test_db().await;
    let type_svc = common::make_type_service(db.clone());
    let mbr_svc = make_membership_service(db.clone());

    let tenant = Uuid::now_v7();
    let ctx = make_ctx(tenant);

    let member_type = create_root_type(&type_svc, "mbr").await;

    let err = mbr_svc
        .add_membership(&ctx, Uuid::now_v7(), &member_type.code, "res-001")
        .await
        .expect_err("should fail for nonexistent group");

    assert!(
        matches!(err, DomainError::GroupNotFound { .. }),
        "expected GroupNotFound, got: {err:?}"
    );
}

// TC-MBR-03: Add duplicate membership
#[tokio::test]
async fn membership_add_duplicate() {
    let db = test_db().await;
    let type_svc = common::make_type_service(db.clone());
    let group_svc = make_group_service(db.clone());
    let mbr_svc = make_membership_service(db.clone());

    let tenant = Uuid::now_v7();
    let ctx = make_ctx(tenant);

    let member_type = create_root_type(&type_svc, "mbr").await;
    let grp_type = create_type_with_memberships(&type_svc, "grp", &[&member_type.code]).await;
    let group = common::create_root_group(&group_svc, &ctx, &grp_type.code, "G1", tenant).await;

    mbr_svc
        .add_membership(&ctx, group.id, &member_type.code, "res-dup")
        .await
        .expect("first add should succeed");

    let err = mbr_svc
        .add_membership(&ctx, group.id, &member_type.code, "res-dup")
        .await
        .expect_err("duplicate add should fail");

    // The duplicate names the member type by its GTS identifier, never by
    // its dictionary key.
    let expected = format!("({}, {}, res-dup)", group.id, member_type.code);
    match err {
        DomainError::DuplicateMembership { key, message } => {
            assert_eq!(key, expected);
            assert_eq!(message, format!("Membership already exists: {expected}"));
        }
        other => panic!("expected DuplicateMembership, got: {other:?}"),
    }
}

// TC-MBR-04: Unregistered resource_type
#[tokio::test]
async fn membership_add_unregistered_resource_type() {
    let db = test_db().await;
    let type_svc = common::make_type_service(db.clone());
    let group_svc = make_group_service(db.clone());
    let mbr_svc = make_membership_service(db.clone());

    let tenant = Uuid::now_v7();
    let ctx = make_ctx(tenant);

    // Create a group type that allows some registered type (we just need a valid group)
    let registered_type = create_root_type(&type_svc, "reg").await;
    let grp_type = create_type_with_memberships(&type_svc, "grp", &[&registered_type.code]).await;
    let group = common::create_root_group(&group_svc, &ctx, &grp_type.code, "G1", tenant).await;

    // Try to add membership with a type path that is NOT registered in gts_type table
    let err = mbr_svc
        .add_membership(
            &ctx,
            group.id,
            gts_id!("cf.fake.nonexistent.type.v1~"),
            "res-001",
        )
        .await
        .expect_err("unregistered type should fail");

    assert!(
        matches!(err, DomainError::Validation { .. }),
        "expected Validation, got: {err:?}"
    );
    assert!(
        format!("{err:?}").contains("Unknown resource type"),
        "error should mention unknown resource type: {err:?}"
    );
}

// TC-MBR-05: resource_type not in allowed_membership_types
#[tokio::test]
async fn membership_add_rejects_a_type_excluded_by_the_schema() {
    let db = test_db().await;
    let type_svc = common::make_type_service(db.clone());
    let group_svc = make_group_service(db.clone());
    let mbr_svc = make_membership_service(db.clone());

    let tenant = Uuid::now_v7();
    let ctx = make_ctx(tenant);

    // Create two types: one allowed, one not
    let allowed_type = create_root_type(&type_svc, "allowed").await;
    let disallowed_type = create_root_type(&type_svc, "disallowed").await;

    // Group only allows `allowed_type`
    let grp_type = create_type_with_memberships(&type_svc, "grp", &[&allowed_type.code]).await;
    let group = common::create_root_group(&group_svc, &ctx, &grp_type.code, "G1", tenant).await;

    let err = mbr_svc
        .add_membership(&ctx, group.id, &disallowed_type.code, "res-001")
        .await
        .expect_err("disallowed type should fail");

    assert!(
        matches!(err, DomainError::Validation { .. }),
        "expected Validation, got: {err:?}"
    );
    assert!(
        format!("{err:?}").contains("Payload does not match type"),
        "the bound schema must reject the payload: {err:?}"
    );
}

// TC-MBR-06: Tenant compatibility violation
#[tokio::test]
async fn membership_add_tenant_incompatibility() {
    let db = test_db().await;
    let type_svc = common::make_type_service(db.clone());
    let group_svc = make_group_service(db.clone());
    let mbr_svc = make_membership_service(db.clone());

    let tenant_a = Uuid::now_v7();
    let tenant_b = Uuid::now_v7();
    let ctx_a = make_ctx(tenant_a);
    let ctx_b = make_ctx(tenant_b);

    let member_type = create_root_type(&type_svc, "mbr").await;
    let grp_type = create_type_with_memberships(&type_svc, "grp", &[&member_type.code]).await;

    let group_a =
        common::create_root_group(&group_svc, &ctx_a, &grp_type.code, "GA", tenant_a).await;
    let group_b =
        common::create_root_group(&group_svc, &ctx_b, &grp_type.code, "GB", tenant_b).await;

    // Add resource to tenant A group
    mbr_svc
        .add_membership(&ctx_a, group_a.id, &member_type.code, "shared-res")
        .await
        .expect("add to tenant A should succeed");

    // Try to add same resource to tenant B group
    let err = mbr_svc
        .add_membership(&ctx_b, group_b.id, &member_type.code, "shared-res")
        .await
        .expect_err("cross-tenant should fail");

    assert!(
        matches!(err, DomainError::TenantIncompatibility { .. }),
        "expected TenantIncompatibility, got: {err:?}"
    );
}

// TC-MBR-07: Remove existing membership
#[tokio::test]
async fn membership_remove_existing() {
    let db = test_db().await;
    let type_svc = common::make_type_service(db.clone());
    let group_svc = make_group_service(db.clone());
    let mbr_svc = make_membership_service(db.clone());

    let tenant = Uuid::now_v7();
    let ctx = make_ctx(tenant);

    let member_type = create_root_type(&type_svc, "mbr").await;
    let grp_type = create_type_with_memberships(&type_svc, "grp", &[&member_type.code]).await;
    let group = common::create_root_group(&group_svc, &ctx, &grp_type.code, "G1", tenant).await;

    mbr_svc
        .add_membership(&ctx, group.id, &member_type.code, "res-rm")
        .await
        .expect("add membership");

    mbr_svc
        .remove_membership(&ctx, group.id, &member_type.code, "res-rm")
        .await
        .expect("remove should succeed");

    // Direct DB assertion: row gone
    let conn = db.conn().expect("db conn");
    let scope = AccessScope::allow_all();
    let rows = MbrEntity::find()
        .filter(MbrColumn::GroupId.eq(group.id))
        .filter(MbrColumn::ResourceId.eq("res-rm"))
        .secure()
        .scope_with(&scope)
        .all(&conn)
        .await
        .expect("query membership table");
    assert!(
        rows.is_empty(),
        "membership row should be gone after remove"
    );
}

// TC-MBR-08: Remove nonexistent membership
#[tokio::test]
async fn membership_remove_nonexistent() {
    let db = test_db().await;
    let type_svc = common::make_type_service(db.clone());
    let group_svc = make_group_service(db.clone());
    let mbr_svc = make_membership_service(db.clone());

    let tenant = Uuid::now_v7();
    let ctx = make_ctx(tenant);

    let member_type = create_root_type(&type_svc, "mbr").await;
    let grp_type = create_type_with_memberships(&type_svc, "grp", &[&member_type.code]).await;
    let group = common::create_root_group(&group_svc, &ctx, &grp_type.code, "G1", tenant).await;

    let err = mbr_svc
        .remove_membership(&ctx, group.id, &member_type.code, "nonexistent")
        .await
        .expect_err("remove nonexistent should fail");

    assert!(
        matches!(err, DomainError::MembershipNotFound { .. }),
        "expected MembershipNotFound, got: {err:?}"
    );
}

// TC-MBR-09: Multiple resource types in same group
#[tokio::test]
async fn membership_multiple_resource_types_same_group() {
    let db = test_db().await;
    let type_svc = common::make_type_service(db.clone());
    let group_svc = make_group_service(db.clone());
    let mbr_svc = make_membership_service(db.clone());

    let tenant = Uuid::now_v7();
    let ctx = make_ctx(tenant);

    let type_a = create_root_type(&type_svc, "typeA").await;
    let type_b = create_root_type(&type_svc, "typeB").await;
    let grp_type =
        create_type_with_memberships(&type_svc, "grp", &[&type_a.code, &type_b.code]).await;
    let group = common::create_root_group(&group_svc, &ctx, &grp_type.code, "G1", tenant).await;

    mbr_svc
        .add_membership(&ctx, group.id, &type_a.code, "res-a")
        .await
        .expect("add type A membership");
    mbr_svc
        .add_membership(&ctx, group.id, &type_b.code, "res-b")
        .await
        .expect("add type B membership");

    let query = ODataQuery::default();
    let page = mbr_svc
        .list_memberships(&ctx, &query)
        .await
        .expect("list memberships");

    let group_member_count = page.items.iter().filter(|m| m.group_id == group.id).count();
    assert_eq!(group_member_count, 2, "should have 2 memberships");
}

// TC-MBR-10: First membership always allowed (tenant)
#[tokio::test]
async fn membership_first_always_allowed_tenant() {
    let db = test_db().await;
    let type_svc = common::make_type_service(db.clone());
    let group_svc = make_group_service(db.clone());
    let mbr_svc = make_membership_service(db.clone());

    let tenant = Uuid::now_v7();
    let ctx = make_ctx(tenant);

    let member_type = create_root_type(&type_svc, "mbr").await;
    let grp_type = create_type_with_memberships(&type_svc, "grp", &[&member_type.code]).await;
    let group = common::create_root_group(&group_svc, &ctx, &grp_type.code, "G1", tenant).await;

    // First membership for a new resource always succeeds (no tenant conflict possible)
    let result = mbr_svc
        .add_membership(&ctx, group.id, &member_type.code, "brand-new-res")
        .await;
    assert!(result.is_ok(), "first membership should always succeed");
}

// TC-MBR-11: Empty resource_id
#[tokio::test]
async fn membership_empty_resource_id() {
    let db = test_db().await;
    let type_svc = common::make_type_service(db.clone());
    let group_svc = make_group_service(db.clone());
    let mbr_svc = make_membership_service(db.clone());

    let tenant = Uuid::now_v7();
    let ctx = make_ctx(tenant);

    let member_type = create_root_type(&type_svc, "mbr").await;
    let grp_type = create_type_with_memberships(&type_svc, "grp", &[&member_type.code]).await;
    let group = common::create_root_group(&group_svc, &ctx, &grp_type.code, "G1", tenant).await;

    let error = mbr_svc
        .add_membership(&ctx, group.id, &member_type.code, "")
        .await
        .expect_err("the resource identifier is required");
    assert!(
        matches!(error, DomainError::Validation { ref message } if message.contains("resource_id")),
        "{error:?}"
    );
}

// TC-MBR-12: Remove with unregistered resource_type
#[tokio::test]
async fn membership_remove_unregistered_resource_type() {
    let db = test_db().await;
    let type_svc = common::make_type_service(db.clone());
    let group_svc = make_group_service(db.clone());
    let mbr_svc = make_membership_service(db.clone());

    let tenant = Uuid::now_v7();
    let ctx = make_ctx(tenant);

    let member_type = create_root_type(&type_svc, "mbr").await;
    let grp_type = create_type_with_memberships(&type_svc, "grp", &[&member_type.code]).await;
    let group = common::create_root_group(&group_svc, &ctx, &grp_type.code, "G1", tenant).await;

    // Removal is keyed by the stored identifier and never asks the types
    // registry, so an unknown type is simply a membership that is not there.
    let err = mbr_svc
        .remove_membership(
            &ctx,
            group.id,
            gts_id!("cf.fake.unregistered.type.v1~"),
            "res-001",
        )
        .await
        .expect_err("no such membership");

    assert!(
        matches!(err, DomainError::MembershipNotFound { .. }),
        "expected MembershipNotFound, got: {err:?}"
    );
}

// TC-MBR-13: Empty allowed_membership_types rejects all
#[tokio::test]
async fn a_membership_schema_can_exclude_all_resource_types() {
    let db = test_db().await;
    let type_svc = common::make_type_service(db.clone());
    let group_svc = make_group_service(db.clone());
    let mbr_svc = make_membership_service(db.clone());

    let tenant = Uuid::now_v7();
    let ctx = make_ctx(tenant);

    let member_type = create_root_type(&type_svc, "mbr").await;
    // Group type with NO allowed memberships
    let grp_type = create_root_type(&type_svc, "grp_empty").await;
    let group = common::create_root_group(&group_svc, &ctx, &grp_type.code, "G1", tenant).await;

    let err = mbr_svc
        .add_membership(&ctx, group.id, &member_type.code, "res-001")
        .await
        .expect_err("the schema excludes every member type");

    assert!(
        matches!(err, DomainError::Validation { .. }),
        "expected Validation, got: {err:?}"
    );
    assert!(
        format!("{err:?}").contains("Payload does not match type"),
        "the bound schema must reject the payload: {err:?}"
    );
}

// TC-MBR-14: Same resource in multiple groups same tenant
#[tokio::test]
async fn membership_same_resource_multiple_groups_same_tenant() {
    let db = test_db().await;
    let type_svc = common::make_type_service(db.clone());
    let group_svc = make_group_service(db.clone());
    let mbr_svc = make_membership_service(db.clone());

    let tenant = Uuid::now_v7();
    let ctx = make_ctx(tenant);

    let member_type = create_root_type(&type_svc, "mbr").await;
    let grp_type = create_type_with_memberships(&type_svc, "grp", &[&member_type.code]).await;

    let group1 = common::create_root_group(&group_svc, &ctx, &grp_type.code, "G1", tenant).await;
    let group2 = common::create_root_group(&group_svc, &ctx, &grp_type.code, "G2", tenant).await;

    mbr_svc
        .add_membership(&ctx, group1.id, &member_type.code, "shared-res")
        .await
        .expect("add to group1");
    mbr_svc
        .add_membership(&ctx, group2.id, &member_type.code, "shared-res")
        .await
        .expect("add to group2 same tenant should succeed");

    // Direct DB assertion: two rows with different group_id for same resource
    let conn = db.conn().expect("db conn");
    let scope = AccessScope::allow_all();
    let rows = MbrEntity::find()
        .filter(MbrColumn::ResourceId.eq("shared-res"))
        .secure()
        .scope_with(&scope)
        .all(&conn)
        .await
        .expect("query membership table");
    assert_eq!(
        rows.len(),
        2,
        "expected 2 membership rows for same resource"
    );
    let group_ids: Vec<Uuid> = rows.iter().map(|r| r.group_id).collect();
    assert!(group_ids.contains(&group1.id));
    assert!(group_ids.contains(&group2.id));
}

// TC-MBR-15: List memberships empty result
#[tokio::test]
async fn membership_list_empty() {
    let db = test_db().await;
    let mbr_svc = make_membership_service(db.clone());

    let tenant = Uuid::now_v7();
    let ctx = make_ctx(tenant);

    let query = ODataQuery::default();
    let page = mbr_svc
        .list_memberships(&ctx, &query)
        .await
        .expect("list memberships");

    assert!(page.items.is_empty(), "should be empty with no memberships");
}

/// `list_memberships_unscoped` returns membership rows with no caller context
/// and no tenant scope — the AuthZ-bypassing read backing the in-process PDP
/// membership contract. The caller supplies the OData filter (the PDP uses
/// `resource_id eq <subject>`); here we assert the unfiltered listing returns
/// the seeded membership.
#[tokio::test]
async fn list_memberships_unscoped_returns_rows_without_ctx() {
    let db = test_db().await;
    let type_svc = common::make_type_service(db.clone());
    let group_svc = make_group_service(db.clone());
    let mbr_svc = make_membership_service(db.clone());

    let tenant = Uuid::now_v7();
    let ctx = make_ctx(tenant);

    let member_type = create_root_type(&type_svc, "umbr").await;
    let grp_type = create_type_with_memberships(&type_svc, "ugrp", &[&member_type.code]).await;
    let group = common::create_root_group(&group_svc, &ctx, &grp_type.code, "UG1", tenant).await;
    mbr_svc
        .add_membership(&ctx, group.id, &member_type.code, "res-u")
        .await
        .expect("add membership");

    let query = ODataQuery::default();
    let page = mbr_svc
        .list_memberships_unscoped(&query)
        .await
        .expect("list_memberships_unscoped returns rows");

    let count = page.items.iter().filter(|m| m.group_id == group.id).count();
    assert_eq!(count, 1, "seeded membership must be listed");
}

// ── Membership guards ───────────────────────────────────────────────────

mod guards {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use resource_group::domain::membership_guard::MembershipGuardDispatcher;
    use resource_group_sdk::MembershipChange;
    use toolkit_canonical_errors::CanonicalError;
    use toolkit_security::SecurityContext;

    use super::*;

    /// A dispatcher that records every change it is asked about and answers
    /// with a fixed verdict.
    struct StubGuards {
        verdict: fn() -> Result<(), DomainError>,
        seen: Mutex<Vec<MembershipChange>>,
    }

    impl StubGuards {
        fn new(verdict: fn() -> Result<(), DomainError>) -> Arc<Self> {
            Arc::new(Self {
                verdict,
                seen: Mutex::new(Vec::new()),
            })
        }

        fn seen(&self) -> Vec<MembershipChange> {
            self.seen.lock().expect("seen lock").clone()
        }
    }

    #[async_trait]
    impl MembershipGuardDispatcher for StubGuards {
        async fn check(
            &self,
            _ctx: &SecurityContext,
            change: &MembershipChange,
        ) -> Result<(), DomainError> {
            self.seen.lock().expect("seen lock").push(change.clone());
            (self.verdict)()
        }
    }

    fn refuse() -> Result<(), DomainError> {
        Err(DomainError::membership_refused(
            "PERMISSION_ESCALATION",
            "user lacks role X",
        ))
    }

    fn unavailable() -> Result<(), DomainError> {
        Err(DomainError::ServiceUnavailable {
            message: "guard down".to_owned(),
            retry_after_seconds: None,
        })
    }

    #[allow(clippy::unnecessary_wraps)]
    fn admit() -> Result<(), DomainError> {
        Ok(())
    }

    async fn membership_rows(
        db: &Arc<toolkit_db::legacy::DBProvider<toolkit_db::DbError>>,
        group_id: Uuid,
    ) -> usize {
        let conn = db.conn().expect("db conn");
        MbrEntity::find()
            .filter(MbrColumn::GroupId.eq(group_id))
            .secure()
            .scope_with(&AccessScope::allow_all())
            .all(&conn)
            .await
            .expect("query membership table")
            .len()
    }

    struct Fixture {
        db: Arc<toolkit_db::legacy::DBProvider<toolkit_db::DbError>>,
        ctx: SecurityContext,
        tenant: Uuid,
        group_id: Uuid,
        group_type: String,
        member_type: String,
    }

    async fn fixture() -> Fixture {
        let db = test_db().await;
        let type_svc = common::make_type_service(db.clone());
        let group_svc = make_group_service(db.clone());
        let tenant = Uuid::now_v7();
        let ctx = make_ctx(tenant);
        let member_type = create_root_type(&type_svc, "mbr").await;
        let grp_type = create_type_with_memberships(&type_svc, "grp", &[&member_type.code]).await;
        let group = common::create_root_group(&group_svc, &ctx, &grp_type.code, "G", tenant).await;
        Fixture {
            db,
            ctx,
            tenant,
            group_id: group.id,
            group_type: grp_type.code,
            member_type: member_type.code,
        }
    }

    #[tokio::test]
    async fn an_admitted_add_is_written_and_the_guard_saw_the_change() {
        let f = fixture().await;
        let guards = StubGuards::new(admit);
        let svc = common::make_membership_service_guarded(f.db.clone(), guards.clone());

        svc.add_membership(&f.ctx, f.group_id, &f.member_type, "res-1")
            .await
            .expect("admitted");

        assert_eq!(membership_rows(&f.db, f.group_id).await, 1);
        assert_eq!(
            guards.seen(),
            vec![MembershipChange::Add {
                tenant_id: f.tenant,
                group_id: f.group_id,
                group_type: f.group_type.clone(),
                resource_type: f.member_type.clone(),
                resource_id: "res-1".to_owned(),
            }]
        );
    }

    #[tokio::test]
    async fn a_refused_add_writes_nothing_and_maps_to_403_with_the_reason() {
        let f = fixture().await;
        let svc = common::make_membership_service_guarded(f.db.clone(), StubGuards::new(refuse));

        let err = svc
            .add_membership(&f.ctx, f.group_id, &f.member_type, "res-1")
            .await
            .expect_err("the guard refuses");

        assert_eq!(membership_rows(&f.db, f.group_id).await, 0);
        assert!(
            matches!(err, DomainError::MembershipRefused { .. }),
            "{err:?}"
        );
        let canonical = CanonicalError::from(err);
        match &canonical {
            CanonicalError::PermissionDenied { ctx, detail, .. } => {
                assert_eq!(ctx.reason, "PERMISSION_ESCALATION");
                assert!(!detail.contains("role X"), "guard detail leaked: {detail}");
            }
            other => panic!("expected PermissionDenied, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_unavailable_guard_writes_nothing_and_maps_to_503() {
        let f = fixture().await;
        let svc =
            common::make_membership_service_guarded(f.db.clone(), StubGuards::new(unavailable));

        let err = svc
            .add_membership(&f.ctx, f.group_id, &f.member_type, "res-1")
            .await
            .expect_err("the guard cannot decide");

        assert_eq!(membership_rows(&f.db, f.group_id).await, 0);
        assert!(matches!(
            CanonicalError::from(err),
            CanonicalError::ServiceUnavailable { .. }
        ));
    }

    /// A refusal carrying `reason`, for the wire-reason tests.
    fn refuse_with(reason: &'static str) -> impl Fn() -> Result<(), DomainError> {
        move || Err(DomainError::membership_refused(reason, "detail"))
    }

    fn wire_reason(err: DomainError) -> String {
        match CanonicalError::from(err) {
            CanonicalError::PermissionDenied { ctx, .. } => ctx.reason,
            other => panic!("expected PermissionDenied, got {other:?}"),
        }
    }

    #[test]
    fn a_stable_guard_reason_reaches_the_wire() {
        for reason in ["A", "PERMISSION_ESCALATION", "R2_D2"] {
            assert_eq!(wire_reason(refuse_with(reason)().unwrap_err()), reason);
        }
    }

    #[test]
    fn a_malformed_guard_reason_becomes_access_denied() {
        let too_long: &'static str = Box::leak("A".repeat(65).into_boxed_str());
        for reason in [
            "",
            "lower_case",
            "Mixed_Case",
            "1_LEADING_DIGIT",
            "_LEADING_UNDERSCORE",
            "HAS SPACE",
            "HAS-DASH",
            too_long,
        ] {
            assert_eq!(
                wire_reason(refuse_with(reason)().unwrap_err()),
                resource_group_sdk::reason::permission::ACCESS_DENIED,
                "reason {reason:?}"
            );
        }
    }

    #[tokio::test]
    async fn guards_are_not_consulted_for_a_request_that_fails_validation() {
        let f = fixture().await;
        let guards = StubGuards::new(admit);
        let svc = common::make_membership_service_guarded(f.db.clone(), guards.clone());

        svc.add_membership(&f.ctx, f.group_id, &f.member_type, "")
            .await
            .expect_err("empty resource id");
        svc.add_membership(&f.ctx, Uuid::now_v7(), &f.member_type, "res-1")
            .await
            .expect_err("unknown group");

        assert!(guards.seen().is_empty());
    }
}
