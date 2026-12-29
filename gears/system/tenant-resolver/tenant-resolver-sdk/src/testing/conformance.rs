//! Conformance suite of [`TenantResolverPluginBackend`].
//!
//! Every plugin runs [`common`]; plugins that hold a hierarchy also run
//! [`hierarchy`]. Each takes a builder that turns a list of tenants into a
//! backend holding exactly those tenants (the plugin's own storage seeded from
//! the list), and panics with the failing scenario.
//!
//! ```ignore
//! #[tokio::test]
//! async fn conformance() {
//!     let build = |tenants| async move { Arc::new(my_plugin_from(tenants)) as Arc<dyn TenantResolverPluginBackend> };
//!     tenant_resolver_sdk::testing::conformance::common(build, None).await;
//!     tenant_resolver_sdk::testing::conformance::hierarchy(build, None).await;
//! }
//! ```

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;

use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

use crate::contract::TenantResolverPluginBackend;
use crate::error::{INVALID_CURSOR, INVALID_LIMIT, not_found_tenant_id};
use crate::models::{
    BarrierMode, GetAncestorsOptions, GetDescendantsOptions, GetRootTenantOptions,
    GetTenantOptions, GetTenantsRequest, IsAncestorOptions, TenantId, TenantInfo, TenantRef,
    TenantStatus,
};
use crate::paging::{DEFAULT_DESCENDANTS_LIMIT, DescendantsCursor, MAX_DESCENDANTS_LIMIT};

/// The root of every fixture.
pub const ROOT: TenantId = id(0x01);
/// Ids that no fixture holds.
pub const MISSING: TenantId = id(0xf1);
/// A second id that no fixture holds.
pub const MISSING_2: TenantId = id(0xf2);

// The hierarchy fixture. Siblings are listed out of id order, so a plugin that
// keeps insertion or hash order fails the order checks.
//
//   ROOT                       active
//   ├─ C   (0x10)              deleted
//   │  └─ C1 (0x11)            active
//   ├─ A   (0x20)              active
//   │  ├─ A2 (0x21)            active
//   │  └─ A1 (0x22)            suspended
//   │     └─ A1X (0x23)        active
//   └─ B   (0x30)              active, self-managed (barrier)
//      └─ B1 (0x31)            active
/// Child of the root, deleted.
pub const C: TenantId = id(0x10);
/// Child of `C`, active.
pub const C1: TenantId = id(0x11);
/// Child of the root, active.
pub const A: TenantId = id(0x20);
/// Child of `A`, active (first in id order).
pub const A2: TenantId = id(0x21);
/// Child of `A`, suspended.
pub const A1: TenantId = id(0x22);
/// Child of the suspended `A1`, active.
pub const A1X: TenantId = id(0x23);
/// Child of the root, self-managed.
pub const B: TenantId = id(0x30);
/// Child of the barrier `B`, active.
pub const B1: TenantId = id(0x31);

// The order fixture: one tree on which pre-order (50, 10, 70, 60) and id order
// (10, 50, 60, 70) differ. A child sorts before its parent, another one after
// its parent's sibling.
//
//   ROOT
//   ├─ N50 (0x50)
//   │  ├─ N10 (0x10)
//   │  └─ N70 (0x70)
//   └─ N60 (0x60)
const N10: TenantId = id(0x10);
const N50: TenantId = id(0x50);
const N60: TenantId = id(0x60);
const N70: TenantId = id(0x70);

const fn id(last: u8) -> TenantId {
    TenantId(Uuid::from_bytes([
        0, 0, 0, 0, 0, 0, 0x40, 0, 0x80, 0, 0, 0, 0, 0, 0, last,
    ]))
}

/// A tenant of a fixture, with the fixture's tenant type.
fn tenant(id: TenantId, name: &str, status: TenantStatus, tenant_type: Option<&str>) -> TenantInfo {
    let tenant = TenantInfo::new(id, name, status);
    match tenant_type {
        Some(tenant_type) => tenant.with_tenant_type(tenant_type),
        None => tenant,
    }
}

/// The tenant list of [`common`]: one root, active, of `tenant_type`.
#[must_use]
pub fn single_tenant(tenant_type: Option<&str>) -> Vec<TenantInfo> {
    vec![tenant(ROOT, "root", TenantStatus::Active, tenant_type)]
}

