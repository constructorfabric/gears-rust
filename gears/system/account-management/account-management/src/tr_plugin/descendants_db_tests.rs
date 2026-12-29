//! `get_descendants` through the real port adapter and a real database.
//!
//! The answer is compared with a walk of the seeded tree in memory, and the
//! statements of a read are counted with the query recorder. The `pg` tests
//! need Docker and run with `--features integration`.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use sea_orm::ActiveValue;
use sea_orm_migration::MigratorTrait;
use tenant_resolver_sdk::{
    BarrierMode, GetDescendantsOptions, GetDescendantsResponse, TenantId, TenantRef,
    TenantResolverError, TenantResolverPluginClient, TenantStatus as SdkStatus,
};
use time::OffsetDateTime;
use toolkit_db::ConnectOpts;
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::secure::secure_insert_many;
use toolkit_db::test_support::{QueryRecorder, connect_with_recorder};
use toolkit_gts::gts_id;
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use super::PluginImpl;
use super::projection::map_status_to_sdk;
use crate::Migrator;
use crate::domain::tenant::hierarchy_read_port::{
    BarrierMode as PortBarrierMode, StatusFilter, TenantHierarchyReadPort,
};
use crate::domain::tenant::model::TenantStatus;
use crate::infra::storage::entity::{tenant_closure, tenants};
use crate::infra::storage::repo_impl::{AmDbProvider, TenantHierarchyReadAdapter};
use crate::infra::types_registry::test_helpers::ConstantTypeRegistry;

const TEST_TYPE_ID: &str = gts_id!("cf.core.test.tenant.v1~");

/// Every status filter a caller can send; the empty one means "all".
const STATUS_FILTERS: [&[SdkStatus]; 8] = [
    &[],
    &[SdkStatus::Active],
    &[SdkStatus::Suspended],
    &[SdkStatus::Deleted],
    &[SdkStatus::Active, SdkStatus::Suspended],
    &[SdkStatus::Active, SdkStatus::Deleted],
    &[SdkStatus::Suspended, SdkStatus::Deleted],
    &[SdkStatus::Active, SdkStatus::Suspended, SdkStatus::Deleted],
];

// ── Fixture ───────────────────────────────────────────────────────────────

struct Fixture {
    db: Arc<AmDbProvider>,
    port: Arc<TenantHierarchyReadAdapter>,
    plugin: PluginImpl,
    recorder: QueryRecorder,
}

impl Fixture {
    async fn connect(dsn: &str, opts: ConnectOpts) -> Self {
        let (db, recorder) = connect_with_recorder(dsn, opts).await.expect("connect");
        run_migrations_for_testing(&db, Migrator::migrations())
            .await
            .expect("migrate");
        let db: Arc<AmDbProvider> = Arc::new(AmDbProvider::new(db));
        let port = Arc::new(TenantHierarchyReadAdapter::new(Arc::clone(&db)));
        let plugin = PluginImpl::new(
            Arc::clone(&port) as Arc<dyn TenantHierarchyReadPort>,
            Arc::new(ConstantTypeRegistry(TEST_TYPE_ID)),
        );
        Self {
            db,
            port,
            plugin,
            recorder,
        }
    }

    /// One connection: every connection to `sqlite::memory:` is a database of
    /// its own.
    async fn sqlite() -> Self {
        let opts = ConnectOpts {
            max_conns: Some(1),
            ..ConnectOpts::default()
        };
        Self::connect("sqlite::memory:", opts).await
    }

    async fn insert(&self, tree: &[Node], closure: Vec<tenant_closure::ActiveModel>) {
        let conn = self.db.conn().expect("connection");
        let scope = AccessScope::allow_all();
        let rows = tree.iter().map(|node| node.row(tree)).collect();
        secure_insert_many::<tenants::Entity>(rows, &scope, &conn)
            .await
            .expect("seed tenants");
        secure_insert_many::<tenant_closure::Entity>(closure, &scope, &conn)
            .await
            .expect("seed closure");
    }

