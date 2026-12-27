//! The record of user deletions against a real Postgres: the scenarios of
//! `common/deletion_record.rs`, and what depends on its locks, its limits and
//! its schema.
//!
//! `cargo test -p cf-gears-account-management --features integration
//!  --test pending_deprovision_pg -- --test-threads=2`

#![cfg(feature = "integration")]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

#[macro_use]
mod common;

use std::sync::Arc;
use std::time::Duration;

use account_management::domain::tenant::TenantRepo;
use account_management::domain::tenant::retention::HardDeleteOutcome;
use account_management::domain::user::pending_deprovision::DeletionPhase::{Confirmed, Pending};
use account_management::domain::user::pending_deprovision::{
    Confirmation, PendingDeletion, PendingDeprovisionRepo, SETTLE_AFTER,
};
use account_management::domain::user_group::membership::model::MAX_GROUPS_PER_USER;
use account_management::infra::storage::migrations::m0013_extend_pending_user_deprovisions::Migration;
use sea_orm::{ConnectionTrait, TransactionTrait};
use sea_orm_migration::{MigrationTrait, SchemaManager};
use toolkit_security::AccessScope;
use uuid::Uuid;

use common::membership::Members;
use common::pg::{PgHarness, bring_up_postgres};
use common::{Harness, insert_deleted_tenant};

async fn database() -> (Harness, PgHarness) {
    let postgres = bring_up_postgres()
        .await
        .expect("postgres testcontainer (Docker daemon required)");
    (postgres.harness(), postgres)
}

deletion_record_scenarios!(database);

/// The record has expired, and somebody deletes the user once more while the sweep
/// removes records. The sweep takes no turn with the writers of the tenant, and it
/// must not wait for them: both kinds of unfinished deletions come after this step.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deletion_that_starts_while_its_old_record_expires_keeps_it() {
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let (user, deletions) = (Uuid::new_v4(), m.deletions());
    m.start_user_deletion(user).await;
    deletions
        .confirmed(m.tenant, user, None, Box::new(|_| {}))
        .await
        .expect("confirm");
    deletions
        .completed(m.tenant, user, Box::new(|_| {}))
        .await
        .expect("complete");
    m.age_deletion(user, SETTLE_AFTER).await;
    let start = postgres.ddl_conn.begin().await.expect("begin");
    let sql = format!("UPDATE pending_user_deprovisions SET state = 0 WHERE user_id = '{user}'");
    let started = start.execute_unprepared(&sql).await.expect("start");
    assert_eq!(started.rows_affected(), 1);

    let sweep = tokio::time::timeout(Duration::from_secs(5), deletions.delete_expired(10));
    let expired = sweep.await.expect("it does not wait for the lock");
    assert_eq!(expired.expect("expire"), 0);
    start.commit().await.expect("commit");

    let expired = deletions.delete_expired(10).await;
    assert_eq!(expired.expect("expire"), 0, "it is unfinished now");
    assert_eq!(m.deletion_phase(user).await, Some(Pending));
}

/// Somebody holds the write row of the tenant, and the deletion has just failed for
/// that reason. To put it behind the others must not wait for the same row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deletion_is_postponed_without_the_write_row_of_its_tenant() {
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let users = [Uuid::new_v4(), Uuid::new_v4()];
    for user in users {
        m.start_user_deletion(user).await;
    }
    let deletions = m.deletions();
    let queue = async || {
        let unfinished = deletions.unfinished(Pending, Duration::ZERO, 100).await;
        unfinished.expect("read")
    };
    let ids =
        |queue: &[PendingDeletion]| -> Vec<_> { queue.iter().map(|row| row.user_id).collect() };
    let read = queue().await;
    assert_eq!(ids(&read), users);
    let lock = postgres.ddl_conn.begin().await.expect("begin");
    let row = "SELECT 1 FROM user_group_write_state FOR UPDATE";
    lock.execute_unprepared(row).await.expect("lock");

    let limit = Duration::from_secs(5);
    let postponed = tokio::time::timeout(limit, deletions.postpone(&read[0])).await;

    postponed.expect("it does not wait").expect("postponed");
    let moved = queue().await;
    assert_eq!(ids(&moved), [users[1], users[0]]);

    // Somebody goes on with the second one at the moment, so its place does not
    // matter.
    let row = format!(
        "SELECT 1 FROM pending_user_deprovisions WHERE user_id = '{}' FOR UPDATE",
        users[1]
    );
    lock.execute_unprepared(&row).await.expect("lock");
    let postponed = tokio::time::timeout(limit, deletions.postpone(&read[1])).await;
    postponed.expect("it does not wait").expect("no error");
    assert_eq!(queue().await, moved);
}