/// The tenant list of [`hierarchy`] (see the module source for the tree), every
/// tenant of `tenant_type`.
#[must_use]
pub fn hierarchy_tenants(tenant_type: Option<&str>) -> Vec<TenantInfo> {
    let node = |id, name: &str, status, parent| {
        tenant(id, name, status, tenant_type).with_parent_id(parent)
    };
    vec![
        tenant(ROOT, "root", TenantStatus::Active, tenant_type),
        node(A, "a", TenantStatus::Active, ROOT),
        node(B, "b", TenantStatus::Active, ROOT).with_self_managed(true),
        node(C, "c", TenantStatus::Deleted, ROOT),
        node(A1, "a1", TenantStatus::Suspended, A),
        node(A2, "a2", TenantStatus::Active, A),
        node(A1X, "a1x", TenantStatus::Active, A1),
        node(B1, "b1", TenantStatus::Active, B),
        node(C1, "c1", TenantStatus::Active, C),
    ]
}

/// The tenant list of the order fixture: parents before their children, siblings
/// out of id order. `n50_status` is the status of `N50`, every other tenant is
/// active.
fn order_tenants(tenant_type: Option<&str>, n50_status: TenantStatus) -> Vec<TenantInfo> {
    let node = |id, name: &str, status, parent| {
        tenant(id, name, status, tenant_type).with_parent_id(parent)
    };
    vec![
        tenant(ROOT, "root", TenantStatus::Active, tenant_type),
        node(N60, "n60", TenantStatus::Active, ROOT),
        node(N50, "n50", n50_status, ROOT),
        node(N70, "n70", TenantStatus::Active, N50),
        node(N10, "n10", TenantStatus::Active, N50),
    ]
}

fn ctx() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

fn ok<T>(result: Result<T, CanonicalError>, scenario: &str) -> T {
    match result {
        Ok(value) => value,
        Err(err) => panic!("{scenario}: unexpected error {err:?}"),
    }
}

fn assert_tenant_missing<T: std::fmt::Debug>(
    result: Result<T, CanonicalError>,
    missing: TenantId,
    scenario: &str,
) {
    match result {
        Err(err) => assert_eq!(
            not_found_tenant_id(&err),
            Some(missing),
            "{scenario}: expected the tenant NotFound of {missing}, got {err:?}"
        ),
        Ok(value) => panic!("{scenario}: expected NotFound of {missing}, got {value:?}"),
    }
}

fn assert_invalid<T: std::fmt::Debug>(
    result: Result<T, CanonicalError>,
    reason: &str,
    scenario: &str,
) {
    match result {
        Err(CanonicalError::InvalidArgument { ref ctx, .. }) => {
            let text = format!("{ctx:?}");
            assert!(
                text.contains(reason),
                "{scenario}: expected reason {reason}, got {ctx:?}"
            );
        }
        other => panic!("{scenario}: expected InvalidArgument {reason}, got {other:?}"),
    }
}

fn ids(tenants: &[TenantRef]) -> Vec<TenantId> {
    tenants.iter().map(|t| t.id).collect()
}

async fn descendants(
    backend: &dyn TenantResolverPluginBackend,
    id: TenantId,
    options: GetDescendantsOptions,
    scenario: &str,
) -> Vec<TenantId> {
    let page = ok(backend.get_descendants(ctx(), id, options).await, scenario);
    assert_eq!(page.tenant.id, id, "{scenario}: the page names its tenant");
    assert!(
        page.page_info.next_cursor.is_none(),
        "{scenario}: one page expected"
    );
    ids(&page.items)
}

/// Walks every page of `options` with page size `limit`, returning the pages.
async fn pages(
    backend: &dyn TenantResolverPluginBackend,
    id: TenantId,
    options: GetDescendantsOptions,
    limit: u32,
    scenario: &str,
) -> Vec<Vec<TenantId>> {
    let mut pages = Vec::new();
    let mut seen = HashSet::new();
    let mut options = options.with_limit(limit);
    loop {
        let page = ok(
            backend.get_descendants(ctx(), id, options.clone()).await,
            scenario,
        );
        assert_eq!(
            page.tenant.id, id,
            "{scenario}: every page names its tenant"
        );
        assert!(
            page.items.len() <= limit as usize,
            "{scenario}: a page holds at most `limit` tenants"
        );
        // The fixture is finite and a page with a cursor is not empty (checked
        // below), so a backend that keeps returning a cursor must repeat a tenant
        // and fails here instead of looping forever.
        for tenant in &page.items {
            assert!(
                seen.insert(tenant.id),
                "{scenario}: {} emitted twice",
                tenant.id
            );
        }
        pages.push(ids(&page.items));
        match page.page_info.next_cursor {
            Some(cursor) => {
                assert!(
                    !page.items.is_empty(),
                    "{scenario}: a page with a cursor is not empty"
                );
                options = options.with_cursor(cursor);
            }
            None => break,
        }
    }
    pages
}

