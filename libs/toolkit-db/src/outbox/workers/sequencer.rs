use std::sync::Arc;

use sea_orm::{ConnectionTrait, FromQueryResult, Statement};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::super::Outbox;
use super::super::dialect::AllocSql;
use super::super::metrics::Worker;
use super::super::prioritizer::SharedPrioritizer;
use super::super::store::OutboxStore;
use super::super::types::{OutboxError, SequencerConfig};
use crate::Db;
use toolkit_taskward::{Directive, WorkerAction};

/// Report emitted by a sequencer execution cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub struct SequencerReport {
    /// The partition that was processed (`-1` when idle / no work).
    pub partition_id: i64,
    /// Number of incoming rows claimed and sequenced.
    pub rows_claimed: u32,
}

/// Background sequencer that consumes from incoming, assigns per-partition
/// sequence numbers, and writes to outgoing.
///
/// Processes only dirty partitions (those with pending incoming rows).
/// Each partition is processed in its own transaction.
/// Uses `FOR UPDATE SKIP LOCKED` on Postgres/MySQL to allow concurrent
/// sequencers without deadlocks. On `SQLite` the sequencers queue for the
/// database's write lock, under `busy_timeout`.
pub struct Sequencer {
    config: SequencerConfig,
    outbox: Arc<Outbox>,
    db: Db,
    /// Shared prioritizer for parallel sequencer workers.
    shared_prioritizer: Arc<SharedPrioritizer>,
}

#[derive(Debug, FromQueryResult)]
struct ClaimedIncoming {
    id: i64,
    body_id: i64,
}

impl Sequencer {
    /// Create a new sequencer.
    #[must_use]
    pub fn new(
        config: SequencerConfig,
        outbox: Arc<Outbox>,
        db: Db,
        shared_prioritizer: Arc<SharedPrioritizer>,
    ) -> Self {
        Self {
            config,
            outbox,
            db,
            shared_prioritizer,
        }
    }

    /// The directive for a pass that would otherwise idle: sleep until the
    /// earliest pending partition is eligible, or `Idle` with `idle` when
    /// nothing is pending.
    ///
    /// No deadline is carried from one pass to the next: every such pass
    /// re-reads the earliest pending entry, so a later pass cannot drop an
    /// earlier partition's cooldown. A notification (an enqueue, a re-dirty,
    /// or another ready partition taken) still ends the sleep early. A pending
    /// entry that is already eligible gives a zero wait, and the next pass
    /// runs at once.
    fn idle_or_sleep_until_deferred(&self, idle: SequencerReport) -> Directive<SequencerReport> {
        self.shared_prioritizer.next_deferred().map_or_else(
            || Directive::Idle(idle),
            |(partition_id, wait)| {
                Directive::Sleep(
                    wait,
                    SequencerReport {
                        partition_id,
                        rows_claimed: 0,
                    },
                )
            },
        )
    }

