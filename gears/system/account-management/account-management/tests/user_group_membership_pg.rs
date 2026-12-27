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
use sea_orm::{ConnectionTrait, TransactionTrait};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use common::Harness;
use common::driver_log::logged;
use common::membership::{Members, Settings, assert_conflict, assert_fresh};
use common::pg::{PgHarness, bring_up_postgres};

async fn database() -> (Harness, PgHarness) {
    let postgres = bring_up_postgres()
        .await
        .expect("postgres testcontainer (Docker daemon required)");
    (postgres.harness(), postgres)
}

membership_scenarios!(database);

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
    postgres.until_waiting(1).await;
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
    postgres.until_waiting(1).await;

    let mut deletion = tokio::spawn({
        let m = m.clone();
        async move { m.start_user_deletion(user).await }
    });
    tokio::select! {
        ended = &mut deletion => panic!("the deletion did not wait: {ended:?}"),
        () = postgres.until_waiting(2) => {}
    }
    gate.commit().await.expect("open the gate");

    assert_fresh(addition.await.expect("join"));
    deletion.await.expect("join");
    assert_eq!(m.of(group).await, [user], "the addition came first");
}

/// The retention runs once a minute. Among 100,000 removals it finds the few
/// old ones through the index, also with a plan for any values.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn old_removals_are_found_through_the_index() {
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let (tenant, group) = (m.tenant, m.group().await);
    for fill in [
        // The first 1,000 are old.
        format!(
            "INSERT INTO user_group_removals (tenant_id, group_id, user_id, revision, removed_at) \
             SELECT '{tenant}', '{group}', md5(n::text)::uuid, n, \
             now() - CASE WHEN n < 1000 THEN interval '1 hour' ELSE interval '1 second' END \
             FROM generate_series(0, 99999) AS n"
        ),
        "VACUUM ANALYZE user_group_removals".to_owned(),
    ] {
        let filled = postgres.ddl_conn.execute_unprepared(&fill).await;
        filled.expect("fill");
    }

    let (deleted, log) = logged(m.service.delete_old_removals(&CancellationToken::new())).await;

    assert_eq!(deleted.expect("delete"), 1_000);
    let statements = log.statements();
    assert_eq!(statements.len(), 4, "in batches: {log:?}");
    let sql = statements[0];
    for plan in [
        postgres.plan(sql, "300, 300, 256").await,
        postgres.generic_plan(sql, "300, 300, 256").await,
    ] {
        assert!(!plan.contains("Seq Scan"), "{sql}\n{plan}");
        let on_the_time = "Index Cond: (removed_at <= ";
        assert!(plan.contains(on_the_time), "{sql}\n{plan}");
    }
}

/// The retention runs while another replica removes the same user again. An
/// addition can be in progress that must hear of the new removal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_removal_is_not_forgotten_with_the_old_one() {
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    assert_fresh(m.remove(m.group().await, m.user()).await);
    let age = "UPDATE user_group_removals SET removed_at = removed_at - interval '1 hour'";
    postgres
        .ddl_conn
        .execute_unprepared(age)
        .await
        .expect("age");
    let again = postgres.ddl_conn.begin().await.expect("begin");
    let remove = "UPDATE user_group_removals SET revision = revision + 1, removed_at = now()";
    again.execute_unprepared(remove).await.expect("remove");
    let stop = CancellationToken::new();
    let retention = m.service.delete_old_removals(&stop);
    let retention = tokio::time::timeout(Duration::from_secs(5), retention).await;
    let deleted = retention.expect("it does not wait for the lock");
    assert_eq!(deleted.expect("delete"), 0);

    again.commit().await.expect("commit");

    let deleted = m.service.delete_old_removals(&stop).await;
    assert_eq!(deleted.expect("delete"), 0, "it is a new one now");
    assert_eq!(m.removals().await.len(), 1);
}

/// The retention tick also deletes tenants. One row that somebody holds must not
/// stop it, and the other old removals go all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_locked_removal_does_not_stop_the_retention() {
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let (group, held) = (m.group().await, m.user());
    for user in [held, m.user(), m.user()] {
        assert_fresh(m.remove(group, user).await);
    }
    let ddl = &postgres.ddl_conn;
    let age = "UPDATE user_group_removals SET removed_at = removed_at - interval '1 hour'";
    ddl.execute_unprepared(age).await.expect("age");
    let lock = ddl.begin().await.expect("begin");
    let row = format!("SELECT 1 FROM user_group_removals WHERE user_id = '{held}' FOR UPDATE");
    lock.execute_unprepared(&row).await.expect("lock");

    let stop = CancellationToken::new();
    let retention = m.service.delete_old_removals(&stop);
    let retention = tokio::time::timeout(Duration::from_secs(5), retention).await;

    let deleted = retention.expect("it does not wait for the lock");
    assert_eq!(deleted.expect("delete"), 2);
    lock.rollback().await.expect("unlock");
    let deleted = m.service.delete_old_removals(&stop).await;
    assert_eq!(deleted.expect("delete"), 1, "a later tick");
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
    postgres.until_waiting(2).await;

    let elsewhere = tokio::time::timeout(Duration::from_secs(5), m.group_in(m.child));
    elsewhere.await.expect("the other tenant is not blocked");

    holder.commit().await.expect("commit");
    for addition in additions {
        assert_fresh(addition.await.expect("join"));
    }
    assert_eq!(m.of(group).await.len(), ADDITIONS);
}

/// The retention removes an old removal without a turn, so it can go between two
/// statements of an addition. The addition must then see that it is too late.
/// Here the read of the removals waits while the removal grows old and goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_addition_does_not_outlive_a_removal_that_is_forgotten_meanwhile() {
    const LIFETIME: Duration = Duration::from_secs(1);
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
    let (elsewhere, ddl) = (m.clone(), postgres.ddl_conn.clone());
    let (send_lock, lock) = tokio::sync::oneshot::channel();
    m.authority.meanwhile(async move {
        assert_fresh(elsewhere.remove(group, user).await);
        let lock = ddl.begin().await.expect("begin");
        let sql = "LOCK TABLE user_group_removals IN ACCESS EXCLUSIVE MODE";
        lock.execute_unprepared(sql).await.expect("lock");
        send_lock.send(lock).expect("the test listens");
    });
    let forget = async {
        let lock = lock.await.expect("the table is locked");
        postgres.until_waiting(1).await;
        tokio::time::sleep(2 * LIFETIME).await;
        let forget = "DELETE FROM user_group_removals";
        lock.execute_unprepared(forget).await.expect("forget");
        lock.commit().await.expect("unlock");
    };

    let (added, ()) = tokio::join!(m.add(group, user), forget);

    assert_conflict(added, "GROUP_CHANGED");
    assert!(m.of(group).await.is_empty());
}