/// The part of the suite every plugin passes, over [`single_tenant`].
///
/// `tenant_type` is the type every fixture tenant carries: `None` for a plugin
/// that keeps no type, the type the plugin's source requires otherwise. The
/// backend must answer it unchanged.
///
/// # Panics
///
/// When the backend answers a scenario differently from the contract.
pub async fn common<F, Fut>(build: F, tenant_type: Option<&str>)
where
    F: Fn(Vec<TenantInfo>) -> Fut,
    Fut: Future<Output = Arc<dyn TenantResolverPluginBackend>>,
{
    let tenants = single_tenant(tenant_type);
    let root = tenants[0].clone();
    let backend = build(tenants).await;
    common_lookups(backend.as_ref(), &root).await;
    common_traversals(backend.as_ref(), &root).await;
    common_is_ancestor(backend.as_ref()).await;
}

async fn common_lookups(backend: &dyn TenantResolverPluginBackend, root: &TenantInfo) {
    let got = ok(
        backend
            .get_tenant(ctx(), ROOT, GetTenantOptions::new())
            .await,
        "get_tenant(root)",
    );
    assert_eq!(&got.tenant, root, "get_tenant(root)");
    assert_tenant_missing(
        backend
            .get_tenant(ctx(), MISSING, GetTenantOptions::new())
            .await,
        MISSING,
        "get_tenant(missing)",
    );

    let got = ok(
        backend
            .get_root_tenant(ctx(), GetRootTenantOptions::new())
            .await,
        "get_root_tenant",
    );
    assert_eq!(&got.tenant, root, "get_root_tenant");

    let got = ok(
        backend
            .get_tenants(ctx(), GetTenantsRequest::new([ROOT, MISSING, ROOT]))
            .await,
        "get_tenants(root, missing, root)",
    );
    assert_eq!(
        got.tenants,
        vec![root.clone()],
        "get_tenants skips missing ids and answers each tenant once"
    );
    let got = ok(
        backend
            .get_tenants(
                ctx(),
                GetTenantsRequest::new([ROOT]).with_status([TenantStatus::Suspended]),
            )
            .await,
        "get_tenants(root, [suspended])",
    );
    assert!(
        got.tenants.is_empty(),
        "get_tenants applies the status filter"
    );
    let got = ok(
        backend
            .get_tenants(ctx(), GetTenantsRequest::new(Vec::new()))
            .await,
        "get_tenants([])",
    );
    assert!(got.tenants.is_empty(), "get_tenants([]) is empty");
}