    async fn read(
        &self,
        id: Uuid,
        barrier_mode: BarrierMode,
        status: &[SdkStatus],
        max_depth: Option<u32>,
    ) -> Result<GetDescendantsResponse, TenantResolverError> {
        let options = GetDescendantsOptions {
            status: status.to_vec(),
            barrier_mode,
            max_depth,
        };
        self.plugin
            .get_descendants(&SecurityContext::anonymous(), TenantId(id), &options)
            .await
    }

    /// The bind parameters of each statement that one read sends.
    async fn statements(&self, id: Uuid, status: &[SdkStatus]) -> Vec<usize> {
        self.recorder.clear();
        self.read(id, BarrierMode::Respect, status, None)
            .await
            .expect("read");
        let events = self.recorder.events();
        events.iter().map(|event| event.param_count).collect()
    }
}

// ── Trees ─────────────────────────────────────────────────────────────────

/// One tenant of a seeded tree; `parent` is an index into the tree.
#[derive(Clone, Copy)]
struct Node {
    id: Uuid,
    parent: Option<usize>,
    status: TenantStatus,
    self_managed: bool,
}

impl Node {
    fn new(id: u128, parent: Option<usize>, status: TenantStatus) -> Self {
        Self {
            id: Uuid::from_u128(id),
            parent,
            status,
            self_managed: false,
        }
    }

    fn row(&self, tree: &[Self]) -> tenants::ActiveModel {
        let now = OffsetDateTime::now_utc();
        let deleted_at = matches!(self.status, TenantStatus::Deleted).then_some(now);
        // `take`: a broken tree may have a cycle.
        let depth = ancestors(tree, self.parent).take(tree.len()).count();
        tenants::ActiveModel {
            id: ActiveValue::Set(self.id),
            parent_id: ActiveValue::Set(self.parent.map(|parent| tree[parent].id)),
            name: ActiveValue::Set(format!("t-{}", self.id)),
            status: ActiveValue::Set(self.status.as_smallint()),
            self_managed: ActiveValue::Set(self.self_managed),
            tenant_type_uuid: ActiveValue::Set(Uuid::nil()),
            depth: ActiveValue::Set(i32::try_from(depth).expect("depth")),
            created_at: ActiveValue::Set(now),
            updated_at: ActiveValue::Set(now),
            deleted_at: ActiveValue::Set(deleted_at),
            retention_window_secs: ActiveValue::Set(None),
            claimed_by: ActiveValue::Set(None),
            claimed_at: ActiveValue::Set(None),
            terminal_failure_at: ActiveValue::Set(None),
        }
    }

    fn tenant_ref(&self, tree: &[Self]) -> TenantRef {
        TenantRef {
            id: TenantId(self.id),
            status: map_status_to_sdk(self.status).expect("visible"),
            tenant_type: Some(TEST_TYPE_ID.to_owned()),
            parent_id: self.parent.map(|parent| TenantId(tree[parent].id)),
            self_managed: self.self_managed,
        }
    }
}

/// `from` and every node above it.
fn ancestors(tree: &[Node], from: Option<usize>) -> impl Iterator<Item = usize> {
    std::iter::successors(from, |node| tree[*node].parent)
}

fn closure_row(
    ancestor: Uuid,
    descendant: Uuid,
    barrier: bool,
    status: TenantStatus,
) -> tenant_closure::ActiveModel {
    tenant_closure::ActiveModel {
        ancestor_id: ActiveValue::Set(ancestor),
        descendant_id: ActiveValue::Set(descendant),
        barrier: ActiveValue::Set(i16::from(barrier)),
        descendant_status: ActiveValue::Set(status.as_smallint()),
    }
}