    /// Process a single partition with a bounded inner drain loop.
    /// Each iteration runs in its own transaction, and shutdown is checked
    /// before starting the next one.
    async fn process_partition(
        &self,
        partition_id: i64,
        cancel: &CancellationToken,
    ) -> Result<PartitionProcessResult, PartitionError> {
        let conn = self.db.sea_internal();
        debug_assert_eq!(
            conn.get_database_backend(),
            self.outbox.statements().backend()
        );
        let store = OutboxStore::new(self.outbox.statements());

        let mut drained = true;
        let mut total_claimed: u32 = 0;

        for _iteration in 0..self.config.max_inner_iterations {
            // Committed iterations stand; what is left stays in incoming.
            if cancel.is_cancelled() {
                drained = false;
                break;
            }

            let txn = self.db.begin_tx().await?;

            // Before the first read: on SQLite this statement waits for the
            // database's write lock, which a write after a read cannot do.
            let locked = self
                .try_lock_partition(&txn, &store, partition_id, store.lock_partition())
                .await?;
            if !locked {
                drop(txn);
                return Err(PartitionError::Skipped);
            }

            let claimed = self
                .claim_incoming_for_partition(&txn, &store, partition_id)
                .await?;

            if claimed.is_empty() {
                drained = true;
                drop(txn);
                break;
            }

            let item_count = i64::try_from(claimed.len()).unwrap_or(i64::MAX);

            #[allow(clippy::cast_possible_truncation)]
            let drained_this_iteration = (claimed.len() as u32) < self.config.batch_size;

            let start_seq = self
                .allocate_sequences(&txn, &store, partition_id, item_count)
                .await?;

            let outgoing_sql = store.build_insert_outgoing_batch(claimed.len());
            let mut values: Vec<sea_orm::Value> = Vec::with_capacity(claimed.len() * 3);
            for (i, item) in claimed.iter().enumerate() {
                #[allow(clippy::cast_possible_wrap)]
                let seq = start_seq + 1 + i as i64;
                values.push(partition_id.into());
                values.push(item.body_id.into());
                values.push(seq.into());
            }
            txn.execute_raw(Statement::from_sql_and_values(
                store.backend(),
                &outgoing_sql,
                values,
            ))
            .await?;

            txn.commit().await?;

            self.outbox
                .metrics()
                .partition_or_unregistered(partition_id)
                .sequenced(partition_id, start_seq, claimed.iter().map(|c| c.id));

            #[allow(clippy::cast_possible_truncation)]
            {
                total_claimed += claimed.len() as u32;
            }

            // Post-commit: notify the partition's processor
            self.outbox.notify_partition(partition_id);

            if drained_this_iteration {
                drained = true;
                break;
            }

            drained = false;
        }

        Ok(PartitionProcessResult {
            drained,
            rows_claimed: total_claimed,
        })
    }
}

/// Internal result for a single partition's processing.
struct PartitionProcessResult {
    drained: bool,
    rows_claimed: u32,
}

/// Internal error type distinguishing skipped vs DB errors.
enum PartitionError {
    Skipped,
    Db(OutboxError),
}

impl From<sea_orm::DbErr> for PartitionError {
    fn from(e: sea_orm::DbErr) -> Self {
        Self::Db(OutboxError::Database(e))
    }
}

impl From<OutboxError> for PartitionError {
    fn from(e: OutboxError) -> Self {
        Self::Db(e)
    }
}

impl WorkerAction for Sequencer {
    type Payload = SequencerReport;
    type Error = OutboxError;

