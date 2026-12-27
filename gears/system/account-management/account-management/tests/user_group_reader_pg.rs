//! AM behind the Identity Resolver with a real Postgres: the scenarios of
//! `common/reader.rs` and `common/process_reader.rs`, and what depends on the
//! pool, the locks and the plans of the database.
//!
//! `cargo test -p cf-gears-account-management --features integration
//!  --test user_group_reader_pg -- --test-threads=2`

#![cfg(feature = "integration")]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

#[macro_use]
mod common;
#[path = "common/process.rs"]
mod process;
#[macro_use]
#[path = "common/process_reader.rs"]
mod process_reader;

use std::sync::Arc;
use std::time::{Duration, Instant};

use account_management::domain::error::DomainError;
use account_management::domain::tenant::TenantRepo;
use account_management::domain::tenant::retention::HardDeleteOutcome;
use account_management::domain::user_group::grants::GrantMode;
use account_management::domain::user_group::membership::model::MAX_GROUPS_PER_USER;
use account_management::domain::user_group::model::NewUserGroup;
use account_management::domain::user_group::reader::MembershipReadRepo;
use account_management::infra::storage::entity::tenants;
use account_management::infra::storage::repo_impl::MembershipReadRepoImpl;
use account_management::infra::user_group::outbox::{self, AUDIT_PARTITIONS, OUTBOX_TABLE_PREFIX};
use futures::future::BoxFuture;
use identity_resolver_sdk::IdentityResolverApi;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, EntityTrait, QueryFilter, TransactionTrait,
};
use serde_json::json;
use time::OffsetDateTime;
use toolkit::ClientHub;
use toolkit_db::secure::SecureUpdateExt;
use toolkit_security::AccessScope;
use uuid::Uuid;

use common::driver_log::logged;
use common::groups::{UnkeyedGroups, group_name};
use common::membership::{Members, assert_fresh};
use common::pg::{PgHarness, bring_up_postgres};
use common::reader::{
    a_confirmed_removal_is_seen_through_another_pool, a_missing_table_is_inconsistent,
    a_read_without_a_free_connection_ends_in_time, the_plugin_passes_the_suite,
};
use common::resolver::{groups_of, resolver};
use common::{DELETED, Harness, allow_all, pool, seed_active_child, sorted, stamp_retention_claim};
use process::{Data, Process};

async fn postgres() -> PgHarness {
    bring_up_postgres()
        .await
        .expect("postgres testcontainer (Docker daemon required)")
}

async fn database() -> (Harness, PgHarness) {
    let postgres = postgres().await;
    (postgres.harness(), postgres)
}

reader_scenarios!(database);