/// The closure AM maintains for `tree`: nothing for a provisioning tenant,
/// and `barrier` over `(ancestor, descendant]`.
fn closure(tree: &[Node]) -> Vec<tenant_closure::ActiveModel> {
    let mut rows = Vec::new();
    for (index, node) in tree.iter().enumerate() {
        if matches!(node.status, TenantStatus::Provisioning) {
            continue;
        }
        let mut barrier = false;
        for ancestor in ancestors(tree, Some(index)) {
            rows.push(closure_row(
                tree[ancestor].id,
                node.id,
                barrier,
                node.status,
            ));
            barrier |= tree[ancestor].self_managed;
        }
    }
    rows
}

/// A tree of 60 tenants, the same on every run and more than ten levels deep:
/// every status, self-managed tenants with children, and siblings whose id
/// order is not the order they were created in. AM never leaves a live tenant
/// below a deleted one; `live_below_deleted` puts some there.
fn generated_tree(live_below_deleted: bool) -> Vec<Node> {
    let mut state = 1_u64;
    // splitmix64
    let mut next = move || {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    let mut tree = vec![Node::new(1, None, TenantStatus::Active)];
    // Indexes a new tenant can hang from: a provisioning one has no children.
    // A deleted one passes its status on, but only one level down.
    let mut parents = vec![0];
    while tree.len() < 60 {
        let recent = &parents[parents.len().saturating_sub(8)..];
        let parent = recent[usize::try_from(next() % 8).expect("small") % recent.len()];
        let inherit_deleted = !live_below_deleted && tree[parent].status == TenantStatus::Deleted;
        let status = match next() % 10 {
            _ if inherit_deleted => TenantStatus::Deleted,
            0 => TenantStatus::Provisioning,
            1..=3 => TenantStatus::Suspended,
            4 => TenantStatus::Deleted,
            _ => TenantStatus::Active,
        };
        if !inherit_deleted && !matches!(status, TenantStatus::Provisioning) {
            parents.push(tree.len());
        }
        tree.push(Node {
            self_managed: next().is_multiple_of(6),
            ..Node::new(u128::from(next()), Some(parent), status)
        });
    }
    tree
}

/// What the contract asks for: the pre-order walk below `pivot`, siblings by
/// id, a barrier cuts the branch, a tenant that fails the filter does not.
fn expected(
    tree: &[Node],
    pivot: usize,
    barrier_mode: BarrierMode,
    status: &[SdkStatus],
    max_depth: Option<u32>,
) -> Vec<TenantRef> {
    fn walk(
        tree: &[Node],
        node: usize,
        depth: u32,
        enter: &dyn Fn(&Node, u32) -> bool,
        out: &mut Vec<TenantRef>,
    ) {
        let mut children: Vec<usize> = (0..tree.len())
            .filter(|child| tree[*child].parent == Some(node) && enter(&tree[*child], depth))
            .collect();
        children.sort_by_key(|child| tree[*child].id);
        for child in children {
            out.push(tree[child].tenant_ref(tree));
            walk(tree, child, depth + 1, enter, out);
        }
    }
    let enter = |node: &Node, depth: u32| {
        let barrier = matches!(barrier_mode, BarrierMode::Respect) && node.self_managed;
        node.status != TenantStatus::Provisioning
            && !barrier
            && max_depth.is_none_or(|limit| depth <= limit)
    };
    let mut out = Vec::new();
    walk(tree, pivot, 1, &enter, &mut out);
    out.retain(|tenant| status.is_empty() || status.contains(&tenant.status));
    out
}

/// Read every subtree of `tree` with every filter and barrier mode, with and
/// without a depth limit, and compare each answer with [`expected`].
async fn assert_every_read_matches(fixture: &Fixture, tree: &[Node]) {
    fixture.insert(tree, closure(tree)).await;
    for (pivot, node) in tree.iter().enumerate() {
        if matches!(node.status, TenantStatus::Provisioning) {
            continue;
        }
        for barrier_mode in [BarrierMode::Respect, BarrierMode::Ignore] {
            for status in STATUS_FILTERS {
                for max_depth in [None, Some(0), Some(1), Some(3)] {
                    let answer = fixture
                        .read(node.id, barrier_mode, status, max_depth)
                        .await
                        .expect("read");
                    let call = format!("{} {barrier_mode:?} {status:?} {max_depth:?}", node.id);
                    assert_eq!(answer.tenant, node.tenant_ref(tree), "{call}");
                    assert_eq!(
                        answer.descendants,
                        expected(tree, pivot, barrier_mode, status, max_depth),
                        "{call}"
                    );
                }
            }
        }
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn every_read_of_a_generated_tree_matches_the_walk_in_memory() {
    for live_below_deleted in [false, true] {
        let tree = generated_tree(live_below_deleted);
        assert_every_read_matches(&Fixture::sqlite().await, &tree).await;
    }
}

#[tokio::test]
async fn deleted_tenants_add_no_statement_and_no_bind_parameter() {
    let mut seen = Vec::new();
    for deleted in [2, 50] {
        let fixture = Fixture::sqlite().await;
        // root -> suspended -> active, and the deleted tenants below the root.
        let mut tree = vec![
            Node::new(1, None, TenantStatus::Active),
            Node::new(2, Some(0), TenantStatus::Suspended),
            Node::new(3, Some(1), TenantStatus::Active),
        ];
        tree.extend((0..deleted).map(|n| Node::new(10 + n, Some(0), TenantStatus::Deleted)));
        fixture.insert(&tree, closure(&tree)).await;

        let mut per_filter = Vec::new();
        for status in STATUS_FILTERS {
            per_filter.push(fixture.statements(tree[0].id, status).await);
        }
        seen.push(per_filter);
    }
    assert_eq!(seen[0], seen[1], "bind parameters per statement and filter");
    let [_, active, _, _, active_suspended, ..] = &seen[0][..] else {
        unreachable!("one entry per filter")
    };
    // The probe of the starting tenant and the subtree; the parents that fail
    // the filter take one more.
    assert_eq!(active_suspended.len(), 2);
    assert_eq!(active.len(), 3);
}

#[tokio::test]
async fn a_repeated_status_adds_no_bind_parameter() {
    let fixture = Fixture::sqlite().await;
    let tree = small_tree();
    fixture.insert(&tree, closure(&tree)).await;

    let once = fixture.statements(tree[0].id, &[SdkStatus::Active]).await;
    let repeated = fixture
        .statements(tree[0].id, &[SdkStatus::Active; 50])
        .await;
    assert_eq!(repeated, once);
}

#[tokio::test]
async fn only_the_parents_of_a_returned_tenant_are_read_past_the_filter() {
    use TenantStatus::{Active, Deleted, Suspended};
    let fixture = Fixture::sqlite().await;
    let tree = [
        Node::new(1, None, Active),
        Node::new(2, Some(0), Suspended),
        Node::new(3, Some(1), Suspended),
        Node::new(4, Some(2), Active),
        // Nothing active below these.
        Node::new(5, Some(0), Suspended),
        Node::new(6, Some(1), Deleted),
    ];
    fixture.insert(&tree, closure(&tree)).await;

    let read = |status| {
        let filter = StatusFilter::VisibleIn(vec![status]);
        let port = Arc::clone(&fixture.port);
        async move {
            let rows = port
                .get_descendants(Uuid::from_u128(1), PortBarrierMode::Respect, &filter)
                .await
                .expect("read");
            let mut ids: Vec<u128> = rows.iter().map(|row| row.id.as_u128()).collect();
            ids.sort_unstable();
            ids
        }
    };
    assert_eq!(read(Active).await, [2, 3, 4]);
    assert_eq!(read(Suspended).await, [2, 3, 5]);
    assert_eq!(read(Deleted).await, [2, 6]);
}

// ── Broken hierarchies ────────────────────────────────────────────────────
//
// `SQLite` has no foreign keys here, so every broken shape can be seeded.

/// root 1 -> suspended 2 -> active 3, and a deleted tenant 4 below the root.
fn small_tree() -> Vec<Node> {
    vec![
        Node::new(1, None, TenantStatus::Active),
        Node::new(2, Some(0), TenantStatus::Suspended),
        Node::new(3, Some(1), TenantStatus::Active),
        Node::new(4, Some(0), TenantStatus::Deleted),
    ]
}

/// What a read of the root answers over `tree` and the closure `rows`.
async fn read_root(
    tree: &[Node],
    rows: Vec<tenant_closure::ActiveModel>,
    status: &[SdkStatus],
) -> Result<Vec<u128>, TenantResolverError> {
    let fixture = Fixture::sqlite().await;
    fixture.insert(tree, rows).await;
    let answer = fixture
        .read(tree[0].id, BarrierMode::Respect, status, None)
        .await?;
    Ok(answer
        .descendants
        .iter()
        .map(|tenant| tenant.id.0.as_u128())
        .collect())
}

fn assert_internal(answer: &Result<Vec<u128>, TenantResolverError>, what: &str) {
    assert!(
        matches!(answer, Err(TenantResolverError::Internal(_))),
        "{what}: {answer:?}"
    );
}

#[tokio::test]
async fn a_broken_hierarchy_at_a_returned_tenant_is_an_error() {
    let root = Uuid::from_u128(1);
    let active = [SdkStatus::Active];

    let tree = small_tree();
    let mut rows = closure(&tree);
    let gone = Uuid::from_u128(9);
    rows.push(closure_row(root, gone, false, TenantStatus::Active));
    assert_internal(&read_root(&tree, rows, &active).await, "no tenant");

    let mut tree = small_tree();
    let mut rows = closure(&tree);
    tree.push(Node::new(9, Some(0), TenantStatus::Provisioning));
    rows.push(closure_row(root, gone, false, TenantStatus::Active));
    assert_internal(&read_root(&tree, rows, &active).await, "provisioning");

    let tree = small_tree();
    let mut rows = closure(&tree);
    let parent = closure_row(root, tree[1].id, false, TenantStatus::Suspended);
    rows.retain(|row| *row != parent);
    assert_internal(&read_root(&tree, rows, &active).await, "parent not below");

    let mut tree = small_tree();
    let rows = closure(&tree);
    tree[1].parent = Some(2);
    assert_internal(&read_root(&tree, rows, &active).await, "cycle");
}

/// The filter keeps the other tenants out of the read, and with them what is
/// wrong there: the integrity check looks at the whole hierarchy.
#[tokio::test]
async fn a_broken_hierarchy_elsewhere_is_an_error_only_without_a_filter() {
    let tree = small_tree();
    let mut rows = closure(&tree);
    rows.push(closure_row(
        tree[0].id,
        Uuid::from_u128(9),
        false,
        TenantStatus::Deleted,
    ));
    assert_internal(&read_root(&tree, rows.clone(), &[]).await, "no filter");
    let answer = read_root(&tree, rows, &[SdkStatus::Active]).await;
    assert_eq!(answer.expect("read"), [3]);
}

/// The path from the root is whole in both cases, so the tenant is returned.
#[tokio::test]
async fn a_closure_row_that_the_path_does_not_need_can_be_missing() {
    let tree = small_tree();
    for ancestor in [tree[1].id, tree[2].id] {
        let mut rows = closure(&tree);
        let gone = closure_row(ancestor, tree[2].id, false, TenantStatus::Active);
        rows.retain(|row| *row != gone);
        let answer = read_root(&tree, rows, &[SdkStatus::Active]).await;
        assert_eq!(answer.expect("read"), [3], "without {ancestor} -> 3");
    }
}

/// AM keeps the two statuses equal. When they differ, the one in the closure
/// selects the row and the one of the tenant has to pass the filter as well.
#[tokio::test]
async fn a_stale_closure_status_never_adds_a_tenant_to_the_answer() {
    let active = [SdkStatus::Active];

    let tree = small_tree();
    let mut stale = tree.clone();
    stale[3].status = TenantStatus::Active;
    let answer = read_root(&tree, closure(&stale), &active).await;
    assert_eq!(answer.expect("read"), [3]);

    stale[2].status = TenantStatus::Deleted;
    let answer = read_root(&tree, closure(&stale), &active).await;
    assert_eq!(answer.expect("read"), Vec::<u128>::new());
}

#[cfg(feature = "integration")]
mod pg {
    use std::ops::RangeInclusive;

    use sea_orm::ConnectionTrait;
    use testcontainers::{ContainerAsync, ImageExt, runners::AsyncRunner};
    use testcontainers_modules::postgres::Postgres;

    use super::*;

    /// The fixture, the DSN for a raw connection, and the server they use.
    async fn postgres() -> (Fixture, String, ContainerAsync<Postgres>) {
        let container = test_containers::postgres()
            .with_env_var("POSTGRES_PASSWORD", "pass")
            .with_env_var("POSTGRES_USER", "user")
            .with_env_var("POSTGRES_DB", "app")
            .start()
            .await
            .expect("postgres");
        let port = container.get_host_port_ipv4(5432).await.expect("port");
        let dsn = format!("postgres://user:pass@127.0.0.1:{port}/app");
        let fixture = Fixture::connect(&dsn, ConnectOpts::default()).await;
        (fixture, dsn, container)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_read_of_a_generated_tree_matches_the_walk_in_memory() {
        let (fixture, _, _container) = postgres().await;
        assert_every_read_matches(&fixture, &generated_tree(false)).await;
    }

    /// `PostgreSQL` takes at most 65,535 bind parameters in a statement.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_subtree_larger_than_the_bind_limit_is_read() {
        const SUSPENDED: RangeInclusive<u128> = 2..=101;
        const ACTIVE: RangeInclusive<u128> = 102..=70_001;

        let (fixture, dsn, _container) = postgres().await;
        // root 1 -> 100 suspended tenants -> 69,900 active ones.
        sea_orm::Database::connect(&dsn)
            .await
            .expect("raw connection")
            .execute_unprepared(
                "INSERT INTO tenants (id, parent_id, name, status, tenant_type_uuid, depth)
                 SELECT lpad(to_hex(n), 32, '0')::uuid,
                        CASE WHEN n > 1 THEN lpad(to_hex(CASE WHEN n > 101 THEN 2 + n % 100 ELSE 1 END), 32, '0')::uuid END,
                        't-' || n,
                        CASE WHEN n BETWEEN 2 AND 101 THEN 2 ELSE 1 END,
                        lpad('', 32, '0')::uuid,
                        CASE WHEN n = 1 THEN 0 WHEN n <= 101 THEN 1 ELSE 2 END
                 FROM generate_series(1, 70001) n;
                 INSERT INTO tenant_closure (ancestor_id, descendant_id, descendant_status)
                 SELECT id, id, status FROM tenants
                 UNION ALL SELECT parent_id, id, status FROM tenants WHERE depth > 0
                 UNION ALL SELECT lpad('1', 32, '0')::uuid, id, status FROM tenants WHERE depth > 1;
                 ANALYZE;",
            )
            .await
            .expect("seed");

        let root = Uuid::from_u128(1);
        let below = |parent: u128| ACTIVE.filter(move |n| 2 + n % 100 == parent);
        let all: Vec<u128> = SUSPENDED
            .flat_map(|parent| std::iter::once(parent).chain(below(parent)))
            .collect();
        let active: Vec<u128> = SUSPENDED.flat_map(below).collect();

        for (status, expected) in [(&[][..], all), (&[SdkStatus::Active], active)] {
            let answer = fixture
                .read(root, BarrierMode::Respect, status, None)
                .await
                .expect("read");
            let ids: Vec<u128> = answer
                .descendants
                .iter()
                .map(|t| t.id.0.as_u128())
                .collect();
            assert!(ids == expected, "{status:?}: {} ids", ids.len());
        }
    }
}
