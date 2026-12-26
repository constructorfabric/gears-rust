//! The reader of user groups for authorization against a real Postgres: the
//! scenarios of `common/reader.rs` and `common/process_reader.rs`, and what
//! depends on the pool, the locks and the plans of the database.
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

use std::time::{Duration, Instant};

use account_management::domain::user_group::membership::model::MAX_GROUPS_PER_USER;
use account_management::domain::user_group::reader::MembershipReadRepo;
use account_management::infra::storage::repo_impl::MembershipReadRepoImpl;
use identity_resolver_sdk::PlatformUserGroupReadApi;
use sea_orm::{ConnectionTrait, DbBackend, Statement, TransactionTrait};
use serde_json::json;
use toolkit::ClientHub;
use uuid::Uuid;

use common::driver_log::logged;
use common::grant_authority::reader;
use common::membership::{Members, assert_fresh};
use common::pg::{PgHarness, bring_up_postgres};
use common::reader::{
    a_confirmed_removal_is_seen_through_another_pool,
    a_read_without_a_free_connection_ends_in_time, a_statement_without_an_answer_is_unavailable,
    groups_of,
};
use common::{Harness, pool, sorted};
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
async fn a_missing_table_is_unavailable() {
    let (harness, postgres) = database().await;
    let without_tables = pool(&postgres.empty_database().await, 1).await;
    a_statement_without_an_answer_is_unavailable(harness, without_tables).await;
}

/// The statement has reached the database and waits there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_ends_in_time_when_the_table_is_locked() {
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    assert_fresh(m.add(group, user).await);
    let pool = postgres.another_pool(1).await;
    let quick = reader(&pool, &m.grants, Duration::from_millis(200));
    let lock = postgres.ddl_conn.begin().await.expect("begin");
    let sql = "LOCK TABLE user_group_memberships IN ACCESS EXCLUSIVE MODE";
    lock.execute_unprepared(sql).await.expect("lock");

    let err = groups_of(&*quick, m.tenant, user).await;

    assert_eq!(err.expect_err("no answer").status_code(), 503);
    lock.rollback().await.expect("unlock");
    // The only connection of the pool is not lost.
    let patient = reader(&pool, &m.grants, Duration::from_secs(20));
    let groups = groups_of(&*patient, m.tenant, user).await;
    assert_eq!(groups.expect("the groups"), [group]);
}

/// The plan that Postgres makes for a statement of the reader, with these
/// values. Nothing in the settings forbids another one.
async fn plan(postgres: &PgHarness, sql: &str, values: &str) -> String {
    let tx = postgres.ddl_conn.begin().await.expect("begin");
    let prepare = format!("PREPARE statement AS {sql}");
    tx.execute_unprepared(&prepare).await.expect("prepare");
    let explain = format!("EXPLAIN EXECUTE statement({values})");
    let explain = Statement::from_string(DbBackend::Postgres, explain);
    let rows = tx.query_all_raw(explain).await.expect("explain");
    let lines = rows.iter().map(|row| row.try_get_by_index::<String>(0));
    let lines: Result<Vec<_>, _> = lines.collect();
    tx.execute_unprepared("DEALLOCATE statement")
        .await
        .expect("deallocate");
    lines.expect("text").join("\n")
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
    let of_a_user = plan(&postgres, sql, &values).await;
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
        let reader = hub.get::<dyn PlatformUserGroupReadApi>().expect("a reader");
        let other = sea_orm::Database::connect(&dsn).await.expect("connect");
        let lock = other.begin().await.expect("begin");
        let sql = "LOCK TABLE user_group_memberships IN ACCESS EXCLUSIVE MODE";
        lock.execute_unprepared(sql).await.expect("lock");

        let begin = Instant::now();
        let read = groups_of(&*reader, Uuid::new_v4(), Uuid::new_v4()).await;

        assert_eq!(read.expect_err("no answer").status_code(), 503);
        assert!(begin.elapsed() < Duration::from_secs(2));
        lock.rollback().await.expect("unlock");
    };
    let data = Data::with_am(dsn.clone());
    data.run_while(&process, ask).await.expect("start");
}
