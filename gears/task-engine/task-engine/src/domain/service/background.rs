//! The work nobody asks for: timers, lost workers and missed deadlines.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures_util::stream::{self, StreamExt};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use toolkit_macros::domain_model;
use uuid::Uuid;

use super::DbProvider;
use crate::config::{TaskEngineConfig, parse_time_of_day};
use crate::domain::authz::{EngineScopeReason, engine_scope};
use crate::domain::clock::{Clock, Reading};
use crate::domain::error::DomainError;
use crate::domain::repos::background::{reconcile_tx, sweep_tx};
use crate::domain::repos::{
    BackgroundStore, CounterKind, Leadership, Outcome, ScanRules, SlotRange, TimerClaim,
};
use crate::domain::setbacks::{Cause, Setbacks};
use crate::domain::signals::Signals;
use crate::domain::slots;
use crate::domain::timers::{DueTimer, LeaseEndCause};

/// How long an instance may keep a timer it took before another instance
/// takes it again, in seconds.
const TIMER_CLAIM_SECS: u32 = 60;

/// So many setbacks of one task in a row are worth a warning.
const SETBACKS_WARN: u32 = 5;

/// So many readings of the database clock in a row that were too slow
/// to use are worth a warning.
const CLOCK_UNREAD_WARN: u32 = 4;

/// How often the clock of the database is read.
const CLOCK_SYNC: Duration = Duration::from_secs(30);

/// How long the clock is read again and again until a first reading is
/// good enough, at the start.
const CLOCK_FIRST_TRIES: u32 = 5;

/// A clock this far from the clock of the database is worth a warning.
const CLOCK_WARN: time::Duration = time::Duration::seconds(1);

/// How long the background work may go on after the stop before it is
/// cut off. A transaction that is cut off is rolled back.
const STOP_GRACE: Duration = Duration::from_secs(10);

/// A timer that was fired, and what came of it.
type Fired = (DueTimer, Result<Outcome, DomainError>);

/// What one round of background work did.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TickReport {
    /// Timers that changed a task or wrote an event.
    pub timers_fired: u32,
    /// Worker sessions marked as expired.
    pub sessions_expired: u64,
    /// Leases ended because the worker was gone or late.
    pub leases_ended: u32,
    /// Tasks or slots that became ready for a claim.
    pub made_ready: u32,
}

/// How long an instance that does not lead the first shard waits before
/// it looks again whether the check of the counters is its work now.
const RECONCILE_LOOK: Duration = Duration::from_secs(10);

/// How long a daily cleanup that failed waits before it is tried again.
const CLEANUP_RETRY: time::Duration = time::Duration::minutes(10);

/// What this instance knows about the daily cleanup, to spare the
/// database a read on every round. The truth is in the database.
#[derive(Debug, Clone, Copy, Default)]
struct CleanupMark {
    /// The day whose cleanup is known to be finished.
    done_on: Option<time::Date>,
    /// A cleanup that failed is not started again before this moment.
    retry_at: Option<OffsetDateTime>,
}

impl TickReport {
    fn count(&mut self, outcome: Outcome, from_timer: bool) {
        if outcome == Outcome::Nothing {
            return;
        }
        if from_timer {
            self.timers_fired += 1;
        } else {
            self.leases_ended += 1;
        }
        if matches!(outcome, Outcome::Ready | Outcome::Ended) {
            self.made_ready += 1;
        }
    }
}

/// Fires due timers, expires silent worker sessions and enforces the
/// assignment and execution deadlines, for the shards this instance holds.
#[domain_model]
pub struct BackgroundService<S: BackgroundStore + 'static> {
    db: Arc<DbProvider>,
    store: Arc<S>,
    leadership: Arc<dyn Leadership>,
    config: Arc<TaskEngineConfig>,
    signals: Arc<Signals>,
    /// Names this instance on the timers it takes.
    instance: String,
    /// The day of the last cleanup this instance ran.
    cleaned: Mutex<CleanupMark>,
    /// The time of the engine: the clock of the node, corrected by the
    /// clock of the database.
    clock: Arc<Clock>,
    /// See [`STOP_GRACE`].
    stop_grace: Duration,
    /// The tasks whose timer or lease end did not succeed, and how long
    /// each is left alone.
    setbacks: Setbacks,
}

/// What one cleanup removed and corrected.
#[domain_model]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CleanupReport {
    /// Ended tasks removed because their retention was over.
    pub tasks_removed: u64,
    /// Unfinished tasks ended because they were older than any retention
    /// allows.
    pub tasks_ended: u64,
    /// Idempotency keys removed because their window was over.
    pub keys_removed: u64,
}

/// Most batches of one kind in one cleanup. What is left waits for the
/// next day; a cleanup never runs without an end.
const CLEANUP_BATCHES: u32 = 1_000;

