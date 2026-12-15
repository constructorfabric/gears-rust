//! Tests for the hub-backed tenant hierarchy.
//!
//! The resolver answers in its own shape and the walk needs another: parents
//! come back nearest-first and the chain wants root-first, descendants come
//! back in pre-order pages and the impact walk wants them level by level. What
//! is pinned here is that reshaping, the barrier mode of each question, the one
//! question answered without a call at all, and that an unwired resolver is
//! unavailability rather than an invented tree.

use std::sync::Arc;

use async_trait::async_trait;
use tenant_resolver_sdk::testing::{MockTenantResolver, Operation};
use tenant_resolver_sdk::{
    GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions, GetDescendantsPage,
    GetRootTenantOptions, GetRootTenantResponse, GetTenantOptions, GetTenantResponse,
    GetTenantsRequest, GetTenantsResponse, IsAncestorOptions, IsAncestorResponse, TenantId,
    TenantInfo, TenantRef, TenantResolverApi, TenantStatus,
};
use toolkit::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

use super::HubTenantHierarchy;
use crate::domain::error::DomainError;
use crate::domain::resolution::TenantHierarchy;

/// An active tenant `id` under `parent`.
fn tenant(id: Uuid, parent: Option<Uuid>) -> TenantInfo {
    let info = TenantInfo::new(TenantId(id), "a tenant", TenantStatus::Active);
    match parent {
        Some(parent) => info.with_parent_id(TenantId(parent)),
        None => info,
    }
}

