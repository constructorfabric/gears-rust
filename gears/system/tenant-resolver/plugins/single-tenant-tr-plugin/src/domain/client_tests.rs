// Created: 2026-04-07 by Constructor Tech
use std::sync::Arc;

use super::*;
use crate::config::{DEFAULT_TENANT_NAME, SingleTenantTrPluginConfig};
use tenant_resolver_sdk::error::not_found_tenant_id;
use tenant_resolver_sdk::testing::conformance;
use tenant_resolver_sdk::{BarrierMode, TenantInfo, TenantStatus};
use toolkit_security::constants::DEFAULT_TENANT_ID;
use uuid::Uuid;

const TENANT_A: &str = "11111111-1111-1111-1111-111111111111";
const TENANT_B: &str = "22222222-2222-2222-2222-222222222222";
const TENANT_C: &str = "33333333-3333-3333-3333-333333333333";

/// The platform context every caller passes; the plugin takes nothing from it.
fn ctx() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

fn tid(id: &str) -> TenantId {
    TenantId(Uuid::parse_str(id).unwrap())
}

/// A service of the tenant `id` named `name`.
fn service_for(id: &str, name: &str) -> Service {
    Service::from_config(&SingleTenantTrPluginConfig {
        tenant_id: Uuid::parse_str(id).unwrap(),
        name: name.to_owned(),
        ..Default::default()
    })
    .expect("valid config")
}

/// The service of `TENANT_A`, named "Tenant A".
fn service() -> Service {
    service_for(TENANT_A, "Tenant A")
}

/// The id of the missing tenant `result` reports.
fn missing<T: std::fmt::Debug>(result: Result<T, CanonicalError>) -> Option<TenantId> {
    not_found_tenant_id(&result.expect_err("a tenant NotFound"))
}

// ==================== conformance ====================

/// The plugin built from a config made from the single tenant in the list.
async fn build(tenants: Vec<TenantInfo>) -> Arc<dyn TenantResolverPluginBackend> {
    assert_eq!(
        tenants.len(),
        1,
        "the single-tenant plugin holds one tenant"
    );
    let tenant = &tenants[0];
    Arc::new(
        Service::from_config(&SingleTenantTrPluginConfig {
            tenant_id: tenant.id.0,
            name: tenant.name.clone(),
            ..Default::default()
        })
        .expect("valid config"),
    )
}

#[tokio::test]
async fn conformance_common() {
    conformance::common(build, None).await;
}

// ==================== configuration ====================

#[tokio::test]
async fn serves_the_configured_tenant() {
    let tenant = service()
        .get_tenant(ctx(), tid(TENANT_A), GetTenantOptions::new())
        .await
        .unwrap()
        .tenant;

    assert_eq!(
        tenant,
        TenantInfo::new(tid(TENANT_A), "Tenant A", TenantStatus::Active)
    );
    assert!(tenant.tenant_type.is_none());
    assert!(tenant.parent_id.is_none(), "the tenant is the root");
    assert!(!tenant.self_managed);
}

#[tokio::test]
async fn serves_the_default_tenant_without_configuration() {
    let service = Service::from_config(&SingleTenantTrPluginConfig::default()).unwrap();
    let default_id = TenantId(DEFAULT_TENANT_ID);

    let root = service
        .get_root_tenant(ctx(), GetRootTenantOptions::new())
        .await
        .unwrap()
        .tenant;
    assert_eq!(
        root,
        TenantInfo::new(default_id, DEFAULT_TENANT_NAME, TenantStatus::Active)
    );
    assert_eq!(DEFAULT_TENANT_NAME, "Default");

    let tenant = service
        .get_tenant(ctx(), default_id, GetTenantOptions::new())
        .await
        .unwrap()
        .tenant;
    assert_eq!(tenant, root);
    assert_eq!(
        missing(
            service
                .get_tenant(ctx(), tid(TENANT_A), GetTenantOptions::new())
                .await
        ),
        Some(tid(TENANT_A)),
        "only the default tenant exists"
    );
}

#[test]
fn config_defaults_and_overrides() {
    let defaults: SingleTenantTrPluginConfig =
        serde_json::from_value(serde_json::json!({})).expect("an empty config is valid");
    assert_eq!(defaults.tenant_id, DEFAULT_TENANT_ID);
    assert_eq!(defaults.name, "Default");

    let cfg: SingleTenantTrPluginConfig = serde_json::from_value(serde_json::json!({
        "tenant_id": TENANT_B,
        "name": "Acme",
    }))
    .expect("tenant_id and name are accepted");
    assert_eq!(cfg.tenant_id, Uuid::parse_str(TENANT_B).unwrap());
    assert_eq!(cfg.name, "Acme");
}

#[test]
fn from_config_rejects_the_nil_tenant_id() {
    let cfg = SingleTenantTrPluginConfig {
        tenant_id: Uuid::nil(),
        ..Default::default()
    };
    assert!(Service::from_config(&cfg).is_err());
}

// ==================== get_tenant tests ====================

#[tokio::test]
async fn get_tenant_other_id_is_not_found() {
    let result = service()
        .get_tenant(ctx(), tid(TENANT_B), GetTenantOptions::new())
        .await;

    assert_eq!(missing(result), Some(tid(TENANT_B)));
}

#[tokio::test]
async fn get_tenant_nil_id_is_not_found() {
    let result = service()
        .get_tenant(ctx(), TenantId::nil(), GetTenantOptions::new())
        .await;

    assert_eq!(missing(result), Some(TenantId::nil()));
}

// ==================== get_tenants tests ====================

