//! The deletion of a user group, with the sweep, against a real Postgres: the
//! scenarios of `common/group_deletion.rs`, and what depends on its locks, its
//! planner and its schema.
//!
//! `cargo test -p cf-gears-account-management --features integration
//!  --test user_group_deletion_pg -- --test-threads=2`

#![cfg(feature = "integration")]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

#[macro_use]
mod common;

use std::sync::Arc;
use std::time::Duration;

use account_management::domain::error::DomainError;
use account_management::domain::user_group::deletion::model::DeletionOutcome::Deleted;
use account_management::domain::user_group::deletion::model::{DeletionResult, IDLE_AFTER};
use account_management::domain::user_group::deletion::repo::GroupDeletionRepo;
use account_management::domain::user_group::grants::GrantMode::Required;
use account_management::domain::user_group::replay::Written;
use account_management::infra::storage::repo_impl::GroupDeletionRepoImpl;
use sea_orm::{ConnectionTrait, TransactionTrait};
use toolkit_security::AccessScope;
use uuid::Uuid;

use common::Harness;
use common::driver_log::logged;
use common::membership::{Members, assert_conflict};
use common::pg::{PgHarness, bring_up_postgres};

async fn database() -> (Harness, PgHarness) {
    let postgres = bring_up_postgres()
        .await
        .expect("postgres testcontainer (Docker daemon required)");
    (postgres.harness(), postgres)
}

group_deletion_scenarios!(database);

/// A link is about to be committed when the group is marked. If the mark did not
/// wait, the group could go before the link, and its end would fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deletion_waits_for_an_addition_and_takes_its_link_too() {
    const GATE: i64 = 42;
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    let trigger = format!(
        "CREATE FUNCTION wait_at_gate() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM pg_advisory_xact_lock({GATE}); RETURN NEW; END $$;
         CREATE TRIGGER wait_at_gate BEFORE INSERT ON user_group_memberships
         FOR EACH ROW EXECUTE FUNCTION wait_at_gate();"
    );
    let ddl = &postgres.ddl_conn;
    ddl.execute_unprepared(&trigger).await.expect("trigger");
    let gate = ddl.begin().await.expect("begin");
    let close = format!("SELECT pg_advisory_xact_lock({GATE})");
    gate.execute_unprepared(&close).await.expect("close");
    let addition = tokio::spawn({
        let m = m.clone();
        async move { m.add(group, user).await }
    });
    postgres.until_waiting(1).await;

    let deletion = tokio::spawn({
        let m = m.clone();
        async move { m.delete_group(group).await }
    });
    postgres.until_waiting(2).await;
    gate.commit().await.expect("open the gate");

    addition.await.expect("join").expect("it came first");
    let deleted = deletion.await.expect("join").expect("deleted");
    assert!(
        matches!(deleted, Written::Fresh(DeletionResult::Deleted { .. })),
        "{deleted:?}"
    );
    assert!(m.of(group).await.is_empty());
}

/// All other writers of the tenant wait for this transaction. It has no batches
/// all the same: a list that is deleted in parts would take access away before
/// the group is certain to go.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_group_with_100_000_members_goes_in_one_transaction() {
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let (group, other) = (m.group().await, m.group().await);
    let fill = format!(
        "INSERT INTO user_group_memberships (tenant_id, group_id, user_id)
         SELECT '{}', ids.id, gen_random_uuid()
         FROM generate_series(1, 100000), (VALUES ('{group}'::uuid), ('{other}'::uuid)) AS ids (id)",
        m.tenant
    );
    let filled = postgres.ddl_conn.execute_unprepared(&fill).await;
    assert_eq!(filled.expect("fill").rows_affected(), 200_000);

    m.delete_group(group).await.expect("deleted");

    let left = "SELECT count(*) AS n FROM user_group_memberships";
    assert_eq!(postgres.count(left).await, 100_000);
    let of_group = format!("{left} WHERE group_id = '{other}'");
    assert_eq!(postgres.count(&of_group).await, 100_000);
}