async fn common_traversals(backend: &dyn TenantResolverPluginBackend, root: &TenantInfo) {
    for mode in [BarrierMode::Respect, BarrierMode::Ignore] {
        let got = ok(
            backend
                .get_ancestors(
                    ctx(),
                    ROOT,
                    GetAncestorsOptions::new().with_barrier_mode(mode),
                )
                .await,
            "get_ancestors(root)",
        );
        assert_eq!(
            got.tenant,
            TenantRef::from(root),
            "get_ancestors(root).tenant"
        );
        assert!(got.ancestors.is_empty(), "the root has no ancestors");
    }
    assert_tenant_missing(
        backend
            .get_ancestors(ctx(), MISSING, GetAncestorsOptions::new())
            .await,
        MISSING,
        "get_ancestors(missing)",
    );

    let page = ok(
        backend
            .get_descendants(ctx(), ROOT, GetDescendantsOptions::new())
            .await,
        "get_descendants(root)",
    );
    assert_eq!(
        page.tenant,
        TenantRef::from(root),
        "get_descendants(root).tenant"
    );
    assert!(page.items.is_empty(), "a single tenant has no descendants");
    assert!(
        page.page_info.next_cursor.is_none(),
        "a single page has no cursor"
    );
    assert_tenant_missing(
        backend
            .get_descendants(ctx(), MISSING, GetDescendantsOptions::new())
            .await,
        MISSING,
        "get_descendants(missing)",
    );
    assert_invalid(
        backend
            .get_descendants(ctx(), ROOT, GetDescendantsOptions::new().with_limit(0))
            .await,
        INVALID_LIMIT,
        "get_descendants(limit 0)",
    );
    assert_invalid(
        backend
            .get_descendants(
                ctx(),
                ROOT,
                GetDescendantsOptions::new().with_limit(MAX_DESCENDANTS_LIMIT + 1),
            )
            .await,
        INVALID_LIMIT,
        "get_descendants(limit above the maximum)",
    );
    assert_invalid(
        backend
            .get_descendants(
                ctx(),
                ROOT,
                GetDescendantsOptions::new().with_cursor(DescendantsCursor::from_token("garbage")),
            )
            .await,
        INVALID_CURSOR,
        "get_descendants(garbage cursor)",
    );
}

async fn common_is_ancestor(backend: &dyn TenantResolverPluginBackend) {
    let got = ok(
        backend
            .is_ancestor(ctx(), ROOT, ROOT, IsAncestorOptions::new())
            .await,
        "is_ancestor(root, root)",
    );
    assert!(!got.is_ancestor, "a tenant is not its own ancestor");
    assert_tenant_missing(
        backend
            .is_ancestor(ctx(), ROOT, MISSING, IsAncestorOptions::new())
            .await,
        MISSING,
        "is_ancestor(root, missing)",
    );
    assert_tenant_missing(
        backend
            .is_ancestor(ctx(), MISSING, ROOT, IsAncestorOptions::new())
            .await,
        MISSING,
        "is_ancestor(missing, root)",
    );
    assert_tenant_missing(
        backend
            .is_ancestor(ctx(), MISSING, MISSING_2, IsAncestorOptions::new())
            .await,
        MISSING,
        "is_ancestor(missing, missing 2) reports the ancestor",
    );
}

/// The part of the suite multi-node plugins pass, over [`hierarchy_tenants`]
/// and trees derived for single scenarios.
///
/// `tenant_type` as in [`common`].
///
/// # Panics
///
/// When the backend answers a scenario differently from the contract.
pub async fn hierarchy<F, Fut>(build: F, tenant_type: Option<&str>)
where
    F: Fn(Vec<TenantInfo>) -> Fut,
    Fut: Future<Output = Arc<dyn TenantResolverPluginBackend>>,
{
    let tenants = hierarchy_tenants(tenant_type);
    let backend = build(tenants.clone()).await;
    hierarchy_lookups(backend.as_ref(), &tenants).await;
    hierarchy_ancestors(backend.as_ref(), &tenants).await;
    hierarchy_is_ancestor(backend.as_ref()).await;
    hierarchy_descendants(backend.as_ref()).await;
    hierarchy_paging(&build, backend.as_ref(), &tenants).await;
    hierarchy_order(&build, tenant_type).await;
}

fn refs(tenants: &[TenantInfo], list: &[TenantId]) -> Vec<TenantRef> {
    let by_id: HashMap<TenantId, &TenantInfo> = tenants.iter().map(|t| (t.id, t)).collect();
    list.iter().map(|id| TenantRef::from(by_id[id])).collect()
}

fn respect() -> GetDescendantsOptions {
    GetDescendantsOptions::new()
}

fn ignore() -> GetDescendantsOptions {
    GetDescendantsOptions::new().with_barrier_mode(BarrierMode::Ignore)
}