    async fn execute(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<Directive<SequencerReport>, OutboxError> {
        let Some(guard) = self.shared_prioritizer.take() else {
            // Nothing ready: a wake that found only a cooling partition sleeps
            // until that partition's cooldown ends, so the deadline is not
            // lost.
            return Ok(self.idle_or_sleep_until_deferred(SequencerReport {
                partition_id: -1,
                rows_claimed: 0,
            }));
        };

        let pid = guard.partition_id();
        match self.process_partition(pid, cancel).await {
            Ok(result) => {
                let report = SequencerReport {
                    partition_id: pid,
                    rows_claimed: result.rows_claimed,
                };
                guard.processed();

                // Re-dirty only when saturated (partition still has rows).
                // Drained partitions don't go back — new enqueues re-dirty them.
                if !result.drained {
                    self.shared_prioritizer.push_dirty(pid);
                }

                // Stop only when zero work was done (partition already stolen
                // or empty), and even then wake when a cooling partition is
                // due, so it does not wait for the next enqueue. Any work →
                // Proceed, because other dirty partitions may be queued in the
                // SharedPrioritizer.
                if result.rows_claimed == 0 {
                    Ok(self.idle_or_sleep_until_deferred(report))
                } else {
                    Ok(Directive::Proceed(report))
                }
            }
            Err(PartitionError::Skipped) => {
                guard.skipped();
                Ok(self.idle_or_sleep_until_deferred(SequencerReport {
                    partition_id: pid,
                    rows_claimed: 0,
                }))
            }
            Err(PartitionError::Db(e)) => {
                warn!(
                    partition_id = pid,
                    error = %e,
                    "sequencer could not move a partition's new messages into their delivery \
                     order; that partition is tried again after a short cooldown"
                );
                self.outbox.metrics().worker_error(Worker::Sequencer);
                guard.error();
                // Other partitions may be ready; this one cools down in the
                // prioritizer and the next would-idle pass sleeps until it is due.
                Ok(Directive::Proceed(SequencerReport {
                    partition_id: pid,
                    rows_claimed: 0,
                }))
            }
        }
    }
}

impl Sequencer {
    /// Try to acquire a row-level lock on the partition row, or on `SQLite` the
    /// database's write lock.
    /// Returns `true` if the lock was acquired, `false` if skipped.
    async fn try_lock_partition(
        &self,
        txn: &impl ConnectionTrait,
        store: &OutboxStore<'_>,
        partition_id: i64,
        sql: &str,
    ) -> Result<bool, OutboxError> {
        let row = txn
            .query_one_raw(Statement::from_sql_and_values(
                store.backend(),
                sql,
                [partition_id.into()],
            ))
            .await?;
        Ok(row.is_some())
    }

    /// Claim incoming items for a single partition.
    ///
    /// Uses SELECT-then-DELETE on all backends to guarantee FIFO order:
    /// the SELECT returns rows ordered by `id`, and the caller assigns
    /// sequences in that iteration order.
    async fn claim_incoming_for_partition(
        &self,
        txn: &impl ConnectionTrait,
        store: &OutboxStore<'_>,
        partition_id: i64,
    ) -> Result<Vec<ClaimedIncoming>, OutboxError> {
        let claim = store.claim_incoming(self.config.batch_size);

        // SELECT id, body_id ... ORDER BY id
        let rows = ClaimedIncoming::find_by_statement(Statement::from_sql_and_values(
            store.backend(),
            &claim.select,
            [partition_id.into()],
        ))
        .all(txn)
        .await?;

        if rows.is_empty() {
            return Ok(rows);
        }

        // DELETE the selected rows by id
        let delete_sql = store.delete_incoming_batch(rows.len());
        let values: Vec<sea_orm::Value> = rows.iter().map(|r| r.id.into()).collect();
        txn.execute_raw(Statement::from_sql_and_values(
            store.backend(),
            &delete_sql,
            values,
        ))
        .await?;

        Ok(rows)
    }

    /// Atomically allocate sequence numbers for a partition.
    ///
    /// Returns the `start_seq` (items get `start_seq` + 1, `start_seq` + 2, etc.).
    async fn allocate_sequences(
        &self,
        txn: &impl ConnectionTrait,
        store: &OutboxStore<'_>,
        partition_id: i64,
        count: i64,
    ) -> Result<i64, OutboxError> {
        match store.allocate_sequences() {
            AllocSql::UpdateReturning(sql) => {
                // Pg/SQLite: one UPDATE ... RETURNING.
                let row = txn
                    .query_one_raw(Statement::from_sql_and_values(
                        store.backend(),
                        sql,
                        // Statement order: the delta, then the row.
                        [count.into(), partition_id.into()],
                    ))
                    .await?
                    .ok_or_else(|| {
                        OutboxError::Database(sea_orm::DbErr::Custom(
                            "UPDATE RETURNING returned no row for sequence allocation".to_owned(),
                        ))
                    })?;
                let start_seq: i64 = row.try_get_by_index(0).map_err(|e| {
                    OutboxError::Database(sea_orm::DbErr::Custom(format!("start_seq column: {e}")))
                })?;
                Ok(start_seq)
            }
            AllocSql::UpdateThenSelect { update, select } => {
                // MySQL: UPDATE, then SELECT the start of the range.
                txn.execute_raw(Statement::from_sql_and_values(
                    store.backend(),
                    update,
                    [count.into(), partition_id.into()],
                ))
                .await?;
                let row = txn
                    .query_one_raw(Statement::from_sql_and_values(
                        store.backend(),
                        select,
                        [count.into(), partition_id.into()],
                    ))
                    .await?
                    .ok_or_else(|| {
                        OutboxError::Database(sea_orm::DbErr::Custom(
                            "SELECT returned no row for sequence allocation".to_owned(),
                        ))
                    })?;
                let start_seq: i64 = row.try_get_by_index(0).map_err(|e| {
                    OutboxError::Database(sea_orm::DbErr::Custom(format!("start_seq column: {e}")))
                })?;
                Ok(start_seq)
            }
        }
    }
}

#[cfg(all(test, feature = "sqlite"))]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::time::Duration;

