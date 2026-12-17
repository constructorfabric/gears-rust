// Created: 2026-04-07 by Constructor Tech
use std::sync::Arc;

use super::*;
use crate::config::{StaticTrPluginConfig, TenantConfig};
use tenant_resolver_sdk::error::not_found_tenant_id;
use tenant_resolver_sdk::testing::conformance;
use tenant_resolver_sdk::{BarrierMode, TenantInfo, TenantStatus};
use uuid::Uuid;

// Helper to create a test tenant config
fn tenant(id: &str, name: &str, status: TenantStatus) -> TenantConfig {
    TenantConfig {
        id: Uuid::parse_str(id).unwrap(),
        name: name.to_owned(),
        status,
        tenant_type: None,
        parent_id: None,
        self_managed: false,
    }
}

fn tenant_with_parent(id: &str, name: &str, parent: &str) -> TenantConfig {
    TenantConfig {
        id: Uuid::parse_str(id).unwrap(),
        name: name.to_owned(),
        status: TenantStatus::Active,
        tenant_type: None,
        parent_id: Some(Uuid::parse_str(parent).unwrap()),
        self_managed: false,
    }
}

fn tenant_barrier(id: &str, name: &str, parent: &str) -> TenantConfig {
    TenantConfig {
        id: Uuid::parse_str(id).unwrap(),
        name: name.to_owned(),
        status: TenantStatus::Active,
        tenant_type: None,
        parent_id: Some(Uuid::parse_str(parent).unwrap()),
        self_managed: true,
    }
}

/// The platform context every caller passes; the plugin takes nothing from it.
fn ctx() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

fn tid(id: &str) -> TenantId {
    TenantId(Uuid::parse_str(id).unwrap())
}

fn service(tenants: Vec<TenantConfig>) -> Service {
    let cfg = StaticTrPluginConfig {
        tenants,
        ..Default::default()
    };
    Service::from_config(&cfg).expect("valid config")
}

/// The id of the missing tenant `result` reports.
fn missing<T: std::fmt::Debug>(result: Result<T, CanonicalError>) -> Option<TenantId> {
    not_found_tenant_id(&result.expect_err("a tenant NotFound"))
}

// Test UUIDs
const TENANT_A: &str = "11111111-1111-1111-1111-111111111111";
const TENANT_B: &str = "22222222-2222-2222-2222-222222222222";
const TENANT_C: &str = "33333333-3333-3333-3333-333333333333";
const TENANT_D: &str = "44444444-4444-4444-4444-444444444444";
const NONEXISTENT: &str = "99999999-9999-9999-9999-999999999999";

// ==================== conformance ====================

/// The plugin's own storage, a [`Service`] built from a configuration, seeded
/// from the conformance tenant list.
async fn build(tenants: Vec<TenantInfo>) -> Arc<dyn TenantResolverPluginBackend> {
    let tenants = tenants
        .into_iter()
        .map(|t| TenantConfig {
            id: t.id.0,
            name: t.name,
            status: t.status,
            tenant_type: t.tenant_type,
            parent_id: t.parent_id.map(|p| p.0),
            self_managed: t.self_managed,
        })
        .collect();
    Arc::new(service(tenants))
}

#[tokio::test]
async fn conformance_common() {
    conformance::common(build, None).await;
}

#[tokio::test]
async fn conformance_hierarchy() {
    conformance::hierarchy(build, None).await;
}

// ==================== get_tenant tests ====================

#[tokio::test]
async fn get_tenant_existing() {
    let service = service(vec![tenant(TENANT_A, "Tenant A", TenantStatus::Active)]);

    let info = service
        .get_tenant(ctx(), tid(TENANT_A), GetTenantOptions::new())
        .await
        .unwrap()
        .tenant;

    assert_eq!(info.name, "Tenant A");
    assert_eq!(info.status, TenantStatus::Active);
}

#[tokio::test]
async fn get_tenant_nonexistent() {
    let service = service(vec![tenant(TENANT_A, "Tenant A", TenantStatus::Active)]);

    let result = service
        .get_tenant(ctx(), tid(NONEXISTENT), GetTenantOptions::new())
        .await;

    assert_eq!(missing(result), Some(tid(NONEXISTENT)));
}

// ==================== get_tenants tests ====================

