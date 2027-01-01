//! Exercise `PluginImpl` through `TenantResolverPluginBackend` using a fresh in-memory
//! `FakePort` seeded for each test or conformance case. Registry stubs cover known and
//! unknown type UUIDs and failed reads, both single and batched.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::missing_panics_doc,
    dead_code
)]

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use toolkit_gts::gts_id;

use async_trait::async_trait;
use tenant_resolver_sdk::{
    BarrierMode, GetAncestorsOptions, GetDescendantsOptions, GetRootTenantOptions,
    GetTenantOptions, GetTenantsRequest, IsAncestorRequest, TenantId, TenantInfo,
    TenantResolverPluginBackend, TenantStatus as SdkStatus, is_tenant_not_found,
};
use time::OffsetDateTime;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use types_registry_sdk::PlatformTypesRegistryApi;
use types_registry_sdk::testing_platform::{Call, Fault, MockTypesRegistry, Seed};
use uuid::Uuid;

use super::PluginImpl;
use crate::domain::error::DomainError;
use crate::domain::tenant::hierarchy_read_port::{
    AncestorChain, BarrierMode as PortBarrierMode, DescendantPath, DescendantQuery,
    DescendantWindow, StatusFilter, TenantHierarchyReadPort,
};
use crate::domain::tenant::model::{TenantModel, TenantStatus};
use crate::infra::types_registry::test_helpers::ConstantTypeRegistry;

// ── Status constants (domain enum aliases, replacing the i16 SMALLINTs) ──

const PROVISIONING: TenantStatus = TenantStatus::Provisioning;
const ACTIVE: TenantStatus = TenantStatus::Active;
const SUSPENDED: TenantStatus = TenantStatus::Suspended;
const DELETED: TenantStatus = TenantStatus::Deleted;

// ── Registry stubs ────────────────────────────────────────────────────────

const TEST_TYPE_ID: &str = gts_id!("cf.core.test.tenant.v1~");

/// Dual-mode registry: `ok` answers [`TEST_TYPE_ID`] for any UUID; `fail`
/// knows no tenant type, so every lookup is absent.
struct TestRegistry;

impl TestRegistry {
    fn ok() -> Arc<dyn PlatformTypesRegistryApi> {
        Arc::new(ConstantTypeRegistry(TEST_TYPE_ID))
    }

    fn fail() -> Arc<dyn PlatformTypesRegistryApi> {
        Arc::new(MockTypesRegistry::new())
    }

    /// Every read fails as the registry being unavailable.
    fn unavailable() -> Arc<dyn PlatformTypesRegistryApi> {
        let registry = MockTypesRegistry::new();
        for call in [Call::BatchGet, Call::BatchResolve] {
            registry.inject(Fault::on(call).fail(CanonicalError::service_unavailable().create()));
        }
        Arc::new(registry)
    }
}

/// In-memory `TenantHierarchyReadPort` for unit-testing `PluginImpl`
/// without touching `SeaORM`. Rows live in two `HashMap`s wrapped in
/// `Mutex` so seed helpers can mutate after construction.
///
/// The fake mirrors the production adapter's semantics:
/// - `get` filters out provisioning rows.
/// - `get_root` returns up to 2 non-provisioning rows ordered by id ASC.
/// - `get_bulk` deduplicates ids, applies the `StatusFilter`, and excludes
///   provisioning.
/// - `get_ancestors` returns the tenant beside its strict ancestors and
///   fails on a closure row without a visible tenant.
/// - `descendant_window` excludes the self-row at the "DB" level (here: a
///   `HashMap` predicate), with optional barrier.
/// - `is_ancestor` is a plain `(ancestor, descendant)` key probe with
///   optional barrier.
///
/// Seeders are sync `&self` methods (no `&mut self` so Arc-wrapping
/// remains trivial). They take `TenantStatus` enum and `u32` depth
/// directly — the SMALLINT/`i16`/`i32` conversions of the old `SeaORM`
/// seeders are unnecessary here.
struct FakePort {
    vanish_after_probe: bool,
    probe_status: Option<TenantStatus>,
    rows: Mutex<HashMap<Uuid, TenantModel>>,
    /// Key: `(ancestor, descendant)`. Value: `barrier` (0 = not barrier,
    /// 1 = barrier-marked). `descendant_status` is intentionally NOT
    /// modeled here — the adapter never reads it from the closure
    /// table on the read paths exercised by these tests; AM's writer
    /// stamps it for downstream uses we don't simulate.
    closure: Mutex<HashMap<(Uuid, Uuid), i16>>,
}

impl FakePort {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            vanish_after_probe: false,
            probe_status: None,
            rows: Mutex::new(HashMap::new()),
            closure: Mutex::new(HashMap::new()),
        })
    }

    /// Seed one tenant row. `depth` is the root-relative depth
    /// (0 for root, 1 for direct child, etc.) — matches AM's
    /// `tenants.depth` semantics.
    fn insert_tenant(&self, id: Uuid, parent_id: Option<Uuid>, status: TenantStatus, depth: u32) {
        let now = OffsetDateTime::now_utc();
        let deleted_at = matches!(status, TenantStatus::Deleted).then_some(now);
        let row = TenantModel {
            id,
            parent_id,
            name: format!("test-{id}"),
            status,
            self_managed: false,
            tenant_type_uuid: Uuid::nil(),
            depth,
            created_at: now,
            updated_at: now,
            deleted_at,
        };
        self.rows.lock().unwrap().insert(id, row);
    }

    /// Seed `tenants` and `tenant_closure` from a tenant list the way AM's
    /// writer maintains them: `depth` from the `parent_id` chain, a closure
    /// row from every ancestor (self included) with `barrier = 1` when a
    /// self-managed tenant lies in `(ancestor, descendant]`.
    fn seed_tenants(&self, tenants: &[TenantInfo]) {
        let by_id: HashMap<Uuid, &TenantInfo> = tenants.iter().map(|t| (t.id.0, t)).collect();
        let now = OffsetDateTime::now_utc();
        for tenant in tenants {
            // The chain from the tenant up to the root, the tenant first.
            let mut chain = vec![tenant];
            while let Some(parent) = chain.last().and_then(|t| t.parent_id) {
                chain.push(by_id[&parent.0]);
            }
            let status = TenantStatus::try_from(tenant.status).expect("an AM status");
            self.rows.lock().unwrap().insert(
                tenant.id.0,
                TenantModel {
                    id: tenant.id.0,
                    parent_id: tenant.parent_id.map(|p| p.0),
                    name: tenant.name.clone(),
                    status,
                    self_managed: tenant.self_managed,
                    tenant_type_uuid: Uuid::nil(),
                    depth: u32::try_from(chain.len() - 1).unwrap(),
                    created_at: now,
                    updated_at: now,
                    deleted_at: matches!(status, TenantStatus::Deleted).then_some(now),
                },
            );
            self.insert_closure(tenant.id.0, tenant.id.0, 0);
            let mut barrier = 0;
            for pair in chain.windows(2) {
                if pair[0].self_managed {
                    barrier = 1;
                }
                self.insert_closure(pair[1].id.0, tenant.id.0, barrier);
            }
        }
    }

    /// Seed one closure row. `barrier` is the i16 stored in
    /// `tenant_closure.barrier` (0 = clear, 1 = `self_managed`
    /// boundary).
    fn insert_closure(&self, ancestor: Uuid, descendant: Uuid, barrier: i16) {
        self.closure
            .lock()
            .unwrap()
            .insert((ancestor, descendant), barrier);
    }
}

