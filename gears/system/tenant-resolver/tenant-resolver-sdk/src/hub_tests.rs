use uuid::Uuid;

use super::*;
use crate::error::tenant_not_found;
use crate::models::{TenantInfo, TenantStatus};
use crate::testing::{MockTenantResolver, Operation};

fn ctx() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

fn unavailable(err: &CanonicalError) -> bool {
    matches!(err, CanonicalError::ServiceUnavailable { .. })
}

#[tokio::test]
async fn without_a_resolver_every_call_is_service_unavailable() {
    let resolver = from_hub(&Arc::new(ClientHub::new()));
    let id = TenantId(Uuid::from_u128(1));
    let errors = [
        resolver
            .get_tenant(ctx(), id, GetTenantOptions::new())
            .await
            .unwrap_err(),
        resolver
            .get_root_tenant(ctx(), GetRootTenantOptions::new())
            .await
            .unwrap_err(),
        resolver
            .get_tenants(ctx(), GetTenantsRequest::new(vec![id]))
            .await
            .unwrap_err(),
        resolver
            .get_ancestors(ctx(), id, GetAncestorsOptions::new())
            .await
            .unwrap_err(),
        resolver
            .get_descendants(ctx(), id, GetDescendantsOptions::new())
            .await
            .unwrap_err(),
        resolver
            .is_ancestor(ctx(), id, id, IsAncestorOptions::new())
            .await
            .unwrap_err(),
    ];
    for err in errors {
        assert!(unavailable(&err), "{err:?}");
    }
}

#[tokio::test]
async fn a_resolver_registered_later_is_used() {
    let hub = Arc::new(ClientHub::new());
    let resolver = from_hub(&hub);
    let err = resolver
        .get_root_tenant(ctx(), GetRootTenantOptions::new())
        .await
        .unwrap_err();
    assert!(unavailable(&err), "{err:?}");

    let root = TenantId(Uuid::from_u128(1));
    let mock = Arc::new(MockTenantResolver::with_tenants([TenantInfo::new(
        root,
        "root",
        TenantStatus::Active,
    )]));
    hub.register::<dyn PlatformTenantResolverApi>(mock.clone());
    let got = resolver
        .get_root_tenant(ctx(), GetRootTenantOptions::new())
        .await
        .unwrap();
    assert_eq!(got.tenant.id, root);
    assert_eq!(mock.calls(Operation::GetRootTenant), 1);
}

#[tokio::test]
async fn the_gear_view_outlives_the_context_that_lent_it() {
    let hub = Arc::new(ClientHub::new());
    let view = hub.for_gear("consumer");
    let resolver = from_hub(&view);
    drop(view); // the runtime drops the gear context after init

    let root = TenantId(Uuid::from_u128(1));
    hub.register::<dyn PlatformTenantResolverApi>(Arc::new(MockTenantResolver::with_tenants([
        TenantInfo::new(root, "root", TenantStatus::Active),
    ])));
    let got = resolver
        .get_tenant(ctx(), root, GetTenantOptions::new())
        .await
        .unwrap();
    assert_eq!(got.tenant.id, root);
}

/// The resolver and its REST clients check their own answers; this client adds
/// nothing to what the registered one returns.
#[tokio::test]
async fn the_registered_resolver_s_error_comes_back_as_it_is() {
    let root = TenantId(Uuid::from_u128(1));
    let other = TenantId(Uuid::from_u128(2));
    let mock = Arc::new(MockTenantResolver::with_tenants([TenantInfo::new(
        root,
        "root",
        TenantStatus::Active,
    )]));
    mock.fail(Operation::GetTenant, tenant_not_found(other));
    let hub = Arc::new(ClientHub::new());
    hub.register::<dyn PlatformTenantResolverApi>(mock);

    let err = from_hub(&hub)
        .get_tenant(ctx(), root, GetTenantOptions::new())
        .await
        .unwrap_err();
    assert_eq!(crate::error::not_found_tenant_id(&err), Some(other));
}