#[tokio::test]
async fn get_tenants_returns_the_tenant_once() {
    let tenants = service()
        .get_tenants(
            ctx(),
            GetTenantsRequest::new([tid(TENANT_A), tid(TENANT_A)]),
        )
        .await
        .unwrap()
        .tenants;

    assert_eq!(tenants.len(), 1);
    assert_eq!(tenants[0].id, tid(TENANT_A));
}

#[tokio::test]
async fn get_tenants_omits_other_ids() {
    // Request the configured tenant and two that do not exist
    let tenants = service()
        .get_tenants(
            ctx(),
            GetTenantsRequest::new([tid(TENANT_B), tid(TENANT_A), TenantId::nil()]),
        )
        .await
        .unwrap()
        .tenants;

    assert_eq!(tenants.len(), 1);
    assert_eq!(tenants[0].id, tid(TENANT_A));

    let tenants = service()
        .get_tenants(ctx(), GetTenantsRequest::new([tid(TENANT_B)]))
        .await
        .unwrap()
        .tenants;
    assert!(tenants.is_empty());
}

#[tokio::test]
async fn get_tenants_with_filter() {
    let service = service();

    // Filter for suspended status (our tenant is Active)
    let req = GetTenantsRequest::new([tid(TENANT_A)]).with_status([TenantStatus::Suspended]);
    let tenants = service.get_tenants(ctx(), req).await.unwrap().tenants;
    assert!(
        tenants.is_empty(),
        "filtered out because status doesn't match"
    );

    let req = GetTenantsRequest::new([tid(TENANT_A)]).with_status([TenantStatus::Active]);
    let tenants = service.get_tenants(ctx(), req).await.unwrap().tenants;
    assert_eq!(tenants.len(), 1);
}

#[tokio::test]
async fn get_tenants_rejects_too_many_ids() {
    let ids = vec![tid(TENANT_A); tenant_resolver_sdk::MAX_GET_TENANTS_IDS + 1];
    let err = service()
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
async fn get_ancestors_returns_empty_for_the_tenant() {
    for mode in [BarrierMode::Respect, BarrierMode::Ignore] {
        let response = service()
            .get_ancestors(
                ctx(),
                tid(TENANT_A),
                GetAncestorsOptions::new().with_barrier_mode(mode),
            )
            .await
            .unwrap();

        assert_eq!(response.tenant.id, tid(TENANT_A));
        assert!(response.ancestors.is_empty());
    }
}

#[tokio::test]
async fn get_ancestors_other_id_is_not_found() {
    let result = service()
        .get_ancestors(ctx(), tid(TENANT_B), GetAncestorsOptions::new())
        .await;

    assert_eq!(missing(result), Some(tid(TENANT_B)));
}

// ==================== get_descendants tests ====================

#[tokio::test]
async fn get_descendants_returns_empty_for_the_tenant() {
    let page = service()
        .get_descendants(ctx(), tid(TENANT_A), GetDescendantsOptions::new())
        .await
        .unwrap();

    assert_eq!(page.tenant.id, tid(TENANT_A));
    assert!(page.items.is_empty());
    assert!(page.page_info.next_cursor.is_none());
}

#[tokio::test]
async fn get_descendants_other_id_is_not_found() {
    let result = service()
        .get_descendants(ctx(), tid(TENANT_B), GetDescendantsOptions::new())
        .await;

    assert_eq!(missing(result), Some(tid(TENANT_B)));
}

#[tokio::test]
async fn get_descendants_rejects_a_bad_limit() {
    let err = service()
        .get_descendants(
            ctx(),
            tid(TENANT_A),
            GetDescendantsOptions::new().with_limit(0),
        )
        .await
        .expect_err("limit 0");

    assert!(
        matches!(err, CanonicalError::InvalidArgument { .. }),
        "{err:?}"
    );
}

// ==================== is_ancestor tests ====================

#[tokio::test]
async fn is_ancestor_self_returns_false() {
    let result = service()
        .is_ancestor(
            ctx(),
            tid(TENANT_A),
            tid(TENANT_A),
            IsAncestorOptions::new(),
        )
        .await
        .unwrap();

    assert!(!result.is_ancestor);
}

#[tokio::test]
async fn is_ancestor_other_ancestor_is_not_found() {
    let result = service()
        .is_ancestor(
            ctx(),
            tid(TENANT_B),
            tid(TENANT_A),
            IsAncestorOptions::new(),
        )
        .await;

    assert_eq!(missing(result), Some(tid(TENANT_B)));
}

#[tokio::test]
async fn is_ancestor_other_descendant_is_not_found() {
    let result = service()
        .is_ancestor(
            ctx(),
            tid(TENANT_A),
            tid(TENANT_B),
            IsAncestorOptions::new(),
        )
        .await;

    assert_eq!(missing(result), Some(tid(TENANT_B)));
}

#[tokio::test]
async fn is_ancestor_both_missing_reports_the_ancestor() {
    let result = service()
        .is_ancestor(
            ctx(),
            tid(TENANT_B),
            tid(TENANT_C),
            IsAncestorOptions::new(),
        )
        .await;

    assert_eq!(missing(result), Some(tid(TENANT_B)));
}

// ==================== get_root_tenant tests ====================

#[tokio::test]
async fn get_root_tenant_returns_the_configured_tenant() {
    let root = service_for(TENANT_C, "Root C")
        .get_root_tenant(ctx(), GetRootTenantOptions::new())
        .await
        .expect("the configured tenant is the root")
        .tenant;

    assert_eq!(root.id, tid(TENANT_C));
    assert_eq!(root.name, "Root C");
    assert!(root.parent_id.is_none());
    assert_eq!(root.status, TenantStatus::Active);
}
