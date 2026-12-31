use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use dashmap::DashMap;
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseExecutor, DbBackend, FromQueryResult, Statement,
};
use tokio::sync::{Notify, RwLock};

use super::manager::OutboxBuilder;
use super::metrics::{OutboxMetrics, QueueMetrics, Tally};
use super::prioritizer::SharedPrioritizer;
use super::record::{Record, RecordItem, Records};
use super::statements::OutboxStatements;
use super::store::OutboxStore;
use super::subscription::{TraceMailbox, TraceRegistry, TraceSubscription, TraceWatch};
use super::trace::{TraceOutcome, TraceState};
use super::types::{OutboxConfig, OutboxError, OutboxMessageId};
use super::wake::Wake;
use crate::Db;
use crate::TxConfig;
use crate::secure::{SeaOrmRunner, TxIsolationLevel, WriteRunner};
use crate::tx_begin::SqliteBeginMode;

/// Per-partition notify map shared between sequencer and processors.
type PartitionNotifyMap = Arc<HashMap<i64, Arc<Notify>>>;

/// Max rows per multi-row INSERT statement to avoid parameter limits.
const BATCH_CHUNK_SIZE: usize = 100;

/// Core outbox handle. Holds partition cache and notification channels.
pub struct Outbox {
    config: OutboxConfig,
    statements: Arc<OutboxStatements>,
    /// Cached queue lookup: `partitions[queue_name].ids[partition_number] =
    /// partitions.id` (PK), with the queue's metrics series.
    partitions: DashMap<String, QueueSlot>,
    /// Reverse map: `partition_id → queue_name`. Populated during `register_queue`.
    partition_to_queue: DashMap<i64, String>,
    /// Flattened, sorted, deduplicated snapshot of all partition IDs.
    /// Rebuilt on each `register_queue` call.
    all_partition_ids: RwLock<Vec<i64>>,
    /// Shared prioritizer for dirty partition tracking. Set once during
    /// `start()`; `None` until then. Set-once, so no lock on the enqueue path.
    pub(crate) prioritizer: OnceLock<Arc<SharedPrioritizer>>,
    /// Per-partition notify map for direct signaling from sequencer to processors.
    /// Set once during `start()` after all processors are spawned.
    partition_notify: RwLock<Option<PartitionNotifyMap>>,
    /// Who this instance is, and who is waiting for a completion. Shared with
    /// the ack path so a completion this instance both finishes and owns is
    /// delivered without a query.
    trace_mailbox: Arc<TraceMailbox>,
    /// Counters, histograms and the commit clock; one series set per queue.
    metrics: OutboxMetrics,
}

/// One registered queue, as the enqueue path looks it up.
struct QueueSlot {
    /// `partitions.id` by partition number.
    ids: Vec<i64>,
    metrics: QueueMetrics,
}

impl QueueSlot {
    fn partition(&self, queue: &str, partition: u32) -> Result<i64, OutboxError> {
        self.ids
            .get(partition as usize)
            .copied()
            .ok_or_else(|| OutboxError::PartitionOutOfRange {
                queue: queue.to_owned(),
                partition,
                #[allow(clippy::cast_possible_truncation)]
                max: self.ids.len() as u32,
            })
    }
}

#[derive(Debug, FromQueryResult)]
struct TraceStatusRow {
    trace: String,
    queue: String,
    entities: i64,
    pending: i64,
    failures: i64,
    attempts: i64,
    last_error: Option<String>,
    retrying_since: Option<chrono::DateTime<chrono::Utc>>,
    created_at: chrono::DateTime<chrono::Utc>,
    completed_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, FromQueryResult)]
struct PartitionRow {
    id: i64,
    queue: String,
}

fn writer(db: &(impl crate::secure::DBRunner + ?Sized)) -> Result<WriteRunner<'_>, OutboxError> {
    WriteRunner::new(db).ok_or(OutboxError::ReadOnlyTransaction)
}

impl Outbox {
    /// Create a fluent builder for the outbox pipeline.
    ///
    /// This is the main entry point. See [`OutboxBuilder`] for usage.
    #[must_use]
    pub fn builder(db: Db) -> OutboxBuilder {
        OutboxBuilder::new(db)
    }

    /// Create a new outbox. Construction goes through [`OutboxBuilder::start()`].
    #[must_use]
    #[allow(dead_code)]
    pub(crate) fn new(config: OutboxConfig) -> Self {
        Self::new_with_backend(config, DbBackend::Sqlite)
    }

    /// Creates an outbox core for the given config and database backend, precomputing its SQL statements.
    ///
    /// Its metrics (feature `otel`) go to the global meter provider.
    #[must_use]
    pub(crate) fn new_with_backend(config: OutboxConfig, backend: DbBackend) -> Self {
        let metrics = OutboxMetrics::new(config.tables.prefix());
        Self::new_with_metrics(config, backend, metrics)
    }

    /// Like [`Self::new_with_backend`], with the metrics' instruments from `provider`.
    #[cfg(feature = "otel")]
    #[must_use]
    pub(crate) fn new_with_provider(
        config: OutboxConfig,
        backend: DbBackend,
        provider: &Arc<dyn opentelemetry::metrics::MeterProvider + Send + Sync>,
    ) -> Self {
        let metrics = OutboxMetrics::with_provider(provider, config.tables.prefix());
        Self::new_with_metrics(config, backend, metrics)
    }

