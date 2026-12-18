#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(all(feature = "integration", feature = "pg"))]

//! `PostgreSQL` variants of the outbox commit-wake tests.
//!
//! Every behavioural row of the commit hook that runs against a database is
//! tested on `SQLite` (chapter 24 of the crate's integration tests) and on
//! `PostgreSQL`, as the commit-hook contract requires. This target holds all
//! rows but three: the "stays live" family (a `SecureConn` taken before the
//! transaction, a legacy `SecureTx`, an outer `DbTx`) reaches the
//! crate-internal surface and runs in the crate-internal, PG-gated module
//! `src/outbox/integration_tests_pg.rs`, which observes through the
//! prioritizer like the `SQLite` suite.
//!
//! This target sits outside the crate, so it cannot observe wakes through the
//! crate-internal prioritizer the way the `SQLite` suite does. It observes the
//! same behaviour through the running pipeline instead: a recording handler
//! receives the payloads. The cold reconciler is idled out of the test window
//! (`RECONCILER_IDLE` against `DELIVERY_BOUND`), so a delivery within the
//! bound can only come from a fired wake, and every test waits for
//! [`toolkit_db::outbox::OutboxHandle::first_reconcile_pass`] before its
//! transaction so the startup pass cannot deliver rows the test commits later.

mod common;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use sea_orm::entity::prelude::*;
use sea_orm::{DbBackend, Set, Statement};
use sea_orm_migration::prelude as mig;
use sea_orm_migration::prelude::MigrationTrait;
use tokio::time::Instant;

use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::outbox::{
    LeasedMessageHandler, MessageResult, Outbox, OutboxHandle, OutboxMessage, Partitions, Record,
    Records, Wake, outbox_migrations, outbox_migrations_with_prefix,
};
use toolkit_db::secure::{AccessScope, DbTx, SecureEntityExt, TxConfig, secure_insert};
use toolkit_db::{ConnectOpts, Db, DbError, connect_db, contention};

const QUEUE: &str = "q";
/// Every delivery must arrive well inside this bound; the cold reconciler's
/// idle period is three hundred sixty times longer, so a delivery within the
/// bound can only come from a fired wake. The bound also has to cover a busy
/// CI machine's delivery latency, which is why the absence windows below use
/// it too.
const DELIVERY_BOUND: Duration = Duration::from_secs(10);
const POLL_STEP: Duration = Duration::from_millis(50);
/// The cold reconciler's idle period, parked far outside every test window:
/// without a fired wake nothing delivers a committed row during a test.
const RECONCILER_IDLE: Duration = Duration::from_secs(3600);

/// The row the commit-fail test inserts: its parent does not exist, and the
/// foreign key is `DEFERRABLE INITIALLY DEFERRED`, so the insert succeeds and
/// only the `COMMIT` fails (issue #6618's prescribed mechanism).
const FK_CHILD_ID: i64 = 1;
const FK_MISSING_PARENT_ID: i64 = 999;

/// The test's payloads. Distinct per enqueue, so the delivery log distinguishes
/// rows without any crate-internal handle.
const PAYLOAD_COMMIT: &str = "pg-commit-wake";
const PAYLOAD_ROLLBACK: &str = "pg-rolled-back";
const PAYLOAD_DROPPED_FUTURE: &str = "pg-dropped-future";
const PAYLOAD_DISCARD_CANCELLED: &str = "pg-discard-cancelled";
const PAYLOAD_DISCARD_KEPT: &str = "pg-discard-kept";
const PAYLOAD_RETRY_ATTEMPT_1: &str = "pg-retry-attempt-1";
const PAYLOAD_RETRY_COMMITTED: &str = "pg-retry-committed";
const PAYLOAD_TWO_OUTBOXES_A: &str = "pg-two-outboxes-a";
const PAYLOAD_TWO_OUTBOXES_B: &str = "pg-two-outboxes-b";
const PAYLOAD_NESTED_INNER: &str = "pg-nested-inner";
const PAYLOAD_BATCH_A: &str = "pg-batch-a";
const PAYLOAD_BATCH_B: &str = "pg-batch-b";

// ======================================================================
// Harness
// ======================================================================

/// What the handlers recorded. A poll loop reads this; no await holds the
/// lock.
#[derive(Default)]
struct DeliveryLog {
    payloads: Mutex<Vec<String>>,
}

/// Delivered payload strings, in arrival order.
fn delivered(log: &DeliveryLog) -> Vec<String> {
    log.payloads.lock().unwrap().clone()
}