/// The table has an answer for every request with a key of the last 24 hours, and
/// the sweep looks for unfinished deletions once a minute.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_finds_the_unfinished_deletions_through_their_index() {
    const INDEX: &str = "ux_user_group_operations_unfinished";
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let fill = format!(
        "INSERT INTO user_group_operations (operation_id, tenant_id, group_id, operation, \
         target, actor_id, actor_tenant_id, replay_key, payload_hash, state, response, \
         expires_at) \
         SELECT gen_random_uuid(), '{tenant}', gen_random_uuid(), 'member_added', '', \
         '{tenant}', '{tenant}', n::text, decode(repeat('00', 32), 'hex'), 1, '{{}}', now() \
         FROM generate_series(1, 100000) AS n",
        tenant = m.tenant
    );
    let ddl = &postgres.ddl_conn;
    ddl.execute_unprepared(&fill).await.expect("fill");
    let mut groups = Vec::new();
    for _ in 0..3 {
        let group = m.group().await;
        m.leave_deletion_unfinished(group).await;
        groups.push(group);
    }
    m.age_group_deletions(IDLE_AFTER).await;
    let analyze = "ANALYZE user_group_operations";
    ddl.execute_unprepared(analyze).await.expect("analyze");
    let deletions = m.group_deletions();

    let (unfinished, sweep) = logged(deletions.unfinished(IDLE_AFTER, 100)).await;
    let (backlog, gauge) = logged(deletions.backlog()).await;

    let found: Vec<Uuid> = unfinished
        .expect("read")
        .into_iter()
        .map(|deletion| deletion.group_id)
        .collect();
    assert_eq!(found, groups);
    assert_eq!(backlog.expect("count").unfinished, 3);
    for (log, values) in [(sweep, "30.0, 100"), (gauge, "")] {
        let [sql] = log.statements()[..] else {
            panic!("one statement, got {log:?}");
        };
        let plan = postgres.generic_plan(sql, values).await;
        assert!(plan.contains(INDEX), "{sql}\n{plan}");
    }
}

/// Somebody holds the write row of the tenant, and the deletion has just failed for
/// that reason. To put it behind the others must not wait for the same row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deletion_is_postponed_without_the_write_row_of_its_tenant() {
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let first = m.leave_deletion_unfinished(m.group().await).await;
    let second = m.leave_deletion_unfinished(m.group().await).await;
    m.age_group_deletions(IDLE_AFTER).await;
    let deletions = m.group_deletions();
    let queue = async || {
        let unfinished = deletions.unfinished(Duration::ZERO, 100).await;
        let ids = unfinished.expect("read").into_iter();
        ids.map(|deletion| deletion.operation_id)
            .collect::<Vec<_>>()
    };
    let ids = [&first, &second].map(|deletion| deletion.operation_id);
    assert_eq!(queue().await, ids);
    let lock = postgres.ddl_conn.begin().await.expect("begin");
    let row = "SELECT 1 FROM user_group_write_state FOR UPDATE";
    lock.execute_unprepared(row).await.expect("lock");

    let limit = Duration::from_secs(5);
    let postponed = tokio::time::timeout(limit, deletions.postpone(&first)).await;

    postponed.expect("it does not wait").expect("postponed");
    assert_eq!(queue().await, [ids[1], ids[0]]);

    // Somebody ends the second one at the moment, so its place does not matter.
    let row = format!(
        "SELECT 1 FROM user_group_operations WHERE operation_id = '{}' FOR UPDATE",
        second.operation_id
    );
    lock.execute_unprepared(&row).await.expect("lock");
    let postponed = tokio::time::timeout(limit, deletions.postpone(&second)).await;
    postponed.expect("it does not wait").expect("no error");
    assert_eq!(queue().await, [ids[1], ids[0]]);
}

/// The recommended `statement_timeout` ends a statement as a restart of the
/// server does. The next attempt can succeed, so nothing is broken.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_statement_that_the_database_has_ended_is_an_outage() {
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let deletion = m.leave_deletion_unfinished(m.group().await).await;
    let ddl = &postgres.ddl_conn;
    let limit = "ALTER DATABASE app SET statement_timeout = '200ms'";
    ddl.execute_unprepared(limit).await.expect("a limit");
    let limited = postgres.another_pool(1).await;
    let deletions = GroupDeletionRepoImpl::new(limited, Arc::clone(&m.harness.outbox));
    let scope = AccessScope::for_tenant(m.tenant);

    let lock = ddl.begin().await.expect("begin");
    let sql = "LOCK TABLE user_group_operations IN ACCESS EXCLUSIVE MODE";
    lock.execute_unprepared(sql).await.expect("lock");
    let ended = deletions.end(&deletion, Deleted, Required, None).await;
    let found = deletions.find(&scope, m.tenant, deletion.operation_id);
    for err in [ended.err(), found.await.err()] {
        let outage = matches!(err, Some(DomainError::ServiceUnavailable { .. }));
        assert!(outage, "{err:?}");
    }
    assert!(m.group_exists(deletion.group_id).await);

    lock.rollback().await.expect("unlock");
    // A busy machine can need longer than the limit for the whole deletion.
    let no_limit = "ALTER DATABASE app RESET statement_timeout";
    ddl.execute_unprepared(no_limit).await.expect("no limit");
    let unlimited = postgres.another_pool(1).await;
    let deletions = GroupDeletionRepoImpl::new(unlimited, Arc::clone(&m.harness.outbox));
    let ended = deletions.end(&deletion, Deleted, Required, None).await;
    ended.expect("the next attempt");
    assert!(!m.group_exists(deletion.group_id).await);
}