async fn passes_the_suite(mode: GrantMode) {
    let postgres = postgres().await;
    let database = async |number| postgres.another_harness(&format!("suite_{number}")).await;
    the_plugin_passes_the_suite(mode, database).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_suite_of_the_contract_with_group_grants() {
    passes_the_suite(GrantMode::Required).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_suite_of_the_contract_without_group_grants() {
    passes_the_suite(GrantMode::Disabled).await;
}

async fn data() -> (Data, PgHarness) {
    let postgres = postgres().await;
    (Data::with_am(postgres.empty_database().await), postgres)
}

process_reader_scenarios!(data);

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removal_is_seen_through_another_pool() {
    let (harness, postgres) = database().await;
    let elsewhere = postgres.another_pool(2).await;
    a_confirmed_removal_is_seen_through_another_pool(harness, elsewhere).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_ends_in_time_when_every_connection_is_taken() {
    let (harness, postgres) = database().await;
    let pool = postgres.another_pool(3).await;
    a_read_without_a_free_connection_ends_in_time(harness, pool, 3).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_without_a_table_is_inconsistent() {
    let (harness, postgres) = database().await;
    let without_tables = pool(&postgres.empty_database().await, 1).await;
    a_missing_table_is_inconsistent(harness, without_tables).await;
}

/// The statement has reached the database and waits there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_ends_in_time_when_the_table_is_locked() {
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    assert_fresh(m.add(group, user).await);
    let pool = postgres.another_pool(1).await;
    let quick = resolver(&pool, &m.grants, Duration::from_millis(200)).await;
    let lock = postgres.ddl_conn.begin().await.expect("begin");
    let sql = "LOCK TABLE user_group_memberships IN ACCESS EXCLUSIVE MODE";
    lock.execute_unprepared(sql).await.expect("lock");

    let err = groups_of(&*quick, m.tenant, user).await;

    assert_eq!(err.expect_err("no answer").status_code(), 503);
    lock.rollback().await.expect("unlock");
    // The only connection of the pool is not lost.
    let patient = resolver(&pool, &m.grants, Duration::from_secs(20)).await;
    let groups = groups_of(&*patient, m.tenant, user).await;
    assert_eq!(groups.expect("the groups"), [group]);
}

/// Everything that can wait in the database at the same time does, in a pool of
/// the default size, ten connections: the workers of the audit outbox hold three,
/// and four writers wait for their tenants. It does not matter whether they
/// change groups or delete tenants. All others wait without a connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn busy_writers_and_the_audit_leave_connections_to_the_reader() {
    const OF_THE_AUDIT: i64 = 3;
    const WRITERS: i64 = 4;
    const EACH: usize = 6;
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    assert_fresh(m.add(group, user).await);
    let provider = &m.harness.provider;
    assert_eq!(provider.db().max_connections(), 10);
    let mut tenants = Vec::new();
    for number in 0..3 * EACH {
        let tenant = Uuid::new_v4();
        seed_active_child(&m.harness, tenant, m.tenant, &format!("busy {number}"), 1).await;
        tenants.push(tenant);
    }
    let writers = writers(&m, &tenants).await;
    let gate = close_the_gate_of_the_audit(&m, &postgres).await;
    let audit = outbox::start(provider.db()).await.expect("start");
    postgres.until_waiting(OF_THE_AUDIT).await;
    let lock = postgres.ddl_conn.begin().await.expect("begin");
    let sql = "LOCK TABLE user_group_write_state IN ACCESS EXCLUSIVE MODE";
    lock.execute_unprepared(sql).await.expect("lock");

    let writers: Vec<_> = writers.into_iter().map(tokio::spawn).collect();
    postgres.until_waiting(OF_THE_AUDIT + WRITERS).await;
    let resolver = resolver(provider, &m.grants, Duration::from_secs(2)).await;
    let read = groups_of(&*resolver, m.tenant, user).await;

    assert_eq!(read.expect("an answer in time"), [group]);
    lock.rollback().await.expect("unlock");
    gate.rollback().await.expect("open the gate");
    for writer in writers {
        let written = writer.await.expect("join");
        written.expect("every writer has its turn");
    }
    audit.stop().await;
}

/// Somebody works on the row of a tenant by hand, and clients repeat their
/// requests to that tenant and hang up each time. The database does not know
/// that nobody waits any more, so every such change keeps its connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropped_requests_of_a_blocked_tenant_leave_connections_to_the_reader() {
    const OF_THE_TENANT: i64 = 2;
    const PATIENCE: Duration = Duration::from_millis(100);
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    assert_fresh(m.add(group, user).await);
    let blocked = Uuid::new_v4();
    seed_active_child(&m.harness, blocked, m.tenant, "blocked", 1).await;
    let groups = UnkeyedGroups::new(&m.harness.provider, &m.harness.outbox);
    let scope = AccessScope::for_tenant(blocked);
    let created = groups.create(&scope, &new_group(blocked)).await;
    created.expect("the first write");
    let lock = postgres.ddl_conn.begin().await.expect("begin");
    let row = format!("SELECT 1 FROM user_group_write_state WHERE tenant_id = '{blocked}'");
    let locked = lock.execute_unprepared(&format!("{row} FOR UPDATE")).await;
    locked.expect("lock");

    for number in 0..20 {
        let dropped = if number % 2 == 0 {
            let new = new_group(blocked);
            let create = groups.create(&scope, &new);
            tokio::time::timeout(PATIENCE, create).await.map(drop)
        } else {
            let (scope, now) = (allow_all(), OffsetDateTime::now_utc());
            let repo = &m.harness.repo;
            let delete =
                repo.schedule_deletion(&scope, blocked, Uuid::nil(), now, None, Box::new(|_| {}));
            tokio::time::timeout(PATIENCE, delete).await.map(drop)
        };
        dropped.expect_err("the tenant is blocked");
    }
    let resolver = resolver(&m.harness.provider, &m.grants, Duration::from_secs(2)).await;
    let read = groups_of(&*resolver, m.tenant, user).await;

    assert_eq!(read.expect("an answer in time"), [group]);
    postgres.until_waiting(OF_THE_TENANT).await;
    lock.rollback().await.expect("unlock");
    postgres.until_waiting(0).await;
}

/// All that wait for the row of their tenant get the answer of a busy tenant and
/// give their connections back, however long somebody else holds the row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_writer_stops_waiting_for_a_locked_row() {
    const LIMIT: Duration = Duration::from_secs(10);
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let mut tenants = Vec::new();
    for number in 0..3 {
        let tenant = Uuid::new_v4();
        seed_active_child(&m.harness, tenant, m.tenant, &format!("busy {number}"), 1).await;
        tenants.push(tenant);
    }
    // Two groups, a soft deletion and a hard one. The pool has a place for each.
    let writers = writers(&m, &tenants).await;
    assert_eq!(writers.len(), 4);
    let lock = postgres.ddl_conn.begin().await.expect("begin");
    let sql = "LOCK TABLE user_group_write_state IN ACCESS EXCLUSIVE MODE";
    lock.execute_unprepared(sql).await.expect("lock");
    let begin = Instant::now();

    let writers = tokio::time::timeout(3 * LIMIT, futures::future::join_all(writers));
    let written = writers.await.expect("nobody waits without end");

    // Nobody has tried again.
    assert!(begin.elapsed() < 2 * LIMIT, "{:?}", begin.elapsed());
    for written in written {
        let err = written.expect_err("the row is locked");
        let DomainError::ServiceUnavailable { retry_after, .. } = err else {
            panic!("expected ServiceUnavailable, got {err:?}");
        };
        assert_eq!(retry_after, Some(LIMIT));
    }
    postgres.until_waiting(0).await;
    lock.rollback().await.expect("unlock");
}

