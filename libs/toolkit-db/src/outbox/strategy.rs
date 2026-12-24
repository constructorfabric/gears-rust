use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;
use std::time::Duration;

use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::batch::Batch;
use super::handler::{HandlerResult, LeasedHandler, OutboxMessage, TransactionalHandler};
use super::metrics::QueueMetrics;
use super::store::OutboxStore;
use super::subscription::TraceMailbox;
use super::trace::TraceAdvance;
use super::types::{LeaseConfig, OutboxError};
use crate::Db;
use sea_orm::{ConnectionTrait, DatabaseExecutor, FromQueryResult, Statement};
use toolkit_taskward::stop_deadline;

/// Context for processing a single partition's batch.
pub struct ProcessContext<'a> {
    pub db: &'a Db,
    pub store: OutboxStore<'a>,
    pub partition_id: i64,
    /// Who this instance is, and who is waiting for a completion.
    pub trace_mailbox: &'a TraceMailbox,
    /// Cancelled when the outbox shuts down.
    pub cancel: &'a CancellationToken,
    /// How long a handler may keep running after `cancel` fires before its
    /// future is dropped (`WorkerTuning::stop_grace`).
    pub stop_grace: Duration,
    /// The series of the partition's queue.
    pub metrics: &'a QueueMetrics,
}

/// Outcome recorded for a batch whose handler was stopped by shutdown.
const SHUTTING_DOWN: &str = "outbox shutting down";

/// Time the worker allows a transactional pass to roll back after its handler
/// was dropped at shutdown - the counterpart of the lease headroom a leased
/// pass reserves for its ack.
pub const ROLLBACK_ALLOWANCE: Duration = Duration::from_secs(2);

/// How long after its nominal end a lease may still be refused to its own
/// worker.
///
/// `SQLite` needs up to one second: it stores and compares the end of a lease
/// in whole seconds and hands the lease out only after that second. `Postgres`
/// and `MySQL` compare microseconds and need nothing. The other second covers
/// the database clock drifting against the worker's monotonic one while the
/// lease runs.
const LEASE_END_MARGIN: Duration = Duration::from_secs(2);

/// Sealed trait for compile-time processing mode dispatch.
///
/// Each implementation manages its own transaction scope. The processor
/// delegates the entire read→handle→ack cycle to the strategy.
pub trait ProcessingStrategy: Send + Sync {
    /// Process one batch for the given partition.
    ///
    /// `msg_batch_size` controls how many messages to fetch per cycle
    /// (from `WorkerTuning::batch_size`, possibly degraded by `PartitionMode`).
    fn process(
        &mut self,
        ctx: &ProcessContext<'_>,
        msg_batch_size: u32,
    ) -> impl std::future::Future<Output = Result<PassOutcome, OutboxError>> + Send;
}

/// What one pass over a partition came to.
#[derive(Debug, PartialEq, Eq)]
pub enum PassOutcome {
    /// The handler was called and its result is stored.
    Processed(ProcessResult),
    /// No message, another processor holds the partition or took it over
    /// before the result was stored, or the outbox is shutting down.
    NothingToDo,
    /// An earlier pass of this worker may not have given its lease back; if
    /// so, that lease has ended once this time has passed.
    OwnLeaseHeld(Duration),
}

/// Result of processing a batch.
#[derive(Debug, PartialEq, Eq)]
pub struct ProcessResult {
    pub count: u32,
    pub handler_result: HandlerResult,
    /// Number of messages the handler successfully processed before the batch
    /// completed (or failed). `Some` for `PerMessageAdapter`-wrapped handlers,
    /// `None` for raw batch handlers. Used for partial-failure semantics.
    pub processed_count: Option<u32>,
}

// ---- SQL row types ----

#[derive(Debug, FromQueryResult)]
struct ProcessorRow {
    processed_seq: i64,
    attempts: i16,
}

#[derive(Debug, FromQueryResult)]
struct OutgoingRow {
    id: i64,
    body_id: i64,
    seq: i64,
}

#[derive(Debug, FromQueryResult)]
struct BodyRow {
    id: i64,
    payload: Vec<u8>,
    payload_type: String,
    created_at: chrono::DateTime<chrono::Utc>,
    trace: Option<String>,
}

/// The trace each message belongs to, by `seq`.
///
/// Keyed by `seq` rather than paired positionally with the messages, so there
/// is no alignment to get wrong, and only traced messages appear - an untraced
/// batch leaves it empty and allocates nothing further.
type TraceIds = HashMap<i64, String>;

// ---- Shared helpers ----

