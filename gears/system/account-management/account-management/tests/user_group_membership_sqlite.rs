//! Members of user groups through the service and the repository on `SQLite`.
//! The scenarios are in `common/membership.rs` and run on Postgres too.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

#[macro_use]
mod common;

use account_management::domain::user_group::grants::StoredGrantMode;

use common::membership::Members;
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

/// The operator has to find out which replica runs with which setting. The mode
/// differs once before the checks of an addition and once after them.
#[tracing_test::traced_test]
#[tokio::test]
async fn a_mode_that_differs_is_logged_with_both_modes() {
    let m = Members::new(setup_sqlite().await.expect("setup_sqlite")).await;
    let (group, user) = (m.group().await, m.user());
    let elsewhere = m.clone();
    m.idp
        .meanwhile(async move { elsewhere.store_mode(StoredGrantMode::Closing).await });

    for _ in 0..2 {
        m.add(group, user).await.expect_err("another mode");
    }

    assert_eq!(m.asked(), (1, 1));
    logs_assert(|lines| {
        let errors: Vec<_> = lines
            .iter()
            .filter(|line| line.contains(" ERROR "))
            .collect();
        let both =
            |line: &&&str| line.contains("process=required") && line.contains("stored=closing");
        match errors.iter().filter(|line| both(line)).count() {
            2 if errors.len() == 2 => Ok(()),
            _ => Err(format!(
                "expected two lines with both modes, got {errors:?}"
            )),
        }
    });
}
