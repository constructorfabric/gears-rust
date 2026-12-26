//! The record of user deletions on `SQLite`. The scenarios are in
//! `common/deletion_record.rs` and run on Postgres too.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

#[macro_use]
mod common;

use common::{Harness, setup_sqlite};

async fn database() -> (Harness, ()) {
    (setup_sqlite().await.expect("setup_sqlite"), ())
}

deletion_record_scenarios!(database);