impl<S: BackgroundStore + 'static> BackgroundService<S> {
    /// A service over the given store.
    #[must_use]
    pub fn new(
        db: Arc<DbProvider>,
        store: Arc<S>,
        leadership: Arc<dyn Leadership>,
        config: Arc<TaskEngineConfig>,
        signals: Arc<Signals>,
    ) -> Self {
        Self {
            db,
            store,
            leadership,
            config,
            signals,
            instance: Uuid::new_v4().to_string(),
            cleaned: Mutex::new(CleanupMark::default()),
            clock: Arc::new(Clock::node()),
            stop_grace: STOP_GRACE,
            setbacks: Setbacks::default(),
        }
    }

    /// The same service on the clock the other services of the node
    /// use. This service keeps that clock right ([`Self::sync_clock`]).
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// The same service with another time to end after a stop.
    #[cfg(test)]
    pub(crate) fn with_stop_grace(mut self, grace: Duration) -> Self {
        self.stop_grace = grace;
        self
    }

    /// The longest time one step of a round may take.
    fn step_limit(&self) -> Duration {
        Duration::from_millis(u64::from(self.config.background_step_timeout_ms.max(1)))
    }

    /// Runs one step of the background work, and cuts it off when it
    /// does not end in time. Nothing else bounds a statement that waits
    /// for a lock: without this, one such statement would stop the
    /// timers and the scans of every shard this instance holds, while
    /// the instance keeps the shards and no other instance takes over.
    ///
    /// A transaction that is cut off is rolled back. Its connection goes
    /// back to the pool only when the database has answered, so a step
    /// on one task is not cut off again and again: see [`Setbacks`].
    ///
    /// `None` when the step was cut off.
    async fn bounded<T>(
        &self,
        step: &'static str,
        work: impl Future<Output = Result<T, DomainError>>,
    ) -> Option<Result<T, DomainError>> {
        let done = tokio::time::timeout(self.step_limit(), work).await.ok();
        if done.is_none() {
            crate::telemetry::background_step_late(step);
        }
        done
    }

    /// [`Self::bounded`], with the cut-off as an error.
    async fn within<T>(
        &self,
        step: &'static str,
        work: impl Future<Output = Result<T, DomainError>>,
    ) -> Result<T, DomainError> {
        match self.bounded(step, work).await {
            Some(done) => done,
            None => Err(self.cut_off(step)),
        }
    }

    /// The error of a step that was cut off.
    fn cut_off(&self, step: &str) -> DomainError {
        DomainError::Internal(format!(
            "{step} did not end within {} ms and was cut off",
            self.step_limit().as_millis()
        ))
    }

    /// Reads the clock of the database and corrects the clock of the
    /// engine by it. `None` when the database has no clock of its own
    /// (`SQLite`) or the answer took too long to be exact; the clock
    /// then stays as it was.
    ///
    /// # Errors
    ///
    /// A database error of the read.
    pub async fn sync_clock(&self) -> Result<Option<time::Duration>, DomainError> {
        let engine = engine_scope(EngineScopeReason::Timers);
        let db_engine = self.db.db().db_engine();
        let asked_at = OffsetDateTime::now_utc();
        let started = Instant::now();
        let database = self
            .within("clock", async {
                let conn = self.db.conn()?;
                Ok(self.store.database_now(&conn, &engine, db_engine).await?)
            })
            .await?;
        let Some(database) = database else {
            return Ok(None);
        };
        let reading = Reading {
            asked_at,
            round_trip: started.elapsed(),
            database,
        };
        if !self.clock.correct(&reading) {
            tracing::debug!(
                round_trip_ms = reading.round_trip.as_millis(),
                "a reading of the database clock took too long and is not used"
            );
            return Ok(None);
        }
        let offset = self.clock.offset();
        crate::telemetry::clock_offset(offset);
        if offset.abs() > CLOCK_WARN {
            tracing::warn!(
                offset_ms = offset.whole_milliseconds(),
                "the clock of this node differs from the clock of the database; \
                 task-engine uses the time of the database"
            );
        }
        Ok(Some(offset))
    }

    /// The first reading of the clock, before the node serves anything.
    /// A first answer can be slow (a connection is opened for it), so
    /// the clock is read a few times. Without a reading the node works
    /// on its own clock until [`Self::run`] gets one.
    pub async fn sync_clock_at_start(&self) {
        for _ in 0..CLOCK_FIRST_TRIES {
            match self.sync_clock().await {
                Ok(Some(_)) => return,
                Ok(None) if self.clock_is_local() => return,
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, "task-engine could not read the database clock");
                    return;
                }
            }
        }
        tracing::warn!(
            "task-engine got no exact reading of the database clock at the start; \
             it uses the clock of the node until it has one"
        );
    }

    /// Whether the database has no clock to read.
    fn clock_is_local(&self) -> bool {
        !matches!(self.db.db().db_engine(), "postgres" | "mysql")
    }

    /// Reads the clock of the database every [`CLOCK_SYNC`], until
    /// cancelled. Not a part of [`Self::run`]: the node needs the right
    /// time for the calls it serves, also while the background work has
    /// not started yet.
    pub async fn keep_clock(&self, cancel: &CancellationToken) {
        if self.clock_is_local() {
            return;
        }
        let mut unread = 0_u32;
        loop {
            unread = self.read_clock_again(unread).await;
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(CLOCK_SYNC) => {}
            }
        }
    }

    /// One reading of [`Self::keep_clock`]. Takes and gives how many
    /// readings in a row were too slow to use.
    async fn read_clock_again(&self, unread: u32) -> u32 {
        match self.sync_clock().await {
            Ok(Some(_)) => 0,
            Ok(None) => {
                let unread = unread.saturating_add(1);
                if unread == CLOCK_UNREAD_WARN {
                    tracing::warn!(
                        readings = unread,
                        "the database answers too slowly for an exact reading of its clock; \
                         task-engine keeps the last correction of the clock of this node"
                    );
                }
                unread
            }
            Err(error) => {
                tracing::warn!(%error, "task-engine could not read the database clock");
                unread
            }
        }
    }

    /// Removes what the engine no longer has to keep: ended tasks past
    /// their retention, unfinished tasks older than the hard limit,
    /// idempotency keys past their window. Every statement handles one
    /// batch.
    ///
    /// # Errors
    ///
    /// A database failure. What was done before it stays done.
    pub async fn cleanup(&self, now: OffsetDateTime) -> Result<CleanupReport, DomainError> {
        self.cleanup_until(now, &CancellationToken::new()).await
    }

    /// [`cleanup`](Self::cleanup) that stops between two batches once
    /// `cancel` fires. What is left waits for the next cleanup.
    ///
    /// # Errors
    ///
    /// The first database failure, after every part of the cleanup ran.
    /// What was done stays done.
    pub async fn cleanup_until(
        &self,
        now: OffsetDateTime,
        cancel: &CancellationToken,
    ) -> Result<CleanupReport, DomainError> {
        let batch = u64::from(self.config.retention.cleanup_batch_size.max(1));
        let mut report = CleanupReport::default();
        // The parts do not depend on each other: one that fails must not
        // keep the others from their work. The first failure is returned
        // when all of them ran.
        let parts = [
            self.end_stale(now, batch, cancel, &mut report).await,
            self.remove_expired(now, batch, cancel, &mut report).await,
            self.remove_keys(now, batch, cancel, &mut report).await,
        ];
        parts.into_iter().collect::<Result<(), DomainError>>()?;
        Ok(report)
    }

    async fn end_stale(
        &self,
        now: OffsetDateTime,
        batch: u64,
        cancel: &CancellationToken,
        report: &mut CleanupReport,
    ) -> Result<(), DomainError> {
        let engine = engine_scope(EngineScopeReason::Retention);
        // Zero turns the age limit off.
        let days = self.config.retention.max_unfinished_age_days;
        if days == 0 {
            return Ok(());
        }
        let limit = time::Duration::days(i64::from(days));
        for _ in 0..CLEANUP_BATCHES {
            if cancel.is_cancelled() {
                break;
            }
            let stale = {
                let conn = self.db.conn()?;
                self.store
                    .stale_tasks(&conn, &engine, now - limit, batch)
                    .await?
            };
            let mut ended = 0;
            for task_id in &stale {
                if cancel.is_cancelled() {
                    break;
                }
                let task_id = *task_id;
                let store = Arc::clone(&self.store);
                let engine = engine.clone();
                let done = self
                    .db
                    .transaction(move |tx| {
                        Box::pin(async move {
                            store
                                .end_stale(tx, &engine, task_id, now)
                                .await
                                .map_err(DomainError::from)
                        })
                    })
                    .await;
                // One task that cannot be ended must not stop the cleanup.
                match done {
                    Ok(done) => ended += u64::from(done),
                    // The task changed under the cleanup and nothing of it
                    // was written: it is looked at again the next day.
                    Err(DomainError::LeaseLost) => {}
                    Err(error) => {
                        tracing::warn!(%task_id, %error, "task-engine could not end a stale task");
                    }
                }
            }
            report.tasks_ended += ended;
            // Nothing left, or nothing that can be ended now.
            if (stale.len() as u64) < batch || ended == 0 {
                break;
            }
        }
        Ok(())
    }

    async fn remove_expired(
        &self,
        now: OffsetDateTime,
        batch: u64,
        cancel: &CancellationToken,
        report: &mut CleanupReport,
    ) -> Result<(), DomainError> {
        let engine = engine_scope(EngineScopeReason::Retention);
        for _ in 0..CLEANUP_BATCHES {
            if cancel.is_cancelled() {
                break;
            }
            let expired = {
                let conn = self.db.conn()?;
                self.store.expired_tasks(&conn, &engine, now, batch).await?
            };
            if expired.is_empty() {
                break;
            }
            let found = expired.len() as u64;
            let store = Arc::clone(&self.store);
            let scope = engine.clone();
            let removed = self
                .db
                .transaction(move |tx| {
                    Box::pin(async move {
                        store
                            .purge_tasks(tx, &scope, &expired, now)
                            .await
                            .map_err(DomainError::from)
                    })
                })
                .await?;
            report.tasks_removed += removed;
            if found < batch || removed == 0 {
                break;
            }
        }
        Ok(())
    }

    async fn remove_keys(
        &self,
        now: OffsetDateTime,
        batch: u64,
        cancel: &CancellationToken,
        report: &mut CleanupReport,
    ) -> Result<(), DomainError> {
        let engine = engine_scope(EngineScopeReason::Retention);
        for _ in 0..CLEANUP_BATCHES {
            if cancel.is_cancelled() {
                break;
            }
            let removed = {
                let conn = self.db.conn()?;
                self.store.purge_keys(&conn, &engine, now, batch).await?
            };
            report.keys_removed += removed;
            if removed < batch {
                break;
            }
        }
        Ok(())
    }

    /// One check of the counters: one batch of each kind, compared with
    /// the task rows it counts and corrected where it is wrong. Returns
    /// how many were wrong.
    ///
    /// # Errors
    ///
    /// A database failure. What was checked before it stays checked.
    pub async fn reconcile_counters(&self, now: OffsetDateTime) -> Result<u64, DomainError> {
        self.reconcile_until(now, &CancellationToken::new()).await
    }

    /// [`reconcile_counters`](Self::reconcile_counters) that stops between
    /// two counters once `cancel` fires.
    ///
    /// The counters of a kind are walked in the order of their keys, and
    /// the place the walk stopped at is kept in the database. So every
    /// counter has its turn, whoever leads the first shard and however
    /// often the other counters are written; after the last counter the
    /// walk starts again at the first.
    ///
    /// # Errors
    ///
    /// The first database failure, after every kind had its batch.
    pub async fn reconcile_until(
        &self,
        now: OffsetDateTime,
        cancel: &CancellationToken,
    ) -> Result<u64, DomainError> {
        let batch = u64::from(self.config.retention.cleanup_batch_size.max(1));
        let mut corrected = 0;
        let mut failed = None;
        for kind in CounterKind::ALL {
            if cancel.is_cancelled() {
                break;
            }
            match self.reconcile_kind(kind, now, batch, cancel).await {
                Ok(wrong) => corrected += wrong,
                Err(error) => {
                    tracing::warn!(%error, kind = kind.name(), "a check of the counters failed");
                    failed.get_or_insert(error);
                }
            }
        }
        crate::telemetry::counters_corrected(corrected);
        failed.map_or(Ok(corrected), Err)
    }

    /// One batch of the counters of one kind.
    async fn reconcile_kind(
        &self,
        kind: CounterKind,
        now: OffsetDateTime,
        batch: u64,
        cancel: &CancellationToken,
    ) -> Result<u64, DomainError> {
        let engine = engine_scope(EngineScopeReason::Reconciliation);
        let counters = {
            let conn = self.db.conn()?;
            self.store
                .next_counters(&conn, &engine, kind, batch)
                .await?
        };
        // A batch that is not full ends at the last counter of the kind.
        let at_the_end = (counters.len() as u64) < batch;
        let mut corrected = 0;
        let mut last = None;
        let mut outcome = Ok(());
        for counter in counters {
            if cancel.is_cancelled() {
                outcome = Err(None);
                break;
            }
            let store = Arc::clone(&self.store);
            let scope = engine.clone();
            let level = reconcile_tx(self.db.db().db_engine());
            let checked = self
                .db
                .transaction_with_config(level, move |tx| {
                    Box::pin(async move {
                        store
                            .reconcile(tx, &scope, &counter, now)
                            .await
                            .map_err(DomainError::from)
                    })
                })
                .await;
            // The walk goes on after this counter, whatever came of it: a
            // counter whose check fails every time must not keep the ones
            // after it from their turn.
            last = Some(counter);
            match checked {
                Ok(true) => {
                    tracing::warn!(?counter, "task-engine corrected a counter");
                    corrected += 1;
                }
                Ok(false) => {}
                Err(error) => {
                    outcome = Err(Some(error));
                    break;
                }
            }
        }
        let stopped = outcome.is_err();
        if last.is_some() || !stopped {
            let resume = if at_the_end && !stopped { None } else { last };
            let conn = self.db.conn()?;
            self.store
                .counters_checked(&conn, &engine, kind, resume, now)
                .await?;
        }
        match outcome {
            Err(Some(error)) => Err(error),
            _ => Ok(corrected),
        }
    }

    /// Checks the counters every `slot_reconcile_interval_secs`, from the
    /// start of the instance on. Only the instance that leads the first
    /// shard does it; the others look now and then whether it is their
    /// work now. An interval of zero turns the check off.
    async fn reconciles(&self, cancel: &CancellationToken) {
        let every = u64::from(self.config.slot_reconcile_interval_secs);
        if every == 0 {
            return;
        }
        let every = Duration::from_secs(every);
        loop {
            let ran = self.reconcile_if_leading(self.clock.now(), cancel).await;
            let wait = if ran {
                every
            } else {
                every.min(RECONCILE_LOOK)
            };
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(wait) => {}
            }
        }
    }

    /// One check of the counters, if this instance leads the first shard.
    /// `true` when the check ran.
    async fn reconcile_if_leading(&self, now: OffsetDateTime, cancel: &CancellationToken) -> bool {
        if !self
            .leadership
            .held(self.config.bg_shards)
            .await
            .contains(&0)
        {
            return false;
        }
        match self.reconcile_until(now, cancel).await {
            Ok(0) => {}
            Ok(corrected) => tracing::info!(corrected, "task-engine corrected counters"),
            Err(error) => tracing::warn!(%error, "task-engine check of the counters failed"),
        }
        true
    }

    /// Runs the daily cleanup once its time of day has come. Only the
    /// instance that leads the first shard runs it.
    ///
    /// The end of a cleanup is written to the database, and only after
    /// the cleanup went through: an instance that starts later in the day,
    /// or takes the first shard over, finds it and does not clean again.
    /// A cleanup that failed is tried again after [`CLEANUP_RETRY`].
    async fn cleanup_if_due(&self, now: OffsetDateTime, cancel: &CancellationToken) {
        let start = parse_time_of_day(&self.config.retention.cleanup_time).unwrap_or(120);
        let minute = u16::from(now.hour()) * 60 + u16::from(now.minute());
        let today = now.date();
        let waits = {
            let mark = self.cleaned.lock().unwrap_or_else(PoisonError::into_inner);
            mark.done_on == Some(today) || mark.retry_at.is_some_and(|at| at > now)
        };
        if waits || minute < start {
            return;
        }
        if !self
            .leadership
            .held(self.config.bg_shards)
            .await
            .contains(&0)
        {
            return;
        }
        // The moment the cleanup of today became due: its time of day, to
        // the second. With the seconds of `now` left in, a cleanup that
        // ran at 02:00:00 would look too old to a process that starts at
        // 14:00:37, and would run again.
        let since_start = now - time::Duration::minutes(i64::from(minute - start));
        let hour = u8::try_from(start.div_euclid(60)).unwrap_or(0);
        let minute_of_hour = u8::try_from(start.rem_euclid(60)).unwrap_or(0);
        let due_since = time::Time::from_hms(hour, minute_of_hour, 0)
            .map_or(since_start, |at| now.replace_time(at));
        match self.clean_once(now, due_since, cancel).await {
            Ok(true) => self.mark_cleanup(Some(today), None),
            // Stopped half-way: the next start goes on.
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(
                    %error,
                    retry_secs = CLEANUP_RETRY.whole_seconds(),
                    "task-engine cleanup failed; it is tried again"
                );
                self.mark_cleanup(None, Some(now + CLEANUP_RETRY));
            }
        }
    }

    /// Runs the cleanup unless one ran since `due_since`, and notes in
    /// the database that it finished, with the time `now` of this pass. `true` when the cleanup of the day is
    /// done, by this call or before it; `false` when it was stopped.
    async fn clean_once(
        &self,
        now: OffsetDateTime,
        due_since: OffsetDateTime,
        cancel: &CancellationToken,
    ) -> Result<bool, DomainError> {
        let engine = engine_scope(EngineScopeReason::Retention);
        let last = {
            let conn = self.db.conn()?;
            self.store.last_cleanup(&conn, &engine).await?
        };
        if last.is_some_and(|finished| finished >= due_since) {
            return Ok(true);
        }
        let report = self.cleanup_until(now, cancel).await?;
        if cancel.is_cancelled() {
            return Ok(false);
        }
        crate::telemetry::cleanup(
            report.tasks_removed,
            report.tasks_ended,
            report.keys_removed,
        );
        tracing::info!(?report, "task-engine cleanup finished");
        let conn = self.db.conn()?;
        self.store.finish_cleanup(&conn, &engine, now).await?;
        Ok(true)
    }

    fn mark_cleanup(&self, done_on: Option<time::Date>, retry_at: Option<OffsetDateTime>) {
        *self.cleaned.lock().unwrap_or_else(PoisonError::into_inner) =
            CleanupMark { done_on, retry_at };
    }

    /// Runs rounds until cancelled. A round that fails is logged; the next
    /// one starts at its usual time.
    ///
    /// The daily cleanup and the check of the counters run beside the
    /// rounds, never inside them: they can take long, and timers, lost
    /// workers and deadlines cannot wait for them.
    ///
    /// After a stop the loops end between two steps. Work that is still
    /// going on [`STOP_GRACE`] later (a statement that waits for a lock)
    /// is cut off, so that the instance always gives its shards back.
    pub async fn run(&self, cancel: CancellationToken) {
        let work = async {
            tokio::join!(
                self.rounds(&cancel),
                self.cleanups(&cancel),
                self.reconciles(&cancel)
            );
        };
        let cut_off = async {
            cancel.cancelled().await;
            tokio::time::sleep(self.stop_grace).await;
        };
        tokio::select! {
            () = work => {}
            () = cut_off => tracing::warn!(
                "task-engine background work did not end in time after the stop and was cut off"
            ),
        }
        self.leadership.resign().await;
    }

    fn pace(&self) -> Duration {
        Duration::from_millis(u64::from(self.config.lease_scan_interval_ms.max(10)))
    }

    async fn rounds(&self, cancel: &CancellationToken) {
        let interval = self.pace();
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(interval) => {}
            }
            // A round says itself what failed in it.
            if let Err(error) = self.tick(self.clock.now()).await {
                tracing::debug!(%error, "task-engine background round failed");
            }
        }
    }

    /// Starts the cleanup when its time has come, and looks again after
    /// each one. A stop ends a running cleanup between two batches.
    async fn cleanups(&self, cancel: &CancellationToken) {
        let interval = self.pace();
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(interval) => {}
            }
            self.cleanup_if_due(self.clock.now(), cancel).await;
        }
    }

    /// One round, as of `now`.
    ///
    /// # Errors
    ///
    /// The first database error of a scan, or that a scan was cut off
    /// because it did not end in time. Such an error does not stop the
    /// round: the other scans and the other shards are still worked on.
    /// An error on one timer or one task is logged.
    pub async fn tick(&self, now: OffsetDateTime) -> Result<TickReport, DomainError> {
        let shards = self.config.bg_shards;
        let mut report = TickReport::default();
        let mut failed = None;
        let mut failed_scans = 0_u32;
        for shard in self.leadership.held(shards).await {
            let Some(range) = slots::bg_slot_range(shard, shards) else {
                continue;
            };
            let scans = [
                self.timers(range, now, &mut report).await,
                self.sessions(range, now, &mut report).await,
                self.deadlines(range, now, &mut report).await,
            ];
            for error in scans.into_iter().filter_map(Result::err) {
                tracing::debug!(shard, %error, "a scan of a background shard failed");
                failed_scans += 1;
                failed.get_or_insert(error);
            }
        }
        Self::say_failed_scans(failed_scans, failed.as_ref());
        if report.made_ready > 0 {
            self.signals.any_ready();
        }
        crate::telemetry::background_round(
            report.timers_fired,
            report.sessions_expired,
            report.leases_ended,
        );
        failed.map_or(Ok(report), Err)
    }

    /// One line for the round: with the database away every scan of
    /// every shard fails, in every round.
    fn say_failed_scans(failed_scans: u32, first: Option<&DomainError>) {
        if let Some(error) = first {
            tracing::warn!(failed_scans, %error, "scans of a background round failed");
        }
    }

    /// Fires the due timers of every held shard and nothing else.
    #[cfg(test)]
    pub(crate) async fn fire_due_timers_only(&self, now: OffsetDateTime) -> TickReport {
        let shards = self.config.bg_shards;
        let mut report = TickReport::default();
        for shard in self.leadership.held(shards).await {
            if let Some(range) = slots::bg_slot_range(shard, shards) {
                self.timers(range, now, &mut report)
                    .await
                    .unwrap_or_else(|error| panic!("the timers ran: {error:?}"));
            }
        }
        report
    }

    fn rules(&self) -> ScanRules {
        ScanRules {
            queued_limit: self.config.queue_depth.tenant_max_queue_depth,
            deferred_limit: self.config.queue_depth.tenant_max_deferred_tasks,
        }
    }

    fn limit(&self) -> u64 {
        u64::from(self.config.lease_scan_limit.max(1))
    }

    async fn timers(
        &self,
        range: SlotRange,
        now: OffsetDateTime,
        report: &mut TickReport,
    ) -> Result<(), DomainError> {
        let engine = engine_scope(EngineScopeReason::Timers);
        let due = self
            .within("claim_timers", async {
                let conn = self.db.conn()?;
                let claim = TimerClaim {
                    slots: range,
                    limit: self.limit(),
                    token: &self.instance,
                    claim_secs: TIMER_CLAIM_SECS,
                };
                Ok(self
                    .store
                    .claim_due_timers(&conn, &engine, claim, now)
                    .await?)
            })
            .await?;
        // The timers of one task fire one after another, in their order:
        // two of them at once would change the same row, and one would lose.
        // The timers of different tasks do not meet, so several tasks are
        // worked on at a time.
        let mut by_task: Vec<Vec<DueTimer>> = Vec::new();
        let mut place: HashMap<Uuid, usize> = HashMap::new();
        for timer in due {
            let index = *place.entry(timer.task_id).or_insert(by_task.len());
            if index == by_task.len() {
                by_task.push(Vec::new());
            }
            by_task[index].push(timer);
        }
        let fired: Vec<Vec<Fired>> = stream::iter(by_task)
            .map(|timers| async move {
                let mut fired = Vec::with_capacity(timers.len());
                for timer in timers {
                    let outcome = self.fire_or_give_back(&timer, now).await;
                    fired.push((timer, outcome));
                }
                fired
            })
            .buffer_unordered(self.workers())
            .collect()
            .await;
        for (timer, outcome) in fired.into_iter().flatten() {
            match outcome {
                Ok(outcome) => report.count(outcome, true),
                // The task changed under the timer twice: the timer was
                // given back and the next round takes it.
                Err(DomainError::LeaseLost) => {}
                Err(error) => {
                    tracing::warn!(timer_id = %timer.id, task_id = %timer.task_id, %error, "a timer failed");
                }
            }
        }
        Ok(())
    }

    /// How many tasks one round works on at a time.
    fn workers(&self) -> usize {
        usize::from(self.config.timer_workers.max(1))
    }

    /// Ends the leases of the given tasks, several at a time. The tasks are
    /// different, so no two of these transactions change the same task.
    async fn end_all(
        &self,
        tasks: Vec<(Uuid, LeaseEndCause)>,
        now: OffsetDateTime,
        report: &mut TickReport,
    ) {
        let ended: Vec<Option<Outcome>> = stream::iter(tasks)
            .map(|(task_id, cause)| self.end(task_id, cause, now))
            .buffer_unordered(self.workers())
            .collect()
            .await;
        for outcome in ended.into_iter().flatten() {
            report.count(outcome, false);
        }
    }

    /// Fires a timer this instance took. A timer that cannot be fired
    /// is not left taken for [`TIMER_CLAIM_SECS`]:
    ///
    /// - When the task changed under the timer (a pause, a cancel or a
    ///   call of a worker at the same moment), or the transaction failed
    ///   (a deadlock, a busy database), the timer is fired once more at
    ///   once, on a fresh read of the task.
    /// - When it fails again, the timer is given back: the next round
    ///   takes it after a lost race, a round some seconds later after
    ///   another error, and one a minute later when it was cut off. Each
    ///   further setback of the same task makes that pause longer
    ///   ([`Setbacks`]).
    async fn fire_or_give_back(
        &self,
        timer: &DueTimer,
        now: OffsetDateTime,
    ) -> Result<Outcome, DomainError> {
        let started = Instant::now();
        if let Some(wait) = self.setbacks.wait(timer.task_id, now) {
            // A step on this task failed a moment ago, or steps that
            // were cut off still wait for the database.
            self.give_back(timer, "wait", now.saturating_add(wait))
                .await;
            return Ok(Outcome::Nothing);
        }
        let mut fired = self.fire(timer.clone(), now).await;
        if matches!(fired, Some(Err(_))) {
            fired = self.fire(timer.clone(), now).await;
        }
        let (cause, label) = match &fired {
            Some(Ok(_)) => {
                self.setbacks.clear(timer.task_id);
                return fired.unwrap_or_else(|| Err(self.cut_off("fire_timer")));
            }
            Some(Err(DomainError::LeaseLost)) => (Cause::Race, "race"),
            Some(Err(_)) => (Cause::Error, "error"),
            None => (Cause::CutOff, "late"),
        };
        // The pause counts from this moment, not from the start of the
        // round: a step that was cut off took long.
        let took = time::Duration::try_from(started.elapsed()).unwrap_or(time::Duration::ZERO);
        let moment = now.saturating_add(took);
        let (pause, in_a_row) = self.setbacks.note(timer.task_id, cause, moment);
        if in_a_row == SETBACKS_WARN {
            tracing::warn!(
                timer_id = %timer.id,
                task_id = %timer.task_id,
                cause = label,
                in_a_row,
                "a timer keeps failing; it is tried at a slower pace"
            );
        }
        self.give_back(timer, label, moment.saturating_add(pause))
            .await;
        fired.unwrap_or_else(|| Err(self.cut_off("fire_timer")))
    }

    /// Lets a timer be taken again from `at` on.
    async fn give_back(&self, timer: &DueTimer, cause: &'static str, at: OffsetDateTime) {
        crate::telemetry::timer_retried(cause);
        let engine = engine_scope(EngineScopeReason::Timers);
        let given = self
            .within("retry_timer", async {
                let conn = self.db.conn()?;
                Ok(self
                    .store
                    .retry_timer(&conn, &engine, timer.id, &self.instance, at)
                    .await?)
            })
            .await;
        if let Err(error) = given {
            // It stays taken, and is taken again when that time is over.
            tracing::warn!(timer_id = %timer.id, %error, "a timer that failed was not given back");
        }
    }

    /// `None` when the transaction was cut off.
    async fn fire(
        &self,
        timer: DueTimer,
        now: OffsetDateTime,
    ) -> Option<Result<Outcome, DomainError>> {
        let store = Arc::clone(&self.store);
        let instance = self.instance.clone();
        let rules = self.rules();
        let fired = self.db.transaction(move |tx| {
            Box::pin(async move {
                let engine = engine_scope(EngineScopeReason::Timers);
                store
                    .fire_timer(tx, &engine, &timer, &instance, &rules, now)
                    .await
                    .map_err(DomainError::from)
            })
        });
        self.bounded("fire_timer", fired).await
    }

    async fn sessions(
        &self,
        range: SlotRange,
        now: OffsetDateTime,
        report: &mut TickReport,
    ) -> Result<(), DomainError> {
        let engine = engine_scope(EngineScopeReason::LeaseScan);
        let (marked, expired) = self
            .within("expire_sessions", async {
                let conn = self.db.conn()?;
                let marked = self
                    .store
                    .expire_sessions(&conn, &engine, range, self.limit(), now)
                    .await?;
                // The sessions nothing depends on go at once, however
                // many: the session of each registered task that ended,
                // and of each worker process that stopped. Only sessions
                // that still hold tasks are handled one by one below.
                let (store, scope) = (Arc::clone(&self.store), engine.clone());
                self.db
                    .transaction_with_config(sweep_tx(self.db.db().db_engine()), move |tx| {
                        Box::pin(async move {
                            store
                                .drop_empty_sessions(tx, &scope, range)
                                .await
                                .map_err(DomainError::from)
                        })
                    })
                    .await?;
                let expired = self
                    .store
                    .expired_sessions(&conn, &engine, range, self.limit())
                    .await?;
                Ok((marked, expired))
            })
            .await?;
        report.sessions_expired += marked;
        for session_id in expired {
            // The tasks of a session that held many are given back over
            // several scans, so that one lost worker does not fill a scan.
            let most = self
                .limit()
                .min(u64::from(self.config.session_requeue_batch.max(1)));
            let held = self
                .within("session_tasks", async {
                    let conn = self.db.conn()?;
                    Ok(self
                        .store
                        .session_tasks(&conn, &engine, session_id, most)
                        .await?)
                })
                .await?;
            if held.is_empty() {
                // Nothing depends on the session any more.
                self.within("drop_session", async {
                    let conn = self.db.conn()?;
                    Ok(self.store.drop_session(&conn, &engine, session_id).await?)
                })
                .await?;
                continue;
            }
            let held = held
                .into_iter()
                .map(|task_id| (task_id, LeaseEndCause::SessionExpired))
                .collect();
            self.end_all(held, now, report).await;
        }
        Ok(())
    }

    async fn deadlines(
        &self,
        range: SlotRange,
        now: OffsetDateTime,
        report: &mut TickReport,
    ) -> Result<(), DomainError> {
        let engine = engine_scope(EngineScopeReason::LeaseScan);
        let overdue = self
            .within("overdue_tasks", async {
                let conn = self.db.conn()?;
                Ok(self
                    .store
                    .overdue_tasks(&conn, &engine, range, self.limit(), now)
                    .await?)
            })
            .await?;
        self.end_all(overdue, now, report).await;
        Ok(())
    }

    async fn end(
        &self,
        task_id: Uuid,
        cause: LeaseEndCause,
        now: OffsetDateTime,
    ) -> Option<Outcome> {
        // A lease end of this task was cut off a moment ago, or many
        // were: its statement may still wait for the database.
        if self.setbacks.wait(task_id, now).is_some() {
            return None;
        }
        let started = Instant::now();
        let store = Arc::clone(&self.store);
        let rules = self.rules();
        let ending = self.db.transaction(move |tx| {
            Box::pin(async move {
                let engine = engine_scope(EngineScopeReason::LeaseScan);
                store
                    .end_lease(tx, &engine, task_id, cause, &rules, now)
                    .await
                    .map_err(DomainError::from)
            })
        });
        match self.bounded("end_lease", ending).await {
            Some(Ok(outcome)) => {
                self.setbacks.clear(task_id);
                Some(outcome)
            }
            // The task changed under the scan: the next round looks again.
            Some(Err(DomainError::LeaseLost)) => None,
            Some(Err(error)) => {
                tracing::warn!(%task_id, cause = cause.as_str(), %error, "ending a lease failed");
                None
            }
            None => {
                let took =
                    time::Duration::try_from(started.elapsed()).unwrap_or(time::Duration::ZERO);
                let (pause, times) =
                    self.setbacks
                        .note(task_id, Cause::CutOff, now.saturating_add(took));
                tracing::warn!(
                    %task_id,
                    cause = cause.as_str(),
                    times,
                    again_in_secs = pause.whole_seconds(),
                    "ending a lease did not end in time and was cut off; \
                     the task is left alone for a while"
                );
                None
            }
        }
    }
}

#[cfg(test)]
#[path = "background_tests.rs"]
mod background_tests;

#[cfg(test)]
#[path = "cleanup_tests.rs"]
mod cleanup_tests;