async fn read_messages(
    txn: &impl ConnectionTrait,
    store: &OutboxStore<'_>,
    partition_id: i64,
    proc_row: &ProcessorRow,
    msg_batch_size: u32,
) -> Result<(Vec<OutboxMessage>, TraceIds), OutboxError> {
    // Use seq > processed_seq (not seq >= processed_seq + 1) - the cursor
    // stores the last processed seq, so `>` is the natural predicate.
    let outgoing_rows = OutgoingRow::find_by_statement(Statement::from_sql_and_values(
        store.backend(),
        store.read_outgoing_batch(msg_batch_size),
        [partition_id.into(), proc_row.processed_seq.into()],
    ))
    .all(txn)
    .await?;

    if outgoing_rows.is_empty() {
        return Ok((Vec::new(), TraceIds::new()));
    }

    // Batch body read: single SELECT ... WHERE id IN (...) instead of N+1 queries
    let body_ids: Vec<i64> = outgoing_rows.iter().map(|r| r.body_id).collect();
    let body_sql = store.build_read_body_batch(body_ids.len());
    let body_values: Vec<sea_orm::Value> = body_ids.iter().map(|&id| id.into()).collect();
    let body_rows = BodyRow::find_by_statement(Statement::from_sql_and_values(
        store.backend(),
        &body_sql,
        body_values,
    ))
    .all(txn)
    .await?;

    let body_map: HashMap<i64, BodyRow> = body_rows.into_iter().map(|b| (b.id, b)).collect();

    let mut msgs = Vec::with_capacity(outgoing_rows.len());
    let mut trace_ids = TraceIds::new();
    for row in &outgoing_rows {
        let body = body_map.get(&row.body_id).ok_or_else(|| {
            OutboxError::Database(sea_orm::DbErr::Custom(format!(
                "body row {} not found for outgoing {}",
                row.body_id, row.id
            )))
        })?;

        if let Some(trace) = &body.trace {
            trace_ids.insert(row.seq, trace.clone());
        }

        msgs.push(OutboxMessage {
            partition_id,
            seq: row.seq,
            payload: body.payload.clone(),
            payload_type: body.payload_type.clone(),
            created_at: body.created_at,
            attempts: proc_row.attempts,
        });
    }

    Ok((msgs, trace_ids))
}

/// How much of one trace an ack is terminalizing.
///
/// A named struct rather than a bare tuple so `terminal` and `failures`, both
/// `i64`, cannot be transposed at the call site.
struct TraceCountdown {
    trace: String,
    /// Entities of this trace that reached a terminal state in this ack.
    terminal: i64,
    /// How many of those terminal entities failed.
    failures: i64,
}

/// How much of each trace an ack is terminalizing: how many of its entities
/// reached a terminal state, and how many of those failed.
///
/// Only traces present in the batch appear, so an untraced batch produces
/// nothing and issues no statement.
fn trace_progress(
    msgs: &[OutboxMessage],
    trace_ids: &TraceIds,
    upto_seq: i64,
    failed: &HashSet<i64>,
) -> Vec<TraceCountdown> {
    let mut per_trace: HashMap<&str, (i64, i64)> = HashMap::new();
    for msg in msgs.iter().filter(|m| m.seq <= upto_seq) {
        if let Some(trace) = trace_ids.get(&msg.seq) {
            let entry = per_trace.entry(trace.as_str()).or_insert((0, 0));
            entry.0 += 1;
            if failed.contains(&msg.seq) {
                entry.1 += 1;
            }
        }
    }
    // Sorted by trace, and that is not cosmetic: an ack takes a row lock on
    // every trace it counts down, so two acks sharing two traces would deadlock
    // if they took them in opposite orders. A `HashMap`'s iteration order is
    // exactly that hazard.
    let mut progress: Vec<TraceCountdown> = per_trace
        .into_iter()
        .map(|(trace, (terminal, failures))| TraceCountdown {
            trace: trace.to_owned(),
            terminal,
            failures,
        })
        .collect();
    progress.sort_unstable_by(|a, b| a.trace.cmp(&b.trace));
    progress
}

/// Count each affected trace down, stamping completion on the one that reaches
/// zero, and claim any completion this instance owns.
///
/// Returns what to deliver. The delivery itself happens **after** the ack
/// commits: a completion handed to a caller inside the transaction would be a
/// lie if the transaction then rolled back.
async fn apply_trace_progress(
    conn: &DatabaseExecutor<'_>,
    store: &OutboxStore<'_>,
    trace_mailbox: &TraceMailbox,
    progress: &[TraceCountdown],
) -> Result<Vec<super::trace::TraceOutcome>, OutboxError> {
    let mut claimed = Vec::new();
    for TraceCountdown {
        trace,
        terminal,
        failures,
    } in progress
    {
        let advanced = store
            .exec_trace_advance(conn, trace, *terminal, *failures)
            .await?;

        // Only an advance that reached zero can be claimed. Skipping the claim
        // otherwise spares the row every partition of the batch contends for
        // one guarded UPDATE per ack that did not finish it. `Unknown` is the
        // dialect that cannot say without another read, so it still tries.
        match advanced {
            // Nothing to claim: entities remain, or another ack got there first.
            TraceAdvance::StillPending | TraceAdvance::NotAffected => continue,
            // Reached zero (or the dialect cannot say without the claim itself).
            TraceAdvance::Completed | TraceAdvance::Unknown => {}
        }

        // Claims only a trace that has completed, is undelivered, and belongs
        // to this instance. Another instance's mail is left for its owner's
        // poller, which is what makes delivery the submitter's alone.
        if let Some(outcome) = store
            .exec_claim_trace_mail(conn, trace, trace_mailbox.instance_id())
            .await?
        {
            claimed.push(outcome);
        }
    }
    Ok(claimed)
}