#[tokio::test]
async fn get_tenants_all_found() {
    let service = service(vec![
        tenant(TENANT_A, "A", TenantStatus::Active),
        tenant_with_parent(TENANT_B, "B", TENANT_A),
        {
            let mut t = tenant_with_parent(TENANT_C, "C", TENANT_A);
            t.status = TenantStatus::Suspended;
            t
        },
    ]);

    let tenants = service
        .get_tenants(
            ctx(),
            GetTenantsRequest::new([tid(TENANT_A), tid(TENANT_B)]),
        )
        .await
        .unwrap()
        .tenants;
    assert_eq!(tenants.len(), 2);
}

#[tokio::test]
async fn get_tenants_some_missing() {
    let service = service(vec![tenant(TENANT_A, "A", TenantStatus::Active)]);

    // NONEXISTENT doesn't exist
    let tenants = service
        .get_tenants(
            ctx(),
            GetTenantsRequest::new([tid(TENANT_A), tid(NONEXISTENT)]),
        )
        .await
        .unwrap()
        .tenants;
    // Only found tenant is returned, missing is silently skipped
    assert_eq!(tenants.len(), 1);
    assert_eq!(tenants[0].id, tid(TENANT_A));
}

#[tokio::test]
async fn get_tenants_with_filter() {
    let service = service(vec![tenant(TENANT_A, "A", TenantStatus::Active), {
        let mut t = tenant_with_parent(TENANT_B, "B", TENANT_A);
        t.status = TenantStatus::Suspended;
        t
    }]);

    let req =
        GetTenantsRequest::new([tid(TENANT_A), tid(TENANT_B)]).with_status([TenantStatus::Active]);
    let tenants = service.get_tenants(ctx(), req).await.unwrap().tenants;
    // Only active tenant is returned
    assert_eq!(tenants.len(), 1);
    assert_eq!(tenants[0].id, tid(TENANT_A));
}

#[tokio::test]
async fn get_tenants_rejects_too_many_ids() {
    let service = service(vec![tenant(TENANT_A, "A", TenantStatus::Active)]);

    let ids = vec![tid(TENANT_A); tenant_resolver_sdk::MAX_GET_TENANTS_IDS + 1];
    let err = service
        .get_tenants(ctx(), GetTenantsRequest::new(ids))
        .await
        .expect_err("above the id bound");
    assert!(
        matches!(err, CanonicalError::InvalidArgument { .. }),
        "{err:?}"
    );
}

// ==================== get_ancestors tests ====================

#[tokio::test]
async fn get_ancestors_root_tenant() {
    let service = service(vec![tenant(TENANT_A, "Root", TenantStatus::Active)]);

    let response = service
        .get_ancestors(ctx(), tid(TENANT_A), GetAncestorsOptions::new())
        .await
        .unwrap();

    assert_eq!(response.tenant.id, tid(TENANT_A));
    assert!(response.ancestors.is_empty());
}

#[tokio::test]
async fn get_ancestors_with_hierarchy() {
    // A -> B -> C
    let service = service(vec![
        tenant(TENANT_A, "Root", TenantStatus::Active),
        tenant_with_parent(TENANT_B, "Child", TENANT_A),
        tenant_with_parent(TENANT_C, "Grandchild", TENANT_B),
    ]);

    let response = service
        .get_ancestors(ctx(), tid(TENANT_C), GetAncestorsOptions::new())
        .await
        .unwrap();

    assert_eq!(response.tenant.id, tid(TENANT_C));
    assert_eq!(response.ancestors.len(), 2);
    assert_eq!(response.ancestors[0].id, tid(TENANT_B));
    assert_eq!(response.ancestors[1].id, tid(TENANT_A));
}

