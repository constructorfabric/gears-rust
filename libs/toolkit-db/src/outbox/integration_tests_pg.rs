#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed database setup or assertion is a test failure"
)]
//! `PostgreSQL` coverage for the commit hook's "stays live" family (issue
//! #6618's rows 6-8): an enqueue on a runner the toolkit transaction guard
//! does not own must keep its wake live, and only a hand `fire()` wakes.
//!
//! Those rows reach through the crate-internal surface (the `SecureConn`
//! wrapper's field, `Db::begin_tx`, the `DbTx` literal), so unlike the other
//! commit-wake rows they cannot run from the external
//! `tests/outbox_commit_wake_postgres.rs` target. The failure family (a
//! rollback, a failed commit, a dropped transaction future) lives here too:
//! the external target observes those rows through the running pipeline only,
//! and these in-crate rows assert the same fact directly on the prioritizer,
//! like the `SQLite` suite they mirror.

use std::sync::Arc;

use sea_orm::ConnectionTrait;
use sea_orm::DbBackend;
use sea_orm::Statement;
use sea_orm_migration::prelude::MigrationTrait;
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, ImageExt};
use testcontainers_modules::postgres::Postgres;

use super::prioritizer::SharedPrioritizer;
use super::record::Record;
use super::types::OutboxConfig;
use super::{Outbox, Wake, outbox_migrations};
use crate::migration_runner::run_migrations_for_testing;
use crate::{ConnectOpts, Db, connect_db};

const QUEUE: &str = "q";

struct TestOutbox {
    outbox: Arc<Outbox>,
    prioritizer: Arc<SharedPrioritizer>,
}

/// A pinned `PostgreSQL` container per test (the run's isolation), with a pool
/// wide enough that a transaction and the connection or transaction the
/// closure enqueues on hold two connections at once.
async fn bring_up_postgres() -> (Db, ContainerAsync<Postgres>) {
    bring_up_postgres_with(outbox_migrations()).await
}

/// Like [`bring_up_postgres`], but runs the migrations the caller names, so a
/// test can add tables the default schema does not carry.
async fn bring_up_postgres_with(
    migrations: Vec<Box<dyn MigrationTrait>>,
) -> (Db, ContainerAsync<Postgres>) {
    let container = test_containers::postgres()
        .with_env_var("POSTGRES_PASSWORD", "pass")
        .with_env_var("POSTGRES_USER", "user")
        .with_env_var("POSTGRES_DB", "outbox_wake")
        .start()
        .await
        .expect("start pinned PostgreSQL");
    let port = container.get_host_port_ipv4(5432).await.unwrap();
    let host = container.get_host().await.unwrap();
    let dsn = format!("postgres://user:pass@{host}:{port}/outbox_wake");
    let db = connect_db(
        &dsn,
        ConnectOpts {
            max_conns: Some(2),
            ..Default::default()
        },
    )
    .await
    .expect("connect");
    run_migrations_for_testing(&db, migrations)
        .await
        .expect("migrations");
    (db, container)
}

fn make_test_outbox() -> TestOutbox {
    let prioritizer = Arc::new(SharedPrioritizer::new());
    let outbox = Arc::new(Outbox::new_with_backend(
        OutboxConfig::default(),
        DbBackend::Postgres,
    ));
    outbox.prioritizer.set(Arc::clone(&prioritizer)).ok();
    TestOutbox {
        outbox,
        prioritizer,
    }
}

fn commit_wake_record(partition: u32) -> Record<'static> {
    Record::to(QUEUE, partition)
        .payload(b"commit-wake".to_vec(), "text/plain")
        .build()
        .expect("record builds")
}

/// A connection taken before the transaction and used inside it autocommits,
/// so its wake stays live: nothing wakes until the test calls `fire()`.
///
/// The connection is the owning `SecureConn` wrapper over the same pool: a
/// transaction closure's future must own what it carries, and a `DbConn`
/// borrows its `Db`.
#[tokio::test]
async fn an_enqueue_on_a_connection_taken_before_the_transaction_returns_a_live_wake() {
    let (db, _container) = bring_up_postgres().await;
    let t = make_test_outbox();
    t.outbox.register_queue(&db, QUEUE, 1).await.unwrap();
    let pid = t.outbox.all_partition_ids()[0];

    let conn = crate::secure::SecureConn {
        conn: db.sea_internal(),
    };
    let outbox = Arc::clone(&t.outbox);
    let (_db, result) = db
        .transaction(move |_tx| {
            let outbox = Arc::clone(&outbox);
            Box::pin(async move {
                outbox
                    .enqueue(&conn, commit_wake_record(0))
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))
            })
        })
        .await;
    let handle = result.expect("the transaction commits");

    assert!(
        t.prioritizer.take().is_none(),
        "the transaction's commit does not fire a connection enqueue's wake"
    );
    handle.fire();
    let guard = t
        .prioritizer
        .take()
        .expect("the connection's live wake fires by hand");
    assert_eq!(guard.partition_id(), pid);
    guard.processed();
}

