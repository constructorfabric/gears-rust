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
    TenantResolverDir::new(resolver, Arc::new(NoopMetrics))
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn chain_includes_self_then_ancestors() {
    let (child, parent, root) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let dir = dir(mock(child, parent, root, &[]));

    let chain = dir
        .ancestor_chain(&make_ctx(), DomainTenantId(child))
        .await
        .expect("ancestor_chain");

    assert_eq!(chain.ids, vec![child, parent, root]);
    assert_eq!(
        chain.visible_len, 3,
        "no barrier: the whole chain is visible"
    );
}

#[tokio::test]
async fn every_call_reads_tenant_resolver() {
    let child = Uuid::new_v4();
    let mock = mock(child, Uuid::new_v4(), Uuid::new_v4(), &[]);
    let dir = dir(Arc::clone(&mock) as _);
    let ctx = make_ctx();

    for _ in 0..2 {
        dir.ancestor_chain(&ctx, DomainTenantId(child))
            .await
            .expect("ancestor chain");
    }

    assert_eq!(
        mock.calls(Operation::GetAncestors),
        2,
        "the adapter keeps no cache"
    );
}

// `shared` secrets inherit through self-managed (isolation-barrier)
// boundaries by design, so the ancestor chain must be requested with barriers
// ignored — read access is the PDP's decision, not the chain's. With barriers
// respected, a self-managed child would get no ancestors at all.
#[tokio::test]
async fn ancestor_chain_requests_barrier_ignoring_mode() {
    let (child, parent, root) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let dir = dir(mock(child, parent, root, &[child, parent]));

    let chain = dir
        .ancestor_chain(&make_ctx(), DomainTenantId(child))
        .await
        .expect("ancestor_chain");

    assert_eq!(
        chain.ids,
        vec![child, parent, root],
        "walk-up must request the full, barrier-ignoring ancestor chain"
    );
}

// A row behind an isolation barrier still holds its reference under the
// creator's hierarchy, so the downward check asks with barriers ignored:
// `root` is an ancestor of `child` only across the self-managed `parent`.
#[tokio::test]
async fn is_ancestor_requests_barrier_ignoring_mode() {
    let (child, parent, root) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let dir = dir(mock(child, parent, root, &[parent]));

    let across_barrier = dir
        .is_ancestor(&make_ctx(), DomainTenantId(root), DomainTenantId(child))
        .await
        .expect("is_ancestor");

    assert!(across_barrier, "the barrier-only ancestor is found");
}

#[tokio::test]
async fn is_ancestor_of_an_unknown_tenant_is_false() {
    let (child, parent, root) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let dir = dir(mock(child, parent, root, &[]));

    let is = dir
        .is_ancestor(
            &make_ctx(),
            DomainTenantId(root),
            DomainTenantId(Uuid::new_v4()),
        )
        .await
        .expect("a tenant NotFound is not an error");

    assert!(!is);
}

#[tokio::test]
async fn is_ancestor_other_failures_are_service_unavailable() {
    let (child, parent, root) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let mock = mock(child, parent, root, &[]);
    mock.fail(
        Operation::IsAncestor,
        CanonicalError::internal("boom").create(),
    );
    let dir = dir(mock);

    let err = dir
        .is_ancestor(&make_ctx(), DomainTenantId(root), DomainTenantId(parent))
        .await
        .expect_err("internal error");

    assert!(
        matches!(err, DomainError::ServiceUnavailable { .. }),
        "{err:?}"
    );
}

#[tokio::test]
async fn ancestor_chain_failure_is_service_unavailable() {
    let (child, parent, root) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let mock = mock(child, parent, root, &[]);
    mock.fail(
        Operation::GetAncestors,
        CanonicalError::internal("boom").create(),
    );
    let dir = dir(mock);

    let err = dir
        .ancestor_chain(&make_ctx(), DomainTenantId(child))
        .await
        .expect_err("internal error");

    assert!(
        matches!(err, DomainError::ServiceUnavailable { .. }),
        "{err:?}"
    );
}

/// No tenant resolver in the hub: both reads fail as `ServiceUnavailable`.
#[tokio::test]
async fn missing_resolver_is_service_unavailable() {
    let hub = Arc::new(ClientHub::new());
    let dir = dir(Arc::new(HubTenantResolver::new(&hub)));
    let (a, b) = (
        DomainTenantId(Uuid::new_v4()),
        DomainTenantId(Uuid::new_v4()),
    );

    let err = dir
        .ancestor_chain(&make_ctx(), a)
        .await
        .expect_err("no resolver registered");
    assert!(
        matches!(err, DomainError::ServiceUnavailable { .. }),
        "{err:?}"
    );

    let err = dir
        .is_ancestor(&make_ctx(), a, b)
        .await
        .expect_err("no resolver registered");
    assert!(
        matches!(err, DomainError::ServiceUnavailable { .. }),
        "{err:?}"
    );
}

/// `visible_len` is the barrier-respecting prefix of the chain (the examples of
/// the tenant-resolver README), computed from the one barrier-ignoring answer.
async fn visible_len_with_barriers(
    self_managed: impl FnOnce(Uuid, Uuid, Uuid) -> Vec<Uuid>,
) -> (usize, usize) {
    let (child, parent, root) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let mock = mock(child, parent, root, &self_managed(child, parent, root));
    let dir = dir(Arc::clone(&mock) as _);
    let chain = dir
        .ancestor_chain(&make_ctx(), DomainTenantId(child))
        .await
        .expect("ancestor_chain");
    assert_eq!(
        chain.ids,
        vec![child, parent, root],
        "the walk is never cut"
    );
    assert_eq!(
        mock.calls(Operation::GetAncestors),
        1,
        "one call serves both views"
    );
    (chain.visible_len, chain.ids.len())
}

#[tokio::test]
async fn visible_len_is_one_for_a_self_managed_caller() {
    let (visible, total) = visible_len_with_barriers(|child, _, _| vec![child]).await;
    assert_eq!((visible, total), (1, 3));
}

#[tokio::test]
async fn visible_len_includes_the_first_barrier_and_stops() {
    // The parent is a barrier: the caller sees itself and the barrier, not
    // what lies above it. A barrier higher up changes nothing.
    let (visible, total) = visible_len_with_barriers(|_, parent, root| vec![parent, root]).await;
    assert_eq!((visible, total), (2, 3));
}

#[tokio::test]
async fn visible_len_with_a_barrier_at_the_root_is_the_whole_chain() {
    let (visible, total) = visible_len_with_barriers(|_, _, root| vec![root]).await;
    assert_eq!((visible, total), (3, 3));
}

#[tokio::test]
async fn visible_len_without_barriers_is_the_whole_chain() {
    let (visible, total) = visible_len_with_barriers(|_, _, _| Vec::new()).await;
    assert_eq!((visible, total), (3, 3));
}
