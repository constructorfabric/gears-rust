//! Members of user groups through the service and the repository on `SQLite`.
//! The scenarios are in `common/membership.rs` and run on Postgres too.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

#[macro_use]
mod common;

use common::{Harness, setup_sqlite, setup_sqlite_file};

/// With one connection a change during an addition can only succeed if the
/// addition holds none while it asks the identity provider and the authority.
mod with_one_connection {
    use super::{Harness, setup_sqlite};

    async fn database() -> (Harness, ()) {
        (setup_sqlite().await.expect("setup_sqlite"), ())
    }

    membership_scenarios!(database);
}

/// With many connections the writers meet in the database.
mod with_many_connections {
    use super::{Harness, setup_sqlite_file};

    async fn database() -> (Harness, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("temp dir");
        let harness = setup_sqlite_file(&dir).await.expect("setup_sqlite_file");
        (harness, dir)
    }

    membership_scenarios!(database);
}
