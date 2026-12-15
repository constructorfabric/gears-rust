//! Unit tests for [`TenantResolverDir`].

use std::sync::Arc;

use credstore_sdk::TenantId as DomainTenantId;
use tenant_resolver_sdk::testing::{MockTenantResolver, Operation};
use tenant_resolver_sdk::{
    HubTenantResolver, TenantId, TenantInfo, TenantResolverApi, TenantStatus,
};
use toolkit::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::ports::metrics::NoopMetrics;
use crate::domain::resolver::TenantDirectory;
use crate::infra::tenant_resolver::TenantResolverDir;

fn make_ctx() -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::new_v4())
        .subject_tenant_id(Uuid::new_v4())
        .build()
        .expect("test ctx")
}

/// `root` ← `parent` ← `child`; the tenants in `self_managed` are isolation
/// barriers.
fn mock(child: Uuid, parent: Uuid, root: Uuid, self_managed: &[Uuid]) -> Arc<MockTenantResolver> {
    let tenant = |id: Uuid, name: &str| {
        TenantInfo::new(TenantId(id), name, TenantStatus::Active)
            .with_self_managed(self_managed.contains(&id))
    };
    Arc::new(MockTenantResolver::with_tenants(vec![
        tenant(root, "root"),
        tenant(parent, "parent").with_parent_id(TenantId(root)),
        tenant(child, "child").with_parent_id(TenantId(parent)),
    ]))
}

fn dir(resolver: Arc<dyn TenantResolverApi>) -> TenantResolverDir {
    TenantResolverDir::new(resolver, Arc::new(NoopMetrics), 60)
}

#[tokio::test]
async fn chain_includes_self_then_ancestors() {
    let (child, parent, root) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let dir = dir(mock(child, parent, root, &[]));

    let chain = dir
        .ancestor_chain(&make_ctx(), DomainTenantId(child))
        .await
        .expect("ancestor_chain");

    assert_eq!(chain, vec![child, parent, root]);
}

#[tokio::test]
async fn cache_hit_avoids_second_call() {
    let (child, parent, root) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let mock = mock(child, parent, root, &[]);
    let dir = dir(Arc::clone(&mock) as _);
    let ctx = make_ctx();

    dir.ancestor_chain(&ctx, DomainTenantId(child))
        .await
        .expect("first call");
    dir.ancestor_chain(&ctx, DomainTenantId(child))
        .await
        .expect("second call");

    assert_eq!(
        mock.calls(Operation::GetAncestors),
        1,
        "client should be called only once within TTL"
    );
}

// `shared` secrets inherit through self-managed (isolation-barrier)
// boundaries by design, so the ancestor chain must be requested with barriers
// ignored — read access is the PDP's decision, not the chain's. With barriers
// respected, a self-managed child and parent would cut the chain at `child`.
#[tokio::test]
async fn ancestor_chain_requests_barrier_ignoring_mode() {
    let (child, parent, root) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let dir = dir(mock(child, parent, root, &[child, parent]));

    let chain = dir
        .ancestor_chain(&make_ctx(), DomainTenantId(child))
        .await
        .expect("ancestor_chain");

    assert_eq!(
        chain,
        vec![child, parent, root],
        "walk-up must request the full, barrier-ignoring ancestor chain"
    );
}

#[tokio::test]
async fn resolver_failure_is_service_unavailable_and_not_cached() {
    let (child, parent, root) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let mock = mock(child, parent, root, &[]);
    mock.fail_call(
        Operation::GetAncestors,
        1,
        CanonicalError::internal("boom").create(),
    );
    let dir = dir(Arc::clone(&mock) as _);

    let err = dir
        .ancestor_chain(&make_ctx(), DomainTenantId(child))
        .await
        .expect_err("resolver failure");
    assert!(
        matches!(err, DomainError::ServiceUnavailable { .. }),
        "{err:?}"
    );

    let chain = dir
        .ancestor_chain(&make_ctx(), DomainTenantId(child))
        .await
        .expect("the failure was not cached");
    assert_eq!(chain, vec![child, parent, root]);
    assert_eq!(mock.calls(Operation::GetAncestors), 2);
}

/// No tenant resolver in the hub: the read fails as `ServiceUnavailable`.
#[tokio::test]
async fn missing_resolver_is_service_unavailable() {
    let hub = Arc::new(ClientHub::new());
    let dir = dir(Arc::new(HubTenantResolver::new(&hub)));

    let err = dir
        .ancestor_chain(&make_ctx(), DomainTenantId(Uuid::new_v4()))
        .await
        .expect_err("no resolver registered");

    assert!(
        matches!(err, DomainError::ServiceUnavailable { .. }),
        "{err:?}"
    );
}