/// An id that sorts by `n`: the resolver orders siblings by id.
fn id(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

/// The hierarchy over a hub holding `resolver`, and the hub (kept alive by the
/// caller).
fn over(resolver: Arc<dyn TenantResolverApi>) -> (HubTenantHierarchy, Arc<ClientHub>) {
    let hub = Arc::new(ClientHub::new());
    hub.register::<dyn TenantResolverApi>(resolver);
    (HubTenantHierarchy::new(&hub), hub)
}

/// The hierarchy over a mock of `tenants`, with the mock.
fn over_tree(
    tenants: Vec<TenantInfo>,
) -> (HubTenantHierarchy, Arc<MockTenantResolver>, Arc<ClientHub>) {
    let mock = Arc::new(MockTenantResolver::with_tenants(tenants));
    let (hierarchy, hub) = over(mock.clone());
    (hierarchy, mock, hub)
}

#[tokio::test]
async fn the_chain_is_turned_root_first_and_ends_at_the_tenant_itself() {
    // The resolver answers nearest parent first; effective-value resolution
    // walks the other way, applying the root's value before anything nearer.
    // The requested tenant is not in the resolver's answer and has to be the
    // last element, or its own override would never be considered.
    let (root, middle, leaf) = (id(1), id(2), id(3));
    let (hierarchy, _, _hub) = over_tree(vec![
        tenant(root, None),
        tenant(middle, Some(root)),
        tenant(leaf, Some(middle)),
    ]);

    assert_eq!(
        hierarchy.chain(leaf).await.expect("a chain"),
        vec![root, middle, leaf]
    );
}

#[tokio::test]
async fn the_chain_walks_through_a_barrier() {
    // Runtime resolution walks the whole chain: a standalone tenant still
    // inherits the platform's defaults.
    let (root, standalone, leaf) = (id(1), id(2), id(3));
    let (hierarchy, _, _hub) = over_tree(vec![
        tenant(root, None),
        tenant(standalone, Some(root)).with_self_managed(true),
        tenant(leaf, Some(standalone)),
    ]);

    assert_eq!(
        hierarchy.chain(leaf).await.expect("a chain"),
        vec![root, standalone, leaf]
    );
}

#[tokio::test]
async fn the_chain_of_the_root_is_the_root_alone() {
    let root = id(1);
    let (hierarchy, _, _hub) = over_tree(vec![tenant(root, None)]);
    assert_eq!(hierarchy.chain(root).await.expect("a chain"), vec![root]);
}

#[tokio::test]
async fn a_tenant_is_within_its_own_subtree_without_asking_anyone() {
    // The commonest question of the write path, and the resolver has nothing
    // to add to it.
    let tenant_id = id(1);
    let (hierarchy, resolver, _hub) = over_tree(vec![tenant(tenant_id, None)]);

    assert!(
        hierarchy
            .is_within_subtree(tenant_id, tenant_id)
            .await
            .expect("an answer")
    );
    assert_eq!(resolver.total_calls(), 0);
}

#[tokio::test]
async fn a_different_tenant_is_referred_to_the_resolver() {
    let (root, child, other) = (id(1), id(2), id(3));
    let (hierarchy, resolver, _hub) = over_tree(vec![
        tenant(root, None),
        tenant(child, Some(root)),
        tenant(other, Some(root)),
    ]);
    assert!(
        hierarchy
            .is_within_subtree(root, child)
            .await
            .expect("an answer")
    );
    assert_eq!(resolver.calls(Operation::IsAncestor), 1);

    assert!(
        !hierarchy
            .is_within_subtree(child, other)
            .await
            .expect("an answer")
    );
}

#[tokio::test]
async fn administration_from_above_cannot_reach_past_a_barrier() {
    let (root, standalone, leaf) = (id(1), id(2), id(3));
    let (hierarchy, _, _hub) = over_tree(vec![
        tenant(root, None),
        tenant(standalone, Some(root)).with_self_managed(true),
        tenant(leaf, Some(standalone)),
    ]);

    assert!(
        !hierarchy
            .is_within_subtree(root, leaf)
            .await
            .expect("an answer")
    );
    assert!(
        hierarchy
            .is_within_subtree(standalone, leaf)
            .await
            .expect("an answer")
    );
}

#[tokio::test]
async fn a_barrier_is_the_resolvers_self_managed_flag() {
    let (root, standalone) = (id(1), id(2));
    let (hierarchy, _, _hub) = over_tree(vec![
        tenant(root, None),
        tenant(standalone, Some(root)).with_self_managed(true),
    ]);
    assert!(
        hierarchy
            .is_standalone(standalone)
            .await
            .expect("an answer")
    );
    assert!(!hierarchy.is_standalone(root).await.expect("an answer"));
}

#[tokio::test]
async fn the_descendants_are_the_set_the_resolver_answers_in_breadth_first_order() {
    let (parent, a, b) = (id(1), id(2), id(3));
    let (hierarchy, _, _hub) = over_tree(vec![
        tenant(parent, None),
        tenant(a, Some(parent)),
        tenant(b, Some(a)),
    ]);

    let (order, truncated) = hierarchy
        .descendants_bfs(parent, 100)
        .await
        .expect("descendants");
    assert_eq!(order, vec![a, b]);
    assert!(!truncated, "well within the budget and the ceiling");
}

#[tokio::test]
async fn the_walk_keeps_the_link_each_descendant_was_reached_through() {
    // A walk over the whole subtree reads every descendant's chain off the
    // links, instead of asking the resolver again per node: one request for
    // the subtree, and the chains are the links'.
    let (parent, a, b, a_child) = (id(1), id(2), id(3), id(4));
    let (hierarchy, resolver, _hub) = over_tree(vec![
        tenant(parent, None),
        tenant(a_child, Some(a)),
        tenant(b, Some(parent)),
        tenant(a, Some(parent)),
    ]);

    let subtree = hierarchy.subtree(parent, 100).await.expect("subtree");
    assert_eq!(subtree.order, vec![a, b, a_child]);
    assert_eq!(
        subtree.parent,
        std::collections::HashMap::from([(b, parent), (a, parent), (a_child, a)])
    );
    assert_eq!(subtree.path_from(parent, a_child), vec![parent, a, a_child]);
    assert!(!subtree.truncated);
    assert_eq!(
        resolver.total_calls(),
        1,
        "one request for the whole subtree"
    );
}

#[tokio::test]
async fn the_breadth_first_walk_is_rebuilt_from_the_parent_links() {
    // The impact report shows the nearest affected scopes first, so the
    // pre-order the resolver answers has to be re-ordered level by level.
    // Depth-first order would put one deep branch ahead of every direct child.
    let (root, a, b, a_child, b_child) = (id(1), id(2), id(3), id(4), id(5));
    let (hierarchy, _, _hub) = over_tree(vec![
        tenant(root, None),
        tenant(a_child, Some(a)),
        tenant(a, Some(root)),
        tenant(b_child, Some(b)),
        tenant(b, Some(root)),
    ]);

    let (order, truncated) = hierarchy
        .descendants_bfs(root, 100)
        .await
        .expect("a walk order");
    assert!(!truncated);
    assert_eq!(order, vec![a, b, a_child, b_child]);
}

#[tokio::test]
async fn the_walk_reads_every_page_of_the_subtree() {
    // The resolver pages its answer; the walk needs the whole subtree, so it
    // reads every page and walks the same tree as from one page.
    let (root, a, b, a_child, b_child) = (id(1), id(2), id(3), id(4), id(5));
    let tenants = vec![
        tenant(root, None),
        tenant(a, Some(root)),
        tenant(b, Some(root)),
        tenant(a_child, Some(a)),
        tenant(b_child, Some(b)),
    ];
    let (hierarchy, resolver, _hub) = over_tree(tenants);
    resolver.set_page_size(2);

    let subtree = hierarchy.subtree(root, 100).await.expect("subtree");
    assert_eq!(subtree.order, vec![a, b, a_child, b_child]);
    assert!(!subtree.truncated);
    assert_eq!(resolver.calls(Operation::GetDescendants), 2);
}

#[tokio::test]
async fn a_failure_on_a_later_page_is_unavailable_not_a_smaller_subtree() {
    let (root, a, b) = (id(1), id(2), id(3));
    let (hierarchy, resolver, _hub) = over_tree(vec![
        tenant(root, None),
        tenant(a, Some(root)),
        tenant(b, Some(root)),
    ]);
    resolver.set_page_size(1);
    resolver.fail_call(
        Operation::GetDescendants,
        2,
        CanonicalError::service_unavailable().create(),
    );

    assert!(matches!(
        hierarchy.subtree(root, 100).await,
        Err(DomainError::Unavailable { .. })
    ));
}

#[tokio::test]
async fn the_walk_stops_at_its_budget_and_says_so() {
    let (root, a, b) = (id(1), id(2), id(3));
    let (hierarchy, _, _hub) = over_tree(vec![
        tenant(root, None),
        tenant(a, Some(root)),
        tenant(b, Some(root)),
    ]);

    let (order, truncated) = hierarchy
        .descendants_bfs(root, 1)
        .await
        .expect("a walk order");
    assert_eq!(order, vec![a]);
    assert!(truncated, "the report reads as `at least this many`");
}

#[tokio::test]
async fn the_walk_stops_at_a_barrier() {
    // Administration stops at a barrier: a standalone tenant and what lies
    // under it are not in the walk.
    let (root, a, standalone, under) = (id(1), id(2), id(3), id(4));
    let (hierarchy, _, _hub) = over_tree(vec![
        tenant(root, None),
        tenant(a, Some(root)),
        tenant(standalone, Some(root)).with_self_managed(true),
        tenant(under, Some(standalone)),
    ]);

    let (order, truncated) = hierarchy
        .descendants_bfs(root, 100)
        .await
        .expect("a walk order");
    assert_eq!(order, vec![a]);
    assert!(!truncated);
}

/// A chain of `levels` tenants under `root`, each the child of the previous.
fn deep_chain(root: Uuid, levels: u32) -> Vec<TenantInfo> {
    let mut tenants = vec![tenant(root, None)];
    let mut parent = root;
    for level in 0..levels {
        let next = id(1_000 + u128::from(level));
        tenants.push(tenant(next, Some(parent)));
        parent = next;
    }
    tenants
}

#[tokio::test]
async fn the_resolver_is_asked_for_a_bounded_depth_and_the_ceiling_marks_truncation() {
    // The request carries the depth ceiling, and a node found at the ceiling
    // may have children below it, so the walk says it was cut.
    let root = id(1);
    let (hierarchy, _, _hub) = over_tree(deep_chain(root, super::SUBTREE_DEPTH_CEILING + 1));

    let (order, truncated) = hierarchy
        .descendants_bfs(root, 10_000)
        .await
        .expect("a walk order");
    assert_eq!(
        order.len(),
        super::SUBTREE_DEPTH_CEILING as usize,
        "the request itself is bounded: the level below the ceiling is not answered"
    );
    assert!(truncated, "a node at the ceiling may hide children");

    // A tree shallower than the ceiling is whole, and says so.
    let (hierarchy, _, _hub) = over_tree(deep_chain(root, 1));
    let (_, truncated) = hierarchy
        .descendants_bfs(root, 10_000)
        .await
        .expect("a walk order");
    assert!(!truncated);
}

#[tokio::test]
async fn the_walk_asks_for_live_tenants_only_and_skips_a_deleted_one() {
    // A soft-deleted tenant is kept for its retention window, is neither
    // administered nor read, and used to count against the subtree budget: a
    // stand whose suites delete the tenants they create refused every search
    // at platform scope once their tombstones passed the budget. The request
    // names the live statuses, so the resolver leaves the tombstones out, and
    // a tenant reachable only through one is not reached.
    let (root, live, suspended, deleted, under_deleted) = (id(1), id(2), id(3), id(4), id(5));
    let (hierarchy, _, _hub) = over_tree(vec![
        tenant(root, None),
        tenant(live, Some(root)),
        TenantInfo::new(TenantId(suspended), "a tenant", TenantStatus::Suspended)
            .with_parent_id(TenantId(root)),
        TenantInfo::new(TenantId(deleted), "a tenant", TenantStatus::Deleted)
            .with_parent_id(TenantId(root)),
        tenant(under_deleted, Some(deleted)),
    ]);

    let (order, truncated) = hierarchy
        .descendants_bfs(root, 2)
        .await
        .expect("a walk order");
    assert_eq!(
        order,
        vec![live, suspended],
        "a suspended tenant is live, a deleted one is not"
    );
    assert!(
        !truncated,
        "two live tenants fit a budget of two: a tombstone is not in the answer, so not in the count"
    );
}

#[tokio::test]
async fn a_tenant_the_resolver_does_not_know_is_absent_not_unavailable() {
    // The two are read differently upstream: absence is the caller's problem,
    // unavailability is the platform's.
    let (hierarchy, _, _hub) = over_tree(Vec::new());
    assert!(matches!(
        hierarchy.chain(Uuid::new_v4()).await,
        Err(DomainError::NotFound { .. })
    ));
    assert!(matches!(
        hierarchy.descendants_bfs(Uuid::new_v4(), 10).await,
        Err(DomainError::NotFound { .. })
    ));
}

#[tokio::test]
async fn an_unwired_resolver_is_unavailable_on_every_question() {
    // The resolver is wired after init, so until it is there the hierarchy has
    // nothing to answer from — and must say so rather than assume a flat tree,
    // which would make every tenant its own root.
    let hub = Arc::new(ClientHub::new());
    let hierarchy = HubTenantHierarchy::new(&hub);
    let tenant = Uuid::new_v4();
    let refusals = [
        hierarchy.chain(tenant).await.err(),
        hierarchy
            .is_within_subtree(tenant, Uuid::new_v4())
            .await
            .err(),
        hierarchy.is_standalone(tenant).await.err(),
        hierarchy.descendants_bfs(tenant, 10).await.err(),
    ];
    for refusal in refusals {
        match refusal.expect("an unwired resolver refuses") {
            DomainError::Unavailable { detail } => {
                assert!(detail.contains("tenant resolver"), "got `{detail}`");
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }
}

/// A resolver answering `get_descendants` with a fixed, malformed page: the
/// mock keeps the hierarchy well formed, so links naming a child under two
/// parents or a pair naming each other need this specialized double.
struct MalformedDescendants {
    descendants: Vec<TenantRef>,
}

#[async_trait]
impl TenantResolverApi for MalformedDescendants {
    async fn get_tenant(
        &self,
        _ctx: PlatformSecurityContext,
        _id: TenantId,
        _options: GetTenantOptions,
    ) -> Result<GetTenantResponse, CanonicalError> {
        unreachable!("not exercised")
    }

    async fn get_root_tenant(
        &self,
        _ctx: PlatformSecurityContext,
        _options: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError> {
        unreachable!("not exercised")
    }

    async fn get_tenants(
        &self,
        _ctx: PlatformSecurityContext,
        _req: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError> {
        unreachable!("not exercised")
    }

    async fn get_ancestors(
        &self,
        _ctx: PlatformSecurityContext,
        _id: TenantId,
        _options: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        unreachable!("not exercised")
    }

    async fn get_descendants(
        &self,
        _ctx: PlatformSecurityContext,
        id: TenantId,
        _options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        Ok(GetDescendantsPage::new(
            TenantRef::new(id, TenantStatus::Active),
            self.descendants.clone(),
            None,
        ))
    }

    async fn is_ancestor(
        &self,
        _ctx: PlatformSecurityContext,
        _ancestor_id: TenantId,
        _descendant_id: TenantId,
        _options: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError> {
        unreachable!("not exercised")
    }
}

#[tokio::test]
async fn a_duplicate_or_cyclic_parent_link_is_walked_once() {
    // Malformed hierarchy data — a child named under two parents, a pair
    // naming each other — must not fill the order with repeats up to the
    // budget: the walk emits distinct tenants, and a cycle is not truncation.
    let root = Uuid::new_v4();
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    let link = |child: Uuid, parent: Uuid| {
        TenantRef::new(TenantId(child), TenantStatus::Active).with_parent_id(TenantId(parent))
    };
    let (hierarchy, _hub) = over(Arc::new(MalformedDescendants {
        descendants: vec![link(a, root), link(b, a), link(a, b), link(b, root)],
    }));

    let (order, truncated) = hierarchy
        .descendants_bfs(root, 100)
        .await
        .expect("descendants");
    assert_eq!(order, vec![a, b], "each tenant once, nearest level first");
    assert!(
        !truncated,
        "two distinct tenants are well within the budget"
    );
}