#[tokio::test]
async fn get_ancestors_with_barrier() {
    // A -> B (barrier) -> C
    let service = service(vec![
        tenant(TENANT_A, "Root", TenantStatus::Active),
        tenant_barrier(TENANT_B, "Barrier", TENANT_A),
        tenant_with_parent(TENANT_C, "Grandchild", TENANT_B),
    ]);

    // Default (BarrierMode::Respect) - stops at barrier
    let response = service
        .get_ancestors(ctx(), tid(TENANT_C), GetAncestorsOptions::new())
        .await
        .unwrap();
    assert_eq!(response.ancestors.len(), 1);
    assert_eq!(response.ancestors[0].id, tid(TENANT_B));

    // BarrierMode::Ignore - traverses through
    let response = service
        .get_ancestors(
            ctx(),
            tid(TENANT_C),
            GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap();
    assert_eq!(response.ancestors.len(), 2);
}

#[tokio::test]
async fn get_ancestors_nonexistent() {
    let service = service(vec![tenant(TENANT_A, "Root", TenantStatus::Active)]);

    let result = service
        .get_ancestors(ctx(), tid(NONEXISTENT), GetAncestorsOptions::new())
        .await;

    assert_eq!(missing(result), Some(tid(NONEXISTENT)));
}

#[tokio::test]
async fn get_ancestors_starting_tenant_is_barrier() {
    // A -> B (barrier)
    // get_ancestors(B) should return empty because B is a barrier
    let service = service(vec![
        tenant(TENANT_A, "Root", TenantStatus::Active),
        tenant_barrier(TENANT_B, "Barrier", TENANT_A),
    ]);

    // Default (BarrierMode::Respect) - B cannot see its parent chain
    let response = service
        .get_ancestors(ctx(), tid(TENANT_B), GetAncestorsOptions::new())
        .await
        .unwrap();
    assert_eq!(response.tenant.id, tid(TENANT_B));
    assert!(response.ancestors.is_empty());

    // BarrierMode::Ignore - B can see A
    let response = service
        .get_ancestors(
            ctx(),
            tid(TENANT_B),
            GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap();
    assert_eq!(response.ancestors.len(), 1);
    assert_eq!(response.ancestors[0].id, tid(TENANT_A));
}

// ==================== get_descendants tests ====================

fn ids(page: &GetDescendantsPage) -> Vec<TenantId> {
    page.descendants.iter().map(|t| t.id).collect()
}

#[tokio::test]
async fn get_descendants_no_children() {
    let service = service(vec![tenant(TENANT_A, "Root", TenantStatus::Active)]);

    let page = service
        .get_descendants(ctx(), tid(TENANT_A), GetDescendantsOptions::new())
        .await
        .unwrap();

    assert_eq!(page.tenant.id, tid(TENANT_A));
    assert!(page.descendants.is_empty());
    assert!(page.next_cursor.is_none());
}

#[tokio::test]
async fn get_descendants_with_hierarchy() {
    // A -> B -> C
    let service = service(vec![
        tenant(TENANT_A, "Root", TenantStatus::Active),
        tenant_with_parent(TENANT_B, "Child", TENANT_A),
        tenant_with_parent(TENANT_C, "Grandchild", TENANT_B),
    ]);

    // Unlimited depth
    let page = service
        .get_descendants(ctx(), tid(TENANT_A), GetDescendantsOptions::new())
        .await
        .unwrap();
    assert_eq!(page.tenant.id, tid(TENANT_A));
    assert_eq!(page.descendants.len(), 2);

    // Depth 1 only
    let page = service
        .get_descendants(
            ctx(),
            tid(TENANT_A),
            GetDescendantsOptions::new().with_max_depth(1),
        )
        .await
        .unwrap();
    assert_eq!(ids(&page), vec![tid(TENANT_B)]);
}

#[tokio::test]
async fn get_descendants_with_barrier() {
    // A -> B (barrier) -> C
    //   -> D
    let service = service(vec![
        tenant(TENANT_A, "Root", TenantStatus::Active),
        tenant_barrier(TENANT_B, "Barrier", TENANT_A),
        tenant_with_parent(TENANT_C, "Under Barrier", TENANT_B),
        tenant_with_parent(TENANT_D, "Normal Child", TENANT_A),
    ]);

    // Default (BarrierMode::Respect) - only D is visible
    let page = service
        .get_descendants(ctx(), tid(TENANT_A), GetDescendantsOptions::new())
        .await
        .unwrap();
    assert_eq!(ids(&page), vec![tid(TENANT_D)]);

    // BarrierMode::Ignore - all descendants visible
    let page = service
        .get_descendants(
            ctx(),
            tid(TENANT_A),
            GetDescendantsOptions::new().with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap();
    assert_eq!(page.descendants.len(), 3);
}

#[tokio::test]
async fn get_descendants_nonexistent() {
    let service = service(vec![tenant(TENANT_A, "Root", TenantStatus::Active)]);

    let result = service
        .get_descendants(ctx(), tid(NONEXISTENT), GetDescendantsOptions::new())
        .await;

    assert_eq!(missing(result), Some(tid(NONEXISTENT)));
}

#[tokio::test]
async fn get_descendants_filter_selects_emitted_tenants() {
    // A (active) -> B (suspended) -> C (active)
    //           -> D (active)
    // The status filter selects what is emitted, not what is walked: an
    // active-only filter skips B but still reaches its active child C.
    let service = service(vec![
        tenant(TENANT_A, "Root", TenantStatus::Active),
        {
            let mut t = tenant_with_parent(TENANT_B, "Suspended", TENANT_A);
            t.status = TenantStatus::Suspended;
            t
        },
        tenant_with_parent(TENANT_C, "Child of Suspended", TENANT_B),
        tenant_with_parent(TENANT_D, "Active Child", TENANT_A),
    ]);

    // Without filter: all 3 descendants (pre-order: B, C, D)
    let page = service
        .get_descendants(ctx(), tid(TENANT_A), GetDescendantsOptions::new())
        .await
        .unwrap();
    assert_eq!(
        ids(&page),
        vec![tid(TENANT_B), tid(TENANT_C), tid(TENANT_D)]
    );

    // With active-only filter: C and D (B is not emitted, its subtree is walked)
    let page = service
        .get_descendants(
            ctx(),
            tid(TENANT_A),
            GetDescendantsOptions::new().with_status([TenantStatus::Active]),
        )
        .await
        .unwrap();
    assert_eq!(ids(&page), vec![tid(TENANT_C), tid(TENANT_D)]);

    // With suspended-only filter: B alone
    let page = service
        .get_descendants(
            ctx(),
            tid(TENANT_A),
            GetDescendantsOptions::new().with_status([TenantStatus::Suspended]),
        )
        .await
        .unwrap();
    assert_eq!(ids(&page), vec![tid(TENANT_B)]);
}

#[tokio::test]
async fn get_descendants_pre_order() {
    // Pre-order traversal: parent before children, siblings ordered by id.
    // A -> D, B (configured out of id order); B -> C
    // Pre-order from A: B, C (B's child), then D
    let service = service(vec![
        tenant(TENANT_A, "Root", TenantStatus::Active),
        tenant_with_parent(TENANT_D, "Child D", TENANT_A),
        tenant_with_parent(TENANT_B, "Child B", TENANT_A),
        tenant_with_parent(TENANT_C, "Grandchild C", TENANT_B),
    ]);

    let page = service
        .get_descendants(ctx(), tid(TENANT_A), GetDescendantsOptions::new())
        .await
        .unwrap();

    assert_eq!(
        ids(&page),
        vec![tid(TENANT_B), tid(TENANT_C), tid(TENANT_D)]
    );
}

#[tokio::test]
async fn get_descendants_pages_through_the_cursor() {
    // A -> B -> C, A -> D: three descendants, one per page
    let service = service(vec![
        tenant(TENANT_A, "Root", TenantStatus::Active),
        tenant_with_parent(TENANT_B, "Child B", TENANT_A),
        tenant_with_parent(TENANT_C, "Grandchild C", TENANT_B),
        tenant_with_parent(TENANT_D, "Child D", TENANT_A),
    ]);

    let mut options = GetDescendantsOptions::new().with_limit(1);
    let mut walked = Vec::new();
    loop {
        let page = service
            .get_descendants(ctx(), tid(TENANT_A), options.clone())
            .await
            .unwrap();
        assert!(page.descendants.len() <= 1);
        walked.extend(ids(&page));
        match page.next_cursor {
            Some(cursor) => options = options.with_cursor(cursor),
            None => break,
        }
        assert!(walked.len() <= 3, "paging does not end");
    }

    assert_eq!(walked, vec![tid(TENANT_B), tid(TENANT_C), tid(TENANT_D)]);
}

// ==================== is_ancestor tests ====================

async fn is_ancestor(
    service: &Service,
    ancestor: &str,
    descendant: &str,
    options: IsAncestorOptions,
) -> Result<bool, CanonicalError> {
    service
        .is_ancestor(ctx(), tid(ancestor), tid(descendant), options)
        .await
        .map(|r| r.is_ancestor)
}

fn ignore() -> IsAncestorOptions {
    IsAncestorOptions::new().with_barrier_mode(BarrierMode::Ignore)
}

#[tokio::test]
async fn is_ancestor_self_returns_false() {
    let service = service(vec![tenant(TENANT_A, "Root", TenantStatus::Active)]);

    let result = is_ancestor(&service, TENANT_A, TENANT_A, IsAncestorOptions::new()).await;
    assert!(!result.unwrap());
}

#[tokio::test]
async fn is_ancestor_direct_parent() {
    let service = service(vec![
        tenant(TENANT_A, "Root", TenantStatus::Active),
        tenant_with_parent(TENANT_B, "Child", TENANT_A),
    ]);

    // A is ancestor of B
    let result = is_ancestor(&service, TENANT_A, TENANT_B, IsAncestorOptions::new()).await;
    assert!(result.unwrap());

    // B is NOT ancestor of A
    let result = is_ancestor(&service, TENANT_B, TENANT_A, IsAncestorOptions::new()).await;
    assert!(!result.unwrap());
}

#[tokio::test]
async fn is_ancestor_with_barrier() {
    // A -> B (barrier) -> C
    let service = service(vec![
        tenant(TENANT_A, "Root", TenantStatus::Active),
        tenant_barrier(TENANT_B, "Barrier", TENANT_A),
        tenant_with_parent(TENANT_C, "Grandchild", TENANT_B),
    ]);

    // B is direct parent of C - allowed
    let result = is_ancestor(&service, TENANT_B, TENANT_C, IsAncestorOptions::new()).await;
    assert!(result.unwrap());

    // A blocked by barrier B
    let result = is_ancestor(&service, TENANT_A, TENANT_C, IsAncestorOptions::new()).await;
    assert!(!result.unwrap());

    // With BarrierMode::Ignore - A is ancestor of C
    let result = is_ancestor(&service, TENANT_A, TENANT_C, ignore()).await;
    assert!(result.unwrap());
}

#[tokio::test]
async fn is_ancestor_direct_barrier_child() {
    // A -> B (barrier)
    // is_ancestor(A, B) should return false because B is a barrier
    let service = service(vec![
        tenant(TENANT_A, "Root", TenantStatus::Active),
        tenant_barrier(TENANT_B, "Barrier", TENANT_A),
    ]);

    // A is NOT ancestor of B when B is a barrier (default BarrierMode::Respect)
    let result = is_ancestor(&service, TENANT_A, TENANT_B, IsAncestorOptions::new()).await;
    assert!(!result.unwrap());

    // With BarrierMode::Ignore, A IS ancestor of B
    let result = is_ancestor(&service, TENANT_A, TENANT_B, ignore()).await;
    assert!(result.unwrap());
}

#[tokio::test]
async fn is_ancestor_nonexistent() {
    let service = service(vec![tenant(TENANT_A, "Root", TenantStatus::Active)]);

    // Nonexistent ancestor
    let result = is_ancestor(&service, NONEXISTENT, TENANT_A, IsAncestorOptions::new()).await;
    assert_eq!(missing(result), Some(tid(NONEXISTENT)));

    // Nonexistent descendant
    let result = is_ancestor(&service, TENANT_A, NONEXISTENT, IsAncestorOptions::new()).await;
    assert_eq!(missing(result), Some(tid(NONEXISTENT)));

    // Both missing: the ancestor is reported
    let result = is_ancestor(&service, NONEXISTENT, TENANT_B, IsAncestorOptions::new()).await;
    assert_eq!(missing(result), Some(tid(NONEXISTENT)));
}

// ==================== get_root_tenant tests ====================

#[tokio::test]
async fn get_root_tenant_returns_cached_root() {
    // A (root) -> B -> C — exactly one root.
    let service = service(vec![
        tenant(TENANT_A, "Root", TenantStatus::Active),
        tenant_with_parent(TENANT_B, "Child", TENANT_A),
        tenant_with_parent(TENANT_C, "Grandchild", TENANT_B),
    ]);

    let root = service
        .get_root_tenant(ctx(), GetRootTenantOptions::new())
        .await
        .expect("root should be cached for single-root config")
        .tenant;
    assert_eq!(root.id, tid(TENANT_A));
    assert_eq!(root.name, "Root");
    assert!(root.parent_id.is_none());
}