/// Hand claimed completions to whoever is waiting, once the ack has committed.
///
/// Mail with nobody waiting was stamped delivered by the claim and is
/// discarded here rather than retained: the guard was dropped, or this is not
/// the process that asked.
fn deliver_claimed(trace_mailbox: &TraceMailbox, claimed: Vec<super::trace::TraceOutcome>) {
    for outcome in claimed {
        let trace = outcome.trace.clone();
        if !trace_mailbox.registry().deliver(outcome) {
            tracing::debug!(trace = %trace, "trace completed with nobody waiting on it");
        }
    }
}

/// The traces still represented past `upto_seq`, i.e. the ones a retry leaves
/// stuck. A trace entirely inside the acked prefix is progressing, not
/// retrying, and must not be marked.
fn traces_beyond(msgs: &[OutboxMessage], trace_ids: &TraceIds, upto_seq: i64) -> TraceIds {
    msgs.iter()
        .filter(|m| m.seq > upto_seq)
        .filter_map(|m| trace_ids.get(&m.seq).map(|t| (m.seq, t.clone())))
        .collect()
}

/// Record that every trace in this batch is being retried rather than
/// progressing, so a consumer can tell a retrying batch from a slow one.
async fn record_trace_retry(
    conn: &DatabaseExecutor<'_>,
    store: &OutboxStore<'_>,
    trace_ids: &TraceIds,
    reason: &str,
) -> Result<(), OutboxError> {
    // Sorted and deduplicated for the same reason the countdown is: these are
    // row locks, and two acks taking the same pair of traces in opposite
    // orders would deadlock.
    let mut traces: Vec<&String> = trace_ids.values().collect();
    traces.sort_unstable();
    traces.dedup();
    for trace in traces {
        conn.execute_raw(Statement::from_sql_and_values(
            store.backend(),
            store.trace_retry(),
            [reason.into(), trace.into()],
        ))
        .await?;
    }
    Ok(())
}

/// The seqs a rejection list refers to.
fn rejected_seqs(msgs: &[OutboxMessage], rejections: &[super::batch::Rejection]) -> HashSet<i64> {
    rejections
        .iter()
        .filter_map(|rej| msgs.get(rej.index).map(|msg| msg.seq))
        .collect()
}

/// Append-only ack: only UPDATE `processed_seq`, no DELETEs.
/// Vacuum handles cleanup of processed outgoing + body rows.
async fn ack(
    conn: &DatabaseExecutor<'_>,
    store: &OutboxStore<'_>,
    partition_id: i64,
    msgs: &[OutboxMessage],
    trace_ids: &TraceIds,
    trace_mailbox: &TraceMailbox,
    result: &HandlerResult,
) -> Result<Vec<super::trace::TraceOutcome>, OutboxError> {
    let last_seq = msgs.last().map_or(0, |m| m.seq);
    let mut claimed = Vec::new();

    match result {
        HandlerResult::Success => {
            conn.execute_raw(Statement::from_sql_and_values(
                store.backend(),
                store.advance_processed_seq(),
                [last_seq.into(), partition_id.into()],
            ))
            .await?;
            conn.execute_raw(Statement::from_sql_and_values(
                store.backend(),
                store.bump_vacuum_counter(),
                [partition_id.into()],
            ))
            .await?;

            let progress = trace_progress(msgs, trace_ids, last_seq, &HashSet::new());
            claimed = apply_trace_progress(conn, store, trace_mailbox, &progress).await?;
        }
        HandlerResult::Retry { reason } => {
            conn.execute_raw(Statement::from_sql_and_values(
                store.backend(),
                store.record_retry(),
                [reason.as_str().into(), partition_id.into()],
            ))
            .await?;

            // Nothing reached a terminal state, so nothing is counted down -
            // the traces are recorded as retrying instead.
            record_trace_retry(conn, store, trace_ids, reason).await?;
        }
        HandlerResult::Reject { reason } => {
            for msg in msgs {
                conn.execute_raw(Statement::from_sql_and_values(
                    store.backend(),
                    store.insert_dead_letter(),
                    [
                        partition_id.into(),
                        msg.seq.into(),
                        msg.payload.clone().into(),
                        msg.payload_type.clone().into(),
                        msg.created_at.into(),
                        reason.as_str().into(),
                        msg.attempts.into(),
                        trace_ids.get(&msg.seq).cloned().into(),
                    ],
                ))
                .await?;
            }

            conn.execute_raw(Statement::from_sql_and_values(
                store.backend(),
                store.advance_processed_seq(),
                [last_seq.into(), partition_id.into()],
            ))
            .await?;
            conn.execute_raw(Statement::from_sql_and_values(
                store.backend(),
                store.bump_vacuum_counter(),
                [partition_id.into()],
            ))
            .await?;

            // A dead letter has left the queue as surely as a delivered one,
            // and counts against its trace as a failure. Counted down last,
            // like the success path does it: a trace row is shared by every
            // partition the batch spread over, so the lock on it is held for
            // as little of the transaction as possible.
            let failed: HashSet<i64> = msgs.iter().map(|m| m.seq).collect();
            let progress = trace_progress(msgs, trace_ids, last_seq, &failed);
            claimed = apply_trace_progress(conn, store, trace_mailbox, &progress).await?;
        }
    }

    Ok(claimed)
}