#[async_trait]
impl TenantHierarchyReadPort for FakePort {
    async fn get(&self, id: Uuid) -> Result<Option<TenantModel>, DomainError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .get(&id)
            .filter(|r| !matches!(r.status, TenantStatus::Provisioning))
            .cloned()
            .map(|mut row| {
                row.status = self.probe_status.unwrap_or(row.status);
                row
            }))
    }

    async fn get_root(&self) -> Result<Vec<TenantModel>, DomainError> {
        let mut found: Vec<TenantModel> = self
            .rows
            .lock()
            .unwrap()
            .values()
            .filter(|r| r.parent_id.is_none() && !matches!(r.status, TenantStatus::Provisioning))
            .cloned()
            .collect();
        found.sort_by_key(|r| r.id);
        found.truncate(2);
        Ok(found)
    }

    async fn get_bulk(
        &self,
        ids: &[Uuid],
        filter: &StatusFilter,
    ) -> Result<Vec<TenantModel>, DomainError> {
        let rows_guard = self.rows.lock().unwrap();
        let mut seen: HashSet<Uuid> = HashSet::new();
        let mut out = Vec::new();
        for id in ids {
            if !seen.insert(*id) {
                continue;
            }
            let Some(r) = rows_guard.get(id) else {
                continue;
            };
            if matches!(r.status, TenantStatus::Provisioning) {
                continue;
            }
            if let StatusFilter::VisibleIn(allowed) = filter
                && !allowed.contains(&r.status)
            {
                continue;
            }
            out.push(r.clone());
        }
        Ok(out)
    }

    async fn get_ancestors(
        &self,
        id: Uuid,
        barrier_mode: PortBarrierMode,
    ) -> Result<Option<AncestorChain>, DomainError> {
        let Some(tenant) = self.get(id).await? else {
            return Ok(None);
        };
        let rows = self.rows.lock().unwrap();
        let mut ancestors = Vec::new();
        for (&(ancestor, descendant), &barrier) in self.closure.lock().unwrap().iter() {
            if descendant != id
                || ancestor == id
                || (matches!(barrier_mode, PortBarrierMode::Respect) && barrier != 0)
            {
                continue;
            }
            let row = rows
                .get(&ancestor)
                .filter(|r| !matches!(r.status, TenantStatus::Provisioning))
                .ok_or_else(|| DomainError::internal("corrupt fake closure"))?;
            ancestors.push(row.clone());
        }
        Ok(Some(AncestorChain { tenant, ancestors }))
    }

    async fn descendant_window(
        &self,
        query: DescendantQuery,
    ) -> Result<DescendantWindow, DomainError> {
        if self.vanish_after_probe {
            return Err(DomainError::NotFound {
                detail: "pivot removed".into(),
                resource: query.ancestor_id.to_string(),
            });
        }
        let rows = self.rows.lock().unwrap();
        let mut paths = Vec::new();
        let bad = || DomainError::internal("corrupt fake closure");
        for (&(ancestor, id), &barrier) in self.closure.lock().unwrap().iter() {
            if ancestor != query.ancestor_id
                || id == ancestor
                || (query.barrier_mode == PortBarrierMode::Respect && barrier != 0)
            {
                continue;
            }
            let status = rows.get(&id).ok_or_else(bad)?.status;
            if let StatusFilter::VisibleIn(set) = &query.status
                && !set.contains(&status)
            {
                continue;
            }
            let mut path = Vec::new();
            let mut current = id;
            while current != ancestor {
                if path.len() >= rows.len() {
                    return Err(bad());
                }
                path.push(current);
                current = rows
                    .get(&current)
                    .and_then(|row| row.parent_id)
                    .ok_or_else(bad)?;
            }
            path.reverse();
            if path > query.after && query.max_depth.is_none_or(|d| path.len() <= d as usize) {
                paths.push(DescendantPath { path, status });
            }
        }
        paths.sort_by(|a, b| a.path.cmp(&b.path));
        let has_more = paths.len() > query.limit as usize;
        paths.truncate(query.limit as usize);
        let ids: HashSet<_> = paths.iter().flat_map(|edge| edge.path.iter()).collect();
        let tenants = ids
            .into_iter()
            .filter_map(|id| rows.get(id))
            .filter(|t| t.status.is_sdk_visible())
            .cloned()
            .collect();
        Ok(DescendantWindow {
            pivot: rows.get(&query.ancestor_id).ok_or_else(bad)?.clone(),
            paths,
            tenants,
            has_more,
        })
    }

    async fn is_ancestor(
        &self,
        ancestor_id: Uuid,
        descendant_id: Uuid,
        barrier_mode: PortBarrierMode,
    ) -> Result<bool, DomainError> {
        let map = self.closure.lock().unwrap();
        Ok(map
            .get(&(ancestor_id, descendant_id))
            .is_some_and(|b| matches!(barrier_mode, PortBarrierMode::Ignore) || *b == 0))
    }
}

// ── Harness helpers ───────────────────────────────────────────────────────

/// Build a fresh in-memory `FakePort`. Sync — no async DB setup needed.
fn setup() -> Arc<FakePort> {
    FakePort::new()
}

/// Build a `PluginImpl` over `port` with the given registry mode.
fn make_plugin(port: Arc<FakePort>, fail_registry: bool) -> PluginImpl {
    let registry = if fail_registry {
        TestRegistry::fail()
    } else {
        TestRegistry::ok()
    };
    let port_dyn: Arc<dyn TenantHierarchyReadPort> = port;
    PluginImpl::new(port_dyn, registry)
}

/// The platform-plane context; the plugin takes nothing from it.
fn ctx() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

/// `Internal`: the category the resolver passes on with a neutral detail.
fn is_internal(err: &CanonicalError) -> bool {
    matches!(err, CanonicalError::Internal { .. })
}

// ── Seed helpers (sync, FakePort-backed) ──────────────────────────────────

/// Seed a single-root tenant with its self-row.
///
/// Provisioning tenants have no closure rows by AM's contract; pass
/// `ACTIVE` / `SUSPENDED` / `DELETED` only.
fn seed_root(port: &FakePort, status: TenantStatus) -> Uuid {
    assert!(
        !matches!(status, TenantStatus::Provisioning),
        "seed_root: provisioning roots have no closure rows; use port.insert_tenant directly"
    );
    let root = Uuid::new_v4();
    port.insert_tenant(root, None, status, 0);
    port.insert_closure(root, root, 0);
    root
}

/// Seed a two-level tree (root → child) with all required closure rows.
/// Returns `(root, child)`.
fn seed_two_level(
    port: &FakePort,
    root_status: TenantStatus,
    child_status: TenantStatus,
) -> (Uuid, Uuid) {
    let root = Uuid::new_v4();
    let child = Uuid::new_v4();
    port.insert_tenant(root, None, root_status, 0);
    port.insert_tenant(child, Some(root), child_status, 1);
    port.insert_closure(root, root, 0);
    port.insert_closure(child, child, 0);
    port.insert_closure(root, child, 0);
    (root, child)
}

// ── Tests: get_tenant ─────────────────────────────────────────────────────

#[tokio::test]
async fn get_tenant_returns_info() {
    let port = setup();
    let root = seed_root(&port, ACTIVE);

    let plugin = make_plugin(Arc::clone(&port), false);
    let info = plugin
        .get_tenant(ctx(), TenantId(root), GetTenantOptions::new())
        .await
        .unwrap()
        .tenant;

    assert_eq!(info.id.0, root);
    assert_eq!(info.status, SdkStatus::Active);
    assert!(info.parent_id.is_none());
    assert!(
        info.tenant_type.is_some(),
        "registry must hydrate tenant_type"
    );
}

#[tokio::test]
async fn get_tenant_not_found() {
    let port = setup();
    let missing = Uuid::new_v4();

    let plugin = make_plugin(Arc::clone(&port), false);
    let err = plugin
        .get_tenant(ctx(), TenantId(missing), GetTenantOptions::new())
        .await
        .unwrap_err();

    assert!(
        is_tenant_not_found(&err),
        "expected TenantNotFound, got {err:?}"
    );
}

// ── Tests: provisioning invisibility ─────────────────────────────────────

#[tokio::test]
async fn provisioning_hidden_from_get_tenant() {
    let port = setup();
    let id = Uuid::new_v4();
    // Provisioning tenants have no closure rows (descendant_status CHECK constraint
    // allows only 1/2/3). The tenant row exists; the status predicate hides it.
    port.insert_tenant(id, None, PROVISIONING, 0);

    let plugin = make_plugin(Arc::clone(&port), false);
    let err = plugin
        .get_tenant(ctx(), TenantId(id), GetTenantOptions::new())
        .await
        .unwrap_err();
    assert!(is_tenant_not_found(&err));
}