async fn hierarchy_lookups(backend: &dyn TenantResolverPluginBackend, tenants: &[TenantInfo]) {
    // get_tenant keeps every field.
    for tenant in tenants {
        let got = ok(
            backend
                .get_tenant(ctx(), tenant.id, GetTenantOptions::new())
                .await,
            "get_tenant",
        );
        assert_eq!(&got.tenant, tenant, "get_tenant({})", tenant.name);
    }
    let got = ok(
        backend
            .get_root_tenant(ctx(), GetRootTenantOptions::new())
            .await,
        "get_root_tenant",
    );
    assert_eq!(got.tenant.id, ROOT, "get_root_tenant");

    // get_tenants: status filter, missing and repeated ids.
    let got = ok(
        backend
            .get_tenants(
                ctx(),
                GetTenantsRequest::new([A, B1, MISSING, A, A1]).with_status([TenantStatus::Active]),
            )
            .await,
        "get_tenants",
    );
    let mut got_ids: Vec<TenantId> = got.tenants.iter().map(|t| t.id).collect();
    got_ids.sort();
    assert_eq!(
        got_ids,
        vec![A, B1],
        "get_tenants([a, b1, missing, a, a1], [active])"
    );
}

async fn hierarchy_ancestors(backend: &dyn TenantResolverPluginBackend, tenants: &[TenantInfo]) {
    // get_ancestors: the chain, barriers both ways.
    let chain = |id, mode| async move {
        let got = ok(
            backend
                .get_ancestors(
                    ctx(),
                    id,
                    GetAncestorsOptions::new().with_barrier_mode(mode),
                )
                .await,
            "get_ancestors",
        );
        assert_eq!(got.tenant.id, id, "get_ancestors names its tenant");
        got.ancestors
    };
    assert_eq!(
        chain(A1X, BarrierMode::Respect).await,
        refs(tenants, &[A1, A, ROOT]),
        "ancestors of a1x"
    );
    assert_eq!(
        chain(B1, BarrierMode::Respect).await,
        refs(tenants, &[B]),
        "ancestors of b1 stop at the barrier b"
    );
    assert_eq!(
        chain(B1, BarrierMode::Ignore).await,
        refs(tenants, &[B, ROOT]),
        "ancestors of b1, barriers ignored"
    );
    assert!(
        chain(B, BarrierMode::Respect).await.is_empty(),
        "a barrier sees no ancestors"
    );
    assert_eq!(
        chain(B, BarrierMode::Ignore).await,
        refs(tenants, &[ROOT]),
        "ancestors of b, barriers ignored"
    );
}

async fn hierarchy_is_ancestor(backend: &dyn TenantResolverPluginBackend) {
    // is_ancestor.
    let is_ancestor = |ancestor, descendant, mode| async move {
        ok(
            backend
                .is_ancestor(
                    ctx(),
                    ancestor,
                    descendant,
                    IsAncestorOptions::new().with_barrier_mode(mode),
                )
                .await,
            "is_ancestor",
        )
        .is_ancestor
    };
    for (ancestor, descendant, mode, expected, scenario) in [
        (ROOT, A1X, BarrierMode::Respect, true, "root of a1x"),
        (A, A1X, BarrierMode::Respect, true, "a of a1x"),
        (A1X, A, BarrierMode::Respect, false, "a1x of a"),
        (
            A,
            B1,
            BarrierMode::Ignore,
            false,
            "a of b1 (another branch)",
        ),
        (B, B1, BarrierMode::Respect, true, "barrier b of its child"),
        (
            ROOT,
            B1,
            BarrierMode::Respect,
            false,
            "root of b1 across the barrier",
        ),
        (
            ROOT,
            B1,
            BarrierMode::Ignore,
            true,
            "root of b1, barriers ignored",
        ),
        (
            ROOT,
            B,
            BarrierMode::Respect,
            false,
            "root of the barrier b",
        ),
        (
            ROOT,
            B,
            BarrierMode::Ignore,
            true,
            "root of b, barriers ignored",
        ),
    ] {
        assert_eq!(
            is_ancestor(ancestor, descendant, mode).await,
            expected,
            "is_ancestor: {scenario}"
        );
    }
    assert_tenant_missing(
        backend
            .is_ancestor(ctx(), MISSING, A, IsAncestorOptions::new())
            .await,
        MISSING,
        "is_ancestor(missing, a)",
    );
    assert_tenant_missing(
        backend
            .is_ancestor(ctx(), A, MISSING, IsAncestorOptions::new())
            .await,
        MISSING,
        "is_ancestor(a, missing)",
    );
}