async fn try_lock_and_read_state(
    txn: &impl ConnectionTrait,
    store: &OutboxStore<'_>,
    partition_id: i64,
) -> Result<Option<ProcessorRow>, OutboxError> {
    if let Some(lock_sql) = store.lock_processor() {
        let row = txn
            .query_one_raw(Statement::from_sql_and_values(
                store.backend(),
                lock_sql,
                [partition_id.into()],
            ))
            .await?;
        if row.is_none() {
            return Ok(None);
        }
    }

    let proc_row = ProcessorRow::find_by_statement(Statement::from_sql_and_values(
        store.backend(),
        store.read_processor(),
        [partition_id.into()],
    ))
    .one(txn)
    .await?;

    Ok(proc_row)
}

// ---- Transactional strategy ----

/// Processes messages inside the DB transaction holding the partition lock.
/// Handler can perform atomic DB writes alongside the ack.
pub struct TransactionalStrategy {
    handler: Box<dyn TransactionalHandler>,
}

impl TransactionalStrategy {
    pub fn new(handler: Box<dyn TransactionalHandler>) -> Self {
        Self { handler }
    }
}

impl ProcessingStrategy for TransactionalStrategy {
    async fn process(
        &mut self,
        ctx: &ProcessContext<'_>,
        msg_batch_size: u32,
    ) -> Result<PassOutcome, OutboxError> {
        let txn = ctx.db.begin_tx().await?;

        let Some(proc_row) = try_lock_and_read_state(&txn, &ctx.store, ctx.partition_id).await?
        else {
            txn.commit().await?;
            return Ok(PassOutcome::NothingToDo);
        };

        let (msgs, trace_ids) = read_messages(
            &txn,
            &ctx.store,
            ctx.partition_id,
            &proc_row,
            msg_batch_size,
        )
        .await?;
        if msgs.is_empty() {
            txn.commit().await?;
            return Ok(PassOutcome::NothingToDo);
        }

        #[allow(clippy::cast_possible_truncation)]
        let count = msgs.len() as u32;

        // No token reaches a transactional handler: at shutdown its future is
        // dropped once the grace is spent, and the rollback undoes whatever it
        // wrote, so the batch is simply redelivered.
        let exec = DatabaseExecutor::Transaction(&txn);
        let started = ctx.metrics.call_started();
        let outcome = tokio::select! {
            biased;
            r = self.handler.handle(&exec, &msgs) => Some(r),
            () = stop_deadline(ctx.cancel, ctx.stop_grace) => None,
        };
        ctx.metrics
            .handler_call(started, msgs.len(), outcome.as_ref());
        let Some(result) = outcome else {
            txn.rollback().await?;
            return Ok(PassOutcome::NothingToDo);
        };
        #[allow(clippy::cast_possible_truncation)]
        let pc = self.handler.processed_count().map(|n| n as u32);

        // Transactional partial-failure semantics: on Reject/Retry the entire
        // transaction (including any handler side-effects) is committed with
        // the ack. Dead letters are created for all messages in the batch on
        // Reject - even those the handler processed successfully - because
        // the handler's successful work is atomic with the cursor advance.
        // The `processed_count` is still recorded in ProcessResult so the
        // PartitionMode state machine can degrade batch size intelligently.
        let claimed = ack(
            &DatabaseExecutor::Transaction(&txn),
            &ctx.store,
            ctx.partition_id,
            &msgs,
            &trace_ids,
            ctx.trace_mailbox,
            &result,
        )
        .await?;

        txn.commit().await?;
        ctx.metrics.acked_batch(&msgs, &result);

        // Committed, so the completion is now true and may be handed over.
        deliver_claimed(ctx.trace_mailbox, claimed);

        Ok(PassOutcome::Processed(ProcessResult {
            count,
            handler_result: result,
            processed_count: pc,
        }))
    }
}

