//! The errors of the database on a real Postgres: the scenarios of
//! `common/database_errors.rs`.
//!
//! `cargo test -p cf-gears-account-management --features integration
//!  --test database_errors_pg -- --test-threads=2`

#![cfg(feature = "integration")]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

#[macro_use]
mod common;
#[path = "common/database_errors.rs"]
mod database_errors;

use std::sync::Arc;

use sea_orm::{ConnectionTrait, TransactionTrait};

use common::membership::Members;
use common::pg::{PgHarness, bring_up_postgres};
use common::pool;

async fn postgres() -> PgHarness {
    bring_up_postgres()
        .await
        .expect("postgres testcontainer (Docker daemon required)")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_missing_table_is_an_internal_error() {
    let postgres = postgres().await;
    let without_tables = pool(&postgres.empty_database().await, 1).await;
    let outbox = Arc::clone(&postgres.outbox);
    database_errors::a_missing_table_is_an_internal_error(
        without_tables,
        outbox,
        "42P01",
        "does not exist",
    )
    .await;
}

/// The recommended `statement_timeout` ends a statement as a restart of the
/// server does, and a later one can succeed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_statement_that_the_database_has_ended_is_an_outage() {
    let postgres = postgres().await;
    let m = Members::new(postgres.harness()).await;
    let ddl = &postgres.ddl_conn;
    let limit = "ALTER DATABASE app SET statement_timeout = '100ms'";
    ddl.execute_unprepared(limit).await.expect("a limit");
    let limited = postgres.another_pool(1).await;
    let lock = ddl.begin().await.expect("begin");
    let tables = "LOCK TABLE tenants, tenant_idp_metadata, user_groups, user_group_memberships, \
                  user_group_operations, user_group_removals, user_group_write_state, \
                  user_group_grant_mode, pending_user_deprovisions IN ACCESS EXCLUSIVE MODE";
    lock.execute_unprepared(tables).await.expect("lock");

    let outbox = Arc::clone(&postgres.outbox);
    let ended = database_errors::a_statement_that_the_database_has_ended_is_an_outage;
    ended(limited, outbox, m.tenant).await;
}