async fn hierarchy_descendants(backend: &dyn TenantResolverPluginBackend) {
    // get_descendants: order, barriers, status as an emission predicate, depth.
    assert_eq!(
        descendants(backend, ROOT, respect(), "descendants of root").await,
        vec![C, C1, A, A2, A1, A1X],
        "pre-order with siblings by id, the barrier b left out"
    );
    assert_eq!(
        descendants(backend, ROOT, ignore(), "descendants of root, ignore").await,
        vec![C, C1, A, A2, A1, A1X, B, B1],
        "pre-order with siblings by id, barriers ignored"
    );
    assert_eq!(
        descendants(
            backend,
            ROOT,
            respect().with_status([TenantStatus::Active]),
            "active descendants"
        )
        .await,
        vec![C1, A, A2, A1X],
        "the status filter selects what is emitted, not what is walked"
    );
    assert_eq!(
        descendants(
            backend,
            A1,
            respect().with_status([TenantStatus::Active]),
            "active descendants of a1"
        )
        .await,
        vec![A1X],
        "the status filter does not apply to the starting tenant"
    );
    assert_eq!(
        descendants(backend, ROOT, respect().with_max_depth(1), "depth 1").await,
        vec![C, A],
        "max_depth 1"
    );
    assert_eq!(
        descendants(backend, ROOT, ignore().with_max_depth(1), "depth 1, ignore").await,
        vec![C, A, B],
        "max_depth 1, barriers ignored"
    );
    assert_eq!(
        descendants(backend, B, respect(), "descendants of the barrier b").await,
        vec![B1],
        "a barrier's own subtree is visible from it"
    );
    assert!(
        descendants(backend, A1X, respect(), "descendants of a leaf")
            .await
            .is_empty(),
        "a leaf has no descendants"
    );
}

async fn hierarchy_paging<F, Fut>(
    build: &F,
    backend: &dyn TenantResolverPluginBackend,
    tenants: &[TenantInfo],
) where
    F: Fn(Vec<TenantInfo>) -> Fut,
    Fut: Future<Output = Arc<dyn TenantResolverPluginBackend>>,
{
    // Paging.
    assert_eq!(
        pages(backend, ROOT, respect(), 1, "limit 1").await,
        vec![vec![C], vec![C1], vec![A], vec![A2], vec![A1], vec![A1X]],
        "limit 1: one tenant per page, the last page without a cursor"
    );
    assert_eq!(
        pages(backend, ROOT, respect(), 2, "limit 2").await,
        vec![vec![C, C1], vec![A, A2], vec![A1, A1X]],
        "limit 2"
    );
    assert_eq!(
        pages(
            backend,
            ROOT,
            ignore().with_status([TenantStatus::Active]),
            3,
            "limit 3, active, ignore"
        )
        .await,
        vec![vec![C1, A, A2], vec![A1X, B, B1]],
        "paging re-applies the filter and the barrier mode"
    );

    let first = ok(
        backend
            .get_descendants(ctx(), ROOT, respect().with_limit(2))
            .await,
        "first page",
    );
    let Some(cursor) = first.page_info.next_cursor else {
        panic!("first page of two: a cursor expected")
    };
    for (scenario, id, options) in [
        ("cursor with another barrier mode", ROOT, ignore()),
        (
            "cursor with another status filter",
            ROOT,
            respect().with_status([TenantStatus::Active]),
        ),
        (
            "cursor with another depth",
            ROOT,
            respect().with_max_depth(3),
        ),
        ("cursor with another tenant", A, respect()),
    ] {
        assert_invalid(
            backend
                .get_descendants(ctx(), id, options.with_cursor(cursor.clone()))
                .await,
            INVALID_CURSOR,
            scenario,
        );
    }
    let same_query_other_limit = ok(
        backend
            .get_descendants(
                ctx(),
                ROOT,
                respect().with_limit(10).with_cursor(cursor.clone()),
            )
            .await,
        "the cursor with another page size",
    );
    assert_eq!(
        ids(&same_query_other_limit.items),
        vec![A, A2, A1, A1X],
        "the page size is not part of the query"
    );

    // The last emitted tenant deleted between pages: the walk resumes after it.
    let without_c1: Vec<TenantInfo> = tenants.iter().filter(|t| t.id != C1).cloned().collect();
    let changed = build(without_c1).await;
    let next = ok(
        changed
            .get_descendants(
                ctx(),
                ROOT,
                respect().with_limit(2).with_cursor(cursor.clone()),
            )
            .await,
        "after the last emitted tenant was deleted",
    );
    assert_eq!(
        ids(&next.items),
        vec![A, A2],
        "resumes after the deleted tenant"
    );

    hierarchy_paging_grown(build, backend, tenants).await;
}