// ---- Lease-guarded ack helpers ----

/// Persist per-message rejections from the blanket impl as dead-letter rows.
async fn persist_rejections(
    txn: &impl ConnectionTrait,
    ctx: &ProcessContext<'_>,
    msgs: &[OutboxMessage],
    rejections: &[super::batch::Rejection],
    trace_ids: &TraceIds,
) -> Result<(), OutboxError> {
    for rej in rejections {
        let msg = &msgs[rej.index];
        insert_dead_letter(txn, ctx, msg, &rej.reason, trace_ids.get(&msg.seq).cloned()).await?;
    }
    Ok(())
}

/// Advance the cursor and bump the vacuum counter. Returns `false` if this
/// worker no longer holds the lease (caller must rollback). Releases the lease
/// if `seq == 0`; a release that finds another holder is a lost lease too.
async fn advance_cursor(
    txn: &impl ConnectionTrait,
    ctx: &ProcessContext<'_>,
    seq: i64,
    lease_id: &str,
) -> Result<bool, OutboxError> {
    if seq == 0 {
        let res = txn
            .execute_raw(Statement::from_sql_and_values(
                ctx.store.backend(),
                ctx.store.lease_release(),
                [ctx.partition_id.into(), lease_id.into()],
            ))
            .await?;
        return Ok(res.rows_affected() > 0);
    }

    let res = txn
        .execute_raw(Statement::from_sql_and_values(
            ctx.store.backend(),
            ctx.store.lease_ack_advance(),
            [seq.into(), ctx.partition_id.into(), lease_id.into()],
        ))
        .await?;
    if res.rows_affected() == 0 {
        return Ok(false);
    }

    txn.execute_raw(Statement::from_sql_and_values(
        ctx.store.backend(),
        ctx.store.bump_vacuum_counter(),
        [ctx.partition_id.into()],
    ))
    .await?;
    Ok(true)
}

/// Record a retry without advancing the cursor. Returns `false` if this worker
/// no longer holds the lease.
async fn record_retry(
    txn: &impl ConnectionTrait,
    ctx: &ProcessContext<'_>,
    reason: &str,
    lease_id: &str,
) -> Result<bool, OutboxError> {
    let res = txn
        .execute_raw(Statement::from_sql_and_values(
            ctx.store.backend(),
            ctx.store.lease_record_retry(),
            [reason.into(), ctx.partition_id.into(), lease_id.into()],
        ))
        .await?;
    Ok(res.rows_affected() > 0)
}

/// Sequence number of the last processed message, or 0 if nothing processed.
fn processed_advance_seq(msgs: &[OutboxMessage], processed: u32) -> i64 {
    if processed > 0 && (processed as usize) <= msgs.len() {
        msgs[processed as usize - 1].seq
    } else {
        0
    }
}