#[tokio::test]
async fn provisioning_only_root_yields_internal_error() {
    let port = setup();
    // Only row in the DB is a provisioning tenant with parent_id=None.
    // No closure rows (AM invariant). get_root_tenant must return Internal
    // because the provisioning-visibility predicate hides it.
    port.insert_tenant(Uuid::new_v4(), None, PROVISIONING, 0);

    let plugin = make_plugin(Arc::clone(&port), false);
    let err = plugin
        .get_root_tenant(ctx(), GetRootTenantOptions::new())
        .await
        .unwrap_err();
    assert!(
        is_internal(&err),
        "expected Internal when no non-provisioning root; got {err:?}"
    );
}

#[tokio::test]
async fn provisioning_hidden_from_is_ancestor_as_ancestor() {
    let port = setup();
    let anc = Uuid::new_v4(); // provisioning
    let desc = Uuid::new_v4(); // active
    // Provisioning tenants have no closure rows by AM invariant.
    port.insert_tenant(anc, None, PROVISIONING, 0);
    port.insert_tenant(desc, Some(anc), ACTIVE, 1);
    port.insert_closure(desc, desc, 0);
    // (anc, desc) closure row: descendant_status=ACTIVE is valid, but we omit
    // it to match AM's invariant that provisioning tenants have no closure rows.

    let plugin = make_plugin(Arc::clone(&port), false);
    // The existence check reads tenants with status != PROVISIONING;
    // anc is filtered → TenantNotFound.
    let err = plugin
        .is_ancestor(
            ctx(),
            IsAncestorRequest::new(TenantId(anc), TenantId(desc))
                .with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap_err();
    assert!(is_tenant_not_found(&err));
}

#[tokio::test]
async fn provisioning_hidden_from_is_ancestor_as_descendant() {
    let port = setup();
    let anc = Uuid::new_v4(); // active root
    let desc = Uuid::new_v4(); // provisioning child
    port.insert_tenant(anc, None, ACTIVE, 0);
    // desc is provisioning: no closure rows (AM invariant).
    port.insert_tenant(desc, Some(anc), PROVISIONING, 1);
    port.insert_closure(anc, anc, 0);

    let plugin = make_plugin(Arc::clone(&port), false);
    // Existence check reads tenants with status != PROVISIONING; desc filtered → TenantNotFound.
    let err = plugin
        .is_ancestor(
            ctx(),
            IsAncestorRequest::new(TenantId(anc), TenantId(desc))
                .with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap_err();
    assert!(is_tenant_not_found(&err));
}

#[tokio::test]
async fn provisioning_hidden_from_get_tenants() {
    let port = setup();
    let active_id = Uuid::new_v4();
    let prov_id = Uuid::new_v4();
    port.insert_tenant(active_id, None, ACTIVE, 0);
    // prov_id is a provisioning child (non-root to avoid the unique-root constraint).
    // No closure rows for provisioning tenants.
    port.insert_tenant(prov_id, Some(active_id), PROVISIONING, 1);
    port.insert_closure(active_id, active_id, 0);

    let plugin = make_plugin(Arc::clone(&port), false);
    let result = plugin
        .get_tenants(
            ctx(),
            GetTenantsRequest::new([TenantId(active_id), TenantId(prov_id)]),
        )
        .await
        .unwrap()
        .tenants;

    assert_eq!(result.len(), 1);
    assert_eq!(result[0].id.0, active_id);
}

#[tokio::test]
async fn provisioning_parent_yields_empty_ancestors() {
    // Hierarchy: provisioning_root → active_child.
    // Per AM's invariant a provisioning tenant carries NO closure
    // rows (in either direction), so `tenant_closure` only contains
    // the child's self-row. `get_ancestors(child)` therefore reads
    // an empty closure set (after self-exclusion) and emits an
    // empty ancestor list — the provisioning-invisibility property
    // is delivered structurally by AM's writer, not by a downstream
    // filter.
    let port = setup();
    let prov_root = Uuid::new_v4();
    let child = Uuid::new_v4();
    port.insert_tenant(prov_root, None, PROVISIONING, 0);
    port.insert_tenant(child, Some(prov_root), ACTIVE, 1);
    // Only the child's self-row — no closure rows reference
    // `prov_root` because it is provisioning.
    port.insert_closure(child, child, 0);

    let plugin = make_plugin(Arc::clone(&port), false);
    let resp = plugin
        .get_ancestors(
            ctx(),
            TenantId(child),
            GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap();

    assert_eq!(resp.tenant.id.0, child);
    assert!(
        resp.ancestors.is_empty(),
        "provisioning parent must not appear in ancestors"
    );
}

#[tokio::test]
#[tracing_test::traced_test]
async fn corrupt_closure_to_provisioning_ancestor_yields_internal() {
    // Defense-in-depth: AM's writer is contractually required to
    // remove every closure row referencing a tenant that becomes
    // provisioning, but if the on-disk state ever diverges from
    // that invariant — bug, partial migration, manual surgery — the
    // plugin MUST surface `Internal` rather than silently truncate
    // the ancestor chain. This test deliberately seeds corrupt data
    // (a closure row from a `provisioning` ancestor to an `active`
    // descendant) and asserts the fail-closed surface.
    let port = setup();
    let prov_root = Uuid::new_v4();
    let child = Uuid::new_v4();
    port.insert_tenant(prov_root, None, PROVISIONING, 0);
    port.insert_tenant(child, Some(prov_root), ACTIVE, 1);
    port.insert_closure(child, child, 0);
    // Corrupt: closure row whose ancestor is provisioning. AM's writer
    // would normally never produce it — that is exactly the corruption
    // the plugin needs to fail closed on.
    port.insert_closure(prov_root, child, 0);

    let plugin = make_plugin(Arc::clone(&port), false);
    let err = plugin
        .get_ancestors(
            ctx(),
            TenantId(child),
            GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap_err();
    assert!(
        is_internal(&err),
        "corrupt closure → provisioning ancestor must surface as Internal; got {err:?}"
    );
    assert!(logs_contain("barrier_bypass"), "the bypass is recorded");
}

#[tokio::test]
#[tracing_test::traced_test]
async fn a_bypass_for_an_unknown_tenant_is_not_recorded() {
    let plugin = make_plugin(setup(), false);
    plugin
        .get_ancestors(
            ctx(),
            TenantId(Uuid::new_v4()),
            GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap_err();
    assert!(!logs_contain("barrier_bypass"));
}

#[tokio::test]
async fn provisioning_start_hidden_from_get_descendants() {
    let port = setup();
    let prov = Uuid::new_v4();
    // Provisioning tenant — no closure rows (AM invariant).
    port.insert_tenant(prov, None, PROVISIONING, 0);

    let plugin = make_plugin(Arc::clone(&port), false);
    let err = plugin
        .get_descendants(
            ctx(),
            TenantId(prov),
            GetDescendantsOptions::new().with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap_err();
    assert!(is_tenant_not_found(&err));
}

#[tokio::test]
async fn corrupt_closure_to_provisioning_descendant_yields_internal() {
    // Symmetric companion to
    // `corrupt_closure_to_provisioning_ancestor_yields_internal`:
    // here the corrupt row is on the descendant side. AM's writer
    // contractually removes every closure row referencing a tenant
    // that becomes provisioning; if on-disk state diverges, the
    // bulk-hydrate vs closure-id-set check inside `get_descendants`
    // MUST surface `Internal` rather than silently truncate the
    // emitted subtree.
    let port = setup();
    let root = Uuid::new_v4();
    let prov_child = Uuid::new_v4();
    port.insert_tenant(root, None, ACTIVE, 0);
    port.insert_tenant(prov_child, Some(root), PROVISIONING, 1);
    port.insert_closure(root, root, 0);
    // Corrupt: closure row whose descendant is provisioning. AM's writer
    // would normally never produce it — the referenced `tenants` row
    // carries `PROVISIONING`, exactly the hydration mismatch the
    // fail-close defends against.
    port.insert_closure(root, prov_child, 0);

    let plugin = make_plugin(Arc::clone(&port), false);
    let err = plugin
        .get_descendants(
            ctx(),
            TenantId(root),
            GetDescendantsOptions::new().with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap_err();
    assert!(
        is_internal(&err),
        "corrupt closure → provisioning descendant must surface as Internal; got {err:?}"
    );
}

// NOTE on the `visited.insert` revisit branch: structurally
// unreachable in valid `tenants` data because every row carries
// exactly one `parent_id`, so each node appears in exactly one
// `children_by_parent[parent]` entry and the walk pushes any given
// node at most once. The check exists as a paranoid guard against
// a future refactor that might break the single-parent invariant
// (e.g., a multi-parent tenant model). It is therefore covered by
// inspection rather than by an end-to-end test — every corruption
// shape we *can* construct from valid `(tenants, tenant_closure)`
// rows surfaces through the bulk-hydrate consistency check or the
// post-walk completeness check below, both of which ARE tested.

#[tokio::test]
async fn unreachable_closure_descendant_yields_internal() {
    // Hierarchy corruption where closure asserts X is a descendant
    // of pivot but X's parent_id chain never reaches pivot. The
    // post-walk completeness check must catch this: closure
    // hydrate succeeds (X resolves to a visible tenants row), but
    // the `parent_id` walk never visits X. With `max_depth = None`
    // the bound is unconstrained, so every closure descendant
    // MUST be visited. Setup: pivot=root, child reachable normally
    // (root → child), orphan in closure but its parent_id points
    // to a separate active tenant outside the subtree.
    let port = setup();
    let root = Uuid::new_v4();
    let child = Uuid::new_v4();
    let outsider = Uuid::new_v4();
    let orphan = Uuid::new_v4();
    port.insert_tenant(root, None, ACTIVE, 0);
    port.insert_tenant(child, Some(root), ACTIVE, 1);
    // `outsider` is a separate ACTIVE tenant not in the test
    // subtree (we make outsider a child of root too). Its only
    // role is to be `orphan.parent_id` so the walk from `root`
    // reaches `outsider` AND `child` legitimately.
    // The corruption is the closure row asserting `(root, orphan)`
    // when no such parent_id chain exists from the orphan back to
    // root through any descendant of root.
    port.insert_tenant(outsider, Some(root), ACTIVE, 1);
    // `orphan.parent_id = orphan itself` makes the parent_id walk from
    // root never reach orphan — self-parent creates an unreachable node.
    port.insert_tenant(orphan, Some(orphan), ACTIVE, 99);
    port.insert_closure(root, root, 0);
    port.insert_closure(child, child, 0);
    port.insert_closure(outsider, outsider, 0);
    port.insert_closure(orphan, orphan, 0);
    port.insert_closure(root, child, 0);
    port.insert_closure(root, outsider, 0);
    // Corrupt: closure asserts orphan is a descendant of root,
    // but orphan.parent_id is itself (no chain to root).
    port.insert_closure(root, orphan, 0);

    let plugin = make_plugin(Arc::clone(&port), false);
    let err = plugin
        .get_descendants(
            ctx(),
            TenantId(root),
            GetDescendantsOptions::new().with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap_err();
    assert!(
        is_internal(&err),
        "closure descendant unreachable via parent_id walk must surface as Internal; got {err:?}"
    );
}

#[tokio::test]
async fn unreachable_in_bound_descendant_with_max_depth_yields_internal() {
    // Companion to `unreachable_closure_descendant_yields_internal`
    // covering the bounded path: an unreachable closure descendant
    // that falls WITHIN the requested `max_depth` envelope MUST
    // still surface `Internal`. A descendant outside the depth
    // envelope (legitimate trim) does NOT surface — that case is
    // covered separately by `get_descendants_max_depth_limits_traversal`.
    //
    // Setup: root → child (depth 1, normal), plus orphan at
    // depth 1 in closure with parent_id = self (unreachable).
    // Walk with `max_depth = Some(1)` should still flag orphan
    // as in-bound-but-unreachable.
    let port = setup();
    let root = Uuid::new_v4();
    let child = Uuid::new_v4();
    let orphan = Uuid::new_v4();
    port.insert_tenant(root, None, ACTIVE, 0);
    port.insert_tenant(child, Some(root), ACTIVE, 1);
    // orphan: depth=1 (in-bound for max_depth=1), parent_id=self.
    port.insert_tenant(orphan, Some(orphan), ACTIVE, 1);
    port.insert_closure(root, root, 0);
    port.insert_closure(child, child, 0);
    port.insert_closure(orphan, orphan, 0);
    port.insert_closure(root, child, 0);
    // Corrupt: closure says orphan is descendant of root.
    port.insert_closure(root, orphan, 0);

    let plugin = make_plugin(Arc::clone(&port), false);
    let err = plugin
        .get_descendants(
            ctx(),
            TenantId(root),
            GetDescendantsOptions::new()
                .with_barrier_mode(BarrierMode::Ignore)
                .with_max_depth(1),
        )
        .await
        .unwrap_err();
    assert!(
        is_internal(&err),
        "in-bound unreachable descendant under max_depth must surface as Internal; got {err:?}"
    );
}

// ── Tests: get_root_tenant ────────────────────────────────────────────────

#[tokio::test]
async fn get_root_tenant_finds_single_root() {
    let port = setup();
    let root = seed_root(&port, ACTIVE);

    let plugin = make_plugin(Arc::clone(&port), false);
    let info = plugin
        .get_root_tenant(ctx(), GetRootTenantOptions::new())
        .await
        .unwrap()
        .tenant;
    assert_eq!(info.id.0, root);
}

#[tokio::test]
async fn get_root_tenant_no_root_yields_internal_error() {
    let port = setup();
    // Empty port — no tenant rows at all.
    let plugin = make_plugin(Arc::clone(&port), false);
    let err = plugin
        .get_root_tenant(ctx(), GetRootTenantOptions::new())
        .await
        .unwrap_err();
    assert!(is_internal(&err));
}

// NOTE: the "multiple roots → Internal" branch of get_root_tenant is
// now exercisable with the FakePort (no DB unique-index constraint).
// The new test `get_root_tenant_multiple_roots_yields_internal_error`
// below covers this path directly.

#[tokio::test]
async fn get_root_tenant_multiple_roots_yields_internal_error() {
    let port = setup();
    let r1 = Uuid::new_v4();
    let r2 = Uuid::new_v4();
    port.insert_tenant(r1, None, ACTIVE, 0);
    port.insert_tenant(r2, None, ACTIVE, 0);
    port.insert_closure(r1, r1, 0);
    port.insert_closure(r2, r2, 0);
    let plugin = make_plugin(Arc::clone(&port), false);
    let err = plugin
        .get_root_tenant(ctx(), GetRootTenantOptions::new())
        .await
        .unwrap_err();
    assert!(
        is_internal(&err),
        "multiple roots must surface as Internal; got {err:?}"
    );
}

// ── Tests: get_tenants ────────────────────────────────────────────────────

#[tokio::test]
async fn get_tenants_deduplicates_input_ids() {
    let port = setup();
    let (root, _child) = seed_two_level(&port, ACTIVE, ACTIVE);

    let plugin = make_plugin(Arc::clone(&port), false);
    // Pass the root ID three times.
    let result = plugin
        .get_tenants(
            ctx(),
            GetTenantsRequest::new([TenantId(root), TenantId(root), TenantId(root)]),
        )
        .await
        .unwrap()
        .tenants;

    assert_eq!(result.len(), 1, "duplicate IDs must be deduplicated");
    assert_eq!(result[0].id.0, root);
}

#[tokio::test]
async fn get_tenants_status_filter() {
    let port = setup();
    let (root, child) = seed_two_level(&port, ACTIVE, SUSPENDED);

    let plugin = make_plugin(Arc::clone(&port), false);
    let active_only = plugin
        .get_tenants(
            ctx(),
            GetTenantsRequest::new([TenantId(root), TenantId(child)])
                .with_status(vec![SdkStatus::Active]),
        )
        .await
        .unwrap()
        .tenants;

    assert_eq!(active_only.len(), 1);
    assert_eq!(active_only[0].id.0, root);
}

#[tokio::test]
async fn get_tenants_empty_status_equals_all_visible() {
    // The `tenants_status_in_condition` projection treats an empty
    // `status` slice as "all SDK-visible statuses" by short-circuiting
    // to the bare provisioning-exclusion predicate. This test pins
    // that equivalence behaviorally: passing `vec![]` and passing
    // `vec![Active, Suspended, Deleted]` must yield the same row set
    // for the same `(ids, port)` pair.
    let port = setup();
    let root = Uuid::new_v4();
    let sus = Uuid::new_v4();
    let del = Uuid::new_v4();
    port.insert_tenant(root, None, ACTIVE, 0);
    port.insert_tenant(sus, Some(root), SUSPENDED, 1);
    port.insert_tenant(del, Some(root), DELETED, 1);
    port.insert_closure(root, root, 0);
    port.insert_closure(sus, sus, 0);
    port.insert_closure(del, del, 0);
    port.insert_closure(root, sus, 0);
    port.insert_closure(root, del, 0);

    let plugin = make_plugin(Arc::clone(&port), false);
    let ids = [TenantId(root), TenantId(sus), TenantId(del)];

    let empty_filter = plugin
        .get_tenants(ctx(), GetTenantsRequest::new(ids))
        .await
        .unwrap()
        .tenants;
    let explicit_filter = plugin
        .get_tenants(
            ctx(),
            GetTenantsRequest::new(ids).with_status(vec![
                SdkStatus::Active,
                SdkStatus::Suspended,
                SdkStatus::Deleted,
            ]),
        )
        .await
        .unwrap()
        .tenants;

    let mut empty_ids: Vec<Uuid> = empty_filter.iter().map(|t| t.id.0).collect();
    let mut explicit_ids: Vec<Uuid> = explicit_filter.iter().map(|t| t.id.0).collect();
    empty_ids.sort_unstable();
    explicit_ids.sort_unstable();
    assert_eq!(
        empty_ids, explicit_ids,
        "empty status slice must equal the explicit all-visible-statuses set"
    );
    assert_eq!(empty_ids.len(), 3);
}

#[tokio::test]
async fn get_tenants_empty_ids_returns_empty() {
    let port = setup();
    let plugin = make_plugin(Arc::clone(&port), false);
    let result = plugin
        .get_tenants(ctx(), GetTenantsRequest::new(Vec::<TenantId>::new()))
        .await
        .unwrap()
        .tenants;
    assert!(result.is_empty());
}

// ── Tests: is_ancestor ────────────────────────────────────────────────────

#[tokio::test]
async fn is_ancestor_direct_parent_returns_true() {
    let port = setup();
    let (root, child) = seed_two_level(&port, ACTIVE, ACTIVE);

    let plugin = make_plugin(Arc::clone(&port), false);
    let ok = plugin
        .is_ancestor(
            ctx(),
            IsAncestorRequest::new(TenantId(root), TenantId(child))
                .with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap()
        .is_ancestor;
    assert!(ok);
}

#[tokio::test]
async fn is_ancestor_self_returns_false() {
    let port = setup();
    let root = seed_root(&port, ACTIVE);

    let plugin = make_plugin(Arc::clone(&port), false);
    let ok = plugin
        .is_ancestor(
            ctx(),
            IsAncestorRequest::new(TenantId(root), TenantId(root))
                .with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap()
        .is_ancestor;
    assert!(!ok, "self is not an ancestor of self");
}

#[tokio::test]
async fn is_ancestor_unrelated_siblings_returns_false() {
    // Both endpoints exist and are non-provisioning (so the visibility
    // probe passes), but no `(ancestor, descendant)` row exists in
    // `tenant_closure`. Exercises the `count == 0` terminal branch of
    // `is_ancestor` — distinct from `is_ancestor_self_returns_false`,
    // which short-circuits before the closure probe.
    let port = setup();
    let root = Uuid::new_v4();
    let sib_a = Uuid::new_v4();
    let sib_b = Uuid::new_v4();
    port.insert_tenant(root, None, ACTIVE, 0);
    port.insert_tenant(sib_a, Some(root), ACTIVE, 1);
    port.insert_tenant(sib_b, Some(root), ACTIVE, 1);
    port.insert_closure(root, root, 0);
    port.insert_closure(sib_a, sib_a, 0);
    port.insert_closure(sib_b, sib_b, 0);
    port.insert_closure(root, sib_a, 0);
    port.insert_closure(root, sib_b, 0);

    let plugin = make_plugin(Arc::clone(&port), false);
    let ok = plugin
        .is_ancestor(
            ctx(),
            IsAncestorRequest::new(TenantId(sib_a), TenantId(sib_b))
                .with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap()
        .is_ancestor;
    assert!(!ok, "siblings are not ancestors of each other");
}

#[tokio::test]
async fn is_ancestor_missing_endpoint_yields_not_found() {
    let port = setup();
    let root = seed_root(&port, ACTIVE);
    let missing = Uuid::new_v4();

    let plugin = make_plugin(Arc::clone(&port), false);
    let err = plugin
        .is_ancestor(
            ctx(),
            IsAncestorRequest::new(TenantId(root), TenantId(missing))
                .with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap_err();
    assert_eq!(
        tenant_resolver_sdk::error::not_found_tenant_id(&err),
        Some(TenantId(missing)),
        "the missing endpoint is reported; got {err:?}"
    );
}

// ── Tests: barrier semantics ──────────────────────────────────────────────
//
// Hierarchy: A (root) → B → C, where the A→B edge carries barrier=1
// (simulating a self_managed tenant boundary as AM's writer would set it).
//
// The plugin only reads `tenant_closure.barrier`; it never inspects
// `tenants.self_managed` directly. Tests therefore seed the correct
// barrier values in the closure rows and leave `self_managed=false` on
// the tenant rows without loss of fidelity.
//
// Closure rows:
//   (A, A, barrier=0)  — self-row
//   (B, B, barrier=0)  — self-row
//   (C, C, barrier=0)  — self-row
//   (A, B, barrier=1)  — barrier set by AM writer at tenant-B creation
//   (B, C, barrier=0)  — within B's subtree, no additional barrier
//   (A, C, barrier=1)  — A→C inherits the barrier from the A→B edge

fn seed_barrier_tree(port: &FakePort) -> (Uuid, Uuid, Uuid) {
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    let c = Uuid::new_v4();
    port.insert_tenant(a, None, ACTIVE, 0);
    port.insert_tenant(b, Some(a), ACTIVE, 1);
    port.insert_tenant(c, Some(b), ACTIVE, 2);
    // Self-rows
    port.insert_closure(a, a, 0);
    port.insert_closure(b, b, 0);
    port.insert_closure(c, c, 0);
    // Cross-boundary rows
    port.insert_closure(a, b, 1);
    port.insert_closure(b, c, 0);
    port.insert_closure(a, c, 1);
    (a, b, c)
}

#[tokio::test]
async fn barrier_respect_is_ancestor_blocked() {
    let port = setup();
    let (a, _b, c) = seed_barrier_tree(&port);

    let plugin = make_plugin(Arc::clone(&port), false);
    let ok = plugin
        .is_ancestor(
            ctx(),
            IsAncestorRequest::new(TenantId(a), TenantId(c))
                .with_barrier_mode(BarrierMode::Respect),
        )
        .await
        .unwrap()
        .is_ancestor;
    assert!(!ok, "Respect should block cross-barrier ancestry");
}

#[tokio::test]
async fn barrier_ignore_is_ancestor_crosses() {
    let port = setup();
    let (a, _b, c) = seed_barrier_tree(&port);

    let plugin = make_plugin(Arc::clone(&port), false);
    let ok = plugin
        .is_ancestor(
            ctx(),
            IsAncestorRequest::new(TenantId(a), TenantId(c)).with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap()
        .is_ancestor;
    assert!(ok, "Ignore should allow cross-barrier ancestry");
}

#[tokio::test]
async fn barrier_respect_get_ancestors_clamps_at_barrier() {
    let port = setup();
    let (a, b, c) = seed_barrier_tree(&port);

    let plugin = make_plugin(Arc::clone(&port), false);
    let resp = plugin
        .get_ancestors(
            ctx(),
            TenantId(c),
            GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Respect),
        )
        .await
        .unwrap();

    let ancestor_ids: Vec<Uuid> = resp.ancestors.iter().map(|t| t.id.0).collect();
    assert!(
        ancestor_ids.contains(&b),
        "B (within-barrier ancestor) must appear"
    );
    assert!(
        !ancestor_ids.contains(&a),
        "A (cross-barrier ancestor) must NOT appear under Respect"
    );
}

#[tokio::test]
async fn barrier_ignore_get_ancestors_crosses_barrier() {
    let port = setup();
    let (a, b, c) = seed_barrier_tree(&port);

    let plugin = make_plugin(Arc::clone(&port), false);
    let resp = plugin
        .get_ancestors(
            ctx(),
            TenantId(c),
            GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap();

    let ancestor_ids: Vec<Uuid> = resp.ancestors.iter().map(|t| t.id.0).collect();
    assert!(ancestor_ids.contains(&a), "A must appear under Ignore");
    assert!(ancestor_ids.contains(&b), "B must appear under Ignore");
}

#[tokio::test]
async fn barrier_respect_get_descendants_stops_at_boundary() {
    let port = setup();
    let (a, b, c) = seed_barrier_tree(&port);

    let plugin = make_plugin(Arc::clone(&port), false);
    let resp = plugin
        .get_descendants(
            ctx(),
            TenantId(a),
            GetDescendantsOptions::new().with_barrier_mode(BarrierMode::Respect),
        )
        .await
        .unwrap();

    let desc_ids: Vec<Uuid> = resp.items.iter().map(|t| t.id.0).collect();
    assert!(
        !desc_ids.contains(&b),
        "B (cross-barrier) must NOT appear under Respect"
    );
    assert!(
        !desc_ids.contains(&c),
        "C (cross-barrier) must NOT appear under Respect"
    );
    assert!(resp.items.is_empty(), "A has no non-barrier descendants");
}

#[tokio::test]
async fn barrier_ignore_get_descendants_crosses_boundary() {
    let port = setup();
    let (a, b, c) = seed_barrier_tree(&port);

    let plugin = make_plugin(Arc::clone(&port), false);
    let resp = plugin
        .get_descendants(
            ctx(),
            TenantId(a),
            GetDescendantsOptions::new().with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap();

    let desc_ids: Vec<Uuid> = resp.items.iter().map(|t| t.id.0).collect();
    assert!(desc_ids.contains(&b), "B must appear under Ignore");
    assert!(desc_ids.contains(&c), "C must appear under Ignore");
}

// ── Tests: status filter semantics ───────────────────────────────────────

#[tokio::test]
async fn status_filter_does_not_prune_branches() {
    // Root (Active) → Mid (Suspended) → Leaf (Active)
    // Filtering by [Active] must still return Leaf even though Mid is
    // Suspended — the filter is an emission predicate, not a branch prune.
    let port = setup();
    let root = Uuid::new_v4();
    let mid = Uuid::new_v4();
    let leaf = Uuid::new_v4();
    port.insert_tenant(root, None, ACTIVE, 0);
    port.insert_tenant(mid, Some(root), SUSPENDED, 1);
    port.insert_tenant(leaf, Some(mid), ACTIVE, 2);
    // Self-rows
    port.insert_closure(root, root, 0);
    port.insert_closure(mid, mid, 0);
    port.insert_closure(leaf, leaf, 0);
    // Ancestor rows (barrier=0 everywhere — no self_managed tenant)
    port.insert_closure(root, mid, 0);
    port.insert_closure(root, leaf, 0);
    port.insert_closure(mid, leaf, 0);

    let plugin = make_plugin(Arc::clone(&port), false);
    let resp = plugin
        .get_descendants(
            ctx(),
            TenantId(root),
            GetDescendantsOptions::new()
                .with_barrier_mode(BarrierMode::Ignore)
                .with_status(vec![SdkStatus::Active]),
        )
        .await
        .unwrap();

    let desc_ids: Vec<Uuid> = resp.items.iter().map(|t| t.id.0).collect();
    assert!(
        desc_ids.contains(&leaf),
        "Leaf (Active) must be emitted even though Mid (Suspended) is on the path"
    );
    assert!(
        !desc_ids.contains(&mid),
        "Mid (Suspended) must not be emitted when filter=[Active]"
    );
}

// ── Tests: get_descendants max_depth ─────────────────────────────────────

#[tokio::test]
async fn get_descendants_max_depth_limits_traversal() {
    // ROOT → CHILD → GRANDCHILD → GREAT
    let port = setup();
    let root = Uuid::new_v4();
    let child = Uuid::new_v4();
    let grandchild = Uuid::new_v4();
    let great = Uuid::new_v4();
    port.insert_tenant(root, None, ACTIVE, 0);
    port.insert_tenant(child, Some(root), ACTIVE, 1);
    port.insert_tenant(grandchild, Some(child), ACTIVE, 2);
    port.insert_tenant(great, Some(grandchild), ACTIVE, 3);
    // Self-rows
    for id in [root, child, grandchild, great] {
        port.insert_closure(id, id, 0);
    }
    // Ancestor rows
    port.insert_closure(root, child, 0);
    port.insert_closure(root, grandchild, 0);
    port.insert_closure(root, great, 0);
    port.insert_closure(child, grandchild, 0);
    port.insert_closure(child, great, 0);
    port.insert_closure(grandchild, great, 0);

    let plugin = make_plugin(Arc::clone(&port), false);

    // max_depth=1 → only CHILD
    let r1 = plugin
        .get_descendants(
            ctx(),
            TenantId(root),
            GetDescendantsOptions::new()
                .with_barrier_mode(BarrierMode::Ignore)
                .with_max_depth(1),
        )
        .await
        .unwrap();
    assert_eq!(r1.items.len(), 1);
    assert_eq!(r1.items[0].id.0, child);

    // max_depth=2 → CHILD + GRANDCHILD
    let r2 = plugin
        .get_descendants(
            ctx(),
            TenantId(root),
            GetDescendantsOptions::new()
                .with_barrier_mode(BarrierMode::Ignore)
                .with_max_depth(2),
        )
        .await
        .unwrap();
    let ids2: Vec<Uuid> = r2.items.iter().map(|t| t.id.0).collect();
    assert!(ids2.contains(&child));
    assert!(ids2.contains(&grandchild));
    assert!(!ids2.contains(&great));

    // max_depth=None → all three
    let r_all = plugin
        .get_descendants(
            ctx(),
            TenantId(root),
            GetDescendantsOptions::new().with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap();
    assert_eq!(r_all.items.len(), 3);
}

// ── Tests: TypesRegistry failure → Internal ───────────────────────────────

#[tokio::test]
async fn registry_fail_get_tenant_yields_internal() {
    let port = setup();
    let root = seed_root(&port, ACTIVE);

    let plugin = make_plugin(Arc::clone(&port), true);
    let err = plugin
        .get_tenant(ctx(), TenantId(root), GetTenantOptions::new())
        .await
        .unwrap_err();
    assert!(
        is_internal(&err),
        "registry failure must surface as Internal; got {err:?}"
    );
}

#[tokio::test]
async fn registry_fail_get_root_tenant_yields_internal() {
    let port = setup();
    seed_root(&port, ACTIVE);

    let plugin = make_plugin(Arc::clone(&port), true);
    let err = plugin
        .get_root_tenant(ctx(), GetRootTenantOptions::new())
        .await
        .unwrap_err();
    assert!(is_internal(&err));
}

#[tokio::test]
async fn registry_fail_get_tenants_yields_internal() {
    let port = setup();
    let root = seed_root(&port, ACTIVE);

    let plugin = make_plugin(Arc::clone(&port), true);
    let err = plugin
        .get_tenants(ctx(), GetTenantsRequest::new([TenantId(root)]))
        .await
        .unwrap_err();
    assert!(is_internal(&err));
}

#[tokio::test]
async fn registry_fail_get_ancestors_yields_internal() {
    let port = setup();
    let (_root, child) = seed_two_level(&port, ACTIVE, ACTIVE);

    let plugin = make_plugin(Arc::clone(&port), true);
    let err = plugin
        .get_ancestors(
            ctx(),
            TenantId(child),
            GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap_err();
    assert!(is_internal(&err));
}

#[tokio::test]
async fn registry_fail_get_descendants_yields_internal() {
    let port = setup();
    let (root, _child) = seed_two_level(&port, ACTIVE, ACTIVE);

    let plugin = make_plugin(Arc::clone(&port), true);
    let err = plugin
        .get_descendants(
            ctx(),
            TenantId(root),
            GetDescendantsOptions::new().with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap_err();
    assert!(is_internal(&err));
}

#[tokio::test]
async fn a_failed_registry_read_yields_internal_for_single_and_batch_hydration() {
    let port = setup();
    let root = seed_root(&port, ACTIVE);
    let port_dyn: Arc<dyn TenantHierarchyReadPort> = Arc::clone(&port) as _;
    let plugin = PluginImpl::new(port_dyn, TestRegistry::unavailable());

    let err = plugin
        .get_tenant(ctx(), TenantId(root), GetTenantOptions::new())
        .await
        .unwrap_err();
    assert!(is_internal(&err), "got {err:?}");
    let err = plugin
        .get_tenants(ctx(), GetTenantsRequest::new([TenantId(root)]))
        .await
        .unwrap_err();
    assert!(is_internal(&err), "got {err:?}");
}

/// A tenant whose type was deleted keeps its identifier on single and
/// batch hydration; only an unknown UUID fails the call.
#[tokio::test]
async fn a_deleted_tenant_type_hydrates_on_single_and_batch_reads() {
    let port = setup();
    let root = seed_root(&port, ACTIVE);
    let type_uuid = types_registry_sdk::GtsId::try_new(TEST_TYPE_ID)
        .expect("valid id")
        .to_uuid();
    port.rows
        .lock()
        .unwrap()
        .get_mut(&root)
        .expect("seeded")
        .tenant_type_uuid = type_uuid;
    let registry = MockTypesRegistry::new();
    registry.seed_entity(Seed::new(TEST_TYPE_ID, serde_json::json!({})).deleted());
    let port_dyn: Arc<dyn TenantHierarchyReadPort> = Arc::clone(&port) as _;
    let plugin = PluginImpl::new(port_dyn, Arc::new(registry));

    let info = plugin
        .get_tenant(ctx(), TenantId(root), GetTenantOptions::new())
        .await
        .unwrap()
        .tenant;
    assert_eq!(info.tenant_type.as_deref(), Some(TEST_TYPE_ID));
    let infos = plugin
        .get_tenants(ctx(), GetTenantsRequest::new([TenantId(root)]))
        .await
        .unwrap()
        .tenants;
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0].tenant_type.as_deref(), Some(TEST_TYPE_ID));
}

#[tokio::test]
async fn is_ancestor_not_affected_by_registry_failure() {
    // `is_ancestor` probes `tenants` for visibility and `tenant_closure` for
    // the edge — it never calls the registry. A failing registry must
    // not affect the result.
    let port = setup();
    let (root, child) = seed_two_level(&port, ACTIVE, ACTIVE);

    let plugin = make_plugin(Arc::clone(&port), true); // registry always fails
    let ok = plugin
        .is_ancestor(
            ctx(),
            IsAncestorRequest::new(TenantId(root), TenantId(child))
                .with_barrier_mode(BarrierMode::Ignore),
        )
        .await
        .unwrap()
        .is_ancestor;
    assert!(ok, "is_ancestor must not depend on TypesRegistry");
}

// ── Tests: ClientHub wiring contract ─────────────────────────────────────

/// Mirror the enabled plugin's `Gear::init` registration. Exercise gateway discovery
/// by resolving `dyn TenantResolverPluginBackend` under AM's GTS instance scope
/// and calling `get_tenant` through the hub.
#[tokio::test]
async fn client_hub_round_trip_resolves_registered_plugin() {
    use tenant_resolver_sdk::TenantResolverPluginSpecV1;
    use toolkit::ClientHub;
    use toolkit::client_hub::ClientScope;

    let port = setup();
    let root = seed_root(&port, ACTIVE);

    // Same instance-id derivation as `Gear::init`; mirror the literal
    // so a rename of the AM-builtin segment trips this test instead of
    // silently flipping TR-gateway selection.
    let instance_id = TenantResolverPluginSpecV1::gts_make_instance_id(
        "cf.builtin.account_management_tenant_resolver.plugin.v1",
    );

    let plugin: Arc<dyn TenantResolverPluginBackend> =
        Arc::new(make_plugin(Arc::clone(&port), false));

    let hub = ClientHub::new();
    hub.register_scoped::<dyn TenantResolverPluginBackend>(
        ClientScope::gts_id(&instance_id),
        Arc::clone(&plugin),
    );

    let resolved = hub
        .get_scoped::<dyn TenantResolverPluginBackend>(&ClientScope::gts_id(&instance_id))
        .expect("registered plugin must be resolvable under its gts-scoped key");

    let info = resolved
        .get_tenant(ctx(), TenantId(root), GetTenantOptions::new())
        .await
        .expect("resolved plugin must answer get_tenant against the seeded root")
        .tenant;

    assert_eq!(info.id.0, root);
    assert_eq!(info.status, SdkStatus::Active);
    assert!(info.parent_id.is_none(), "seeded tenant is the root");
}

/// Negative twin: a fresh `ClientHub` with no registration must miss
/// the same scoped lookup, surfacing `ScopedNotFound`. This pins that
/// the `enabled = false` branch of `Gear::init` -- which intentionally
/// skips both the types-registry advertise and the `register_scoped`
/// call -- leaves the hub clean from the TR gateway's perspective, so
/// AM does not accidentally win selection when an operator opts out.
#[tokio::test]
async fn client_hub_lookup_misses_when_plugin_not_registered() {
    use tenant_resolver_sdk::TenantResolverPluginSpecV1;
    use toolkit::ClientHub;
    use toolkit::client_hub::{ClientHubError, ClientScope};

    let instance_id = TenantResolverPluginSpecV1::gts_make_instance_id(
        "cf.builtin.account_management_tenant_resolver.plugin.v1",
    );

    let hub = ClientHub::new();
    // `Arc<dyn TenantResolverPluginBackend>` does not implement `Debug`,
    // so `expect_err` is unavailable -- match on the `Result` directly.
    match hub.get_scoped::<dyn TenantResolverPluginBackend>(&ClientScope::gts_id(&instance_id)) {
        Ok(_) => panic!("empty hub must not produce a resolved client"),
        Err(ClientHubError::ScopedNotFound { .. }) => {}
        Err(other) => panic!("expected ScopedNotFound, got {other:?}"),
    }
}

// ── Tests: the plugin contract's conformance suite ───────────────────────

/// A plugin over a fresh `FakePort` seeded from `tenants`. The registry
/// answers [`TEST_TYPE_ID`] for every tenant type, so the suite's tenants
/// carry that type.
async fn conformance_backend(tenants: Vec<TenantInfo>) -> Arc<dyn TenantResolverPluginBackend> {
    let port = setup();
    port.seed_tenants(&tenants);
    Arc::new(make_plugin(port, false))
}

#[tokio::test]
async fn passes_the_common_conformance_suite() {
    tenant_resolver_sdk::testing::conformance::common(conformance_backend, Some(TEST_TYPE_ID))
        .await;
}

#[tokio::test]
async fn passes_the_hierarchy_conformance_suite() {
    tenant_resolver_sdk::testing::conformance::hierarchy(conformance_backend, Some(TEST_TYPE_ID))
        .await;
}

// ── Tests: paging ─────────────────────────────────────────────────────────

/// A chain `root -> t1 -> ... -> t{len}` seeded through `seed_tenants`.
fn seed_chain(port: &FakePort, len: usize) -> Vec<TenantId> {
    let mut ids = vec![TenantId(Uuid::new_v4())];
    let mut tenants = vec![TenantInfo::new(ids[0], "root", SdkStatus::Active)];
    for i in 1..=len {
        let id = TenantId(Uuid::new_v4());
        tenants.push(
            TenantInfo::new(id, format!("t{i}"), SdkStatus::Active).with_parent_id(ids[i - 1]),
        );
        ids.push(id);
    }
    port.seed_tenants(&tenants);
    ids
}

/// AM enforces depth only in strict mode. Beyond `MAX_CURSOR_DEPTH`, fail with `Internal`
/// only if the page needs an unencodable continuation. Shallower page boundaries and
/// complete results remain valid.
#[tokio::test]
async fn a_page_ending_deeper_than_the_cursor_bound_fails_closed() {
    use tenant_resolver_sdk::paging::MAX_CURSOR_DEPTH;

    let port = setup();
    let chain = seed_chain(&port, MAX_CURSOR_DEPTH + 2);
    let plugin = make_plugin(Arc::clone(&port), false);
    let root = chain[0];
    let limit = |n: usize| u32::try_from(n).unwrap();

    let page = plugin
        .get_descendants(
            ctx(),
            root,
            GetDescendantsOptions::new().with_limit(limit(MAX_CURSOR_DEPTH)),
        )
        .await
        .expect("a page ending at the bound has a cursor");
    assert_eq!(page.items.len(), MAX_CURSOR_DEPTH);
    assert!(page.page_info.next_cursor.is_some());

    let err = plugin
        .get_descendants(
            ctx(),
            root,
            GetDescendantsOptions::new().with_limit(limit(MAX_CURSOR_DEPTH + 1)),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, CanonicalError::Internal { .. }),
        "a page ending below the bound fails closed; got {err:?}"
    );

    let whole = plugin
        .get_descendants(ctx(), root, GetDescendantsOptions::new())
        .await
        .expect("the whole chain fits one page");
    assert_eq!(whole.items.len(), MAX_CURSOR_DEPTH + 2);
    assert!(whole.page_info.next_cursor.is_none());
}

/// Paging walks the same subtree page after page: siblings by id, every
/// tenant once, the last page without a cursor.
#[tokio::test]
async fn get_descendants_pages_the_ordered_walk() {
    let port = setup();
    let root = TenantId(Uuid::new_v4());
    let mut tenants = vec![TenantInfo::new(root, "root", SdkStatus::Active)];
    let mut children: Vec<TenantId> = (0..7).map(|_| TenantId(Uuid::new_v4())).collect();
    for (i, child) in children.iter().enumerate() {
        tenants
            .push(TenantInfo::new(*child, format!("c{i}"), SdkStatus::Active).with_parent_id(root));
    }
    port.seed_tenants(&tenants);
    children.sort();
    let plugin = make_plugin(Arc::clone(&port), false);

    let mut seen = Vec::new();
    let mut options = GetDescendantsOptions::new().with_limit(3);
    let mut pages = 0;
    loop {
        let page = plugin
            .get_descendants(ctx(), root, options.clone())
            .await
            .unwrap();
        pages += 1;
        assert_eq!(page.tenant.id, root);
        seen.extend(page.items.iter().map(|t| t.id));
        match page.page_info.next_cursor {
            Some(cursor) => {
                options = GetDescendantsOptions::new()
                    .with_limit(3)
                    .with_cursor(cursor);
            }
            None => break,
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(seen, children, "siblings by id, each once");
}

#[tokio::test]
async fn get_tenants_rejects_too_many_ids() {
    let port = setup();
    let plugin = make_plugin(Arc::clone(&port), false);
    let ids: Vec<TenantId> = (0..=tenant_resolver_sdk::MAX_GET_TENANTS_IDS)
        .map(|_| TenantId(Uuid::new_v4()))
        .collect();
    let err = plugin
        .get_tenants(ctx(), GetTenantsRequest::new(ids))
        .await
        .unwrap_err();
    assert!(
        matches!(err, CanonicalError::InvalidArgument { .. }),
        "got {err:?}"
    );
}

// ── Tests: dependency text never reaches the logs ─────────────────────────

/// Text no log line may carry: it stands for a dependency's own detail.
const SENTINEL: &str = "SENTINEL-dependency-text-7f3a";

/// A failed registry read (single and batch) is logged with a reason code
/// and its category, never with the registry's text.
#[tokio::test]
#[tracing_test::traced_test]
async fn registry_failure_text_never_reaches_the_logs() {
    let port = setup();
    let (root, _child) = seed_two_level(&port, ACTIVE, ACTIVE);
    let registry = MockTypesRegistry::new();
    for call in [Call::BatchGet, Call::BatchResolve] {
        registry.inject(
            Fault::on(call).fail(
                CanonicalError::service_unavailable()
                    .with_detail(SENTINEL)
                    .create(),
            ),
        );
    }
    let port_dyn: Arc<dyn TenantHierarchyReadPort> = Arc::clone(&port) as _;
    let plugin = PluginImpl::new(port_dyn, Arc::new(registry));

    let err = plugin
        .get_tenant(ctx(), TenantId(root), GetTenantOptions::new())
        .await
        .unwrap_err();
    assert!(is_internal(&err), "got {err:?}");
    let err = plugin
        .get_descendants(ctx(), TenantId(root), GetDescendantsOptions::new())
        .await
        .unwrap_err();
    assert!(is_internal(&err), "got {err:?}");

    assert!(logs_contain("tenant_type_resolution_failed"));
    assert!(logs_contain("tenant_type_batch_resolution_failed"));
    assert!(
        logs_contain("Service Unavailable"),
        "the category is logged"
    );
    assert!(!logs_contain(SENTINEL), "the registry's text is not logged");
    assert!(!format!("{err:?}").contains(SENTINEL));
}

/// A port whose every read fails with a storage diagnostic.
struct FailingPort;

#[async_trait]
impl TenantHierarchyReadPort for FailingPort {
    async fn get(&self, _id: Uuid) -> Result<Option<TenantModel>, DomainError> {
        Err(DomainError::internal(SENTINEL))
    }

    async fn get_root(&self) -> Result<Vec<TenantModel>, DomainError> {
        Err(DomainError::internal(SENTINEL))
    }

    async fn get_bulk(
        &self,
        _ids: &[Uuid],
        _filter: &StatusFilter,
    ) -> Result<Vec<TenantModel>, DomainError> {
        Err(DomainError::internal(SENTINEL))
    }

    async fn get_ancestors(
        &self,
        _id: Uuid,
        _barrier_mode: PortBarrierMode,
    ) -> Result<Option<AncestorChain>, DomainError> {
        Err(DomainError::internal(SENTINEL))
    }

    async fn descendant_window(
        &self,
        _query: DescendantQuery,
    ) -> Result<DescendantWindow, DomainError> {
        Err(DomainError::internal(SENTINEL))
    }

    async fn is_ancestor(
        &self,
        _ancestor_id: Uuid,
        _descendant_id: Uuid,
        _barrier_mode: PortBarrierMode,
    ) -> Result<bool, DomainError> {
        Err(DomainError::internal(SENTINEL))
    }
}

/// A failed storage read is logged with a reason code and its category,
/// never with the storage diagnostic.
#[tokio::test]
#[tracing_test::traced_test]
async fn storage_failure_text_never_reaches_the_logs() {
    let plugin = PluginImpl::new(Arc::new(FailingPort), TestRegistry::ok());

    let err = plugin
        .get_root_tenant(ctx(), GetRootTenantOptions::new())
        .await
        .unwrap_err();
    assert!(is_internal(&err), "got {err:?}");
    let err = plugin
        .get_tenants(ctx(), GetTenantsRequest::new([TenantId(Uuid::new_v4())]))
        .await
        .unwrap_err();
    assert!(is_internal(&err), "got {err:?}");

    assert!(logs_contain("storage_read_failed"));
    assert!(
        !logs_contain(SENTINEL),
        "the storage diagnostic is not logged"
    );
    assert!(!format!("{err:?}").contains(SENTINEL));
}

mod storage;

#[tokio::test]
async fn descendants_return_the_pivot_from_the_page_snapshot() {
    let mut port = setup();
    // The parent was reactivated and the child created after the visibility probe.
    Arc::get_mut(&mut port).unwrap().probe_status = Some(SUSPENDED);
    let (parent, child) = seed_two_level(&port, ACTIVE, ACTIVE);
    let page = make_plugin(port, false)
        .get_descendants(ctx(), TenantId(parent), GetDescendantsOptions::new())
        .await
        .unwrap();
    assert_eq!(page.tenant.status, SdkStatus::Active);
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].id, TenantId(child));
}

#[tokio::test]
async fn a_starting_tenant_deleted_after_the_probe_is_not_found() {
    let mut port = setup();
    Arc::get_mut(&mut port).unwrap().vanish_after_probe = true;
    let id = Uuid::new_v4();
    port.insert_tenant(id, None, ACTIVE, 0);
    let err = make_plugin(port, false)
        .get_descendants(ctx(), TenantId(id), GetDescendantsOptions::new())
        .await
        .unwrap_err();
    assert!(is_tenant_not_found(&err));
}