struct RecordingHandler {
    log: Arc<DeliveryLog>,
}

#[async_trait::async_trait]
impl LeasedMessageHandler for RecordingHandler {
    async fn handle(&self, msg: &OutboxMessage) -> MessageResult {
        self.log
            .payloads
            .lock()
            .unwrap()
            .push(String::from_utf8(msg.payload.clone()).expect("the test writes utf-8 payloads"));
        MessageResult::Ok
    }
}

/// Wait until every payload in `wanted` has been delivered, then return the
/// full delivery list. Bounded poll loop with a fixed step and a deadline.
async fn wait_for_deliveries(log: &Arc<DeliveryLog>, wanted: &[&str]) -> Vec<String> {
    let deadline = Instant::now() + DELIVERY_BOUND;
    loop {
        let got = delivered(log);
        if wanted.iter().all(|want| got.iter().any(|p| p == want)) {
            return got;
        }
        assert!(
            Instant::now() < deadline,
            "delivery of {wanted:?} did not arrive within {DELIVERY_BOUND:?}; got {got:?}"
        );
        tokio::time::sleep(POLL_STEP).await;
    }
}

/// Give the whole bound for any delivery beyond `expected` to arrive, asserting
/// the exact list at every step. This is the absence check: a wake that fired
/// when it must not delivers within the bound, so the list only stays
/// `expected` if nothing woke.
async fn assert_exact_deliveries(log: &Arc<DeliveryLog>, expected: &[&str]) {
    let deadline = Instant::now() + DELIVERY_BOUND;
    loop {
        let got_payloads = delivered(log);
        let got: Vec<&str> = got_payloads.iter().map(String::as_str).collect();
        assert_eq!(
            got.as_slice(),
            expected,
            "the delivery log must be exactly {expected:?} within {DELIVERY_BOUND:?}"
        );
        if Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep(POLL_STEP).await;
    }
}

async fn setup(
    db_migrations: Vec<Box<dyn MigrationTrait>>,
) -> Result<(common::DbUnderTest, Db, OutboxHandle, Arc<DeliveryLog>)> {
    let container = common::bring_up_postgres().await?;
    let db = connect_db(&container.url, ConnectOpts::default()).await?;
    run_migrations_for_testing(&db, db_migrations)
        .await
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let log = Arc::new(DeliveryLog::default());
    let handle = Outbox::builder(db.clone())
        .reconciler_tuning(
            toolkit_db::outbox::WorkerTuning::reconciler().idle_interval(RECONCILER_IDLE),
        )
        .queue(QUEUE, Partitions::of(2))
        .leased(RecordingHandler {
            log: Arc::clone(&log),
        })
        .start()
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    // The startup reconcile pass scans rows committed before it ran; after it
    // no pass runs again inside the test window, so only a fired wake delivers.
    handle.first_reconcile_pass().await;
    Ok((container, db, handle, log))
}

fn default_setup() -> Vec<Box<dyn MigrationTrait>> {
    outbox_migrations()
}

/// The default outbox table family plus the prefixed second family the
/// two-outboxes test brings its own outbox up on.
fn two_outbox_migrations() -> Vec<Box<dyn MigrationTrait>> {
    let mut migrations = outbox_migrations();
    migrations.extend(outbox_migrations_with_prefix("b_outbox").expect("prefix builds"));
    migrations
}

