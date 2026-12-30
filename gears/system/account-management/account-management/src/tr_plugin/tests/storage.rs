//! Exercise the real read port, including the upgrade from the pre-path schema.
use super::*;
use crate::Migrator;
use crate::infra::storage::entity::{tenant_closure, tenants};
use crate::infra::storage::repo_impl::{AmDbProvider, TenantHierarchyReadAdapter};
use sea_orm::{ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter};
use sea_orm_migration::MigratorTrait;
use tenant_resolver_sdk::testing::{TenantTree, conformance};
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::secure::{SecureDeleteExt, SecureInsertManyExt, SecureUpdateExt};
use toolkit_db::test_support::{QueryKind, QueryRecorder, connect_with_recorder};
use toolkit_security::AccessScope;

struct Store {
    plugin: PluginImpl,
    db: Arc<AmDbProvider>,
    recorder: QueryRecorder,
}

/// Seed an existing hierarchy with native UUID binds, then backfill tenant paths.
/// All fixtures have parents before children, even when sibling order varies.
async fn upgrade(dsn: &str, nodes: &[TenantInfo]) -> Store {
    let (db, recorder) = connect_with_recorder(
        dsn,
        toolkit_db::ConnectOpts {
            max_conns: Some(1),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let mut before = Migrator::migrations();
    before.truncate(9);
    run_migrations_for_testing(&db, before).await.unwrap();
    let provider = Arc::new(AmDbProvider::new(db.clone()));
    let conn = provider.conn().unwrap();
    let scope = AccessScope::allow_all();
    let by_id: HashMap<_, _> = nodes.iter().map(|t| (t.id, t)).collect();
    for batch in nodes.chunks(400) {
        let mut rows = Vec::new();
        let mut edges = Vec::new();
        for node in batch {
            let status = TenantStatus::try_from(node.status).unwrap().as_smallint();
            let mut ancestor = node;
            let mut barrier = false;
            let mut depth = 0;
            loop {
                edges.push(tenant_closure::ActiveModel {
                    ancestor_id: Set(ancestor.id.0),
                    descendant_id: Set(node.id.0),
                    barrier: Set(i16::from(barrier)),
                    descendant_status: Set(status),
                });
                let Some(parent) = ancestor.parent_id else {
                    break;
                };
                barrier |= ancestor.self_managed;
                ancestor = by_id[&parent];
                depth += 1;
            }
            rows.push(tenants::ActiveModel {
                id: Set(node.id.0),
                parent_id: Set(node.parent_id.map(|t| t.0)),
                name: Set(node.name.clone()),
                status: Set(status),
                self_managed: Set(node.self_managed),
                tenant_type_uuid: Set(Uuid::nil()),
                depth: Set(depth),
                ..Default::default()
            });
        }
        tenants::Entity::insert_many(rows)
            .secure()
            .scope_unchecked(&scope)
            .unwrap()
            .exec(&conn)
            .await
            .unwrap();
        tenant_closure::Entity::insert_many(edges)
            .secure()
            .scope_unchecked(&scope)
            .unwrap()
            .exec(&conn)
            .await
            .unwrap();
        recorder.clear();
    }
    run_migrations_for_testing(&db, Migrator::migrations())
        .await
        .unwrap();
    recorder.clear();
    let plugin = PluginImpl::new(
        Arc::new(TenantHierarchyReadAdapter::new(Arc::clone(&provider))),
        TestRegistry::ok(),
    );
    Store {
        plugin,
        db: provider,
        recorder,
    }
}

const SQLITE: &str = "sqlite::memory:";

#[tokio::test]
async fn sqlite_conformance() {
    let build = |nodes: Vec<TenantInfo>| async move {
        Arc::new(upgrade(SQLITE, &nodes).await.plugin) as Arc<dyn TenantResolverPluginBackend>
    };
    conformance::common(build, Some(TEST_TYPE_ID)).await;
    conformance::hierarchy(build, Some(TEST_TYPE_ID)).await;
}

fn active() -> TenantInfo {
    TenantInfo::new(TenantId(Uuid::new_v4()), "tenant", SdkStatus::Active)
        .with_tenant_type(TEST_TYPE_ID)
}

async fn depth_and_order(dsn: &str) {
    let mut nodes = vec![active()];
    for _ in 0..87 {
        nodes.push(active().with_parent_id(nodes.last().unwrap().id));
    }
    nodes.push(active().with_parent_id(nodes[64].id));
    let db = upgrade(dsn, &nodes).await;
    let root = nodes[0].id;
    let without_path = tenants::ActiveModel {
        id: Set(Uuid::new_v4()),
        parent_id: Set(Some(root.0)),
        name: Set("missing-path".to_owned()),
        status: Set(0),
        self_managed: Set(false),
        tenant_type_uuid: Set(Uuid::nil()),
        depth: Set(1),
        ..Default::default()
    };
    let failed = tenants::Entity::insert_many([without_path])
        .secure()
        .scope_unchecked(&AccessScope::allow_all())
        .unwrap()
        .exec(&db.db.conn().unwrap())
        .await;
    assert!(failed.is_err(), "missing tenant path must be rejected");
    let pivots = [nodes[62].id, nodes[63].id, nodes[64].id, nodes[65].id];
    // Resume inside the overflow bucket after the old leaf disappeared.
    let mut missing: Vec<_> = nodes[1..=64].iter().map(|node| node.id).collect();
    missing.push(TenantId(Uuid::new_v4()));
    let expected = TenantTree::new(nodes);
    let options = GetDescendantsOptions::new().with_limit(3);
    let cursor = tenant_resolver_sdk::cursor_after(root, &options, &missing).unwrap();
    let options = options.with_cursor(cursor);
    let actual = db
        .plugin
        .get_descendants(ctx(), root, options.clone())
        .await
        .unwrap();
    assert_eq!(actual, expected.get_descendants(root, &options).unwrap());
    for pivot in pivots {
        let mut options = GetDescendantsOptions::new().with_limit(3);
        loop {
            let page = db
                .plugin
                .get_descendants(ctx(), pivot, options.clone())
                .await
                .unwrap();
            assert_eq!(page, expected.get_descendants(pivot, &options).unwrap());
            let Some(cursor) = page.page_info.next_cursor else {
                break;
            };
            options = options.with_cursor(cursor);
        }
    }
    for depth in [0, 1, 63, 64, 65, u32::MAX] {
        let mut options = GetDescendantsOptions::new()
            .with_limit(1)
            .with_max_depth(depth);
        loop {
            let page = db
                .plugin
                .get_descendants(ctx(), root, options.clone())
                .await
                .unwrap();
            assert_eq!(page, expected.get_descendants(root, &options).unwrap());
            let Some(cursor) = page.page_info.next_cursor else {
                break;
            };
            options = options.with_cursor(cursor);
        }
    }
}

#[tokio::test]
async fn sqlite_index_prefix_and_deep_pivots() {
    depth_and_order(SQLITE).await;
}

#[tokio::test]
async fn repeated_descendant_statuses_fit_the_sqlite_bind_limit() {
    let root = active();
    let child = active().with_parent_id(root.id);
    let store = upgrade(SQLITE, &[root.clone(), child.clone()]).await;
    let options = GetDescendantsOptions::new().with_status(vec![SdkStatus::Active; 33_000]);
    let page = store
        .plugin
        .get_descendants(ctx(), root.id, options)
        .await
        .unwrap();
    assert_eq!(page.items, [tenant_resolver_sdk::TenantRef::from(child)]);
}

#[tokio::test]
async fn a_path_alone_cannot_grant_membership_even_under_ignore() {
    let root = active();
    let child = active().with_parent_id(root.id);
    let store = upgrade(SQLITE, &[root.clone(), child.clone()]).await;
    tenant_closure::Entity::delete_many()
        .filter(tenant_closure::Column::AncestorId.eq(root.id.0))
        .filter(tenant_closure::Column::DescendantId.eq(child.id.0))
        .secure()
        .scope_with(&AccessScope::allow_all())
        .exec(&store.db.conn().unwrap())
        .await
        .unwrap();
    for mode in [BarrierMode::Respect, BarrierMode::Ignore] {
        let options = GetDescendantsOptions::new().with_barrier_mode(mode);
        let page = store
            .plugin
            .get_descendants(ctx(), root.id, options)
            .await
            .unwrap();
        assert!(page.items.is_empty());
        assert!(page.page_info.next_cursor.is_none());
    }
}

#[tokio::test]
async fn a_barred_parent_outside_the_page_fails_closed() {
    let root = active();
    let mid = active().with_parent_id(root.id);
    let leaf = active().with_parent_id(mid.id);
    let store = upgrade(SQLITE, &[root.clone(), mid.clone(), leaf]).await;
    let opts = GetDescendantsOptions::new().with_limit(1);
    let first = store
        .plugin
        .get_descendants(ctx(), root.id, opts.clone())
        .await
        .unwrap();
    let cursor = first.page_info.next_cursor.unwrap();
    // Simulate a broken conversion where the leaf edge remained visible.
    tenant_closure::Entity::update_many()
        .col_expr(
            tenant_closure::Column::Barrier,
            sea_orm::sea_query::Expr::value(1_i16),
        )
        .filter(tenant_closure::Column::AncestorId.eq(root.id.0))
        .filter(tenant_closure::Column::DescendantId.eq(mid.id.0))
        .secure()
        .scope_with(&AccessScope::allow_all())
        .exec(&store.db.conn().unwrap())
        .await
        .unwrap();
    let err = store
        .plugin
        .get_descendants(ctx(), root.id, opts.with_cursor(cursor))
        .await
        .unwrap_err();
    assert!(is_internal(&err));
}

#[tokio::test]
async fn a_path_that_skips_the_actual_parent_is_internal() {
    let root = active();
    let mid = active().with_parent_id(root.id);
    let leaf = active().with_parent_id(mid.id);
    let store = upgrade(SQLITE, &[root.clone(), mid, leaf.clone()]).await;
    tenants::Entity::update_many()
        .col_expr(
            tenants::Column::Path,
            sea_orm::sea_query::Expr::value(format!("/{}/{}", root.id.0, leaf.id.0)),
        )
        .filter(tenants::Column::Id.eq(leaf.id.0))
        .secure()
        .scope_with(&AccessScope::allow_all())
        .exec(&store.db.conn().unwrap())
        .await
        .unwrap();
    let err = store
        .plugin
        .get_descendants(ctx(), root.id, GetDescendantsOptions::new())
        .await
        .unwrap_err();
    assert!(is_internal(&err));
}

/// A one-item final page must seek by path. Scanning every edge from the
/// beginning and filtering on the cursor would also pass the result checks.
async fn check_last_seek(dsn: &str, sql: &str) {
    use sea_orm::ConnectionTrait;
    let conn = sea_orm::Database::connect(dsn).await.unwrap();
    let backend = conn.get_database_backend();
    let (explain, field, range) = match backend {
        sea_orm::DatabaseBackend::Sqlite => ("EXPLAIN QUERY PLAN", "detail", "<expr>>?"),
        _ => ("EXPLAIN", "QUERY PLAN", "substr("),
    };
    let plan = conn
        .query_all_raw(sea_orm::Statement::from_string(
            backend,
            format!("{explain} {sql}"),
        ))
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.try_get::<String>("", field).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        plan.contains("pk_tenant_closure")
            || plan.contains("sqlite_autoindex_tenant_closure_1")
            || plan.contains("idx_tenant_closure_descendant"),
        "expected a keyed membership probe: {plan}"
    );
    let index = plan
        .split_once("idx_tenants__path")
        .expect("tenant path index")
        .1;
    let indexed_range = if backend == sea_orm::DatabaseBackend::Sqlite {
        index.lines().next().unwrap()
    } else {
        index
            .lines()
            .skip(1)
            .find(|line| line.contains("Index Cond:"))
            .unwrap()
    };
    assert!(
        indexed_range.contains(range) && indexed_range.contains('>'),
        "{plan}"
    );
}

/// Pin the SQL issued to storage, including the last partial page. A LIMIT
/// applied after loading all rows or a full hydration on every page fails.
async fn cost(dsn: &str, n: usize) {
    let root = active();
    let mut nodes = vec![root.clone()];
    nodes.extend((0..n).map(|_| active().with_parent_id(root.id)));
    let store = upgrade(dsn, &nodes).await;
    let tree = TenantTree::new(nodes);
    let mut options = GetDescendantsOptions::new().with_limit(5000);
    let mut received = 0;
    let mut elapsed = std::time::Duration::ZERO;
    loop {
        store.recorder.clear();
        let started = std::time::Instant::now();
        let page = store
            .plugin
            .get_descendants(ctx(), root.id, options.clone())
            .await
            .unwrap();
        let took = started.elapsed();
        elapsed += took;
        assert_eq!(page, tree.get_descendants(root.id, &options).unwrap());
        let reads: Vec<_> = store
            .recorder
            .events()
            .into_iter()
            .filter(|q| q.kind == QueryKind::Select)
            .collect();
        assert_eq!(
            reads.len(),
            3,
            "visibility, pivot path and one bounded seek"
        );
        let seek = &reads[2];
        assert!(
            seek.raw_sql.contains("LIMIT 5001")
                && seek.raw_sql.contains("ORDER BY")
                && seek.raw_sql.contains("substr")
                && seek.raw_sql.contains("IS NOT NULL")
                && !seek.raw_sql.contains("OFFSET"),
            "{}",
            seek.raw_sql
        );
        assert!(seek.in_tx && reads[1].tx_id == seek.tx_id);
        assert_eq!(
            seek.param_count, 5,
            "bind both path bounds, ancestor, barrier and limit, but keep provisioning constant"
        );
        eprintln!(
            "n={n} after={received} selects={} emitted={} page_us={} total_us={}",
            reads.len(),
            page.items.len(),
            took.as_micros(),
            elapsed.as_micros()
        );
        if n == 5001 && received == 5000 {
            check_last_seek(dsn, &seek.raw_sql).await;
        }
        received += page.items.len();
        let Some(cursor) = page.page_info.next_cursor else {
            break;
        };
        options = options.with_cursor(cursor);
    }
    assert_eq!(received, n);
    if n == 5001 {
        let options = GetDescendantsOptions::new()
            .with_limit(5000)
            .with_status([SdkStatus::Active]);
        let first = store
            .plugin
            .get_descendants(ctx(), root.id, options.clone())
            .await
            .unwrap();
        store.recorder.clear();
        let options = options.with_cursor(first.page_info.next_cursor.unwrap());
        let last = store
            .plugin
            .get_descendants(ctx(), root.id, options)
            .await
            .unwrap();
        assert_eq!(last.items.len(), 1);
        let query = store
            .recorder
            .events()
            .into_iter()
            .find(|r| r.raw_sql.contains("substr"))
            .unwrap();
        check_last_seek(dsn, &query.raw_sql).await;
    }
}

#[tokio::test]
async fn sqlite_source_cost() {
    for n in [5000, 5001, 15_000] {
        let dir = tempfile::tempdir().unwrap();
        cost(
            &format!("sqlite://{}/am.db?mode=rwc", dir.path().display()),
            n,
        )
        .await;
    }
}

#[cfg(feature = "integration")]
async fn postgres_path_roundtrip(dsn: &str) {
    use crate::infra::storage::migrations::m0010_descendant_paths::Migration;
    use sea_orm_migration::{MigrationTrait, SchemaManager};

    let root = active();
    let child = active().with_parent_id(root.id);
    let store = upgrade(dsn, &[root.clone(), child.clone()]).await;
    let conn = sea_orm::Database::connect(dsn).await.unwrap();
    let manager = SchemaManager::new(&conn);
    Migration.down(&manager).await.unwrap();
    assert!(!manager.has_column("tenants", "path").await.unwrap());
    assert!(!manager.has_column("tenant_closure", "path").await.unwrap());
    Migration.up(&manager).await.unwrap();
    let page = store
        .plugin
        .get_descendants(ctx(), root.id, GetDescendantsOptions::new())
        .await
        .unwrap();
    assert_eq!(page.items, [tenant_resolver_sdk::TenantRef::from(&child)]);
}

#[cfg(feature = "integration")]
#[tokio::test]
async fn postgres_descendant_pages() {
    use sea_orm::ConnectionTrait;
    use testcontainers::{ImageExt, runners::AsyncRunner};
    let container = test_containers::postgres()
        .with_env_var("POSTGRES_PASSWORD", "pass")
        .with_env_var("POSTGRES_USER", "user")
        .with_env_var("POSTGRES_DB", "app")
        .start()
        .await
        .unwrap();
    let port = container.get_host_port_ipv4(5432).await.unwrap();
    let base = format!("postgres://user:pass@127.0.0.1:{port}");
    let admin = sea_orm::Database::connect(format!("{base}/app"))
        .await
        .unwrap();
    // The conformance suite reads earlier fixtures after building later ones.
    let fresh = || async {
        let name = format!("test_{}", Uuid::new_v4().simple());
        admin
            .execute_unprepared(&format!("CREATE DATABASE {name}"))
            .await
            .unwrap();
        format!("{base}/{name}")
    };
    let build = |nodes: Vec<TenantInfo>| async move {
        Arc::new(upgrade(&fresh().await, &nodes).await.plugin)
            as Arc<dyn TenantResolverPluginBackend>
    };
    conformance::common(build, Some(TEST_TYPE_ID)).await;
    conformance::hierarchy(build, Some(TEST_TYPE_ID)).await;
    postgres_path_roundtrip(&fresh().await).await;
    depth_and_order(&fresh().await).await;
    for n in [5000, 5001, 15_000] {
        cost(&fresh().await, n).await;
    }
}