/// The tenant is hard-deleted while a deletion in it is confirmed. Both take the
/// write row of the tenant first. In another order each could hold what the
/// other one waits for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hard_deletion_waits_for_a_confirmation_without_holding_its_record() {
    const GATE: i64 = 42;
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let (tenant, claimed_by, user) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let now = time::OffsetDateTime::now_utc();
    insert_deleted_tenant(
        &m.harness.provider,
        tenant,
        Some(m.tenant),
        "deleted",
        1,
        now,
        Some(0),
        Some(claimed_by),
        Some(now),
        None,
    )
    .await
    .expect("seed a deleted tenant");
    let m = Members { tenant, ..m };
    m.record_like_the_previous_release(user).await;
    // The confirmation has the write row and waits before it changes the record.
    let trigger = format!(
        "CREATE FUNCTION wait_at_gate() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM pg_advisory_xact_lock({GATE}); RETURN NEW; END $$;
         CREATE TRIGGER wait_at_gate BEFORE INSERT ON pending_user_deprovisions
         FOR EACH ROW EXECUTE FUNCTION wait_at_gate();"
    );
    let ddl = &postgres.ddl_conn;
    ddl.execute_unprepared(&trigger).await.expect("trigger");
    let gate = ddl.begin().await.expect("begin");
    let close = format!("SELECT pg_advisory_xact_lock({GATE})");
    gate.execute_unprepared(&close).await.expect("close");
    let deletions = m.deletions();
    let confirmation = tokio::spawn(async move {
        deletions
            .confirmed(tenant, user, None, Box::new(|_| {}))
            .await
    });
    postgres.until_waiting(1).await;

    let repo = Arc::clone(&m.harness.repo);
    let hard_deletion = tokio::spawn(async move {
        let scope = AccessScope::allow_all();
        repo.hard_delete_one(&scope, tenant, claimed_by, false, Box::new(|_| {}))
            .await
    });
    postgres.until_waiting(2).await;
    let record = "SELECT 1 FROM pending_user_deprovisions FOR UPDATE NOWAIT";
    let free = ddl.execute_unprepared(record).await;
    gate.commit().await.expect("open the gate");

    free.expect("the hard deletion does not hold the record");
    confirmation.await.expect("join").expect("confirmed");
    let outcome = hard_deletion.await.expect("join").expect("hard deletion");
    assert_eq!(outcome, HardDeleteOutcome::Cleaned);
    assert_eq!(m.deletion(user).await, None);
}

/// As many groups as a deployment can allow. The statements must not run into
/// the limit of 65,535 parameters.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_links_to_the_most_groups_go_in_one_transaction() {
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let user = m.user();
    let groups = usize::try_from(MAX_GROUPS_PER_USER).expect("small");
    common::groups::insert_groups(&m.harness.provider, m.tenant, groups, &[user]).await;

    let links = "SELECT count(*) AS n FROM user_group_memberships";
    assert_eq!(postgres.count(links).await, i64::from(MAX_GROUPS_PER_USER));

    let confirmed = m
        .deletions()
        .confirmed(m.tenant, user, None, Box::new(|_| {}))
        .await;

    assert_eq!(confirmed.expect("confirm"), Confirmation::CleanupFollows);
    assert_eq!(postgres.count(links).await, 0);
    // Reading them through the outbox would take two minutes.
    let events = "SELECT count(*) AS n FROM am_user_groups_outbox_incoming";
    assert_eq!(postgres.count(events).await, i64::from(MAX_GROUPS_PER_USER));
}

/// The way back keeps what is unfinished, and the way forth takes it as
/// pending, whatever the phase was.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_migration_goes_back_and_forth() {
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let deletions = m.deletions();
    let [pending, confirmed, completed] = [(); 3].map(|()| Uuid::new_v4());
    for user in [pending, confirmed, completed] {
        m.start_user_deletion(user).await;
        if user != pending {
            let result = deletions
                .confirmed(m.tenant, user, None, Box::new(|_| {}))
                .await;
            result.expect("confirm");
        }
    }
    deletions
        .completed(m.tenant, completed, Box::new(|_| {}))
        .await
        .expect("complete");
    assert_eq!(m.deletion_phase(confirmed).await, Some(Confirmed));
    let without_time = format!(
        "UPDATE pending_user_deprovisions SET confirmed_at = NULL WHERE user_id = '{confirmed}'"
    );
    let unknown_state =
        format!("UPDATE pending_user_deprovisions SET state = 3 WHERE user_id = '{confirmed}'");
    for forbidden in [without_time, unknown_state] {
        let result = postgres.ddl_conn.execute_unprepared(&forbidden).await;
        assert!(result.is_err(), "{forbidden}");
    }

    let schema = SchemaManager::new(&postgres.ddl_conn);
    Migration.down(&schema).await.expect("down");
    m.record_like_the_previous_release(Uuid::new_v4()).await;
    Migration.up(&schema).await.expect("up");

    for user in [pending, confirmed] {
        assert_eq!(m.deletion_phase(user).await, Some(Pending));
    }
    assert_eq!(m.deletion(completed).await, None);
    assert_eq!(m.deletions().backlog().await.expect("count").pending, 3);
}