    fn new_with_metrics(config: OutboxConfig, backend: DbBackend, metrics: OutboxMetrics) -> Self {
        let statements = Arc::new(OutboxStatements::new(backend, &config.tables));
        let trace_mailbox = Arc::new(TraceMailbox::new(
            config.instance_id.clone(),
            TraceRegistry::new(),
        ));
        Self {
            config,
            trace_mailbox,
            statements,
            partitions: DashMap::new(),
            partition_to_queue: DashMap::new(),
            all_partition_ids: RwLock::new(Vec::new()),
            prioritizer: OnceLock::new(),
            partition_notify: RwLock::new(None),
            metrics,
        }
    }

    /// The outbox's metrics.
    pub(crate) fn metrics(&self) -> &OutboxMetrics {
        &self.metrics
    }

    /// Register interest in a traced batch's completion.
    ///
    /// Do this **before** the enqueuing transaction commits. A completion
    /// cannot precede that commit, so registering first means nothing can be
    /// missed; registering afterwards races the pipeline.
    ///
    /// The trace must be the same unique id the batch was enqueued under. The
    /// outbox does not resolve trace collisions, so subscribing to a trace that
    /// another live batch also uses can resolve this waiter from that batch.
    ///
    /// ```ignore
    /// let sub = outbox.subscribe("import-2026-09-08")?;
    /// db.transaction(TxConfig::read_write(), async |txn| {
    ///     orders_repo.insert(txn, &orders).await?;
    ///     outbox.enqueue_batch(txn, batch).await
    /// }).await?;
    /// let outcome = sub.await;
    /// ```
    ///
    /// Dropping the returned subscription releases it and issues no statement.
    ///
    /// Rejects a trace the enqueue path would also reject (empty, over 256
    /// bytes, or non-printable), so a subscription is never registered against a
    /// trace nothing could ever be enqueued or delivered under.
    ///
    /// # Errors
    ///
    /// Returns [`OutboxError::InvalidTrace`] or [`OutboxError::TraceTooLong`] if
    /// the trace is not a valid 1-256 byte printable-ASCII id.
    pub fn subscribe(&self, trace: &str) -> Result<TraceSubscription, OutboxError> {
        super::validation::validate_trace(trace)?;
        Ok(self.trace_mailbox.registry().subscribe(trace))
    }

