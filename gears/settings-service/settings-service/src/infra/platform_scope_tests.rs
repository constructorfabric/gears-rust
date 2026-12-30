//! Tests for the hub-backed platform scope.
//!
//! What is pinned: the lookup is deferred to first use and fails as
//! *unavailable* rather than guessing, and a learned id is not asked for twice.

use std::sync::Arc;

use tenant_resolver_sdk::testing::{MockTenantResolver, Operation};
use tenant_resolver_sdk::{TenantId, TenantInfo, TenantStatus};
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
    let scope = HubPlatformScope::new(Arc::new(MockTenantResolver::unavailable()));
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
    let scope = HubPlatformScope::new(resolver.clone());

    assert_eq!(scope.root_tenant().await.expect("first"), root);
    assert_eq!(scope.root_tenant().await.expect("second"), root);
    assert_eq!(resolver.calls(Operation::GetRootTenant), 1);
}

#[tokio::test]
async fn a_failed_lookup_is_retried_on_the_next_call() {
    let root = Uuid::new_v4();
    let resolver = resolver(root);
    resolver.fail_call(
        Operation::GetRootTenant,
        1,
        toolkit_canonical_errors::CanonicalError::service_unavailable().create(),
    );
    let scope = HubPlatformScope::new(resolver);
    assert!(scope.root_tenant().await.is_err());
    assert_eq!(scope.root_tenant().await.expect("wired now"), root);
}