/// Commit an event in each partition of the audit outbox, and let its workers
/// wait in the database as soon as they want to do something with one, until the
/// returned transaction ends.
async fn close_the_gate_of_the_audit(m: &Members, postgres: &PgHarness) -> DatabaseTransaction {
    const GATE: i64 = 42;
    let groups = UnkeyedGroups::new(&m.harness.provider, &m.harness.outbox);
    for partition in 0..u128::from(AUDIT_PARTITIONS) {
        let tenant = Uuid::from_u128((0xA0D1 << 64) + partition);
        let name = format!("partition {partition}");
        seed_active_child(&m.harness, tenant, m.tenant, &name, 1).await;
        let (scope, new) = (AccessScope::for_tenant(tenant), new_group(tenant));
        groups.create(&scope, &new).await.expect("create");
    }
    let ddl = &postgres.ddl_conn;
    let triggers = format!(
        "CREATE FUNCTION wait_at_gate() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM pg_advisory_xact_lock_shared({GATE}); RETURN NULL; END $$;
         CREATE TRIGGER sequencer BEFORE INSERT ON {OUTBOX_TABLE_PREFIX}_outgoing
         FOR EACH STATEMENT EXECUTE FUNCTION wait_at_gate();
         CREATE TRIGGER processor BEFORE UPDATE ON {OUTBOX_TABLE_PREFIX}_processor
         FOR EACH STATEMENT EXECUTE FUNCTION wait_at_gate();"
    );
    ddl.execute_unprepared(&triggers).await.expect("triggers");
    let gate = ddl.begin().await.expect("begin");
    let close = format!("SELECT pg_advisory_xact_lock({GATE})");
    gate.execute_unprepared(&close).await.expect("close");
    gate
}

fn new_group(tenant_id: Uuid) -> NewUserGroup {
    let id = Uuid::new_v4();
    NewUserGroup {
        tenant_id,
        id,
        name: group_name(&id.to_string()),
    }
}

type Writer = BoxFuture<'static, Result<(), DomainError>>;