/// Something still refers to the group. It is there at every later attempt too,
/// and the operator finds out from the log what it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_end_that_violates_a_constraint_is_no_outage() {
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let (group, member) = (m.group().await, m.user());
    m.link(m.tenant, group, member).await;
    let deletion = m.leave_deletion_unfinished(group).await;
    let reference = format!(
        "CREATE TABLE left_over (tenant_id uuid, group_id uuid,
             CONSTRAINT still_needed FOREIGN KEY (tenant_id, group_id) REFERENCES user_groups (tenant_id, id));
         INSERT INTO left_over VALUES ('{}', '{}')",
        m.tenant, deletion.group_id
    );
    let refers = postgres.ddl_conn.execute_unprepared(&reference).await;
    refers.expect("a reference");

    let deletions = m.group_deletions();
    let ended = deletions.end(&deletion, Deleted, Required, None).await;
    let err = ended.expect_err("the reference");
    assert!(matches!(err, DomainError::Internal { .. }), "{err:?}");

    let ((), log) = Box::pin(logged(m.sweep_groups_later())).await;

    assert!(m.group_exists(deletion.group_id).await);
    let [line] = log.errors()[..] else {
        panic!("one error, got {:?}", log.errors());
    };
    let deletion = deletion.operation_id.to_string();
    for named in [
        "code 23503",
        "still_needed",
        &m.tenant.to_string(),
        &deletion,
    ] {
        assert!(line.contains(named), "{named}: {line}");
    }
    assert!(!line.contains(&member.to_string()), "{line}");
}

/// The write row makes a second one impossible. The index is there for whoever
/// writes without it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_table_refuses_a_second_deletion_and_one_that_is_neither_running_nor_over() {
    let (harness, postgres) = database().await;
    let m = Members::new(harness).await;
    let (group, user) = (m.group().await, m.user());
    m.leave_deletion_unfinished(group).await;
    let copy = |changes: &str| {
        format!(
            "INSERT INTO user_group_operations (operation_id, tenant_id, group_id, operation, \
             target, actor_id, actor_tenant_id, replay_key, payload_hash, state, outcome, \
             expires_at) \
             SELECT gen_random_uuid(), tenant_id, {changes} FROM user_group_operations"
        )
    };
    let rest = "operation, target, actor_id, actor_tenant_id";
    let hash = "decode(repeat('00', 32), 'hex')";
    for (what, changes) in [
        (
            "a second one",
            format!("group_id, {rest}, NULL, NULL, 0, NULL, NULL"),
        ),
        (
            "one without a group",
            format!("NULL, {rest}, NULL, NULL, 0, NULL, NULL"),
        ),
        (
            "one with a key",
            format!("gen_random_uuid(), {rest}, 'k', {hash}, 0, NULL, NULL"),
        ),
        (
            "one with an outcome",
            format!("gen_random_uuid(), {rest}, NULL, NULL, 0, 1, NULL"),
        ),
        (
            "an ended one without an outcome",
            format!("gen_random_uuid(), {rest}, NULL, NULL, 1, NULL, now()"),
        ),
        (
            "an ended one that never expires",
            format!("gen_random_uuid(), {rest}, NULL, NULL, 1, 1, NULL"),
        ),
        (
            "an unknown outcome",
            format!("gen_random_uuid(), {rest}, NULL, NULL, 1, 2, now()"),
        ),
    ] {
        let refused = postgres.ddl_conn.execute_unprepared(&copy(&changes)).await;
        assert!(refused.is_err(), "{what}");
    }
    for (what, changes) in [
        ("of another group", "0, NULL, NULL"),
        ("that has ended", "1, 1, now()"),
    ] {
        let copy = copy(&format!("gen_random_uuid(), {rest}, NULL, NULL, {changes}"));
        let accepted = postgres.ddl_conn.execute_unprepared(&copy).await;
        accepted.expect(what);
    }
    assert_conflict(m.add(group, user).await, "GROUP_DELETING");
}