/// Phase 3: Lease-guarded ack. Used by `LeasedStrategy`. After an `Ok` the
/// worker no longer holds the lease.
async fn lease_guarded_ack(
    ctx: &ProcessContext<'_>,
    msgs: &[OutboxMessage],
    trace_ids: &TraceIds,
    lease_id: &str,
    result: HandlerResult,
    processed: u32,
    rejections: &[super::batch::Rejection],
) -> Result<PassOutcome, OutboxError> {
    let ack_txn = ctx.db.begin_tx().await?;
    let count = u32::try_from(msgs.len()).unwrap_or(u32::MAX);

    // All three branches persist rejections first, then differ in cursor behavior.
    let ack_exec = DatabaseExecutor::Transaction(&ack_txn);
    let mut claimed = Vec::new();
    persist_rejections(&ack_txn, ctx, msgs, rejections, trace_ids).await?;
    let rejected = rejected_seqs(msgs, rejections);

    let lease_ok = match &result {
        HandlerResult::Success => {
            let seq = processed_advance_seq(msgs, processed);
            // Cursor first, traces last. A trace row is shared by every
            // partition its batch spread over, so its lock is held for as
            // little of the transaction as possible - and a lost lease skips
            // the trace statements altogether, since the rollback would undo
            // them anyway.
            let ok = advance_cursor(&ack_txn, ctx, seq, lease_id).await?;
            if ok {
                let progress = trace_progress(msgs, trace_ids, seq, &rejected);
                claimed.extend(
                    apply_trace_progress(&ack_exec, &ctx.store, ctx.trace_mailbox, &progress)
                        .await?,
                );
            }
            ok
        }
        HandlerResult::Retry { reason } => {
            let advance_seq = processed_advance_seq(msgs, processed);
            if advance_seq > 0 {
                // Partial progress: advance past processed prefix, retry the tail.
                let ok = advance_cursor(&ack_txn, ctx, advance_seq, lease_id).await?;
                if ok {
                    let progress = trace_progress(msgs, trace_ids, advance_seq, &rejected);
                    claimed.extend(
                        apply_trace_progress(&ack_exec, &ctx.store, ctx.trace_mailbox, &progress)
                            .await?,
                    );
                    // Only the traces still represented in the retried tail.
                    // A trace whose entities were all in the acked prefix is
                    // making progress, and marking it retrying here would undo
                    // the clearing the line above just did.
                    let retrying = traces_beyond(msgs, trace_ids, advance_seq);
                    record_trace_retry(&ack_exec, &ctx.store, &retrying, reason).await?;
                }
                ok
            } else {
                // Nothing processed: record retry, no cursor advance.
                record_trace_retry(&ack_exec, &ctx.store, trace_ids, reason).await?;
                record_retry(&ack_txn, ctx, reason, lease_id).await?
            }
        }
        HandlerResult::Reject { reason } => {
            // Dead-letter the unprocessed tail (rejections already persisted above).
            let skip = (processed as usize).min(msgs.len());
            let mut failed = rejected.clone();
            for msg in &msgs[skip..] {
                insert_dead_letter(&ack_txn, ctx, msg, reason, trace_ids.get(&msg.seq).cloned())
                    .await?;
                failed.insert(msg.seq);
            }
            // Advance past the entire batch (all messages handled or dead-lettered).
            let last_seq = msgs.last().map_or(0, |m| m.seq);
            let ok = advance_cursor(&ack_txn, ctx, last_seq, lease_id).await?;
            if ok {
                let progress = trace_progress(msgs, trace_ids, last_seq, &failed);
                claimed.extend(
                    apply_trace_progress(&ack_exec, &ctx.store, ctx.trace_mailbox, &progress)
                        .await?,
                );
            }
            ok
        }
    };

    if !lease_ok {
        tracing::error!(
            partition_id = ctx.partition_id,
            "lease expired before ack, another processor may have taken over"
        );
        ctx.metrics.lease_lost();
        ack_txn.rollback().await?;
        // The claims are rolled back with everything else, and are
        // deliberately not delivered: a caller told its batch finished must
        // not learn it from a transaction that did not commit.
        return Ok(PassOutcome::NothingToDo);
    }

    ack_txn.commit().await?;
    ctx.metrics
        .acked_leased(msgs, &result, processed, rejections);
    deliver_claimed(ctx.trace_mailbox, claimed);

    Ok(PassOutcome::Processed(ProcessResult {
        count,
        handler_result: result,
        processed_count: Some(processed),
    }))
}

/// Insert a single dead-letter row.
async fn insert_dead_letter(
    txn: &impl ConnectionTrait,
    ctx: &ProcessContext<'_>,
    msg: &OutboxMessage,
    reason: &str,
    trace: Option<String>,
) -> Result<(), OutboxError> {
    txn.execute_raw(Statement::from_sql_and_values(
        ctx.store.backend(),
        ctx.store.insert_dead_letter(),
        [
            ctx.partition_id.into(),
            msg.seq.into(),
            msg.payload.clone().into(),
            msg.payload_type.clone().into(),
            msg.created_at.into(),
            reason.into(),
            msg.attempts.into(),
            trace.into(),
        ],
    ))
    .await?;
    Ok(())
}

// ---- Leased strategy ----

use std::sync::Arc;

/// Processes messages under a time-limited lease using `LeasedHandler`.
///
/// Three-phase pipeline: acquire lease + read, call handler with `timeout_at`,
/// lease-guarded ack. Cancellation is graceful: `batch.should_stop()` signals
/// the handler to stop between messages; dropping the handler future at the
/// lease deadline or `stop_grace` after shutdown is the hard backstop.
pub struct LeasedStrategy {
    handler: Arc<dyn LeasedHandler>,
    worker_id: String,
    lease_config: LeaseConfig,
    /// When this worker's last lease has surely ended. Set just before the
    /// commit that takes the lease; `None` once it was given back or lost.
    own_lease_until: Option<Instant>,
}

impl LeasedStrategy {
    pub fn new(
        handler: Arc<dyn LeasedHandler>,
        worker_id: String,
        lease_config: LeaseConfig,
    ) -> Self {
        Self {
            handler,
            worker_id,
            lease_config,
            own_lease_until: None,
        }
    }

