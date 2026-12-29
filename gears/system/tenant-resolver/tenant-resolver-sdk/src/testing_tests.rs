use std::sync::Arc;

use uuid::Uuid;

use super::*;
use crate::error::is_tenant_not_found;
use crate::ext::{GetAllDescendantsOptions, PlatformTenantResolverApiExt};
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
        PlatformTenantResolverApi::get_tenant(&self.0, ctx, id, options).await
    }
    async fn get_root_tenant(
        &self,
        ctx: PlatformSecurityContext,
        options: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError> {
        PlatformTenantResolverApi::get_root_tenant(&self.0, ctx, options).await
    }
    async fn get_tenants(
        &self,
        ctx: PlatformSecurityContext,
        req: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError> {
        PlatformTenantResolverApi::get_tenants(&self.0, ctx, req).await
    }
    async fn get_ancestors(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        PlatformTenantResolverApi::get_ancestors(&self.0, ctx, id, options).await
    }
    async fn get_descendants(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        PlatformTenantResolverApi::get_descendants(&self.0, ctx, id, options).await
    }
    async fn is_ancestor(
        &self,
        ctx: PlatformSecurityContext,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        options: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError> {
        PlatformTenantResolverApi::is_ancestor(&self.0, ctx, ancestor_id, descendant_id, options)
            .await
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
    // Pages shorter than requested are valid as long as the cursor moves on.
    for (calls, options) in [
        (2, GetAllDescendantsOptions::unbounded()),
        (4, GetAllDescendantsOptions::bounded(2)),
    ] {
        let all = mock
            .get_all_descendants(ctx(), tid(1), options)
            .await
            .unwrap();
        let ids: Vec<TenantId> = all.descendants.iter().map(|t| t.id).collect();
        assert_eq!(ids, [tid(2), tid(3)]);
        assert_eq!(mock.calls(Operation::GetDescendants), calls);
    }
}

#[tokio::test]
async fn the_page_size_cap_keeps_the_limit_check() {
    let mock = MockTenantResolver::with_tenants(small_tree());
    mock.set_page_size(1);
    let options = GetDescendantsOptions::new().with_limit(crate::paging::MAX_DESCENDANTS_LIMIT + 1);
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

#[tokio::test(start_paused = true)]
async fn calls_snapshot_the_source_and_count_before_the_hook_and_delay() {
    let mock = Arc::new(MockTenantResolver::with_tenants(small_tree()));
    let weak = Arc::downgrade(&mock);
    let op = Operation::GetAncestors;
    mock.on_call(op, move || {
        let mock = weak.upgrade().unwrap();
        assert_eq!(mock.calls(op), 1);
        assert_eq!(
            mock.last_ancestors_options().unwrap().barrier_mode(),
            BarrierMode::Ignore
        );
        mock.set_tenants([]);
    });
    let delay = Duration::from_secs(5);
    mock.set_delay(op, delay);
    let start = tokio::time::Instant::now();
    let options = GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Ignore);
    let chain = mock.get_ancestors(ctx(), tid(2), options).await.unwrap();
    assert_eq!(chain.ancestors.len(), 1);
    assert_eq!(start.elapsed(), delay);
    assert!(
        mock.get_tenant(ctx(), tid(2), GetTenantOptions::new())
            .await
            .is_err()
    );
}

#[tokio::test(start_paused = true)]
async fn hanging_calls_are_counted_and_failures_can_be_cleared() {
    let mock = MockTenantResolver::with_tenants(small_tree());
    let op = Operation::GetDescendants;
    let options = GetDescendantsOptions::new().with_limit(10);
    mock.set_page_size(1);
    mock.hang(op);
    mock.fail(op, CanonicalError::service_unavailable().create());
    let call = || mock.get_descendants(ctx(), tid(1), options.clone());
    assert!(
        tokio::time::timeout(Duration::from_secs(1), call())
            .await
            .is_err()
    );
    assert_eq!(mock.calls(op), 1);
    assert_eq!(mock.last_descendants_options(), Some(options.clone()));
    mock.set_delay(op, Duration::ZERO);
    assert!(matches!(
        call().await,
        Err(CanonicalError::ServiceUnavailable { .. })
    ));
    mock.clear_failures(op);
    assert_eq!(call().await.unwrap().items.len(), 1);
    assert_eq!(mock.calls(op), 3);
}

#[tokio::test]
async fn fixed_responses_bypass_the_tree_but_not_injected_failures() {
    let mock = MockTenantResolver::new();
    let tenants = GetTenantsResponse::new(small_tree());
    mock.set_tenants_response(tenants.clone());
    mock.fail_call(
        Operation::GetTenants,
        1,
        CanonicalError::service_unavailable().create(),
    );
    let call = || mock.get_tenants(ctx(), GetTenantsRequest::new([tid(9)]));
    assert!(matches!(
        call().await,
        Err(CanonicalError::ServiceUnavailable { .. })
    ));
    assert_eq!(call().await.unwrap(), tenants);
    let page = GetDescendantsPage::new(
        TenantRef::new(tid(7), TenantStatus::Active),
        vec![],
        None,
        1,
    );
    mock.set_descendants_response(page.clone());
    assert_eq!(
        mock.get_descendants(ctx(), tid(1), GetDescendantsOptions::new())
            .await
            .unwrap(),
        page
    );
}

#[tokio::test]
async fn isolated_tenants_are_independent_roots_without_a_global_root() {
    let mock = MockTenantResolver::with_isolated_tenants(|id| {
        TenantInfo::new(id, "t", TenantStatus::Active)
    });
    assert!(matches!(
        mock.get_root_tenant(ctx(), GetRootTenantOptions::new())
            .await,
        Err(CanonicalError::Internal { .. })
    ));
    let chain = mock
        .get_ancestors(ctx(), tid(42), GetAncestorsOptions::new())
        .await
        .unwrap();
    assert_eq!(chain.tenant.id, tid(42));
    assert!(chain.ancestors.is_empty());
    assert!(
        mock.get_descendants(ctx(), tid(42), GetDescendantsOptions::new())
            .await
            .unwrap()
            .items
            .is_empty()
    );
}