fn commit_wake_record(partition: u32, payload: &'static str) -> Record<'static> {
    Record::to(QUEUE, partition)
        .payload(payload.as_bytes().to_vec(), "text/plain")
        .build()
        .expect("record builds")
}

/// The registered partition row's id in the default outbox's partitions table,
/// read back from the database (the crate-internal `all_partition_ids` is not
/// reachable from this target).
async fn registered_partition_id(db: &Db, queue: &str, partition: i16) -> i64 {
    let conn = db.conn().expect("conn");
    let rows = outbox_partition::Entity::find()
        .secure()
        .scope_with(&AccessScope::allow_all())
        .all(&conn)
        .await
        .expect("read partitions");
    let found: Vec<&outbox_partition::Model> = rows
        .iter()
        .filter(|row| row.queue == queue && row.partition == partition)
        .collect();
    assert_eq!(
        found.len(),
        1,
        "expected exactly one partition row for {queue}/{partition}, got {rows:?}"
    );
    found[0].id
}

/// The registered partition row's id in the prefixed outbox's partitions table.
async fn registered_b_prefix_partition_id(db: &Db, queue: &str, partition: i16) -> i64 {
    let conn = db.conn().expect("conn");
    let rows = b_outbox_partition::Entity::find()
        .secure()
        .scope_with(&AccessScope::allow_all())
        .all(&conn)
        .await
        .expect("read partitions");
    let found: Vec<&b_outbox_partition::Model> = rows
        .iter()
        .filter(|row| row.queue == queue && row.partition == partition)
        .collect();
    assert_eq!(
        found.len(),
        1,
        "expected exactly one partition row for {queue}/{partition}, got {rows:?}"
    );
    found[0].id
}

/// Every row in the incoming table as `(partition_id, body_id)`, so a test
/// asserts the rows themselves, not a count through a helper.
async fn incoming_rows(db: &Db) -> Vec<(i64, i64)> {
    let conn = db.conn().expect("conn");
    let rows = outbox_incoming::Entity::find()
        .secure()
        .scope_with(&AccessScope::allow_all())
        .all(&conn)
        .await
        .expect("read incoming rows");
    rows.into_iter()
        .map(|row| (row.partition_id, row.body_id))
        .collect()
}

mod outbox_partition {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, toolkit_db::secure::Scopable)]
    #[sea_orm(table_name = "toolkit_outbox_partitions")]
    #[secure(unrestricted)]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: i64,
        pub queue: String,
        pub partition: i16,
        pub sequence: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

mod b_outbox_partition {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, toolkit_db::secure::Scopable)]
    #[sea_orm(table_name = "b_outbox_partitions")]
    #[secure(unrestricted)]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: i64,
        pub queue: String,
        pub partition: i16,
        pub sequence: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

mod outbox_incoming {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, toolkit_db::secure::Scopable)]
    #[sea_orm(table_name = "toolkit_outbox_incoming")]
    #[secure(unrestricted)]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: i64,
        pub partition_id: i64,
        pub body_id: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

mod tx_commit_fk_child {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, toolkit_db::secure::Scopable)]
    #[sea_orm(table_name = "tx_commit_fk_child")]
    #[secure(unrestricted)]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: i64,
        pub parent_id: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

// ======================================================================
// The committed path
// ======================================================================

/// No `fire()` anywhere: the transaction's own commit drives the pipeline to
/// the row, and the returned handle still reports what it wrote.
#[tokio::test]
async fn an_enqueue_in_a_committed_transaction_wakes_the_sequencer_with_no_fire_call() -> Result<()>
{
    let (_container, db, pipeline, log) = setup(default_setup()).await?;
    let outbox = Arc::clone(pipeline.outbox());
    let pid = registered_partition_id(&db, QUEUE, 0).await;

    let outbox_for_tx = Arc::clone(&outbox);
    let (_db, result) = db
        .clone()
        .transaction(move |tx| {
            let outbox = Arc::clone(&outbox_for_tx);
            Box::pin(async move {
                outbox
                    .enqueue(tx, commit_wake_record(0, PAYLOAD_COMMIT))
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))
            })
        })
        .await;
    let wake = result.expect("the transaction commits");

    // The handle still reports the write, exact values.
    assert_eq!(
        wake.partitions(),
        &[pid],
        "the handle reports its partition"
    );
    let [message_id] = wake.ids() else {
        panic!("one enqueued message, got {:?}", wake.ids());
    };
    assert!(message_id.0 > 0, "the handle reports the incoming row id");

    // The commit woke the sequencer: the handler receives the payload with no
    // fire call anywhere.
    let got = wait_for_deliveries(&log, &[PAYLOAD_COMMIT]).await;
    assert_eq!(
        got,
        vec![PAYLOAD_COMMIT.to_owned()],
        "the commit-time wake drove the pipeline to the row"
    );
    assert_exact_deliveries(&log, &[PAYLOAD_COMMIT]).await;
    Ok(())
}