    /// Phase 1: Acquire a time-based lease and read messages.
    /// Breaks with the outcome of the pass if the lease is refused or no
    /// messages are available.
    async fn acquire_lease_and_read(
        &mut self,
        ctx: &ProcessContext<'_>,
        msg_batch_size: u32,
    ) -> Result<ControlFlow<PassOutcome, (Vec<OutboxMessage>, TraceIds)>, OutboxError> {
        let lease_secs = i64::try_from(self.lease_config.duration.as_secs()).unwrap_or(i64::MAX);
        let txn = ctx.db.begin_tx().await?;

        let proc_row = ctx
            .store
            .exec_lease_acquire(
                &DatabaseExecutor::Transaction(&txn),
                &self.worker_id,
                lease_secs,
                ctx.partition_id,
            )
            .await?
            .map(|(processed_seq, attempts)| ProcessorRow {
                processed_seq,
                // lease_acquire increments attempts in the DB so a crash leaves
                // a trace. Subtract 1 so the handler sees the pre-increment
                // value (0 = first attempt, 1 = one previous attempt, etc.).
                attempts: attempts.saturating_sub(1),
            });

        let Some(proc_row) = proc_row else {
            txn.commit().await?;
            return Ok(ControlFlow::Break(self.refused_outcome()));
        };

        // The lease was free to take, so an older one of this worker is gone.
        self.own_lease_until = None;
        // The database read its clock before it answered, so counting from now
        // never ends too early.
        let lease_end = Instant::now()
            .checked_add(self.lease_config.duration)
            .and_then(|end| end.checked_add(LEASE_END_MARGIN));

        let (msgs, trace_ids) = read_messages(
            &txn,
            &ctx.store,
            ctx.partition_id,
            &proc_row,
            msg_batch_size,
        )
        .await?;

        // Not before the read: if that fails, the lease is rolled back. Before
        // the commit, because a commit can take effect and still return an error.
        self.own_lease_until = lease_end;
        txn.commit().await?;

        if msgs.is_empty() {
            // Release the lease AND reset `attempts` back to 0.
            // The increment from `lease_acquire` is a crash-detection trace only:
            // if the process crashes between acquire and ack, the next processor
            // sees a non-zero attempt count. On idle polls (no messages),
            // `lease_release` resets attempts so they do not accumulate across
            // empty cycles.
            let conn = ctx.db.sea_internal();
            conn.execute_raw(Statement::from_sql_and_values(
                ctx.store.backend(),
                ctx.store.lease_release(),
                [ctx.partition_id.into(), self.worker_id.as_str().into()],
            ))
            .await?;
            self.own_lease_until = None;
            return Ok(ControlFlow::Break(PassOutcome::NothingToDo));
        }

        Ok(ControlFlow::Continue((msgs, trace_ids)))
    }

    /// The outcome of a pass whose lease was refused: the holder is this worker
    /// itself as long as its own last lease may be live, else another one.
    fn refused_outcome(&self) -> PassOutcome {
        let left = self
            .own_lease_until
            .map(|until| until.saturating_duration_since(Instant::now()))
            .filter(|left| !left.is_zero());
        left.map_or(PassOutcome::NothingToDo, PassOutcome::OwnLeaseHeld)
    }
}

impl ProcessingStrategy for LeasedStrategy {
    async fn process(
        &mut self,
        ctx: &ProcessContext<'_>,
        msg_batch_size: u32,
    ) -> Result<PassOutcome, OutboxError> {
        // Capture the clock before Phase 1 so that acquire+read time is
        // deducted from the handler budget. The DB lease starts at SQL
        // NOW(), so our Rust deadline must track the same origin.
        let lease_start = Instant::now();

        // A pass that starts after shutdown takes no lease, so the message
        // keeps its full delivery budget for the next process.
        if ctx.cancel.is_cancelled() {
            return Ok(PassOutcome::NothingToDo);
        }

        let (msgs, trace_ids) = match self.acquire_lease_and_read(ctx, msg_batch_size).await? {
            ControlFlow::Continue(batch) => batch,
            ControlFlow::Break(outcome) => return Ok(outcome),
        };

        // Phase 2: call handler with graceful two-phase cancellation.
        //
        // Soft signal: batch.should_stop() turns true once the lease budget is
        // spent or the outbox is shutting down. The blanket impl checks it
        // between messages and stops starting new work.
        //
        // Hard drop: the handler future is dropped at the lease deadline, or
        // `stop_grace` after shutdown, whichever comes first (catches handlers
        // that ignore should_stop()). Either way phase 3 still runs, and its
        // ack is what hands the partition back.
        let deadline = lease_start + self.lease_config.handler_budget();
        let mut batch = Batch::new(&msgs, deadline, ctx.cancel.clone());

        let started = ctx.metrics.call_started();
        let result = tokio::select! {
            biased;
            r = tokio::time::timeout_at(deadline, self.handler.handle(&mut batch)) => {
                r.unwrap_or_else(|_| HandlerResult::Retry {
                    reason: "lease expired".into(),
                })
            }
            () = stop_deadline(ctx.cancel, ctx.stop_grace) => HandlerResult::Retry {
                reason: SHUTTING_DOWN.into(),
            },
        };
        ctx.metrics.handler_call(started, msgs.len(), Some(&result));

        // Phase 3: lease-guarded ack
        let outcome = lease_guarded_ack(
            ctx,
            &msgs,
            &trace_ids,
            &self.worker_id,
            result,
            batch.processed(),
            batch.rejections(),
        )
        .await?;
        self.own_lease_until = None;
        Ok(outcome)
    }
}

