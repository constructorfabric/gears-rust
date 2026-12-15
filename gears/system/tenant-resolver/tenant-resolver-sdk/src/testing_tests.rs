use std::sync::Arc;

use uuid::Uuid;

use super::*;
use crate::error::is_tenant_not_found;
use crate::ext::{GetAllDescendantsOptions, TenantResolverApiExt};
use crate::models::TenantStatus;

fn ctx() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

fn tid(n: u128) -> TenantId {
    TenantId(Uuid::from_u128(n))
}

fn small_tree() -> Vec<TenantInfo> {
    vec![
        TenantInfo::new(tid(1), "root", TenantStatus::Active),
        TenantInfo::new(tid(2), "a", TenantStatus::Active).with_parent_id(tid(1)),
        TenantInfo::new(tid(3), "b", TenantStatus::Active).with_parent_id(tid(1)),
    ]
}

#[tokio::test]
async fn the_tenant_tree_passes_the_conformance_suite() {
    let build = |tenants: Vec<TenantInfo>| async move {
        Arc::new(TenantTree::new(tenants)) as Arc<dyn TenantResolverPluginBackend>
    };
    conformance::common(build, None).await;
    conformance::hierarchy(build, Some("gts.cf.test.tenant.v1~")).await;
}

/// The mock as a backend, so the suite runs against its API.
struct MockAsBackend(MockTenantResolver);

#[async_trait]
impl TenantResolverPluginBackend for MockAsBackend {
    async fn get_tenant(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetTenantOptions,
    ) -> Result<GetTenantResponse, CanonicalError> {
        TenantResolverApi::get_tenant(&self.0, ctx, id, options).await
    }
    async fn get_root_tenant(
        &self,
        ctx: PlatformSecurityContext,
        options: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError> {
        TenantResolverApi::get_root_tenant(&self.0, ctx, options).await
    }
    async fn get_tenants(
        &self,
        ctx: PlatformSecurityContext,
        req: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError> {
        TenantResolverApi::get_tenants(&self.0, ctx, req).await
    }
    async fn get_ancestors(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        TenantResolverApi::get_ancestors(&self.0, ctx, id, options).await
    }
    async fn get_descendants(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        TenantResolverApi::get_descendants(&self.0, ctx, id, options).await
    }
    async fn is_ancestor(
        &self,
        ctx: PlatformSecurityContext,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        options: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError> {
        TenantResolverApi::is_ancestor(&self.0, ctx, ancestor_id, descendant_id, options).await
    }
}

#[tokio::test]
async fn the_mock_passes_the_conformance_suite() {
    let build = |tenants: Vec<TenantInfo>| async move {
        Arc::new(MockAsBackend(MockTenantResolver::with_tenants(tenants)))
            as Arc<dyn TenantResolverPluginBackend>
    };
    conformance::common(build, None).await;
    conformance::hierarchy(build, Some("gts.cf.test.tenant.v1~")).await;
}

#[tokio::test]
async fn an_unconfigured_mock_fails_explicitly() {
    let mock = MockTenantResolver::new();
    let err = mock
        .get_tenant(ctx(), tid(1), GetTenantOptions::new())
        .await
        .unwrap_err();
    assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
    assert!(
        format!("{err:?}").contains("without tenants configured"),
        "{err:?}"
    );
    assert_eq!(mock.calls(Operation::GetTenant), 1);
}

#[tokio::test]
async fn injected_failures_and_counters() {
    let mock = MockTenantResolver::with_tenants(small_tree());
    mock.fail(
        Operation::GetAncestors,
        CanonicalError::service_unavailable().create(),
    );
    mock.fail_call(
        Operation::GetTenant,
        2,
        CanonicalError::internal("boom").create(),
    );

    assert!(
        mock.get_tenant(ctx(), tid(1), GetTenantOptions::new())
            .await
            .is_ok()
    );
    assert!(
        mock.get_tenant(ctx(), tid(1), GetTenantOptions::new())
            .await
            .is_err()
    );
    assert!(
        mock.get_tenant(ctx(), tid(1), GetTenantOptions::new())
            .await
            .is_ok()
    );
    let err = mock
        .get_ancestors(ctx(), tid(2), GetAncestorsOptions::new())
        .await
        .unwrap_err();
    assert!(matches!(err, CanonicalError::ServiceUnavailable { .. }));

    assert_eq!(mock.calls(Operation::GetTenant), 3);
    assert_eq!(mock.calls(Operation::GetAncestors), 1);
    assert_eq!(mock.total_calls(), 4);
    mock.assert_not_called(Operation::GetDescendants);
}

#[test]
#[should_panic(expected = "get_tenants was called 1 time(s)")]
fn assert_not_called_panics_after_a_call() {
    let mock = MockTenantResolver::with_tenants(small_tree());
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(mock.get_tenants(ctx(), GetTenantsRequest::new([tid(1)])))
        .unwrap();
    mock.assert_not_called(Operation::GetTenants);
}

#[tokio::test]
async fn the_page_size_cap_splits_a_drain() {
    let mock = MockTenantResolver::with_tenants(small_tree());
    mock.set_page_size(1);
    let all = mock
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::new())
        .await
        .unwrap();
    let ids: Vec<TenantId> = all.descendants.iter().map(|t| t.id).collect();
    assert_eq!(ids, [tid(2), tid(3)]);
    assert_eq!(mock.calls(Operation::GetDescendants), 2);
}

#[tokio::test]
async fn the_page_size_cap_keeps_the_limit_check() {
    let mock = MockTenantResolver::with_tenants(small_tree());
    mock.set_page_size(1);
    let options = GetDescendantsOptions::new().with_limit(crate::MAX_DESCENDANTS_LIMIT + 1);
    let err = mock
        .get_descendants(ctx(), tid(1), options)
        .await
        .unwrap_err();
    assert!(
        format!("{err:?}").contains(crate::error::INVALID_LIMIT),
        "{err:?}"
    );
}

#[tokio::test]
async fn set_tenants_replaces_the_tree() {
    let mock = MockTenantResolver::with_tenants(small_tree());
    mock.set_tenants(vec![TenantInfo::new(tid(9), "other", TenantStatus::Active)]);
    let err = mock
        .get_tenant(ctx(), tid(1), GetTenantOptions::new())
        .await
        .unwrap_err();
    assert!(is_tenant_not_found(&err));
}

#[tokio::test]
async fn a_tree_with_two_roots_has_no_root_tenant() {
    let tree = TenantTree::new(vec![
        TenantInfo::new(tid(1), "a", TenantStatus::Active),
        TenantInfo::new(tid(2), "b", TenantStatus::Active),
    ]);
    let err = tree.get_root_tenant().unwrap_err();
    assert!(matches!(err, CanonicalError::Internal { .. }));
}
