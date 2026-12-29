//! Tests for the hub-backed platform scope.
//!
//! What is pinned: the lookup is deferred to first use and fails as
//! *unavailable* rather than guessing, and a learned id is not asked for twice.

use std::sync::Arc;

use tenant_resolver_sdk::testing::{MockTenantResolver, Operation};
use tenant_resolver_sdk::{PlatformTenantResolverApi, TenantId, TenantInfo, TenantStatus};
use toolkit::ClientHub;
use uuid::Uuid;

use super::HubPlatformScope;
use crate::domain::error::DomainError;
use crate::domain::platform_scope::PlatformScope;

/// A resolver that knows the root.
fn resolver(root: Uuid) -> Arc<MockTenantResolver> {
    Arc::new(MockTenantResolver::with_tenants(vec![TenantInfo::new(
        TenantId(root),
        "root",
        TenantStatus::Active,
    )]))
}

#[tokio::test]
async fn an_unwired_resolver_is_unavailable_not_a_guess() {
    // The resolver is a consumed client wired after init; until it is there,
    // a platform-scoped mutation must be refused as unavailable rather than
    // filed under an invented scope.
    let hub = Arc::new(ClientHub::new());
    let scope = HubPlatformScope::new(&hub);
    match scope.root_tenant().await {
        Err(DomainError::Unavailable { detail }) => {
            assert!(detail.contains("tenant resolver"), "got `{detail}`");
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
}

#[tokio::test]
async fn the_root_tenant_is_asked_for_once() {
    // The root tenant is install-time and undeletable, so the first answer is
    // the only answer; a second lookup would only spend a call.
    let root = Uuid::new_v4();
    let resolver = resolver(root);
    let hub = Arc::new(ClientHub::new());
    hub.register::<dyn PlatformTenantResolverApi>(resolver.clone());
    let scope = HubPlatformScope::new(&hub);

    assert_eq!(scope.root_tenant().await.expect("first"), root);
    assert_eq!(scope.root_tenant().await.expect("second"), root);
    assert_eq!(resolver.calls(Operation::GetRootTenant), 1);
}

#[tokio::test]
async fn a_failed_lookup_is_retried_on_the_next_call() {
    // Nothing is cached on failure: a resolver that was not yet wired at the
    // first mutation must not leave the gear permanently unable to audit.
    let hub = Arc::new(ClientHub::new());
    let scope = HubPlatformScope::new(&hub);
    assert!(scope.root_tenant().await.is_err());

    let root = Uuid::new_v4();
    hub.register::<dyn PlatformTenantResolverApi>(resolver(root));
    assert_eq!(scope.root_tenant().await.expect("wired now"), root);
}