    /// Run `on_complete` when a traced batch finishes, without holding a future.
    ///
    /// The callback runs on a spawned task - never inline in a worker - so a
    /// slow handler cannot stall the pipeline. It is handed `None` if this
    /// process can no longer answer (the durable answer is then
    /// [`Outbox::trace_status`]). Dropping the returned [`TraceWatch`] stops the
    /// watch; keep it for as long as the callback matters.
    ///
    /// ```ignore
    /// let _guard = outbox.watch_trace("import-1", |outcome| match outcome {
    ///     Some(o) => info!(clean = o.is_clean(), "done"),
    ///     None => { /* process gone; read trace_status */ }
    /// })?;
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`OutboxError::InvalidTrace`] or [`OutboxError::TraceTooLong`] if
    /// the trace is not a valid 1-256 byte printable-ASCII id.
    pub fn watch_trace<F>(&self, trace: &str, on_complete: F) -> Result<TraceWatch, OutboxError>
    where
        F: FnOnce(Option<TraceOutcome>) + Send + 'static,
    {
        let sub = self.subscribe(trace)?;
        let handle = tokio::spawn(async move { on_complete(sub.completion().await) });
        Ok(TraceWatch::new(handle))
    }

    /// Like [`Outbox::watch_trace`], but the callback also sees every retry
    /// state, and fires a final time on completion.
    ///
    /// The callback runs on a spawned task and stops after the terminal
    /// [`TraceState::Completed`], or when this process can no longer answer.
    ///
    /// # Errors
    ///
    /// Returns [`OutboxError::InvalidTrace`] or [`OutboxError::TraceTooLong`] if
    /// the trace is not a valid 1-256 byte printable-ASCII id.
    pub fn watch_trace_events<F>(
        &self,
        trace: &str,
        mut on_event: F,
    ) -> Result<TraceWatch, OutboxError>
    where
        F: FnMut(TraceState) + Send + 'static,
    {
        let mut sub = self.subscribe(trace)?;
        let handle = tokio::spawn(async move {
            while let Some(state) = sub.next().await {
                let done = matches!(state, TraceState::Completed(_));
                on_event(state);
                if done {
                    break;
                }
            }
        });
        Ok(TraceWatch::new(handle))
    }

    /// How many traced batches this instance is currently waiting on.
    ///
    /// Zero means the notifier issues no query at all, so this is also the
    /// answer to "is this instance polling for mail right now".
    #[must_use]
    pub fn outstanding_traces(&self) -> usize {
        self.trace_mailbox.registry().len()
    }

    /// Who this instance is and who is waiting, for the ack path.
    pub(crate) fn trace_mailbox(&self) -> Arc<TraceMailbox> {
        Arc::clone(&self.trace_mailbox)
    }

    /// Record a traced submission.
    ///
    /// `pending` starts at the batch's entity count and the ack counts it
    /// down, so completion is a fact about the row rather than something
    /// anyone has to compute. The row's numeric `id` is never read back - the
    /// body rows carry the caller's `trace` string, which is what the ack
    /// counts down against, so there is nothing to thread from here.
    async fn insert_trace_row(
        &self,
        writer: &WriteRunner<'_>,
        trace: &str,
        queue: &str,
        entities: i64,
    ) -> Result<(), OutboxError> {
        let store = OutboxStore::new(self.statements());
        let conn = writer.executor();
        store
            .exec_insert_trace(&conn, trace, self.instance_id(), queue, entities)
            .await?;
        Ok(())
    }

    /// What became of a traced batch.
    ///
    /// Answers from the trace row, which outlives both the messages it
    /// describes and the instance that enqueued them - so this is what a
    /// restarted process asks when its in-memory subscription died with it.
    /// Returns `None` once the row has been swept, which for a completed trace
    /// means it finished and was collected.
    ///
    /// Nothing requires a caller's traces to be unique; the most recently
    /// enqueued one is reported.
    ///
    /// # Errors
    ///
    /// Returns an error if the read fails.
    pub async fn trace_status(
        &self,
        db: &(impl crate::secure::DBRunner + Sync + ?Sized),
        trace: &str,
    ) -> Result<Option<super::trace::TraceStatus>, OutboxError> {
        let store = OutboxStore::new(self.statements());
        let query = TraceStatusRow::find_by_statement(Statement::from_sql_and_values(
            store.backend(),
            store.trace_status(),
            [trace.into()],
        ));
        let row = match db.as_seaorm() {
            SeaOrmRunner::Conn(conn) => query.one(conn).await?,
            SeaOrmRunner::Tx(tx) => query.one(tx).await?,
        };

        Ok(row.map(|row| super::trace::TraceStatus {
            trace: row.trace,
            queue: row.queue,
            entities: row.entities,
            pending: row.pending,
            failures: row.failures,
            attempts: row.attempts,
            last_error: row.last_error,
            retrying_since: row.retrying_since,
            created_at: row.created_at,
            completed_at: row.completed_at,
        }))
    }

    /// This instance's name, as trace completions are addressed.
    #[must_use]
    pub fn instance_id(&self) -> &str {
        self.config.instance_id.as_str()
    }

    /// Register a queue with `num_partitions` partitions `[0, num_partitions)`.
    ///
    /// Idempotent when the partition count matches. Returns
    /// [`OutboxError::PartitionCountMismatch`] if the count differs.
    ///
    /// # Errors
    ///
    /// Returns an error if the database operation fails or if the partition
    /// count does not match an existing registration.
    ///
    /// # Concurrency note
    ///
    /// There is a TOCTOU window between the partition-count check and the
    /// INSERT. During hot upgrades, multiple instances may call
    /// `register_queue` concurrently for the same queue. The INSERT uses
    /// `ON CONFLICT DO NOTHING`, so concurrent inserts are safe — the
    /// second caller will see the already-inserted rows on its read-back.
    /// PostgreSQL, MySQL and MariaDB use `READ COMMITTED` here so registration
    /// observes commits from active processors, rather than retaining a stale metadata
    /// snapshot. This override does not change the pooled connection's default.
    /// On MySQL and MariaDB, when binary logging is enabled, use `ROW` or
    /// `MIXED` for these writes.
    pub async fn register_queue(
        &self,
        db: &Db,
        queue: &str,
        num_partitions: u16,
    ) -> Result<(), OutboxError> {
        super::validation::validate_queue_name(queue)?;
        // Queue metadata must observe commits from active processors and other
        // registrants, regardless of the server connection's default isolation.
        let isolation = matches!(db.backend(), DbBackend::Postgres | DbBackend::MySql)
            .then_some(TxIsolationLevel::ReadCommitted);
        let txn = db
            .begin_tx_with_config(TxConfig {
                isolation,
                ..TxConfig::DATABASE_DEFAULTS
            })
            .await?;
        let store = OutboxStore::new(self.statements());

        let ids = Self::ensure_partition_rows(&txn, &store, queue, num_partitions).await?;
        Self::ensure_processor_rows(&txn, &store, &ids).await?;
        Self::ensure_vacuum_counter_rows(&txn, &store, &ids).await?;

        txn.commit().await?;

        self.populate_caches(queue, &ids).await;
        Ok(())
    }

    /// Check existing partition rows; insert new ones if absent.
    ///
    /// Returns the partition IDs (PKs) for the queue — whether they were
    /// already present or freshly inserted.
    async fn ensure_partition_rows<C: ConnectionTrait>(
        conn: &C,
        store: &OutboxStore<'_>,
        queue: &str,
        num_partitions: u16,
    ) -> Result<Vec<i64>, OutboxError> {
        let existing = PartitionRow::find_by_statement(Statement::from_sql_and_values(
            store.backend(),
            store.register_queue_select(),
            [queue.into()],
        ))
        .all(conn)
        .await?;

        Self::check_queue_spelling(&existing, queue)?;
        if !existing.is_empty() {
            if existing.len() != usize::from(num_partitions) {
                return Err(OutboxError::PartitionCountMismatch {
                    queue: queue.to_owned(),
                    expected: num_partitions,
                    found: existing.len(),
                });
            }
            return Ok(existing.into_iter().map(|r| r.id).collect());
        }

        // First registration — insert partition rows
        for p in 0..num_partitions {
            conn.execute_raw(Statement::from_sql_and_values(
                store.backend(),
                store.register_queue_insert(),
                #[allow(clippy::cast_possible_wrap)]
                [queue.into(), (p as i16).into()],
            ))
            .await?;
        }

        // Read back inserted rows to get their PKs
        let rows = PartitionRow::find_by_statement(Statement::from_sql_and_values(
            store.backend(),
            store.register_queue_select(),
            [queue.into()],
        ))
        .all(conn)
        .await?;

        Self::check_queue_spelling(&rows, queue)?;
        Ok(rows.into_iter().map(|r| r.id).collect())
    }

    /// A case-insensitive database collation must not alias two in-memory
    /// queues (and two clocks) to the same partitions. Also check the read-back
    /// after insert, since another instance can register a spelling concurrently.
    fn check_queue_spelling(rows: &[PartitionRow], queue: &str) -> Result<(), OutboxError> {
        if rows.iter().any(|row| row.queue != queue) {
            return Err(OutboxError::InvalidQueueName {
                reason: "must match the exact spelling already registered in the database",
            });
        }
        Ok(())
    }

    /// Insert a processor row for each partition ID (idempotent via
    /// `ON CONFLICT DO NOTHING`).
    async fn ensure_processor_rows<C: ConnectionTrait>(
        conn: &C,
        store: &OutboxStore<'_>,
        ids: &[i64],
    ) -> Result<(), OutboxError> {
        for &id in ids {
            conn.execute_raw(Statement::from_sql_and_values(
                store.backend(),
                store.insert_processor_row(),
                [id.into()],
            ))
            .await?;
        }
        Ok(())
    }

    /// Insert a vacuum counter row for each partition ID (idempotent via
    /// insert-or-ignore).
    async fn ensure_vacuum_counter_rows<C: ConnectionTrait>(
        conn: &C,
        store: &OutboxStore<'_>,
        ids: &[i64],
    ) -> Result<(), OutboxError> {
        for &id in ids {
            conn.execute_raw(Statement::from_sql_and_values(
                store.backend(),
                store.insert_vacuum_counter_row(),
                [id.into()],
            ))
            .await?;
        }
        Ok(())
    }

    /// Update in-memory caches with the partition IDs for a queue.
    async fn populate_caches(&self, queue: &str, ids: &[i64]) {
        for &id in ids {
            self.partition_to_queue.insert(id, queue.to_owned());
        }
        let metrics = self.metrics.register(queue, ids);
        self.partitions.insert(
            queue.to_owned(),
            QueueSlot {
                ids: ids.to_vec(),
                metrics,
            },
        );
        self.rebuild_partition_id_cache().await;
    }

    /// Resolve the `partition_id` (PK) for a `(queue, partition)` pair from
    /// cache, with the queue's metrics series.
    fn resolve_partition(
        &self,
        queue: &str,
        partition: u32,
    ) -> Result<(i64, QueueMetrics), OutboxError> {
        let slot = self.queue_slot(queue)?;
        Ok((slot.partition(queue, partition)?, slot.metrics.clone()))
    }

    /// The cached entry of a registered queue. Never hold it across an
    /// `.await`: it locks a shard of the map.
    fn queue_slot(
        &self,
        queue: &str,
    ) -> Result<dashmap::mapref::one::Ref<'_, String, QueueSlot>, OutboxError> {
        self.partitions
            .get(queue)
            .ok_or_else(|| OutboxError::QueueNotRegistered(queue.to_owned()))
    }

    /// Record one entity. Accepts `&impl DBRunner` - use within a transaction
    /// for atomicity with business data, or with a standalone connection.
    ///
    /// [`Record`] validates the payload. Enqueue checks the registered queue,
    /// partition and transaction access mode before writing.
    ///
    /// Returns a [`Wake`]: the write does not wake the sequencers on its
    /// own. On a toolkit transaction the wake is deferred: it fires after that
    /// transaction commits, with no call from the caller, and `discard()` on
    /// the returned handle cancels the fire at commit. Afterwards
    /// `partitions()` reads empty and `ids()` still reports the ids. On a
    /// connection, or on a legacy `SecureTx`, the wake stays live, and `fire()`
    /// after the write marks the partition dirty against durable rows.
    ///
    /// # Errors
    ///
    /// Returns an error if the queue is not registered, the partition is out of
    /// range, the transaction is read-only, or the database rejects the write.
    pub async fn enqueue(
        &self,
        db: &(impl crate::secure::DBRunner + Sync + ?Sized),
        msg: Record<'_>,
    ) -> Result<Wake, OutboxError> {
        let (queue, item, trace) = msg.into_parts();
        let (partition_id, series) = self.resolve_partition(queue, item.partition)?;

        let runner = writer(db)?;
        if let Some(trace) = trace {
            self.insert_trace_row(&runner, trace, queue, 1).await?;
        }
        let incoming_id = Self::insert_body_and_incoming(
            &runner,
            self.statements(),
            partition_id,
            item.payload,
            item.payload_type,
            trace,
        )
        .await?;

        let wake = Wake::new(
            vec![OutboxMessageId(incoming_id)],
            vec![partition_id],
            self.prioritizer.get().cloned(),
        )
        .counted(Tally::of(&series, 1));
        Ok(crate::secure::defer_to_commit(runner.as_runner(), wake))
    }

    /// Enqueue a batch of entities for a single queue.
    ///
    /// All partitions are resolved before any DB write - one unresolvable
    /// entity rejects the whole batch, matching the validation the
    /// [`Records`] already performed as a whole.
    ///
    /// Returns a [`Wake`] like [`enqueue`](Self::enqueue): on a toolkit
    /// transaction it fires after that transaction commits, with no call from
    /// the caller; `discard()` cancels the fire at commit, leaving
    /// `partitions()` empty. On a connection, or on a legacy `SecureTx`, it
    /// stays live until `fire()` marks the partitions dirty against durable
    /// rows. A batch with no entities writes nothing and returns an empty wake,
    /// whatever its queue.
    ///
    /// # Errors
    ///
    /// Returns an error if the queue is not registered, any partition is out of
    /// range, the transaction is read-only, or the database rejects the write.
    pub async fn enqueue_batch(
        &self,
        db: &(impl crate::secure::DBRunner + Sync + ?Sized),
        batch: Records<'_>,
    ) -> Result<Wake, OutboxError> {
        let (queue, items, trace) = batch.into_parts();
        // An untraced batch with no entities (a traced one is refused when it
        // is built) asks for nothing: no lookup, no write, nothing to wake.
        if items.is_empty() {
            return Ok(Wake::empty());
        }

        // One lookup for the whole batch, released before the first write.
        let (resolved, series) = {
            let slot = self.queue_slot(queue)?;
            let resolved = items
                .iter()
                .map(|item| slot.partition(queue, item.partition))
                .collect::<Result<Vec<_>, _>>()?;
            (resolved, slot.metrics.clone())
        };

        let runner = writer(db)?;
        if let Some(trace) = trace {
            // Propagate rather than clamp: an i64::MAX count would write a
            // `pending` that can never reach zero, so the subscriber would wait
            // for ever. (Unreachable below usize::MAX > i64::MAX, but the type
            // permits it, so it is an error not a silent floor.)
            let entities =
                i64::try_from(items.len()).map_err(|_| OutboxError::TracedBatchTooLarge {
                    entities: items.len(),
                })?;
            self.insert_trace_row(&runner, trace, queue, entities)
                .await?;
        }
        let ids = Self::insert_batch(&runner, self.statements(), &resolved, &items, trace).await?;

        // Distinct partitions touched by the batch, to be marked dirty when the wake fires.
        let mut partitions = resolved;
        partitions.sort_unstable();
        partitions.dedup();

        let tally = Tally::of(&series, ids.len());
        let wake = Wake::new(ids, partitions, self.prioritizer.get().cloned()).counted(tally);
        Ok(crate::secure::defer_to_commit(runner.as_runner(), wake))
    }

    /// Insert a batch of body + incoming rows using multi-row INSERTs.
    async fn insert_batch(
        writer: &WriteRunner<'_>,
        statements: &OutboxStatements,
        partition_ids: &[i64],
        items: &[RecordItem<'_>],
        trace: Option<&str>,
    ) -> Result<Vec<OutboxMessageId>, OutboxError> {
        let runner = writer.as_runner();
        let backend = Self::runner_backend(runner);
        debug_assert_eq!(backend, statements.backend());

        if let Some(c) = Self::conn_requiring_composite_write_tx(runner) {
            // MySQL only, so the SQLite begin mode does not apply.
            let txn = crate::tx_begin::begin(c, None, None, SqliteBeginMode::Deferred).await?;
            let exec = DatabaseExecutor::Transaction(&txn);
            let ids =
                Self::insert_batch_on_conn(&exec, statements, partition_ids, items, trace).await?;
            txn.commit().await?;
            return Ok(ids);
        }

        let conn = writer.executor();
        Self::insert_batch_on_conn(&conn, statements, partition_ids, items, trace).await
    }

    async fn insert_batch_on_conn(
        conn: &DatabaseExecutor<'_>,
        statements: &OutboxStatements,
        partition_ids: &[i64],
        items: &[RecordItem<'_>],
        trace: Option<&str>,
    ) -> Result<Vec<OutboxMessageId>, OutboxError> {
        let store = OutboxStore::new(statements);

        if items.is_empty() {
            return Ok(Vec::new());
        }

        let mut all_body_ids: Vec<i64> = Vec::with_capacity(items.len());

        // Insert body rows in chunks
        for chunk in items.chunks(BATCH_CHUNK_SIZE) {
            let payloads: Vec<(&[u8], &str, Option<&str>)> = chunk
                .iter()
                .map(|item| (item.payload.as_slice(), item.payload_type, trace))
                .collect();
            let chunk_ids = store.exec_insert_body_batch(conn, &payloads).await?;
            all_body_ids.extend(chunk_ids);
        }

        let mut all_incoming_ids: Vec<OutboxMessageId> = Vec::with_capacity(items.len());

        // Insert incoming rows in chunks
        for chunk_start in (0..items.len()).step_by(BATCH_CHUNK_SIZE) {
            let chunk_end = (chunk_start + BATCH_CHUNK_SIZE).min(items.len());
            let entries: Vec<(i64, i64)> = (chunk_start..chunk_end)
                .map(|i| (partition_ids[i], all_body_ids[i]))
                .collect();
            let chunk_ids = store.exec_insert_incoming_batch(conn, &entries).await?;
            all_incoming_ids.extend(chunk_ids.into_iter().map(OutboxMessageId));
        }

        Ok(all_incoming_ids)
    }

    /// Insert body + incoming rows, returning the `incoming_id`.
    async fn insert_body_and_incoming(
        writer: &WriteRunner<'_>,
        statements: &OutboxStatements,
        partition_id: i64,
        payload: Vec<u8>,
        payload_type: &str,
        trace: Option<&str>,
    ) -> Result<i64, OutboxError> {
        let runner = writer.as_runner();
        let backend = Self::runner_backend(runner);
        debug_assert_eq!(backend, statements.backend());

        if let Some(c) = Self::conn_requiring_composite_write_tx(runner) {
            // MySQL only, so the SQLite begin mode does not apply.
            let txn = crate::tx_begin::begin(c, None, None, SqliteBeginMode::Deferred).await?;
            let store = OutboxStore::new(statements);
            let incoming_id = store
                .exec_insert_body_and_incoming(
                    &DatabaseExecutor::Transaction(&txn),
                    partition_id,
                    payload,
                    payload_type,
                    trace,
                )
                .await?;
            txn.commit().await?;
            return Ok(incoming_id);
        }

        let conn = writer.executor();
        let store = OutboxStore::new(statements);
        let incoming_id = store
            .exec_insert_body_and_incoming(&conn, partition_id, payload, payload_type, trace)
            .await?;

        Ok(incoming_id)
    }

    fn runner_backend(runner: &SeaOrmRunner<'_>) -> DbBackend {
        match runner {
            SeaOrmRunner::Conn(c) => c.get_database_backend(),
            SeaOrmRunner::Tx(t) => t.get_database_backend(),
        }
    }

    fn conn_requiring_composite_write_tx<'a>(
        runner: &'a SeaOrmRunner<'_>,
    ) -> Option<&'a DatabaseConnection> {
        match runner {
            SeaOrmRunner::Conn(c) if c.get_database_backend() == DbBackend::MySql => Some(*c),
            SeaOrmRunner::Conn(_) | SeaOrmRunner::Tx(_) => None,
        }
    }

    /// List dead-lettered messages with optional filtering.
    ///
    /// Dead letters are an **exceptional recovery mechanism** for messages that
    /// handlers explicitly rejected. They are operator-level tools, not part of
    /// the normal processing pipeline. If dead letter replay is a regular part
    /// of your workflow, consider fixing the handler instead.
    ///
    /// # Errors
    /// Returns error if the database operation fails.
    pub async fn dead_letter_list(
        &self,
        db: &(impl crate::secure::DBRunner + Sync),
        filter: &super::dead_letter::DeadLetterFilter,
    ) -> Result<Vec<super::dead_letter::DeadLetterMessage>, OutboxError> {
        super::dead_letter::dead_letter_list(db.as_seaorm(), self.statements(), filter).await
    }

    /// Count dead-lettered messages matching the filter.
    ///
    /// # Errors
    /// Returns error if the database operation fails.
    pub async fn dead_letter_count(
        &self,
        db: &(impl crate::secure::DBRunner + Sync),
        filter: &super::dead_letter::DeadLetterFilter,
    ) -> Result<u64, OutboxError> {
        super::dead_letter::dead_letter_count(db.as_seaorm(), self.statements(), filter).await
    }

    /// Claim dead letters for reprocessing. Returns the claimed messages.
    ///
    /// The caller decides what to do — process inline, re-enqueue, etc.
    /// Call `dead_letter_resolve()` on success or `dead_letter_reject()` on failure.
    ///
    /// # Errors
    /// Returns an error if the transaction is read-only or the database operation fails.
    pub async fn dead_letter_replay(
        &self,
        db: &(impl crate::secure::DBRunner + Sync),
        scope: &super::dead_letter::DeadLetterScope,
        timeout: std::time::Duration,
    ) -> Result<Vec<super::dead_letter::DeadLetterMessage>, OutboxError> {
        super::dead_letter::dead_letter_replay(
            writer(db)?,
            db.sqlite_begin_mode(),
            self.statements(),
            scope,
            timeout,
        )
        .await
    }

    /// Transition claimed dead letters to `resolved`.
    ///
    /// # Errors
    /// Returns an error if the transaction is read-only or the database operation fails.
    pub async fn dead_letter_resolve(
        &self,
        db: &(impl crate::secure::DBRunner + Sync),
        ids: &[i64],
    ) -> Result<u64, OutboxError> {
        super::dead_letter::dead_letter_resolve(writer(db)?, self.statements(), ids).await
    }

    /// Transition claimed dead letters back to `pending` with attempts++.
    ///
    /// # Errors
    /// Returns an error if the transaction is read-only or the database operation fails.
    pub async fn dead_letter_reject(
        &self,
        db: &(impl crate::secure::DBRunner + Sync),
        ids: &[i64],
        reason: &str,
    ) -> Result<u64, OutboxError> {
        super::dead_letter::dead_letter_reject(writer(db)?, self.statements(), ids, reason).await
    }

    /// Discard pending dead letters — transitions to `discarded`.
    ///
    /// # Errors
    /// Returns an error if the transaction is read-only or the database operation fails.
    pub async fn dead_letter_discard(
        &self,
        db: &(impl crate::secure::DBRunner + Sync),
        scope: &super::dead_letter::DeadLetterScope,
    ) -> Result<u64, OutboxError> {
        super::dead_letter::dead_letter_discard(
            writer(db)?,
            db.sqlite_begin_mode(),
            self.statements(),
            scope,
        )
        .await
    }

    /// Delete terminal-state dead letters (`resolved` + `discarded`).
    ///
    /// # Errors
    /// Returns an error if the transaction is read-only or the database operation fails.
    pub async fn dead_letter_cleanup(
        &self,
        db: &(impl crate::secure::DBRunner + Sync),
        scope: &super::dead_letter::DeadLetterScope,
    ) -> Result<u64, OutboxError> {
        super::dead_letter::dead_letter_cleanup(writer(db)?, self.statements(), scope).await
    }

    /// Install the shared prioritizer. Called once during `start()`.
    pub(crate) fn set_prioritizer(&self, prioritizer: Arc<SharedPrioritizer>) {
        // Set-once; a redundant call returns Err and is intentionally ignored.
        self.prioritizer.set(prioritizer).ok();
    }

    /// Install the per-partition notify map. Called once during `start()`.
    pub(crate) async fn set_partition_notify(&self, map: PartitionNotifyMap) {
        *self.partition_notify.write().await = Some(map);
    }

    /// Signal a partition's processor that new outgoing rows are available.
    pub(crate) fn notify_partition(&self, partition_id: i64) {
        if let Some(guard) = self.partition_notify.try_read().ok()
            && let Some(map) = guard.as_ref()
            && let Some(notify) = map.get(&partition_id)
        {
            notify.notify_one();
        }
    }

    /// Returns all registered partition IDs in deterministic order (sorted by PK).
    /// Reads from a pre-computed cache that is rebuilt on each `register_queue` call.
    #[allow(dead_code)] // used in integration tests
    pub(crate) fn all_partition_ids(&self) -> Vec<i64> {
        // try_read is non-blocking and always succeeds when no writer is active.
        // Writers only hold the lock briefly during register_queue (startup).
        self.all_partition_ids
            .try_read()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Rebuild the flattened partition ID cache from the `DashMap`.
    async fn rebuild_partition_id_cache(&self) {
        let mut ids: Vec<i64> = self
            .partitions
            .iter()
            .flat_map(|entry| entry.value().ids.clone())
            .collect();
        ids.sort_unstable();
        ids.dedup();
        *self.all_partition_ids.write().await = ids;
    }

    /// Access the outbox config.
    #[must_use]
    pub fn config(&self) -> &OutboxConfig {
        &self.config
    }

    #[must_use]
    pub(super) fn statements(&self) -> &OutboxStatements {
        &self.statements
    }

    #[must_use]
    pub(super) fn statements_arc(&self) -> Arc<OutboxStatements> {
        Arc::clone(&self.statements)
    }

    /// Returns the partition IDs for a specific queue, in order.
    #[must_use]
    pub(crate) fn partition_ids_for_queue(&self, queue: &str) -> Vec<i64> {
        self.partitions
            .get(queue)
            .map(|slot| slot.ids.clone())
            .unwrap_or_default()
    }

    /// Look up the queue name for a partition ID.
    #[must_use]
    pub fn partition_to_queue(&self, partition_id: i64) -> Option<String> {
        self.partition_to_queue
            .get(&partition_id)
            .map(|v| v.clone())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::outbox::types::*;

    fn make_outbox(config: OutboxConfig) -> Arc<Outbox> {
        Arc::new(Outbox::new(config))
    }

    fn make_default_outbox() -> Arc<Outbox> {
        make_outbox(OutboxConfig::default())
    }

    // -- subscribe validation tests --

    #[test]
    fn subscribe_rejects_an_invalid_trace() {
        let outbox = make_default_outbox();
        assert!(matches!(
            outbox.subscribe(""),
            Err(OutboxError::InvalidTrace { .. })
        ));
        assert!(matches!(
            outbox.subscribe(&"a".repeat(257)),
            Err(OutboxError::TraceTooLong { .. })
        ));
        assert!(matches!(
            outbox.subscribe("bad\u{7f}control"),
            Err(OutboxError::InvalidTrace { .. })
        ));
        assert!(outbox.subscribe("import-2026-09-08").is_ok());
    }

    #[test]
    fn outstanding_traces_counts_live_subscriptions() {
        let outbox = make_default_outbox();
        assert_eq!(outbox.outstanding_traces(), 0);
        let sub = outbox.subscribe("t1").unwrap();
        assert_eq!(
            outbox.outstanding_traces(),
            1,
            "a live subscription is outstanding traced work"
        );
        drop(sub);
        assert_eq!(
            outbox.outstanding_traces(),
            0,
            "dropping the subscription clears the count"
        );
    }

    // -- resolve_partition tests --

    /// Cache `ids` as the partitions of `queue`, as registration does.
    fn cache_queue(outbox: &Outbox, queue: &str, ids: &[i64]) {
        outbox.partitions.insert(
            queue.to_owned(),
            QueueSlot {
                ids: ids.to_vec(),
                metrics: outbox.metrics.register(queue, ids),
            },
        );
    }

    #[test]
    fn resolve_partition_cache_hit() {
        let outbox = make_default_outbox();
        cache_queue(&outbox, "orders", &[10, 20, 30]);

        assert_eq!(outbox.resolve_partition("orders", 0).unwrap().0, 10);
        assert_eq!(outbox.resolve_partition("orders", 1).unwrap().0, 20);
        assert_eq!(outbox.resolve_partition("orders", 2).unwrap().0, 30);
    }

    #[test]
    fn resolve_partition_unregistered_queue() {
        let outbox = make_default_outbox();

        let err = outbox.resolve_partition("nonexistent", 0).unwrap_err();
        assert!(matches!(err, OutboxError::QueueNotRegistered(q) if q == "nonexistent"));
    }

    #[test]
    fn resolve_partition_out_of_range() {
        let outbox = make_default_outbox();
        cache_queue(&outbox, "orders", &[10, 20, 30]);

        let err = outbox.resolve_partition("orders", 3).unwrap_err();
        assert!(matches!(
            err,
            OutboxError::PartitionOutOfRange { queue, partition: 3, max: 3 } if queue == "orders"
        ));
    }

    // -- request building rejects before the database is involved --
    // The rules themselves are covered in `validation.rs`; these assert that
    // building a request is where they are applied, so a rejected submission
    // has issued no statement.

    #[test]
    fn building_rejects_an_oversized_payload() {
        let oversized = vec![0u8; crate::outbox::validation::MAX_PAYLOAD_SIZE + 1];
        let err = Record::to("orders", 0)
            .payload(oversized, "application/json")
            .build()
            .unwrap_err();
        assert!(matches!(err, OutboxError::PayloadTooLarge { .. }));
    }

    #[test]
    fn building_rejects_a_bad_queue_name() {
        let err = Record::to("orders/v2", 0)
            .payload(vec![1], "application/json")
            .build()
            .unwrap_err();
        assert!(matches!(err, OutboxError::InvalidQueueName { .. }));
    }

    #[test]
    fn building_rejects_an_over_long_trace() {
        let err = Record::to("orders", 0)
            .payload(vec![1], "application/json")
            .trace(&"t".repeat(257))
            .build()
            .unwrap_err();
        assert!(matches!(
            err,
            OutboxError::TraceTooLong {
                size: 257,
                max: 256
            }
        ));
    }

    #[test]
    fn a_batch_is_rejected_whole_on_one_bad_entity() {
        let err = Records::to("orders")
            .payload_type("application/json")
            .push(0, vec![1])
            .push(
                1,
                vec![0u8; crate::outbox::validation::MAX_PAYLOAD_SIZE + 1],
            )
            .build()
            .unwrap_err();
        assert!(matches!(err, OutboxError::PayloadTooLarge { .. }));
    }

    #[test]
    fn a_batch_carries_its_own_trace_and_totals() {
        let batch = Records::to("orders")
            .payload_type("application/json")
            .trace("import-2026-09-08")
            .push(0, vec![1, 2, 3])
            .push_with_type(1, vec![4, 5], "application/vnd.legacy+json")
            .build()
            .unwrap();
        assert_eq!(batch.queue(), "orders");
        assert_eq!(batch.len(), 2);
        assert_eq!(batch.bytes(), 5);
        assert!(!batch.is_empty());
        // The trace the name promises: it must survive the build onto the batch.
        let (_, _, trace) = batch.into_parts();
        assert_eq!(trace, Some("import-2026-09-08"));
    }

    #[tokio::test]
    async fn enqueue_batch_rejects_out_of_range_partition() {
        let outbox = make_default_outbox();
        cache_queue(&outbox, "q", &[10, 20]);

        let err = outbox.resolve_partition("q", 5).unwrap_err();
        assert!(matches!(err, OutboxError::PartitionOutOfRange { .. }));
    }

    // -- config defaults test --

    #[test]
    fn config_defaults_match_constants() {
        let config = OutboxConfig::default();
        assert_eq!(config.sequencer.batch_size, DEFAULT_SEQUENCER_BATCH_SIZE);
        assert_eq!(config.sequencer.poll_interval, DEFAULT_POLL_INTERVAL);
    }
}