    use toolkit_taskward::Directive;

    use super::*;

    /// Wait bound of the cooldown test: above the 200 ms first-error cooldown
    /// plus worker startup, so a worker that idles through the deadline fails
    /// instead of hanging.
    const BOUND: Duration = Duration::from_secs(5);

    /// A partition that errored once is retried when its 200 ms cooldown ends,
    /// with no wake after the one that found only the cooling partition.
    ///
    /// The setup runs one pass directly to put the partition in cooldown. The
    /// spawned worker then gets the prioritizer's signal as its only wake
    /// source (the manager gives a sequencer no poker) and one wake, sent
    /// while the partition is still cooling. When the setup finished inside
    /// the cooldown, only the worker's own cooldown wait can retry the
    /// partition inside `BOUND`. When the setup outlasted the cooldown, the
    /// worker's first pass already finds the partition eligible, the retry
    /// does not use the wait, and the test prints a warning.
    #[tokio::test]
    async fn a_cooling_partition_is_retried_at_its_cooldown_without_another_wake() {
        use crate::outbox::types::OutboxConfig;
        use crate::outbox::{Outbox, Record};
        use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
        use tokio_util::sync::CancellationToken;
        use toolkit_taskward::WorkerBuilder;

        let db = crate::connect_db(
            "sqlite:file:sequencer_deferred_retry?mode=memory&cache=shared",
            crate::ConnectOpts {
                max_conns: Some(1),
                ..Default::default()
            },
        )
        .await
        .expect("connect");
        crate::migration_runner::run_migrations_for_testing(
            &db,
            crate::outbox::outbox_migrations(),
        )
        .await
        .expect("migrations");
        let prioritizer = Arc::new(SharedPrioritizer::new());
        let outbox = Arc::new(Outbox::new(OutboxConfig::default()));
        assert!(outbox.prioritizer.set(Arc::clone(&prioritizer)).is_ok());
        outbox
            .register_queue(&db, "q", 1)
            .await
            .expect("register the queue");
        let partition_id = outbox.all_partition_ids()[0];

        let conn = db.conn().expect("a connection");
        let wake = outbox
            .enqueue(
                &conn,
                Record::to("q", 0)
                    .payload(b"cooling".to_vec(), "text/plain")
                    .build()
                    .expect("a complete record"),
            )
            .await
            .expect("enqueue");
        wake.fire();

        // The blocked table makes the pass fail the way a write error does and
        // puts the partition in its 200 ms cooldown.
        let raw = db.sea_internal();
        raw.execute_unprepared(
            "ALTER TABLE toolkit_outbox_outgoing RENAME TO toolkit_outbox_outgoing_blocked",
        )
        .await
        .expect("block the outgoing write");
        let mut sequencer = Sequencer::new(
            SequencerConfig::default(),
            Arc::clone(&outbox),
            db.clone(),
            Arc::clone(&prioritizer),
        );
        let directive = sequencer
            .execute(&CancellationToken::new())
            .await
            .expect("a partition error is acknowledged, not returned");
        assert_eq!(
            directive,
            Directive::Proceed(SequencerReport {
                partition_id,
                rows_claimed: 0,
            }),
        );
        raw.execute_unprepared(
            "ALTER TABLE toolkit_outbox_outgoing_blocked RENAME TO toolkit_outbox_outgoing",
        )
        .await
        .expect("restore the outgoing table");

        // The manager's sequencer wiring for pending work: the prioritizer's
        // signal, no poker tick.
        let cancel = CancellationToken::new();
        let worker =
            WorkerBuilder::<SequencerReport>::new("sequencer-deferred-retry", cancel.clone())
                .notifier(prioritizer.notifier())
                .build(Sequencer::new(
                    SequencerConfig::default(),
                    Arc::clone(&outbox),
                    db.clone(),
                    Arc::clone(&prioritizer),
                ));
        // Drop the permit the setup's enqueue wake left, so the worker sees
        // only the wake sent below.
        let notify = prioritizer.notifier();
        drop(tokio::time::timeout(Duration::ZERO, notify.notified()).await);
        // A warning, not an assert: under load the setup can outlast the 200 ms
        // cooldown, and the retry asserted below holds on both paths. This is a
        // best-effort signal read before the spawn; a non-zero wait here does
        // not prove the worker's first pass still saw the partition cooling.
        match prioritizer.next_deferred() {
            Some((_, wait)) if !wait.is_zero() => {}
            None => eprintln!(
                "warning: the setup outlasted the cooldown, so this run did not cover \
                 the worker's cooldown wait; nothing is pending"
            ),
            Some((partition_id, wait)) => eprintln!(
                "warning: the setup outlasted the cooldown, so this run did not cover \
                 the worker's cooldown wait; partition {partition_id} is due in {} ms",
                wait.as_millis()
            ),
        }
        let handle = tokio::spawn(worker.run());
        notify.notify_one();

        let deadline = tokio::time::Instant::now() + BOUND;
        loop {
            let counts = raw
                .query_one_raw(Statement::from_string(
                    DatabaseBackend::Sqlite,
                    "SELECT (SELECT COUNT(*) FROM toolkit_outbox_incoming), \
                     (SELECT COUNT(*) FROM toolkit_outbox_outgoing)",
                ))
                .await
                .expect("read the row counts")
                .expect("one count row");
            let incoming: i64 = counts.try_get_by_index(0).expect("the incoming count");
            let outgoing: i64 = counts.try_get_by_index(1).expect("the outgoing count");
            if outgoing == 1 {
                assert_eq!(incoming, 0, "the claimed row is moved, not copied");
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the sequencer did not retry within {BOUND:?} after one wake: \
                 incoming={incoming}, outgoing={outgoing}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        cancel.cancel();
        tokio::time::timeout(BOUND, handle)
            .await
            .expect("the worker stops within BOUND")
            .expect("the worker task joins");
    }

    /// How long a pass that must wait for the write lock is watched before the
    /// lock is released.
    const STILL_WAITING: Duration = Duration::from_millis(300);

    /// Migrates `db` and gives it one partition with one new message.
    #[expect(
        clippy::expect_used,
        reason = "test setup; clippy does not see this module's combined cfg as test code"
    )]
    async fn sequencer_with_one_message(db: &Db) -> (Sequencer, i64) {
        use crate::outbox::Record;
        use crate::outbox::types::OutboxConfig;

        crate::migration_runner::run_migrations_for_testing(db, crate::outbox::outbox_migrations())
            .await
            .expect("migrations");
        let outbox = Arc::new(Outbox::new(OutboxConfig::default()));
        outbox
            .register_queue(db, "q", 1)
            .await
            .expect("register the queue");
        let partition_id = outbox.all_partition_ids()[0];
        outbox
            .enqueue(
                &db.conn().expect("a connection"),
                Record::to("q", 0)
                    .payload(b"waiting".to_vec(), "text/plain")
                    .build()
                    .expect("a complete record"),
            )
            .await
            .expect("enqueue")
            .discard();
        let sequencer = Sequencer::new(
            SequencerConfig::default(),
            outbox,
            db.clone(),
            Arc::new(SharedPrioritizer::new()),
        );
        (sequencer, partition_id)
    }

