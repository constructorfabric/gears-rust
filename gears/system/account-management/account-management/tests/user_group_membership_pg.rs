//! Members of user groups against a real Postgres: the scenarios of
//! `common/membership.rs`, and what depends on the locks, the clock and the
//! pool of the database.
//!
//! `cargo test -p cf-gears-account-management --features integration
//!  --test user_group_membership_pg -- --test-threads=2`

#![cfg(feature = "integration")]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

#[macro_use]
mod common;

use std::time::Duration;

use account_management::domain::user_group::membership::model::AdmissionLimits;
use sea_orm::{ConnectionTrait, DbBackend, Statement, TransactionTrait};
use tokio::task::JoinHandle;
use uuid::Uuid;

use common::Harness;
use common::membership::{Members, Settings, assert_conflict, assert_fresh};
use common::pg::{PgHarness, bring_up_postgres};

async fn database() -> (Harness, PgHarness) {
    let postgres = bring_up_postgres()
        .await
        .expect("postgres testcontainer (Docker daemon required)");
    (postgres.harness(), postgres)
}

membership_scenarios!(database);

/// Wait until this many sessions wait for a lock of Postgres.
async fn until_waiting(postgres: &PgHarness, sessions: i64) {
    let waiting = "SELECT count(*) AS n FROM pg_stat_activity WHERE wait_event_type = 'Lock'";
    let seen = tokio::time::timeout(Duration::from_secs(20), async {
        while count(postgres, waiting).await != sessions {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    seen.await.expect("the sessions wait in time");
}

async fn count(postgres: &PgHarness, sql: &str) -> i64 {
    let statement = Statement::from_string(DbBackend::Postgres, sql);
    let row = postgres.ddl_conn.query_one_raw(statement).await;
    let row = row.expect("query").expect("one row");
    row.try_get("", "n").expect("a number")
}

/// Hold the write row of the tenant, as another replica would, until the
/// returned transaction ends.
async fn hold_write_row(postgres: &PgHarness, tenant: Uuid) -> sea_orm::DatabaseTransaction {
    let holder = postgres.ddl_conn.begin().await.expect("begin");
    let sql = format!(
        "UPDATE user_group_write_state SET revision = revision + 1 WHERE tenant_id = '{tenant}'"
    );
    let held = holder.execute_unprepared(&sql).await.expect("take the row");
    assert_eq!(held.rows_affected(), 1);
    holder
}

/// The time of the commit is taken after the wait for the lock. The start of
/// the transaction would be before the deadline.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_addition_that_waits_for_the_lock_past_its_deadline_is_refused() {
    const LIFETIME: Duration = Duration::from_secs(3);
    let (harness, postgres) = database().await;
    let settings = Settings {
        limits: AdmissionLimits {
            lifetime: LIFETIME.try_into().expect("a short time"),
            ..AdmissionLimits::new(200)
        },
        ..Settings::default()
    };
    let m = Members::with(harness, settings).await;
    let (group, user) = (m.group().await, m.user());
    let holder = hold_write_row(&postgres, m.tenant).await;
    let addition = tokio::spawn({
        let m = m.clone();
        async move { m.add(group, user).await }
    });
    until_waiting(&postgres, 1).await;
    assert_eq!(m.asked(), (1, 1), "both said yes in time");

    tokio::time::sleep(LIFETIME).await;
    holder.commit().await.expect("commit");

    assert_conflict(addition.await.expect("join"), "GROUP_CHANGED");
    assert_eq!(m.asked(), (1, 1));
    assert!(m.of(group).await.is_empty());
}

/// An addition has seen that no deletion of the user is recorded, and has not
/// committed yet. If the record did not wait, the addition would then store a
/// link of a user who is being deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_user_deletion_is_recorded_after_the_addition_in_progress() {
    const GATE: i64 = 42;
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    // The insert of the link waits until the test opens the gate.
    postgres
        .ddl_conn
        .execute_unprepared(&format!(
            "CREATE FUNCTION wait_at_gate() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN PERFORM pg_advisory_xact_lock({GATE}); RETURN NEW; END $$;
             CREATE TRIGGER wait_at_gate BEFORE INSERT ON user_group_memberships
             FOR EACH ROW EXECUTE FUNCTION wait_at_gate();"
        ))
        .await
        .expect("create trigger");
    let gate = postgres.ddl_conn.begin().await.expect("begin");
    let close = format!("SELECT pg_advisory_xact_lock({GATE})");
    gate.execute_unprepared(&close).await.expect("close");
    let addition = tokio::spawn({
        let m = m.clone();
        async move { m.add(group, user).await }
    });
    until_waiting(&postgres, 1).await;

    let mut deletion = tokio::spawn({
        let m = m.clone();
        async move { m.start_user_deletion(user).await }
    });
    tokio::select! {
        ended = &mut deletion => panic!("the deletion did not wait: {ended:?}"),
        () = until_waiting(&postgres, 2) => {}
    }
    gate.commit().await.expect("open the gate");

    assert_fresh(addition.await.expect("join"));
    deletion.await.expect("join");
    assert_eq!(m.of(group).await, [user], "the addition came first");
}

/// Many additions in one tenant while its write row is taken: they must not use
/// up the connections of the pool.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bulk_change_of_one_tenant_leaves_connections_to_the_others() {
    /// Twice the pool.
    const ADDITIONS: usize = 20;
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let group = m.group().await;
    let holder = hold_write_row(&postgres, m.tenant).await;
    let additions: Vec<JoinHandle<_>> = (0..ADDITIONS)
        .map(|_| {
            let (m, user) = (m.clone(), m.user());
            tokio::spawn(async move { m.add(group, user).await })
        })
        .collect();
    let all_asked = async {
        while m.asked() != (ADDITIONS, ADDITIONS) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let all_asked = tokio::time::timeout(Duration::from_secs(20), all_asked);
    all_asked
        .await
        .expect("no addition waits before its commit");
    until_waiting(&postgres, 2).await;

    let elsewhere = tokio::time::timeout(Duration::from_secs(5), m.group_in(m.child));
    elsewhere.await.expect("the other tenant is not blocked");

    holder.commit().await.expect("commit");
    for addition in additions {
        assert_fresh(addition.await.expect("join"));
    }
    assert_eq!(m.of(group).await.len(), ADDITIONS);
}