async fn hierarchy_paging_grown<F, Fut>(
    build: &F,
    backend: &dyn TenantResolverPluginBackend,
    tenants: &[TenantInfo],
) where
    F: Fn(Vec<TenantInfo>) -> Fut,
    Fut: Future<Output = Arc<dyn TenantResolverPluginBackend>>,
{
    // A tree changed between pages: every tenant eligible throughout is emitted once.
    let first = ok(
        backend
            .get_descendants(ctx(), ROOT, respect().with_limit(3))
            .await,
        "first page of three",
    );
    assert_eq!(ids(&first.items), vec![C, C1, A], "first page of three");
    let Some(cursor) = first.page_info.next_cursor else {
        panic!("first page of three: a cursor expected")
    };
    let tenant_type = tenants[0].tenant_type.as_deref();
    let new_under_c = tenant(id(0x12), "c2", TenantStatus::Active, tenant_type).with_parent_id(C);
    let new_under_a = tenant(id(0x24), "a3", TenantStatus::Active, tenant_type).with_parent_id(A);
    let mut grown = tenants.to_vec();
    grown.push(new_under_c);
    grown.push(new_under_a);
    let grown = build(grown).await;
    let rest = pages(
        grown.as_ref(),
        ROOT,
        respect().with_cursor(cursor),
        3,
        "after the tree grew",
    )
    .await;
    let mut all: Vec<TenantId> = ids(&first.items);
    all.extend(rest.into_iter().flatten());
    for eligible in [C, C1, A, A2, A1, A1X] {
        assert_eq!(
            all.iter().filter(|id| **id == eligible).count(),
            1,
            "a tenant eligible throughout the walk is emitted exactly once ({eligible})"
        );
    }
}

/// Descendants come in one pre-order across all pages, not in id order.
async fn hierarchy_order<F, Fut>(build: &F, tenant_type: Option<&str>)
where
    F: Fn(Vec<TenantInfo>) -> Fut,
    Fut: Future<Output = Arc<dyn TenantResolverPluginBackend>>,
{
    let tenants = order_tenants(tenant_type, TenantStatus::Active);
    let backend = build(tenants.clone()).await;
    assert_order(
        backend.as_ref(),
        &tenants,
        &respect(),
        &[N50, N10, N70, N60],
        "pre-order differs from id order",
    )
    .await;

    // The filter hides the parent; its children keep their place and `parent_id`.
    let tenants = order_tenants(tenant_type, TenantStatus::Suspended);
    let backend = build(tenants.clone()).await;
    assert_order(
        backend.as_ref(),
        &tenants,
        &respect().with_status([TenantStatus::Active]),
        &[N10, N70, N60],
        "pre-order under a parent the filter hides",
    )
    .await;
}

/// The descendants of the root are `expected`, read with page sizes 1, 2 and 3
/// and in one page: full pages in that order, a cursor on each but the last.
async fn assert_order(
    backend: &dyn TenantResolverPluginBackend,
    tenants: &[TenantInfo],
    options: &GetDescendantsOptions,
    expected: &[TenantId],
    scenario: &str,
) {
    let root = refs(tenants, &[ROOT]);
    let expected = refs(tenants, expected);
    for limit in [1, 2, 3, DEFAULT_DESCENDANTS_LIMIT] {
        let chunks: Vec<&[TenantRef]> = expected.chunks(limit as usize).collect();
        let mut options = options.clone().with_limit(limit);
        for (i, chunk) in chunks.iter().enumerate() {
            let at = format!("{scenario}: limit {limit}, page {}", i + 1);
            let page = ok(
                backend.get_descendants(ctx(), ROOT, options.clone()).await,
                &at,
            );
            assert_eq!(page.tenant, root[0], "{at}: the starting tenant");
            assert_eq!(page.items, *chunk, "{at}: the descendants");
            assert_eq!(
                page.page_info.next_cursor.is_some(),
                i + 1 < chunks.len(),
                "{at}: a cursor on every page but the last"
            );
            if let Some(cursor) = page.page_info.next_cursor {
                options = options.with_cursor(cursor);
            }
        }
    }
}