/// One `enqueue_batch` inside a committed transaction touches two partitions:
/// the transaction's commit wakes both sequencers with no `fire()` call
/// anywhere, and the returned handle still reports the whole write.
#[tokio::test]
async fn an_enqueue_batch_in_a_committed_transaction_wakes_both_partitions_with_no_fire_call()
-> Result<()> {
    let (_container, db, pipeline, log) = setup(default_setup()).await?;
    let outbox = Arc::clone(pipeline.outbox());
    let first_pid = registered_partition_id(&db, QUEUE, 0).await;
    let second_pid = registered_partition_id(&db, QUEUE, 1).await;

    let outbox_for_tx = Arc::clone(&outbox);
    let (_db, result) = db
        .clone()
        .transaction(move |tx| {
            let outbox = Arc::clone(&outbox_for_tx);
            Box::pin(async move {
                let batch = Records::to(QUEUE)
                    .payload_type("text/plain")
                    .push(0, PAYLOAD_BATCH_A.as_bytes().to_vec())
                    .push(1, PAYLOAD_BATCH_B.as_bytes().to_vec())
                    .build()
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                outbox
                    .enqueue_batch(tx, batch)
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))
            })
        })
        .await;
    let wake = result.expect("the transaction commits");

    // The handle reports the write, exact values: one id per message, the two
    // distinct partitions sorted.
    assert_eq!(wake.ids().len(), 2, "the batch wrote two incoming rows");
    assert_eq!(
        wake.partitions(),
        &[first_pid, second_pid],
        "the handle reports the batch's distinct partitions, sorted"
    );

    // The commit woke both sequencers. The two partitions deliver in either
    // order, so the absence check compares the sorted delivery list: exactly
    // the batch's two payloads, and nothing beyond them, across the whole
    // bound. No incoming-row assert follows delivery: the sequencer's staging
    // claim deletes the incoming rows (SELECT-then-DELETE), so the table is
    // empty once delivery is observed.
    wait_for_deliveries(&log, &[PAYLOAD_BATCH_A, PAYLOAD_BATCH_B]).await;
    let mut wanted = vec![PAYLOAD_BATCH_A.to_owned(), PAYLOAD_BATCH_B.to_owned()];
    wanted.sort();
    let deadline = Instant::now() + DELIVERY_BOUND;
    loop {
        let mut got = delivered(&log);
        got.sort();
        assert_eq!(
            got, wanted,
            "exactly the batch's two payloads are delivered"
        );
        if Instant::now() >= deadline {
            return Ok(());
        }
        tokio::time::sleep(POLL_STEP).await;
    }
}

/// A rolled-back closure wakes nothing: its rows are gone and the handler never
/// sees the payload.
#[tokio::test]
async fn an_enqueue_in_a_rolled_back_transaction_wakes_nothing() -> Result<()> {
    let (_container, db, pipeline, log) = setup(default_setup()).await?;
    let outbox = Arc::clone(pipeline.outbox());

    let outbox_for_tx = Arc::clone(&outbox);
    let (_db, result) = db
        .clone()
        .transaction(move |tx| {
            let outbox = Arc::clone(&outbox_for_tx);
            Box::pin(async move {
                let rolled_back_wake = outbox
                    .enqueue(tx, commit_wake_record(0, PAYLOAD_ROLLBACK))
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                drop(rolled_back_wake);
                Err::<Wake, _>(anyhow::anyhow!("forced rollback"))
            })
        })
        .await;
    let err = result.expect_err("the closure fails");
    assert!(
        err.to_string().contains("forced rollback"),
        "the closure's own error surfaces, got {err:?}"
    );

    assert_exact_deliveries(&log, &[]).await;
    assert_eq!(
        incoming_rows(&db).await,
        vec![],
        "the rollback removed the rows"
    );
    Ok(())
}

// ======================================================================
// The failed-commit path (deferred foreign key, issue #6618's mechanism)
// ======================================================================

