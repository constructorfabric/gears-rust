//! What a viewer sees of users and groups, with a real Postgres. The scenarios are in
//! `common/directory.rs`.
//!
//! `cargo test -p cf-gears-account-management --features integration
//!  --test identity_directory_pg -- --test-threads=2`

#![cfg(feature = "integration")]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

#[macro_use]
mod common;

use common::directory::{
    a_database_that_is_gone_is_an_outage,
    a_read_of_groups_without_their_table_is_an_internal_error, the_plugin_passes_the_suite,
};
use common::pg::{PgHarness, bring_up_postgres};
use common::{Harness, pool};

async fn database() -> (Harness, PgHarness) {
    let postgres = bring_up_postgres()
        .await
        .expect("postgres testcontainer (Docker daemon required)");
    (postgres.harness(), postgres)
}

directory_scenarios!(database);

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_suite_of_the_contract() {
    let (_, postgres) = database().await;
    let another = async |number| postgres.another_harness(&format!("suite_{number}")).await;
    the_plugin_passes_the_suite(another).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_closed_database_is_an_outage() {
    let (harness, postgres) = database().await;
    let gone = postgres.another_pool(1).await;
    a_database_that_is_gone_is_an_outage(harness, gone).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_missing_table_is_an_internal_error() {
    let (harness, postgres) = database().await;
    let without_tables = pool(&postgres.empty_database().await, 1).await;
    a_read_of_groups_without_their_table_is_an_internal_error(harness, without_tables).await;
}