/// A third of the tenants get two groups at once, a third are deleted, and the
/// others were deleted long ago and go for good.
async fn writers(m: &Members, tenants: &[Uuid]) -> Vec<Writer> {
    let harness = &m.harness;
    let groups = Arc::new(UnkeyedGroups::new(&harness.provider, &harness.outbox));
    let now = OffsetDateTime::now_utc();
    let mut writers = Vec::<Writer>::new();
    for [busy, leaving, gone] in tenants.as_chunks::<3>().0 {
        let (busy, leaving, gone) = (*busy, *leaving, *gone);
        for _ in 0..2 {
            let groups = Arc::clone(&groups);
            writers.push(Box::pin(async move {
                let scope = AccessScope::for_tenant(busy);
                groups.create(&scope, &new_group(busy)).await.map(drop)
            }));
        }
        let repo = Arc::clone(&harness.repo);
        writers.push(Box::pin(async move {
            let scope = allow_all();
            let deleted =
                repo.schedule_deletion(&scope, leaving, Uuid::nil(), now, None, Box::new(|_| {}));
            deleted.await.map(drop)
        }));
        let worker = Uuid::new_v4();
        let conn = harness.provider.conn().expect("conn");
        tenants::Entity::update_many()
            .col_expr(tenants::Column::Status, Expr::value(DELETED))
            .col_expr(tenants::Column::DeletedAt, Expr::value(Some(now)))
            .filter(tenants::Column::Id.eq(gone))
            .secure()
            .scope_with(&allow_all())
            .exec(&conn)
            .await
            .expect("deleted long ago");
        let claimed = stamp_retention_claim(&harness.provider, gone, worker, now).await;
        claimed.expect("claim");
        let repo = Arc::clone(&harness.repo);
        writers.push(Box::pin(async move {
            let scope = allow_all();
            let outcome = repo
                .hard_delete_one(&scope, gone, worker, false, Box::new(|_| {}))
                .await?;
            assert_eq!(outcome, HardDeleteOutcome::Cleaned);
            Ok(())
        }));
    }
    writers
}

/// The read of the groups uses the index for a user and never the table. There
/// are enough links that a scan is no option: 1,000 users with 50 groups each.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn links_are_read_from_the_reverse_index() {
    const INDEX: &str = "Index Only Scan using idx_user_group_memberships_user";
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let users: Vec<_> = (0..1_000).map(|_| Uuid::new_v4()).collect();
    let provider = &m.harness.provider;
    let groups = common::groups::insert_groups(provider, m.tenant, 50, &users).await;
    let analyze = "VACUUM ANALYZE user_group_memberships";
    let analyzed = postgres.ddl_conn.execute_unprepared(analyze).await;
    analyzed.expect("analyze");
    let store = MembershipReadRepoImpl::new(provider.clone());
    let limit = u64::from(MAX_GROUPS_PER_USER) + 1;

    let (read, log) = logged(store.group_ids(m.tenant, users[0], limit)).await;

    assert_eq!(read.expect("the groups"), sorted(groups));
    let [sql] = log.statements()[..] else {
        panic!("one statement, got {log:?}");
    };
    let values = format!("'{}', '{}', {limit}", m.tenant, users[0]);
    let of_a_user = postgres.plan(sql, &values).await;
    assert!(of_a_user.contains(INDEX), "{sql}\n{of_a_user}");
    // The order is that of the index, and both ids limit what is read from it.
    assert!(!of_a_user.contains("Sort"), "{of_a_user}");
    let mut lines = of_a_user.lines();
    let condition = lines.find(|line| line.contains("Index Cond"));
    let condition = condition.expect("a condition");
    for column in ["user_id", "tenant_id"] {
        assert!(condition.contains(column), "{of_a_user}");
    }
}

/// The setting reaches the reader. Its default is two seconds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_configured_time_limit_ends_a_read() {
    let postgres = postgres().await;
    let dsn = postgres.empty_database().await;
    let process = Process {
        user_groups: json!({ "read_timeout_ms": 100 }),
        ..Process::without_authority("disabled")
    };
    let ask = async |hub: &ClientHub| {
        let resolver = hub.get::<dyn IdentityResolverApi>().expect("the resolver");
        let other = sea_orm::Database::connect(&dsn).await.expect("connect");
        let lock = other.begin().await.expect("begin");
        let sql = "LOCK TABLE user_group_memberships IN ACCESS EXCLUSIVE MODE";
        lock.execute_unprepared(sql).await.expect("lock");

        let begin = Instant::now();
        let read = groups_of(&*resolver, Uuid::new_v4(), Uuid::new_v4()).await;

        assert_eq!(read.expect_err("no answer").status_code(), 503);
        assert!(begin.elapsed() < Duration::from_secs(2));
        lock.rollback().await.expect("unlock");
    };
    let data = Data::with_am(dsn.clone());
    data.run_while(&process, ask).await.expect("start");
}