/// A legacy `SecureTx` transaction opened inside a toolkit transaction's
/// closure does not run through the toolkit guard, so its enqueue's wake stays
/// live and `fire()` wakes.
#[tokio::test]
async fn an_enqueue_on_a_legacy_secure_tx_stays_live_inside_a_toolkit_transaction_closure() {
    let (db, _container) = bring_up_postgres().await;
    let t = make_test_outbox();
    t.outbox.register_queue(&db, QUEUE, 1).await.unwrap();
    let pid = t.outbox.all_partition_ids()[0];

    let secure_conn = crate::secure::SecureConn {
        conn: db.sea_internal(),
    };
    let outbox = Arc::clone(&t.outbox);
    let (_db, result) = db
        .transaction(move |_tx| {
            let outbox = Arc::clone(&outbox);
            Box::pin(async move {
                let (_conn, secure) = secure_conn
                    .transaction_with(|stx| {
                        let outbox = Arc::clone(&outbox);
                        Box::pin(async move {
                            outbox
                                .enqueue(stx, commit_wake_record(0))
                                .await
                                .map_err(|e| anyhow::anyhow!("{e}"))
                        })
                    })
                    .await;
                secure
            })
        })
        .await;
    let handle = result.expect("both transactions commit");

    assert!(
        t.prioritizer.take().is_none(),
        "the toolkit commit does not fire a SecureTx enqueue's wake"
    );
    handle.fire();
    let guard = t.prioritizer.take().expect("the SecureTx wake is live");
    assert_eq!(guard.partition_id(), pid);
    guard.processed();
}

/// An enqueue on a transaction other than the inner collector's own: its wake
/// stays live and the inner commit does not fire it.
///
/// The outer transaction is begun inside the inner closure (a closure's future
/// must own what it carries, so a transaction begun outside cannot be carried
/// in) and rolled back after the enqueue.
#[tokio::test]
async fn an_enqueue_on_an_outer_transaction_stays_live_and_an_inner_commit_does_not_fire_it() {
    let (db, _container) = bring_up_postgres().await;
    let t = make_test_outbox();
    t.outbox.register_queue(&db, QUEUE, 1).await.unwrap();
    let pid = t.outbox.all_partition_ids()[0];

    let other_db = db.clone();
    let outbox = Arc::clone(&t.outbox);
    let (_db, result) = db
        .transaction(move |_inner_tx| {
            let outbox = Arc::clone(&outbox);
            Box::pin(async move {
                let outer_txn = other_db.begin_tx().await.expect("outer transaction");
                let outer_tx = crate::secure::DbTx { tx: &outer_txn };
                let handle = outbox
                    .enqueue(&outer_tx, commit_wake_record(0))
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                drop(outer_txn);
                Ok(handle)
            })
        })
        .await;
    let handle = result.expect("the inner transaction commits");

    assert!(
        t.prioritizer.take().is_none(),
        "the inner commit does not fire another transaction's wake"
    );
    handle.fire();
    let guard = t.prioritizer.take().expect("the outer wake is live");
    assert_eq!(guard.partition_id(), pid);
    guard.processed();
}

// ======================================================================
// The failure family: a rollback, a failed commit and a dropped
// transaction future wake nothing
// ======================================================================

/// A rolled-back closure wakes nothing: the prioritizer never sees the
/// partition, the same fact the `SQLite` suite asserts for every exit.
#[tokio::test]
async fn an_enqueue_in_a_rolled_back_transaction_wakes_nothing() {
    let (db, _container) = bring_up_postgres().await;
    let t = make_test_outbox();
    t.outbox.register_queue(&db, QUEUE, 1).await.unwrap();

    let outbox = Arc::clone(&t.outbox);
    let (_db, result) = db
        .transaction(move |tx| {
            let outbox = Arc::clone(&outbox);
            Box::pin(async move {
                let wake = outbox
                    .enqueue(tx, commit_wake_record(0))
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                drop(wake);
                Err::<Wake, _>(anyhow::anyhow!("forced rollback"))
            })
        })
        .await;
    let err = result.expect_err("the closure fails");
    assert!(
        err.to_string().contains("forced rollback"),
        "the closure's own error surfaces, got {err:?}"
    );

    assert!(t.prioritizer.take().is_none(), "a rollback wakes nothing");
}