/// Generate a worker ID in the format `"{name}-{XXXXXX}"` where XXXXXX
/// is 6 random alphanumeric characters (A-Z, 0-9).
pub fn generate_worker_id(queue_name: &str) -> String {
    const CHARSET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    // Simple PRNG seeded from nanosecond clock - sufficient for worker ID uniqueness
    let mut seed = u64::from(nanos) ^ u64::from(std::process::id());
    let mut suffix = String::with_capacity(6);
    for _ in 0..6 {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        let idx = ((seed >> 33) as usize) % CHARSET.len();
        suffix.push(CHARSET[idx] as char);
    }
    format!("{queue_name}-{suffix}")
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn worker_id_format() {
        let id = generate_worker_id("orders");
        assert!(id.starts_with("orders-"), "expected orders- prefix: {id}");
        let suffix = &id["orders-".len()..];
        assert_eq!(suffix.len(), 6, "suffix should be 6 chars: {suffix}");
        assert!(
            suffix
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()),
            "suffix should be A-Z0-9: {suffix}"
        );
    }

    #[test]
    fn worker_ids_differ() {
        let id1 = generate_worker_id("q");
        std::thread::sleep(std::time::Duration::from_millis(1));
        let id2 = generate_worker_id("q");
        assert_ne!(id1, id2, "worker IDs should differ: {id1} vs {id2}");
    }

    // -- ack bookkeeping helpers --

    fn msg(seq: i64) -> OutboxMessage {
        OutboxMessage {
            partition_id: 1,
            seq,
            payload: Vec::new(),
            payload_type: "t".to_owned(),
            created_at: chrono::Utc::now(),
            attempts: 0,
        }
    }

    fn trace_ids(pairs: &[(i64, &str)]) -> TraceIds {
        pairs.iter().map(|&(seq, t)| (seq, t.to_owned())).collect()
    }

    #[test]
    fn trace_progress_counts_terminal_and_failed_entities_up_to_the_cursor() {
        let msgs = [msg(1), msg(2), msg(3)];
        let ids = trace_ids(&[(1, "a"), (2, "a"), (3, "b")]);
        let failed = HashSet::from([2]);
        // Only seqs <= upto_seq (2) count; seq 3 ("b") is still past the cursor.
        let progress = trace_progress(&msgs, &ids, 2, &failed);
        assert_eq!(progress.len(), 1);
        assert_eq!(progress[0].trace, "a");
        assert_eq!(progress[0].terminal, 2);
        assert_eq!(progress[0].failures, 1);
    }

    #[test]
    fn trace_progress_is_sorted_by_trace_to_avoid_deadlock() {
        let msgs = [msg(1), msg(2)];
        let ids = trace_ids(&[(1, "z"), (2, "a")]);
        let progress = trace_progress(&msgs, &ids, 2, &HashSet::new());
        let order: Vec<&str> = progress.iter().map(|c| c.trace.as_str()).collect();
        assert_eq!(
            order,
            ["a", "z"],
            "row locks must be taken in a stable order"
        );
    }

    #[test]
    fn trace_progress_of_an_untraced_batch_is_empty() {
        let msgs = [msg(1), msg(2)];
        assert!(trace_progress(&msgs, &TraceIds::new(), 2, &HashSet::new()).is_empty());
    }

    #[test]
    fn traces_beyond_keeps_only_traces_past_the_cursor() {
        let msgs = [msg(1), msg(2), msg(3)];
        let ids = trace_ids(&[(1, "a"), (2, "b"), (3, "c")]);
        let beyond = traces_beyond(&msgs, &ids, 1);
        assert_eq!(beyond.len(), 2);
        assert_eq!(beyond.get(&2).map(String::as_str), Some("b"));
        assert_eq!(beyond.get(&3).map(String::as_str), Some("c"));
        assert!(
            !beyond.contains_key(&1),
            "a trace inside the acked prefix is progressing, not retrying"
        );
    }

    #[test]
    fn rejected_seqs_maps_rejection_indices_to_seqs() {
        use super::super::batch::Rejection;
        let msgs = [msg(10), msg(20), msg(30)];
        let rejections = [
            Rejection {
                index: 0,
                reason: "x".to_owned(),
            },
            Rejection {
                index: 2,
                reason: "y".to_owned(),
            },
        ];
        assert_eq!(rejected_seqs(&msgs, &rejections), HashSet::from([10, 30]));
    }

    #[test]
    fn rejected_seqs_ignores_an_out_of_range_index() {
        use super::super::batch::Rejection;
        let msgs = [msg(10)];
        let rejections = [Rejection {
            index: 5,
            reason: "oob".to_owned(),
        }];
        assert!(rejected_seqs(&msgs, &rejections).is_empty());
    }
}
