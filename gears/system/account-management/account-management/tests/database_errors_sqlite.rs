//! The errors of the database on `SQLite`: the scenarios of
//! `common/database_errors.rs`.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

#[macro_use]
mod common;
#[path = "common/database_errors.rs"]
mod database_errors;

use std::sync::Arc;

use common::{pool, setup_sqlite};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_missing_table_is_an_internal_error() {
    let harness = setup_sqlite().await.expect("setup_sqlite");
    let without_tables = pool("sqlite::memory:", 1).await;
    let outbox = Arc::clone(&harness.outbox);
    database_errors::a_missing_table_is_an_internal_error(
        without_tables,
        outbox,
        "1",
        "no such table",
    )
    .await;
}