/// Tables whose deferred foreign key only fails at `COMMIT`, so a commit-fail
/// branch is reached deterministically: the closure inserts a child row whose
/// parent does not exist and returns `Ok`, and `PostgreSQL` refuses the
/// `COMMIT` with a foreign-key violation.
fn fk_probe_migrations() -> Vec<Box<dyn MigrationTrait>> {
    struct CreateFkProbe;

    impl sea_orm_migration::prelude::MigrationName for CreateFkProbe {
        fn name(&self) -> &'static str {
            "m999_create_tx_commit_fk_probe"
        }
    }

    #[async_trait::async_trait]
    impl MigrationTrait for CreateFkProbe {
        async fn up(
            &self,
            manager: &sea_orm_migration::SchemaManager,
        ) -> Result<(), sea_orm_migration::prelude::DbErr> {
            manager
                .get_connection()
                .execute_raw(Statement::from_string(
                    DbBackend::Postgres,
                    "CREATE TABLE tx_commit_fk_parent (id BIGINT PRIMARY KEY)",
                ))
                .await?;
            manager
                .get_connection()
                .execute_raw(Statement::from_string(
                    DbBackend::Postgres,
                    "CREATE TABLE tx_commit_fk_child (\
                         id BIGINT PRIMARY KEY, \
                         parent_id BIGINT NOT NULL \
                             REFERENCES tx_commit_fk_parent (id) \
                             DEFERRABLE INITIALLY DEFERRED\
                     )",
                ))
                .await?;
            Ok(())
        }
    }

    let mut migrations = outbox_migrations();
    migrations.push(Box::new(CreateFkProbe));
    migrations
}

/// A deferred foreign key the closure violates is only checked at `COMMIT`, so
/// the commit itself fails after the closure returned `Ok`: the exit must
/// discard the wake it would have fired.
#[tokio::test]
async fn a_failed_commit_wakes_nothing() {
    let (db, _container) = bring_up_postgres_with(fk_probe_migrations()).await;
    let t = make_test_outbox();
    t.outbox.register_queue(&db, QUEUE, 1).await.unwrap();

    let outbox = Arc::clone(&t.outbox);
    let (_db, result) = db
        .transaction(move |tx| {
            let outbox = Arc::clone(&outbox);
            Box::pin(async move {
                let wake = outbox
                    .enqueue(tx, commit_wake_record(0))
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                tx.tx
                    .execute_raw(Statement::from_sql_and_values(
                        DbBackend::Postgres,
                        "INSERT INTO tx_commit_fk_child (id, parent_id) VALUES ($1, $2)",
                        [1i64.into(), 999i64.into()],
                    ))
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                Ok(wake)
            })
        })
        .await;
    let err = result.expect_err("the commit fails on the deferred foreign key");
    assert!(
        err.to_string().contains("foreign key"),
        "the commit fails on the foreign key, got {err:?}"
    );

    assert!(
        t.prioritizer.take().is_none(),
        "a failed commit wakes nothing"
    );
}

/// Dropping the transaction future after its enqueue drops the wake with it:
/// the rows were never committed and nothing may wake a sequencer for them.
#[tokio::test]
async fn a_transaction_future_dropped_before_it_completes_wakes_nothing() {
    let (db, _container) = bring_up_postgres().await;
    let t = make_test_outbox();
    t.outbox.register_queue(&db, QUEUE, 1).await.unwrap();

    let outbox = Arc::clone(&t.outbox);
    let (sent, sent_rx) = tokio::sync::oneshot::channel::<Wake>();
    let (_gate, gate_rx) = tokio::sync::oneshot::channel::<()>();
    let fut = db.transaction(move |tx| {
        let outbox = Arc::clone(&outbox);
        Box::pin(async move {
            let wake = outbox
                .enqueue(tx, commit_wake_record(0))
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            sent.send(wake)
                .expect("the test reads the wake before aborting");
            // Park here so the future is dropped mid-transaction, deterministically
            // after the enqueue and before the commit. The gate is never opened;
            // the task stays parked until the test aborts it.
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the gate is never opened; the task parks here until the test aborts it"
            )]
            let _ = gate_rx.await;
            Ok(())
        })
    });
    let task = tokio::spawn(fut);
    let wake = sent_rx
        .await
        .expect("the enqueue ran inside the transaction");

    task.abort();
    // The aborted task is awaited and its join error checked before the wake
    // asserts: a not-yet-cancelled transaction could otherwise still commit
    // underneath them.
    let joined = task.await;
    assert!(
        matches!(&joined, Err(error) if error.is_cancelled()),
        "the aborted task ends as a cancellation, got {joined:?}"
    );
    assert_eq!(wake.ids().len(), 1, "the enqueue wrote one row");
    assert!(
        t.prioritizer.take().is_none(),
        "a dropped transaction future wakes nothing"
    );
}