    #[expect(
        clippy::expect_used,
        reason = "test setup; clippy does not see this module's combined cfg as test code"
    )]
    async fn hold_write_lock(holder: &Db) -> sea_orm::DatabaseTransaction {
        crate::tx_begin::begin(
            &holder.sea_internal(),
            None,
            None,
            crate::tx_begin::SqliteBeginMode::Immediate,
        )
        .await
        .expect("take the write lock")
    }

    /// While another connection holds the write lock of a `SQLite` file, a pass waits without
    /// reading a new message, and gives up when `busy_timeout` runs out. Once the lock is
    /// released, a pass moves the message.
    ///
    /// The lock stays held for the whole first pass, so the outcome does not depend on timing.
    #[tokio::test]
    async fn a_pass_waits_for_the_sqlite_write_lock_before_it_reads() {
        use std::sync::Mutex;

        let dir = tempfile::tempdir().expect("a directory");
        let dsn = format!(
            "sqlite://{}?mode=rwc&busy_timeout=500",
            dir.path().join("outbox.sqlite3").display()
        );
        // The statements on new messages, as SeaORM reports them once each has run.
        let statements = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&statements);
        let db = crate::connect_db_with_metric_callback(
            &dsn,
            crate::ConnectOpts::default(),
            move |info: &sea_orm::metric::Info<'_>| {
                if info.statement.sql.contains("toolkit_outbox_incoming") {
                    recorded
                        .lock()
                        .expect("the statements")
                        .push(info.statement.sql.clone());
                }
            },
        )
        .await
        .expect("connect");
        let (sequencer, partition_id) = sequencer_with_one_message(&db).await;
        let holder = crate::connect_db(&dsn, crate::ConnectOpts::default())
            .await
            .expect("connect the holder");
        let cancel = CancellationToken::new();

        let held = hold_write_lock(&holder).await;
        statements.lock().expect("the statements").clear();
        let behind_writer = sequencer.process_partition(partition_id, &cancel).await;
        assert_eq!(
            *statements.lock().expect("the statements"),
            Vec::<String>::new(),
            "the pass read new messages while another connection held the write lock"
        );
        let Err(PartitionError::Db(OutboxError::Database(refused))) = behind_writer else {
            panic!("a pass behind a held write lock ends with a database error");
        };
        assert!(
            crate::contention::is_retryable_contention(sea_orm::DbBackend::Sqlite, &refused),
            "{refused}"
        );
        held.rollback().await.expect("release the write lock");

        let Ok(moved) = sequencer.process_partition(partition_id, &cancel).await else {
            panic!("the pass failed with the write lock free");
        };
        assert_eq!((moved.rows_claimed, moved.drained), (1, true));
        assert!(
            !statements.lock().expect("the statements").is_empty(),
            "the callback reports the statements of a pass"
        );
    }

    /// A pass that starts behind another connection's write moves its message once that write
    /// ends within `busy_timeout`, here the default 5 s.
    ///
    /// `SQLite` does not report when a connection starts to wait, so `STILL_WAITING` is no
    /// condition for the pass: it succeeds for any window well below 5 s, also when it has not
    /// reached its first statement yet. The window only gives a pass that does not wait the
    /// time to fail.
    #[tokio::test]
    async fn a_pass_succeeds_when_the_sqlite_write_lock_is_released_within_busy_timeout() {
        let dir = tempfile::tempdir().expect("a directory");
        let dsn = format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("outbox.sqlite3").display()
        );
        let db = crate::connect_db(&dsn, crate::ConnectOpts::default())
            .await
            .expect("connect");
        let (sequencer, partition_id) = sequencer_with_one_message(&db).await;
        let holder = crate::connect_db(&dsn, crate::ConnectOpts::default())
            .await
            .expect("connect the holder");
        let cancel = CancellationToken::new();

        let held = hold_write_lock(&holder).await;
        let mut pass = std::pin::pin!(sequencer.process_partition(partition_id, &cancel));
        if let Ok(ended) = tokio::time::timeout(STILL_WAITING, &mut pass).await {
            let ended = ended.map(|moved| moved.rows_claimed).map_err(|e| match e {
                PartitionError::Skipped => "skipped".to_owned(),
                PartitionError::Db(e) => e.to_string(),
            });
            panic!("the pass ended while another connection held the write lock: {ended:?}");
        }
        held.rollback().await.expect("release the write lock");

        let Ok(moved) = pass.await else {
            panic!("the pass failed although the write lock was released in time");
        };
        assert_eq!((moved.rows_claimed, moved.drained), (1, true));
    }

    /// An error on a second partition does not hand the worker that
    /// partition's deadline: each error pass returns `Proceed`, and the first
    /// partition's earlier cooldown stays the first to wake.
    ///
    /// B is made dirty before the first pass, so its `dirty_since` is earlier
    /// than A's post-error deadline and the second pass takes B whatever the
    /// machine's speed. There is no third pass: it could take A once its
    /// 200 ms cooldown passes on a stalled machine.
    #[tokio::test]
    async fn a_second_partition_error_leaves_the_first_partition_cooldown_first() {
        use crate::outbox::types::OutboxConfig;
        use crate::outbox::{Outbox, Record};
        use tokio_util::sync::CancellationToken;

        let db = crate::connect_db(
            "sqlite:file:sequencer_two_errors?mode=memory&cache=shared",
            crate::ConnectOpts {
                max_conns: Some(1),
                ..Default::default()
            },
        )
        .await
        .expect("connect");
        crate::migration_runner::run_migrations_for_testing(
            &db,
            crate::outbox::outbox_migrations(),
        )
        .await
        .expect("migrations");
        let prioritizer = Arc::new(SharedPrioritizer::new());
        let outbox = Arc::new(Outbox::new(OutboxConfig::default()));
        assert!(outbox.prioritizer.set(Arc::clone(&prioritizer)).is_ok());
        outbox
            .register_queue(&db, "q", 2)
            .await
            .expect("register the queue");
        let ids = outbox.partition_ids_for_queue("q");
        let [a, b] = ids.as_slice() else {
            panic!("two partitions, got {ids:?}");
        };
        let (a, b) = (*a, *b);

        let conn = db.conn().expect("a connection");
        for partition in [0, 1] {
            let wake = outbox
                .enqueue(
                    &conn,
                    Record::to("q", partition)
                        .payload(b"failing".to_vec(), "text/plain")
                        .build()
                        .expect("a complete record"),
                )
                .await
                .expect("enqueue");
            wake.fire();
        }

        // The blocked table makes both passes fail the way a write error does.
        let raw = db.sea_internal();
        raw.execute_unprepared(
            "ALTER TABLE toolkit_outbox_outgoing RENAME TO toolkit_outbox_outgoing_blocked",
        )
        .await
        .expect("block the outgoing write");
        let mut sequencer = Sequencer::new(
            SequencerConfig::default(),
            Arc::clone(&outbox),
            db.clone(),
            Arc::clone(&prioritizer),
        );
        let first = sequencer
            .execute(&CancellationToken::new())
            .await
            .expect("a partition error is acknowledged, not returned");
        let second = sequencer
            .execute(&CancellationToken::new())
            .await
            .expect("a partition error is acknowledged, not returned");

        assert_eq!(
            [first, second],
            [
                Directive::Proceed(SequencerReport {
                    partition_id: a,
                    rows_claimed: 0,
                }),
                Directive::Proceed(SequencerReport {
                    partition_id: b,
                    rows_claimed: 0,
                }),
            ],
        );
        assert_eq!(
            prioritizer.next_deferred().map(|(pid, _)| pid),
            Some(a),
            "A's earlier cooldown is still the first to wake"
        );
    }

    /// A pass that claims no rows while another partition is cooling sleeps
    /// until that partition is due, instead of idling until the next wake.
    ///
    /// B is made dirty before the first pass (with no rows), so its
    /// `dirty_since` is earlier than A's post-error deadline and the second
    /// pass takes B whatever the machine's speed.
    #[tokio::test]
    async fn an_empty_pass_sleeps_until_a_cooling_partition_is_due() {
        use crate::outbox::types::OutboxConfig;
        use crate::outbox::{Outbox, Record};
        use tokio_util::sync::CancellationToken;

        let db = crate::connect_db(
            "sqlite:file:sequencer_empty_pass?mode=memory&cache=shared",
            crate::ConnectOpts {
                max_conns: Some(1),
                ..Default::default()
            },
        )
        .await
        .expect("connect");
        crate::migration_runner::run_migrations_for_testing(
            &db,
            crate::outbox::outbox_migrations(),
        )
        .await
        .expect("migrations");
        let prioritizer = Arc::new(SharedPrioritizer::new());
        let outbox = Arc::new(Outbox::new(OutboxConfig::default()));
        assert!(outbox.prioritizer.set(Arc::clone(&prioritizer)).is_ok());
        outbox
            .register_queue(&db, "q", 2)
            .await
            .expect("register the queue");
        let ids = outbox.partition_ids_for_queue("q");
        let [a, b] = ids.as_slice() else {
            panic!("two partitions, got {ids:?}");
        };
        let (a, b) = (*a, *b);

        let conn = db.conn().expect("a connection");
        let wake = outbox
            .enqueue(
                &conn,
                Record::to("q", 0)
                    .payload(b"cooling".to_vec(), "text/plain")
                    .build()
                    .expect("a complete record"),
            )
            .await
            .expect("enqueue");
        wake.fire();
        // Partition 1 holds no rows: its pass claims nothing.
        prioritizer.push_dirty(b);

        // The blocked table makes A's pass fail the way a write error does and
        // puts A in its 200 ms cooldown.
        let raw = db.sea_internal();
        raw.execute_unprepared(
            "ALTER TABLE toolkit_outbox_outgoing RENAME TO toolkit_outbox_outgoing_blocked",
        )
        .await
        .expect("block the outgoing write");
        let mut sequencer = Sequencer::new(
            SequencerConfig::default(),
            Arc::clone(&outbox),
            db.clone(),
            Arc::clone(&prioritizer),
        );
        let first = sequencer
            .execute(&CancellationToken::new())
            .await
            .expect("a partition error is acknowledged, not returned");
        raw.execute_unprepared(
            "ALTER TABLE toolkit_outbox_outgoing_blocked RENAME TO toolkit_outbox_outgoing",
        )
        .await
        .expect("restore the outgoing table");
        let second = sequencer
            .execute(&CancellationToken::new())
            .await
            .expect("an empty pass succeeds");

        assert_eq!(
            first,
            Directive::Proceed(SequencerReport {
                partition_id: a,
                rows_claimed: 0,
            }),
        );
        let Directive::Sleep(wait, report) = second else {
            panic!("an empty pass with A cooling must sleep, got {second:?}");
        };
        assert_eq!(
            report,
            SequencerReport {
                partition_id: a,
                rows_claimed: 0,
            },
        );
        assert!(
            wait <= Duration::from_millis(200),
            "A's remaining cooldown, got {wait:?}"
        );
    }
}