/// Tables whose deferred foreign key only fails at `COMMIT`, so a commit-fail
/// branch is reached deterministically: the closure inserts a child row whose
/// parent does not exist and returns `Ok`, and `PostgreSQL` refuses the
/// `COMMIT` with a foreign-key violation.
fn fk_probe_migrations() -> Vec<Box<dyn MigrationTrait>> {
    struct CreateFkProbe;

    impl mig::MigrationName for CreateFkProbe {
        fn name(&self) -> &'static str {
            "m999_create_tx_commit_fk_probe"
        }
    }

    #[async_trait::async_trait]
    impl mig::MigrationTrait for CreateFkProbe {
        async fn up(&self, manager: &mig::SchemaManager) -> Result<(), mig::DbErr> {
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

/// The body the per-exit matrix runs in each transaction: enqueue, then insert
/// the child row that violates the deferred foreign key, then return `Ok` so
/// the failure surfaces at the `COMMIT` itself.
async fn tx_exit_commit_fail_body(
    tx: &DbTx<'_>,
    outbox: Arc<Outbox>,
    payload: &'static str,
) -> Result<Wake, anyhow::Error> {
    let wake = outbox
        .enqueue(tx, commit_wake_record(0, payload))
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    secure_insert::<tx_commit_fk_child::Entity>(
        tx_commit_fk_child::ActiveModel {
            id: Set(FK_CHILD_ID),
            parent_id: Set(FK_MISSING_PARENT_ID),
        },
        &AccessScope::allow_all(),
        tx,
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(wake)
}

/// One of the six `Db` transaction entry points, mirroring the `SQLite`
/// suite's per-exit matrix: no exit keeps a private commit path.
#[derive(Debug, Clone, Copy)]
enum TxExit {
    TransactionRef,
    TransactionRefMapped,
    TransactionRefMappedWithConfig,
    Transaction,
    InTransaction,
    TransactionWithConfig,
}

const TX_EXITS: [TxExit; 6] = [
    TxExit::TransactionRef,
    TxExit::TransactionRefMapped,
    TxExit::TransactionRefMappedWithConfig,
    TxExit::Transaction,
    TxExit::InTransaction,
    TxExit::TransactionWithConfig,
];

/// Drive one transaction through `exit` with [`tx_exit_commit_fail_body`].
async fn run_tx_exit_commit_fail(
    db: &Db,
    exit: TxExit,
    outbox: &Arc<Outbox>,
    payload: &'static str,
) -> Result<Wake, anyhow::Error> {
    match exit {
        TxExit::TransactionRef => {
            let outbox = Arc::clone(outbox);
            let result = db
                .transaction_ref(|tx| {
                    let outbox = Arc::clone(&outbox);
                    Box::pin(async move {
                        tx_exit_commit_fail_body(tx, outbox, payload)
                            .await
                            .map_err(DbError::from)
                    })
                })
                .await;
            result.map_err(anyhow::Error::from)
        }
        TxExit::TransactionRefMapped => {
            let outbox = Arc::clone(outbox);
            db.transaction_ref_mapped(|tx| {
                let outbox = Arc::clone(&outbox);
                Box::pin(async move { tx_exit_commit_fail_body(tx, outbox, payload).await })
            })
            .await
        }
        TxExit::TransactionRefMappedWithConfig => {
            let outbox = Arc::clone(outbox);
            db.transaction_ref_mapped_with_config(TxConfig::default(), |tx| {
                let outbox = Arc::clone(&outbox);
                Box::pin(async move { tx_exit_commit_fail_body(tx, outbox, payload).await })
            })
            .await
        }
        TxExit::Transaction => {
            let outbox = Arc::clone(outbox);
            let (_db, result) = db
                .clone()
                .transaction(move |tx| {
                    Box::pin(async move { tx_exit_commit_fail_body(tx, outbox, payload).await })
                })
                .await;
            result
        }
        TxExit::InTransaction => {
            let outbox = Arc::clone(outbox);
            let (_db, result) = db
                .clone()
                .in_transaction::<Wake, anyhow::Error, _>(move |tx| {
                    Box::pin(async move { tx_exit_commit_fail_body(tx, outbox, payload).await })
                })
                .await;
            result.map_err(|tx_err| match tx_err {
                toolkit_db::secure::TxError::Domain(e) => e,
                toolkit_db::secure::TxError::Infra(infra) => anyhow::anyhow!("{infra}"),
            })
        }
        TxExit::TransactionWithConfig => {
            let outbox = Arc::clone(outbox);
            let (_db, result) = db
                .clone()
                .transaction_with_config(TxConfig::default(), move |tx| {
                    Box::pin(async move { tx_exit_commit_fail_body(tx, outbox, payload).await })
                })
                .await;
            result
        }
    }
}

/// A deferred foreign key the closure violates is only checked at `COMMIT`, so
/// the commit itself fails after the closure returned `Ok`: every exit must
/// discard the wake it would have fired.
#[tokio::test]
async fn a_failed_commit_wakes_nothing() -> Result<()> {
    let (_container, db, pipeline, log) = setup(fk_probe_migrations()).await?;
    let outbox = Arc::clone(pipeline.outbox());

    for exit in TX_EXITS {
        let payload: &'static str = match exit {
            TxExit::TransactionRef => "pg-commit-fail-transaction-ref",
            TxExit::TransactionRefMapped => "pg-commit-fail-transaction-ref-mapped",
            TxExit::TransactionRefMappedWithConfig => "pg-commit-fail-ref-mapped-config",
            TxExit::Transaction => "pg-commit-fail-transaction",
            TxExit::InTransaction => "pg-commit-fail-in-transaction",
            TxExit::TransactionWithConfig => "pg-commit-fail-transaction-config",
        };
        let err = run_tx_exit_commit_fail(&db, exit, &outbox, payload)
            .await
            .expect_err("the commit fails on the deferred foreign key");
        assert!(
            err.to_string().contains("foreign key"),
            "{exit:?}: the commit fails on the foreign key, got {err:?}"
        );
        assert!(
            incoming_rows(&db).await.is_empty(),
            "{exit:?}: the failed commit rolled the enqueue's row back"
        );
    }

    // Across all six exits nothing was ever delivered.
    assert_exact_deliveries(&log, &[]).await;
    Ok(())
}

/// Dropping the transaction future after its enqueue drops the wake with it:
/// the rows were never committed and nothing may deliver them.
#[tokio::test]
async fn a_transaction_future_dropped_before_it_completes_wakes_nothing() -> Result<()> {
    let (_container, db, pipeline, log) = setup(default_setup()).await?;
    let outbox = Arc::clone(pipeline.outbox());

    let outbox_for_tx = Arc::clone(&outbox);
    let (sent, sent_rx) = tokio::sync::oneshot::channel::<Wake>();
    let (_gate, gate_rx) = tokio::sync::oneshot::channel::<()>();
    let fut = db.clone().transaction(move |tx| {
        let outbox = Arc::clone(&outbox_for_tx);
        Box::pin(async move {
            let wake = outbox
                .enqueue(tx, commit_wake_record(0, PAYLOAD_DROPPED_FUTURE))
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
    // and delivery asserts: a not-yet-cancelled transaction could otherwise
    // still commit underneath them.
    let joined = task.await;
    assert!(
        matches!(&joined, Err(error) if error.is_cancelled()),
        "the aborted task ends as a cancellation, got {joined:?}"
    );
    assert_eq!(wake.ids().len(), 1, "the enqueue wrote one row");
    assert_exact_deliveries(&log, &[]).await;
    assert!(
        incoming_rows(&db).await.is_empty(),
        "the aborted transaction left no row"
    );
    Ok(())
}

/// `discard()` on one handle cancels that wake's fire at commit and leaves the
/// other wakes of the same transaction to fire.
#[tokio::test]
async fn a_discarded_handle_cancels_its_wake_and_leaves_the_others_of_the_same_transaction_to_fire()
-> Result<()> {
    let (_container, db, pipeline, log) = setup(default_setup()).await?;
    let outbox = Arc::clone(pipeline.outbox());
    let first_pid = registered_partition_id(&db, QUEUE, 0).await;
    let second_pid = registered_partition_id(&db, QUEUE, 1).await;
    assert_ne!(
        first_pid, second_pid,
        "the queue's two partitions are distinct rows"
    );

    let outbox_for_tx = Arc::clone(&outbox);
    let (_db, result) = db
        .transaction(move |tx| {
            let outbox = Arc::clone(&outbox_for_tx);
            Box::pin(async move {
                let first = outbox
                    .enqueue(tx, commit_wake_record(0, PAYLOAD_DISCARD_CANCELLED))
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                first.discard();
                let second = outbox
                    .enqueue(tx, commit_wake_record(1, PAYLOAD_DISCARD_KEPT))
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                Ok(second)
            })
        })
        .await;
    let second = result.expect("the transaction commits");

    let got = wait_for_deliveries(&log, &[PAYLOAD_DISCARD_KEPT]).await;
    assert_eq!(
        got,
        vec![PAYLOAD_DISCARD_KEPT.to_owned()],
        "only the kept handle's payload is delivered"
    );
    assert_exact_deliveries(&log, &[PAYLOAD_DISCARD_KEPT]).await;
    assert_eq!(
        second.partitions(),
        &[second_pid],
        "the kept handle reports its partition"
    );
    Ok(())
}

// ======================================================================
// The retry path
// ======================================================================

/// The retry test's domain error: `Retryable` carries a constructed
/// `PostgreSQL` SQLSTATE `40001` `DbErr` that `contention::is_retryable_contention`
/// recognises.
#[derive(Debug)]
enum RetryError {
    Retryable(sea_orm::DbErr),
    #[expect(
        dead_code,
        reason = "constructed for the error path through `From<DbError>`, but the \
                  retry test only matches `Retryable`"
    )]
    Db(DbError),
}

impl From<DbError> for RetryError {
    fn from(e: DbError) -> Self {
        RetryError::Db(e)
    }
}

/// The genuine shape `sqlx`/`sea-orm` surface for a serialization failure:
/// both the numeric SQLSTATE and the message text `contention.rs` matches on.
fn pg_serialization_failure() -> sea_orm::DbErr {
    sea_orm::DbErr::Exec(sea_orm::RuntimeErr::Internal(
        "error returned from database: error with SQLSTATE 40001: could not serialize \
         access due to concurrent update"
            .to_owned(),
    ))
}

/// Under `transaction_with_retry`, only the wakes of the attempt that commits
/// fire: attempt 1 enqueues into one partition and fails with a constructed
/// SQLSTATE `40001` error, attempt 2 enqueues into another and commits.
#[tokio::test]
async fn a_retried_attempt_fires_only_the_wakes_of_the_attempt_that_commits() -> Result<()> {
    let (_container, db, pipeline, log) = setup(default_setup()).await?;
    let outbox = Arc::clone(pipeline.outbox());
    let second_pid = registered_partition_id(&db, QUEUE, 1).await;

    // Positive control: the constructed error is what the retry path classifies.
    assert!(
        contention::is_retryable_contention(DbBackend::Postgres, &pg_serialization_failure()),
        "the constructed SQLSTATE 40001 error must classify as retryable on PostgreSQL"
    );

    let attempts = Arc::new(AtomicU32::new(0));
    let attempts_body = Arc::clone(&attempts);
    let outbox_body = Arc::clone(&outbox);
    let result: Result<Wake, RetryError> = db
        .transaction_with_retry(
            TxConfig::default(),
            |e| match e {
                RetryError::Retryable(err) => Some(err),
                RetryError::Db(_) => None,
            },
            move |tx| {
                let outbox = Arc::clone(&outbox_body);
                let attempts = Arc::clone(&attempts_body);
                Box::pin(async move {
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                    let (partition, payload) = match attempt {
                        0 => (0, PAYLOAD_RETRY_ATTEMPT_1),
                        _ => (1, PAYLOAD_RETRY_COMMITTED),
                    };
                    let attempt_wake = outbox
                        .enqueue(tx, commit_wake_record(partition, payload))
                        .await
                        .map_err(|e| RetryError::Db(DbError::Other(anyhow::anyhow!("{e}"))))?;
                    if attempt == 0 {
                        // Attempt 1's wake is dropped with its collector when the
                        // attempt fails and is retried.
                        drop(attempt_wake);
                        Err(RetryError::Retryable(pg_serialization_failure()))
                    } else {
                        Ok(attempt_wake)
                    }
                })
            },
        )
        .await;
    let committed_wake = result.expect("attempt 2 commits");
    assert_eq!(
        committed_wake.partitions(),
        &[second_pid],
        "the committing attempt's handle reports its partition"
    );

    let got = wait_for_deliveries(&log, &[PAYLOAD_RETRY_COMMITTED]).await;
    assert_eq!(
        got,
        vec![PAYLOAD_RETRY_COMMITTED.to_owned()],
        "only the committing attempt's payload is delivered"
    );
    assert_exact_deliveries(&log, &[PAYLOAD_RETRY_COMMITTED]).await;

    // No incoming-row assert follows delivery: the sequencer's staging claim
    // deletes the incoming rows it selected (SELECT-then-DELETE in
    // `claim_incoming_for_partition`) inside its own transaction before it
    // notifies the processor, so once delivery is observed the incoming table
    // is legitimately empty. Attempt 1's rollback stays witnessed above: its
    // payload never appears in the delivery log.
    Ok(())
}

// ======================================================================
// Several outboxes, nested transactions
// ======================================================================

/// Two outboxes in one transaction: the commit wakes each outbox's own
/// sequencer, and no handler sees the other outbox's payload.
#[tokio::test]
async fn two_outboxes_in_one_transaction_each_wake_their_own_sequencers() -> Result<()> {
    let (_container, db, pipeline, log) = setup(two_outbox_migrations()).await?;
    let outbox_a = Arc::clone(pipeline.outbox());

    let log_b = Arc::new(DeliveryLog::default());
    let pipeline_b = Outbox::builder(db.clone())
        .table_prefix("b_outbox")
        .map_err(|error| anyhow::anyhow!("{error}"))?
        .reconciler_tuning(
            toolkit_db::outbox::WorkerTuning::reconciler().idle_interval(RECONCILER_IDLE),
        )
        .queue(QUEUE, Partitions::of(1))
        .leased(RecordingHandler {
            log: Arc::clone(&log_b),
        })
        .start()
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    pipeline_b.first_reconcile_pass().await;
    let outbox_b = Arc::clone(pipeline_b.outbox());

    let a_pid = registered_partition_id(&db, QUEUE, 0).await;
    let b_pid = registered_b_prefix_partition_id(&db, QUEUE, 0).await;

    let a_for_tx = Arc::clone(&outbox_a);
    let b_for_tx = Arc::clone(&outbox_b);
    let (_db, result) = db
        .transaction(move |tx| {
            let (a, b) = (Arc::clone(&a_for_tx), Arc::clone(&b_for_tx));
            Box::pin(async move {
                let a_wake = a
                    .enqueue(tx, commit_wake_record(0, PAYLOAD_TWO_OUTBOXES_A))
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                let b_wake = b
                    .enqueue(tx, commit_wake_record(0, PAYLOAD_TWO_OUTBOXES_B))
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                Ok((a_wake, b_wake))
            })
        })
        .await;
    let (first_wake, second_wake) = result.expect("the transaction commits");

    let got_a = wait_for_deliveries(&log, &[PAYLOAD_TWO_OUTBOXES_A]).await;
    assert_eq!(
        got_a,
        vec![PAYLOAD_TWO_OUTBOXES_A.to_owned()],
        "outbox a's sequencer wakes"
    );
    assert_exact_deliveries(&log, &[PAYLOAD_TWO_OUTBOXES_A]).await;
    let got_b = wait_for_deliveries(&log_b, &[PAYLOAD_TWO_OUTBOXES_B]).await;
    assert_eq!(
        got_b,
        vec![PAYLOAD_TWO_OUTBOXES_B.to_owned()],
        "outbox b's sequencer wakes"
    );
    assert_exact_deliveries(&log_b, &[PAYLOAD_TWO_OUTBOXES_B]).await;

    assert_eq!(
        first_wake.partitions(),
        &[a_pid],
        "outbox a's handle reports its own partition"
    );
    assert_eq!(
        second_wake.partitions(),
        &[b_pid],
        "outbox b's handle reports its own partition"
    );
    Ok(())
}

/// A transaction opened inside another's closure is independent: its commit
/// fires its own wakes, and the outer transaction's later rollback fires
/// nothing.
#[tokio::test]
async fn a_transaction_opened_inside_another_fires_its_own_wakes_at_its_own_commit() -> Result<()> {
    let (_container, db, pipeline, log) = setup(default_setup()).await?;
    let outbox = Arc::clone(pipeline.outbox());
    let pid = registered_partition_id(&db, QUEUE, 0).await;

    let inner_db = db.clone();
    let outbox_for_tx = Arc::clone(&outbox);
    let log_for_tx = Arc::clone(&log);
    let (_db, outer) = db
        .clone()
        .transaction(move |_outer_tx| {
            let (outbox, inner_db, log) = (
                Arc::clone(&outbox_for_tx),
                inner_db,
                Arc::clone(&log_for_tx),
            );
            Box::pin(async move {
                let (_inner_db, inner) = inner_db
                    .transaction(move |inner_tx| {
                        let outbox = Arc::clone(&outbox);
                        Box::pin(async move {
                            outbox
                                .enqueue(inner_tx, commit_wake_record(0, PAYLOAD_NESTED_INNER))
                                .await
                                .map_err(|e| anyhow::anyhow!("{e}"))
                        })
                    })
                    .await;
                let inner_wake = inner?;
                assert_eq!(
                    inner_wake.partitions(),
                    &[pid],
                    "the inner handle still reports its partition"
                );

                // The inner commit already fired its own wake, before the outer
                // transaction's outcome was decided.
                let got = wait_for_deliveries(&log, &[PAYLOAD_NESTED_INNER]).await;
                assert_eq!(
                    got,
                    vec![PAYLOAD_NESTED_INNER.to_owned()],
                    "the inner commit fires its own wake"
                );

                Err::<(), _>(anyhow::anyhow!("roll the outer transaction back"))
            })
        })
        .await;
    assert!(outer.is_err(), "the outer transaction rolled back");
    assert_exact_deliveries(&log, &[PAYLOAD_NESTED_INNER]).await;
    Ok(())
}
