//! What a worker does with the tasks it holds.

use std::sync::Arc;

use task_engine_sdk::{
    DomainId, Fault, HeartbeatOutcome, Lease, LeaseHeartbeat, LeaseStatus, NewEntry, Progress,
    Reason, ReleaseRequest, Task, TaskEntry, TaskError, TaskResult, TaskResultCode, TaskState,
    WaitGroup,
};
use toolkit_macros::domain_model;
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use super::{DbProvider, retried, show_written};
use crate::config::TaskEngineConfig;
use crate::domain::authority::AuthorityRecord;
use crate::domain::authz::{
    Authorizer, AuthzError, EngineScopeReason, TaskAction, TaskTarget, engine_scope, tenant_rows,
};
use crate::domain::catalog::resolve::EffectiveSettings;
use crate::domain::catalog::{Catalog, CatalogError};
use crate::domain::dispatch::{DEFAULT_DOMAIN, heartbeat_interval};
use crate::domain::error::DomainError;
use crate::domain::events::Actor;
use crate::domain::progress::ProgressCache;
use crate::domain::repos::{
    Departed, Ending, EntryDraft, Fence, ProgressSaved, Requeue, WorkStore,
};
use crate::domain::signals::Signals;
use crate::domain::tasks::input::validate_payload;
use crate::domain::tasks::model::{TaskRecord, error_to_json};
use crate::domain::timers::{backoff_secs, jittered_secs};
use crate::domain::waits::Park;

/// Longest domain and code of a task error, in characters.
pub const ERROR_CODE_MAX_CHARS: usize = 128;
/// Longest message of a task error or warning, and longest release reason,
/// in characters.
pub const MESSAGE_MAX_CHARS: usize = 4096;
/// Most warnings of one result.
pub const WARNINGS_MAX: usize = 50;
/// How often a write is tried again when it lost a race with another write
/// on the same task while the lease stayed valid.
const RACE_RETRIES: usize = 3;

/// Checks a result before anything is read or written.
fn check_result(result: &TaskResult, limit: usize) -> Result<(), DomainError> {
    if !result.code.worker_may_report() {
        return Err(DomainError::invalid(
            "result.code",
            "a worker can report success, warning, error or cancelled",
        ));
    }
    // The output is measured before anything reads it: before its schema
    // is looked up, and before it is checked against it (DESIGN §4.5).
    // The store checks it again, with the input of the task, in the write.
    if let Some(output) = &result.output {
        within(output, "output", limit)?;
    }
    match (&result.error, result.code) {
        (None, TaskResultCode::Error) => {
            return Err(DomainError::invalid(
                "result.error",
                "an error result needs an error",
            ));
        }
        (Some(_), code) if code != TaskResultCode::Error => {
            return Err(DomainError::invalid(
                "result.error",
                "only an error result carries an error",
            ));
        }
        (Some(error), _) => check_error(error, limit)?,
        (None, _) => {}
    }
    if result.warnings.len() > WARNINGS_MAX {
        return Err(DomainError::invalid(
            "result.warnings",
            format!("at most {WARNINGS_MAX} warnings"),
        ));
    }
    let too_long = |warning: &task_engine_sdk::TaskWarning| {
        warning.code.is_empty()
            || warning.code.chars().count() > ERROR_CODE_MAX_CHARS
            || warning.message.chars().count() > MESSAGE_MAX_CHARS
    };
    if result.warnings.iter().any(too_long) {
        return Err(DomainError::invalid(
            "result.warnings",
            "a warning needs a code, and its code and message must be short",
        ));
    }
    if !result.warnings.is_empty() {
        let stored = crate::domain::tasks::model::warnings_to_json(&result.warnings);
        within(&stored, "result.warnings", limit)?;
    }
    Ok(())
}

/// Refuses a value whose stored JSON is above the payload limit of a
/// task. An error and the warnings of a result are stored with the task
/// like its output: without this they would be the one part of it with no
/// limit, and a value above it could be written but never read again.
fn within(
    stored: &serde_json::Value,
    field: &'static str,
    limit: usize,
) -> Result<(), DomainError> {
    let size = serde_json::to_vec(stored).map_or(usize::MAX, |json| json.len());
    if size > limit {
        return Err(DomainError::PayloadTooLarge { field, size, limit });
    }
    Ok(())
}

fn check_error(error: &TaskError, limit: usize) -> Result<(), DomainError> {
    within(&error_to_json(error), "error", limit)?;
    let named = |text: &str| !text.is_empty() && text.chars().count() <= ERROR_CODE_MAX_CHARS;
    if !named(&error.domain) {
        return Err(DomainError::invalid(
            "error.domain",
            format!("must be 1 to {ERROR_CODE_MAX_CHARS} characters"),
        ));
    }
    if !named(&error.code) {
        return Err(DomainError::invalid(
            "error.code",
            format!("must be 1 to {ERROR_CODE_MAX_CHARS} characters"),
        ));
    }
    if error.message.chars().count() > MESSAGE_MAX_CHARS {
        return Err(DomainError::invalid(
            "error.message",
            format!("must be at most {MESSAGE_MAX_CHARS} characters"),
        ));
    }
    Ok(())
}

/// A rule of the settings a task was created with; `false` for a task
/// whose settings cannot be read.
fn rule(record: &TaskRecord, pick: fn(&EffectiveSettings) -> bool) -> bool {
    record.settings.as_ref().is_some_and(pick)
}

/// The refusal of a call that would put a registered task in a queue.
pub(crate) fn registered_task(what: &str) -> DomainError {
    DomainError::InvalidState(format!(
        "a registered task cannot be {what}: the engine did not start its work and cannot \
         start it again"
    ))
}

/// The state a result code ends a task in.
const fn state_for(code: TaskResultCode) -> TaskState {
    match code {
        TaskResultCode::Success | TaskResultCode::Warning => TaskState::Completed,
        TaskResultCode::Cancelled => TaskState::Cancelled,
        _ => TaskState::Failed,
    }
}

/// How often the flush loop of the progress cache looks for reports to
/// write. A report waits for its interval and at most this long on top.
const PROGRESS_FLUSH_PACE: std::time::Duration = std::time::Duration::from_secs(1);

/// A progress report leaves the cache, written or not, when it is this
/// many flush intervals old, and no sooner than the minimum: the bound of
/// a cache whose writes keep failing.
const PROGRESS_ABANDON_INTERVALS: u32 = 12;
const PROGRESS_ABANDON_MIN: std::time::Duration = std::time::Duration::from_secs(60);

/// What one pass of the progress flush did.
#[domain_model]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProgressFlush {
    /// Reports written to the database.
    pub written: u32,
    /// Reports that were not written and never will be: their lease is
    /// over, the database has them or a later one, or they are older than
    /// the cache keeps anything.
    pub dropped: usize,
    /// Tasks that still have a report in memory.
    pub held: usize,
}

/// Runs the tasks workers hold: start, heartbeat, release, complete, fail.
#[domain_model]
pub struct WorkService<S: WorkStore + 'static> {
    db: Arc<DbProvider>,
    store: Arc<S>,
    catalog: Arc<dyn Catalog>,
    authorizer: Authorizer,
    config: Arc<TaskEngineConfig>,
    signals: Arc<Signals>,
    progress: Arc<ProgressCache>,
    /// The time of the engine: the clock of the node, corrected by the
    /// clock of the database.
    clock: Arc<crate::domain::clock::Clock>,
}

impl<S: WorkStore + 'static> WorkService<S> {
    /// A service over the given store.
    #[must_use]
    pub fn new(
        db: Arc<DbProvider>,
        store: Arc<S>,
        catalog: Arc<dyn Catalog>,
        authorizer: Authorizer,
        config: Arc<TaskEngineConfig>,
        signals: Arc<Signals>,
        progress: Arc<ProgressCache>,
    ) -> Self {
        Self {
            db,
            store,
            catalog,
            authorizer,
            config,
            signals,
            progress,
            clock: Arc::new(crate::domain::clock::Clock::node()),
        }
    }

    /// The same service on the clock the other services of the node use
    /// ([`Clock`](crate::domain::clock::Clock)). Without it the service
    /// reads the clock of the node.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<crate::domain::clock::Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Starts a claimed task: `claimed` to `running`. Starting a task the
    /// same lease already started changes nothing.
    ///
    /// # Errors
    ///
    /// [`DomainError::LeaseLost`], [`DomainError::ClaimRevoked`]; see
    /// [`DomainError`] for the rest.
    pub async fn start(&self, ctx: &SecurityContext, lease: &Lease) -> Result<Task, DomainError> {
        let (fence, scope) = self.admit(ctx, lease).await?;
        let default_secs = self.config.default_execution_timeout_secs;
        let started = retried(|| {
            let store = Arc::clone(&self.store);
            let scope = scope.clone();
            let clock = Arc::clone(&self.clock);
            self.db.transaction(move |tx| {
                Box::pin(async move {
                    let now = clock.now();
                    store
                        .start(tx, &scope, &fence, default_secs, now)
                        .await
                        .map_err(DomainError::from)
                })
            })
        })
        .await?;
        let Some(record) = started else {
            return Err(self.not_held(&fence, &scope).await);
        };
        // A worker must not act on a proof of the creator's rights that is
        // too old. Retries, waits and pauses never make it younger.
        if AuthorityRecord::from_json(&record.authority).expired(self.clock.now()) {
            let expired = TaskError {
                domain: "task-engine".to_owned(),
                code: Reason::AuthorityExpired.as_str().to_owned(),
                message: "the creator checks of the task have expired".to_owned(),
                retryable: false,
                fault: Fault::Task,
                details: None,
            };
            self.fail(ctx, lease, expired).await?;
            return Err(DomainError::AuthorityExpired);
        }
        Ok(show_written(self.catalog.as_ref(), ctx, record).await)
    }

    /// Renews a worker session and reports the state of the leases listed.
    /// The session proves the caller; no policy decision is asked for.
    ///
    /// # Errors
    ///
    /// [`DomainError::SessionNotFound`] for a session that expired or
    /// belongs to another subject.
    pub async fn heartbeat(
        &self,
        ctx: &SecurityContext,
        domain: &DomainId,
        session_id: Uuid,
        leases: &[&Lease],
    ) -> Result<HeartbeatOutcome, DomainError> {
        let result = async {
            check_domain(domain)?;
            // The list is as long as the caller made it: it is checked
            // before anything is read for it.
            let most = usize::try_from(self.config.heartbeat_batch_max).unwrap_or(usize::MAX);
            if leases.len() > most {
                return Err(DomainError::invalid(
                    "leases",
                    format!("must be at most {most} leases; send the rest in another heartbeat"),
                ));
            }
            let subject = ctx.subject_id();
            let fences: Vec<Fence> = leases
                .iter()
                .map(|lease| Fence {
                    task_id: lease.task_id,
                    lease_token: lease.lease_token,
                    subject,
                })
                .collect();
            let engine = engine_scope(EngineScopeReason::Heartbeat);
            let conn = self.db.conn()?;
            let now = self.clock.now();
            let beat = self
                .store
                .heartbeat(&conn, &engine, session_id, subject, &fences, now)
                .await?
                .ok_or(DomainError::SessionNotFound(session_id))?;
            Ok(HeartbeatOutcome {
                session_deadline: beat.lease_until,
                heartbeat_interval: Some(heartbeat_interval(beat.lease_secs)),
                leases: beat
                    .leases
                    .into_iter()
                    .map(|(task_id, flags)| LeaseHeartbeat {
                        task_id,
                        status: flags.map_or(LeaseStatus::Lost, |flags| LeaseStatus::Active {
                            pause_requested: flags.pause_requested,
                            cancel_requested: flags.cancel_requested,
                        }),
                    })
                    .collect(),
            })
        }
        .await;
        crate::telemetry::heartbeat(&result);
        result
    }

    /// Completes a task with a result. Sending the same completion again is
    /// safe: the finished task is returned.
    ///
    /// # Errors
    ///
    /// [`DomainError::Invalid`] for a result a worker may not report or an
    /// output that does not match the type; [`DomainError::LeaseLost`];
    /// [`DomainError::ClaimRevoked`]; [`DomainError::PayloadTooLarge`].
    pub async fn complete(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
        result: TaskResult,
    ) -> Result<Task, DomainError> {
        let result = async {
        check_result(&result, self.payload_limit())?;
        let (fence, scope) = self.admit(ctx, lease).await?;
        let record = {
            let conn = self.db.conn()?;
            self.store.task(&conn, &scope, fence.task_id).await?
        };
        let Some(record) = record else {
            return Err(self.not_held(&fence, &scope).await);
        };
        if record.state.is_terminal() {
            if replay_of(&record, &fence, result.code) {
                return Ok(show_written(self.catalog.as_ref(), ctx, record).await);
            }
            return Err(DomainError::LeaseLost);
        }
        // A worker may not hide a failure as a cancel: it reports a cancel
        // nobody asked for only where the type of the task allows it.
        let own_cancel = result.code == TaskResultCode::Cancelled && !record.cancel_requested;
        if own_cancel && !rule(&record, |settings| settings.worker_cancel) {
            return Err(DomainError::invalid(
                "result.code",
                "a task ends as cancelled only after a cancel was requested, \
                 unless its type sets `worker_cancel: allowed`",
            ));
        }
        if let (true, Some(output)) = (result.code.is_success(), &result.output) {
            self.check_output(ctx, &record, output).await?;
        }

        // The last progress report is written with the end of the task.
        // It is no reason to refuse the result.
        if let Err(error) = self.flush_progress(&scope, &fence).await {
            tracing::debug!(task_id = %fence.task_id, %error, "the last progress report was not written");
        }
        self.progress.forget(fence.task_id);

        let code = result.code;
        let mut tries = 0;
        loop {
            let ending = Ending {
                state: state_for(code),
                code,
                output: result.output.clone(),
                error: result.error.clone(),
                warnings: result.warnings.clone(),
                actor: Actor::Subject(fence.subject),
                timed_out: None,
                own_cancel,
                now: self.clock.now(),
            };
            let finished = retried(|| {
                let store = Arc::clone(&self.store);
                let (tx_scope, ending) = (scope.clone(), ending.clone());
                self.db.transaction(move |tx| {
                    Box::pin(async move {
                        let counted = tenant_rows(&tx_scope);
                        store
                            .finish(tx, &tx_scope, &counted, &fence, &ending)
                            .await
                            .map_err(DomainError::from)
                    })
                })
            })
            .await;
            match finished {
                Ok(departed) => {
                    // Parked claims look again only when a concurrency
                    // slot is free now. A task that held none changes
                    // nothing for them.
                    self.signal_if_woken(&departed);
                    return Ok(show_written(self.catalog.as_ref(), ctx, departed.record).await);
                }
                Err(DomainError::LeaseLost) => {
                    if let Some(record) = self.replayed(&scope, &fence, code).await? {
                        return Ok(show_written(self.catalog.as_ref(), ctx, record).await);
                    }
                    tries += 1;
                    match self.not_held(&fence, &scope).await {
                        DomainError::ConcurrentModification if tries < RACE_RETRIES => {}
                        error => return Err(error),
                    }
                }
                Err(error) => return Err(error),
            }
        }
        }
        .await;
        crate::telemetry::attempt_ended(&result);
        result
    }

    /// Reports a failure of the work. The task ends as `failed`.
    ///
    /// # Errors
    ///
    /// As [`Self::complete`].
    pub async fn fail(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
        error: TaskError,
    ) -> Result<Task, DomainError> {
        let result = async {
            check_error(&error, self.payload_limit())?;
            let (fence, scope) = self.admit(ctx, lease).await?;
            let mut tries = 0;
            loop {
                // Only the holder of the lease changes the retry count, so the
                // decision made here still holds when the fenced write runs.
                let live = {
                    let conn = self.db.conn()?;
                    self.store.task(&conn, &scope, fence.task_id).await?
                };
                // A registered task cannot be run again, whatever the worker
                // says about the failure.
                let delay_secs = live
                    .as_ref()
                    .filter(|record| !record.state.is_terminal())
                    .filter(|record| !rule(record, |settings| settings.registered))
                    .and_then(|record| retry_delay(record, &error));
                let Some(delay_secs) = delay_secs else {
                    // No retry is left, or the failure is final: the task ends.
                    let result = TaskResult {
                        code: TaskResultCode::Error,
                        output: None,
                        error: Some(error),
                        warnings: Vec::new(),
                    };
                    return self.complete(ctx, lease, result).await;
                };
                let mut requeue =
                    self.requeue(Some(delay_secs).filter(|s| *s > 0), "retry", None, fence);
                requeue.retry_error = Some(error.clone());
                match self.give_back(&scope, fence, requeue).await {
                    Ok(record) => return Ok(show_written(self.catalog.as_ref(), ctx, record).await),
                    Err(DomainError::LeaseLost) => {
                        tries += 1;
                        match self.not_held(&fence, &scope).await {
                            DomainError::ConcurrentModification if tries < RACE_RETRIES => {}
                            error => return Err(error),
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        .await;
        crate::telemetry::attempt_ended(&result);
        result
    }

    /// Gives a task back to the queue, at once or after a delay. It uses no
    /// retry attempt: the next claim continues the same attempt.
    ///
    /// # Errors
    ///
    /// [`DomainError::LeaseLost`]; [`DomainError::ClaimRevoked`];
    /// [`DomainError::DepthLimit`] when a delay is asked for and the
    /// tenant's deferred tasks are at their limit. The lease stays valid
    /// after every error but the first two.
    pub async fn release(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
        request: ReleaseRequest,
    ) -> Result<Task, DomainError> {
        let result = async {
            if let Some(reason) = &request.reason
                && reason.chars().count() > MESSAGE_MAX_CHARS
            {
                return Err(DomainError::invalid(
                    "reason",
                    format!("must be at most {MESSAGE_MAX_CHARS} characters"),
                ));
            }
            let (fence, scope) = self.admit(ctx, lease).await?;
            self.not_registered(&scope, &fence, "released").await?;
            // A part of a second counts as a whole one, as over REST: a short
            // delay does not become no delay.
            let delay_secs = request
                .delay
                .map(|delay| delay.as_secs() + u64::from(delay.subsec_nanos() > 0))
                .map(|secs| u32::try_from(secs).unwrap_or(u32::MAX))
                .filter(|secs| *secs > 0);
            let mut tries = 0;
            loop {
                let requeue = self.requeue(delay_secs, "released", request.reason.clone(), fence);
                match self.give_back(&scope, fence, requeue).await {
                    Ok(record) => return Ok(show_written(self.catalog.as_ref(), ctx, record).await),
                    Err(DomainError::LeaseLost) => {
                        tries += 1;
                        match self.not_held(&fence, &scope).await {
                            DomainError::ConcurrentModification if tries < RACE_RETRIES => {}
                            error => return Err(error),
                        }
                    }
                    Err(DomainError::DepthLimit { dimension, .. }) => {
                        return Err(DomainError::DepthLimit {
                            dimension,
                            retry_after_secs: self.config.queue_depth.retry_after_secs,
                        });
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        .await;
        crate::telemetry::attempt_ended(&result);
        result
    }

    /// Parks a running task until its wait group is met, and frees the
    /// worker and its slot. The lease ends on success. When the wait is
    /// over, the next claim continues the same attempt.
    ///
    /// # Errors
    ///
    /// [`DomainError::Invalid`] for a group the engine does not accept;
    /// [`DomainError::InvalidState`] for a task that was not started;
    /// [`DomainError::DepthLimit`] when the tenant's deferred tasks are at
    /// their limit; [`DomainError::LeaseLost`];
    /// [`DomainError::ClaimRevoked`]. The lease stays valid after every
    /// error but the last two.
    pub async fn park(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
        group: &WaitGroup,
    ) -> Result<Task, DomainError> {
        let result = async {
            let limit = usize::try_from(self.config.waits.max_conditions_per_group).unwrap_or(1);
            let park = Park::check(group, limit)?;
            let (fence, scope) = self.admit(ctx, lease).await?;
            self.not_registered(&scope, &fence, "put to wait").await?;
            let mut tries = 0;
            loop {
                let live = {
                    let conn = self.db.conn()?;
                    self.store.task(&conn, &scope, fence.task_id).await?
                };
                let held = live
                    .as_ref()
                    .is_some_and(|record| record.lease_token == Some(fence.lease_token));
                if held && live.is_some_and(|record| record.state == TaskState::Claimed) {
                    return Err(DomainError::InvalidState(
                        "a task must be started before it can wait".to_owned(),
                    ));
                }
                let mut requeue = self.requeue(None, "waiting", None, fence);
                requeue.park = Some(park.clone());
                match self.give_back(&scope, fence, requeue).await {
                    Ok(record) => return Ok(show_written(self.catalog.as_ref(), ctx, record).await),
                    Err(DomainError::LeaseLost) => {
                        tries += 1;
                        match self.not_held(&fence, &scope).await {
                            DomainError::ConcurrentModification if tries < RACE_RETRIES => {}
                            error => return Err(error),
                        }
                    }
                    Err(DomainError::DepthLimit { dimension, .. }) => {
                        return Err(DomainError::DepthLimit {
                            dimension,
                            retry_after_secs: self.config.queue_depth.retry_after_secs,
                        });
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        .await;
        crate::telemetry::attempt_ended(&result);
        result
    }

    /// Takes a progress report of a running task. Reports may come often:
    /// the latest one is kept in memory and written at most once per flush
    /// interval, and with the end of the task.
    ///
    /// # Errors
    ///
    /// [`DomainError::Invalid`] for a report out of range;
    /// [`DomainError::LeaseLost`]; [`DomainError::ClaimRevoked`].
    pub async fn progress(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
        mut progress: Progress,
    ) -> Result<(), DomainError> {
        crate::domain::progress::check(&progress)?;
        let (fence, scope) = self.admit(ctx, lease).await?;
        // A report is taken only from the worker that holds the task.
        let view = {
            let conn = self.db.conn()?;
            self.store
                .lease_view(&conn, &tenant_rows(&scope), fence.task_id)
                .await?
        };
        if !view.is_some_and(|view| view.held_by(&fence)) {
            return Err(self.not_held(&fence, &scope).await);
        }
        progress.reported_at = Some(self.clock.now());
        let due = self
            .progress
            .put(fence, &scope, progress, self.progress_flush_every());
        if due {
            self.flush_progress(&scope, &fence).await?;
        }
        Ok(())
    }

    /// The shortest time between two writes of the progress of one task.
    fn progress_flush_every(&self) -> std::time::Duration {
        let every = self
            .config
            .progress_flush_interval_secs
            .max(self.config.progress_min_flush_interval_secs);
        std::time::Duration::from_secs(u64::from(every))
    }

    /// Writes the progress reports whose turn has come, and drops from
    /// memory what the cache no longer has to keep.
    ///
    /// Without this a report that came inside the flush interval would be
    /// written only if the worker called again on this node, and a task
    /// that ended on another node, by a timer or by a cancel would leave
    /// its report in memory for as long as the process lives.
    pub async fn flush_due_progress(&self) -> ProgressFlush {
        self.flush_progress_due_after(self.progress_flush_every())
            .await
    }

    /// Writes every progress report that waits, whatever its age: the
    /// node is about to stop.
    pub async fn flush_all_progress(&self) -> ProgressFlush {
        self.flush_progress_due_after(std::time::Duration::ZERO)
            .await
    }

    async fn flush_progress_due_after(&self, every: std::time::Duration) -> ProgressFlush {
        let mut report = ProgressFlush::default();
        for due in self.progress.due(every) {
            let fence = due.fence;
            let stored = crate::domain::progress::to_json(&due.progress);
            let reported_at = due.progress.reported_at.unwrap_or_else(|| self.clock.now());
            let saved = match self.db.conn() {
                Ok(conn) => self
                    .store
                    .save_progress(&conn, &due.scope, &fence, &stored, reported_at)
                    .await
                    .map_err(DomainError::from),
                Err(error) => Err(error),
            };
            match saved {
                Ok(ProgressSaved::Written) => {
                    self.progress
                        .written(fence.task_id, fence.lease_token, &due.progress);
                    report.written += 1;
                }
                // Another node wrote a later report of the same lease:
                // this one is not written over it, and nothing is left
                // to write.
                Ok(ProgressSaved::Superseded) => {
                    self.progress
                        .written(fence.task_id, fence.lease_token, &due.progress);
                    report.dropped += 1;
                }
                // The lease is over: the task ended or went to another
                // worker, and nobody reads this report again.
                Ok(ProgressSaved::NotHeld) => {
                    self.progress.forget_lease(fence.task_id, fence.lease_token);
                    report.dropped += 1;
                }
                // It stays for the next pass, up to the bound of the sweep.
                Err(error) => {
                    tracing::debug!(task_id = %fence.task_id, %error, "a progress report was not written");
                }
            }
        }
        // The bound follows the configured interval, not the one of this
        // pass: the last pass of a node asks for every report at once.
        let abandon_after = self
            .progress_flush_every()
            .saturating_mul(PROGRESS_ABANDON_INTERVALS)
            .max(PROGRESS_ABANDON_MIN);
        report.dropped += self.progress.sweep(every, abandon_after);
        report.held = self.progress.held();
        report
    }

    /// Runs the progress flush until `cancel`, then writes once what still
    /// waits.
    pub async fn run_progress_flush(&self, cancel: tokio_util::sync::CancellationToken) {
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                () = tokio::time::sleep(PROGRESS_FLUSH_PACE) => {}
            }
            self.flush_due_progress().await;
        }
        let last = self.flush_all_progress().await;
        tracing::debug!(
            written = last.written,
            "task-engine wrote the progress reports that waited"
        );
    }

    /// Writes the latest progress report of a task, if it is not written.
    async fn flush_progress(&self, scope: &AccessScope, fence: &Fence) -> Result<(), DomainError> {
        let Some(latest) = self.progress.unwritten(fence.task_id, fence.lease_token) else {
            return Ok(());
        };
        let stored = crate::domain::progress::to_json(&latest);
        let reported_at = latest.reported_at.unwrap_or_else(|| self.clock.now());
        let saved = {
            let conn = self.db.conn()?;
            self.store
                .save_progress(&conn, scope, fence, &stored, reported_at)
                .await?
        };
        // A report the task already has, or a later one of another node,
        // is no error of the worker: its lease holds.
        if saved == ProgressSaved::NotHeld {
            return Err(self.not_held(fence, scope).await);
        }
        self.progress
            .written(fence.task_id, fence.lease_token, &latest);
        Ok(())
    }

    /// Adds an entry to a task: an immutable record of something the work
    /// did or found.
    ///
    /// # Errors
    ///
    /// [`DomainError::Invalid`] for an unknown entry type or data that does
    /// not match its schema; [`DomainError::PayloadTooLarge`];
    /// [`DomainError::LeaseLost`]; [`DomainError::ClaimRevoked`].
    pub async fn add_entry(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
        entry: NewEntry,
    ) -> Result<TaskEntry, DomainError> {
        let size = serde_json::to_vec(&entry.data).map_or(0, |bytes| bytes.len());
        let limit = usize::try_from(self.config.max_payload_size_bytes).unwrap_or(usize::MAX);
        if size > limit {
            return Err(DomainError::PayloadTooLarge {
                field: "data",
                size,
                limit,
            });
        }
        let (fence, scope) = self.admit(ctx, lease).await?;
        let entry_type = match self.catalog.entry_type(ctx, &entry.entry_type).await {
            Ok(entry_type) => entry_type,
            Err(CatalogError::Unavailable(_)) => {
                return Err(DomainError::Unavailable("the types registry".to_owned()));
            }
            Err(_) => {
                return Err(DomainError::invalid(
                    "entry_type",
                    "is not a registered entry type",
                ));
            }
        };
        validate_payload(&entry_type.schema, "payload", &entry.data).map_err(|violation| {
            DomainError::invalid(format!("data{}", violation.pointer), violation.problem)
        })?;
        let draft = EntryDraft {
            entry_type: entry_type.id.clone(),
            type_uuid: entry_type.uuid,
            data: entry.data,
            now: self.clock.now(),
        };
        let added = {
            let conn = self.db.conn()?;
            self.store.add_entry(&conn, &scope, &fence, &draft).await?
        };
        match added {
            Some(added) => Ok(added),
            None => Err(self.not_held(&fence, &scope).await),
        }
    }

    /// Checks the domain and the caller's right to work on the task.
    ///
    /// A refusal ends the lease: the engine gives the task back, so it does
    /// not stay with a worker that may no longer touch it.
    async fn admit(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
    ) -> Result<(Fence, AccessScope), DomainError> {
        check_domain(&lease.domain)?;
        let fence = Fence {
            task_id: lease.task_id,
            lease_token: lease.lease_token,
            subject: ctx.subject_id(),
        };
        // The claim was allowed for the queue of the task, so the right to
        // go on is asked for the same queue, for the type of the task, and
        // for the task itself: its tenant and its holder.
        let placed = self.placed(ctx, lease.task_id).await?;
        let target = placed
            .as_ref()
            .map_or_else(TaskTarget::default, |placed| TaskTarget {
                owner_tenant_id: Some(placed.tenant_id),
                task_type: Some(&placed.task_type),
                type_ref: Some(placed.type_id),
                queue: Some(&placed.queue),
                queue_ref: Some(placed.queue_id),
                created_by: Some(placed.created_by),
                owner_id: placed.owner_id,
                assignee_subject: placed.assignee_subject,
                ..TaskTarget::default()
            });
        let target = TaskTarget {
            task_id: Some(lease.task_id),
            ..target
        };
        match self.authorizer.task(ctx, TaskAction::Claim, target).await {
            Ok(scope) => Ok((fence, scope)),
            Err(AuthzError::Denied) => {
                if self.revoke(&fence).await? {
                    Err(DomainError::ClaimRevoked)
                } else {
                    // The caller does not hold the task. That is all it
                    // is told, for a task of another tenant as for a
                    // task that does not exist.
                    Err(DomainError::LeaseLost)
                }
            }
            Err(error) => Err(error.into()),
        }
    }

    /// What the engine tells the decision point about the task of a
    /// worker call; `None` for a task that does not exist. Read without
    /// the caller's scope: the caller has none before the decision, and
    /// only the decision point sees what is read (DESIGN §3.3, prefetch).
    ///
    /// Six columns are read, of the live row of a task that runs or of
    /// the result row of one that ended: both keep who created the task
    /// and who owns it. No input, context or result of the task is read.
    async fn placed(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
    ) -> Result<Option<Placed>, DomainError> {
        // The live row, or the result row of a task that ended (the same
        // completion may be sent again). Six columns of one of them.
        let known = {
            let conn = self.db.conn()?;
            let engine = engine_scope(EngineScopeReason::Prefetch);
            self.store
                .placement(&conn, &engine, task_id)
                .await?
                .map(|known| Placed {
                    tenant_id: known.tenant_id,
                    type_id: known.type_id,
                    queue_id: known.queue_id,
                    created_by: known.created_by,
                    owner_id: known.owner_id,
                    assignee_subject: known.assignee_subject,
                    task_type: String::new(),
                    queue: String::new(),
                })
        };
        let Some(known) = known else {
            return Ok(None);
        };
        let (task_type, queue) =
            super::names(self.catalog.as_ref(), ctx, known.type_id, known.queue_id).await?;
        Ok(Some(Placed {
            task_type,
            queue,
            ..known
        }))
    }

    /// Why a fenced write matched no task.
    ///
    /// When the lease is still the caller's but the caller's scope no
    /// longer covers the task, the task was not lost: access to it was
    /// taken away. The engine gives it back and says so.
    async fn not_held(&self, fence: &Fence, scope: &AccessScope) -> DomainError {
        match self.diagnose(fence, scope).await {
            Ok(error) | Err(error) => error,
        }
    }

    async fn diagnose(
        &self,
        fence: &Fence,
        scope: &AccessScope,
    ) -> Result<DomainError, DomainError> {
        let (held, visible) = {
            let conn = self.db.conn()?;
            let engine = engine_scope(EngineScopeReason::Revocation);
            let view = self.store.lease_view(&conn, &engine, fence.task_id).await?;
            let held = view.is_some_and(|view| view.held_by(fence));
            let visible = held
                && self
                    .store
                    .task(&conn, scope, fence.task_id)
                    .await?
                    .is_some();
            (held, visible)
        };
        if !held {
            return Ok(DomainError::LeaseLost);
        }
        if visible {
            // Held and visible: another write on the task came first.
            return Ok(DomainError::ConcurrentModification);
        }
        Ok(if self.revoke(fence).await? {
            DomainError::ClaimRevoked
        } else {
            DomainError::LeaseLost
        })
    }

    /// Gives the task back on the engine's own path, if the fence still
    /// names its lease. `true` when it did.
    async fn revoke(&self, fence: &Fence) -> Result<bool, DomainError> {
        let engine = engine_scope(EngineScopeReason::Revocation);
        let held = {
            let conn = self.db.conn()?;
            let view = self.store.lease_view(&conn, &engine, fence.task_id).await?;
            view.is_some_and(|view| view.held_by(fence))
        };
        if !held {
            return Ok(false);
        }
        // The rule of the type, from the settings in the row of the task:
        // nothing else of the task is read without the caller's scope.
        let ends = {
            let conn = self.db.conn()?;
            self.store
                .ends_when_worker_lost(&conn, &engine, fence.task_id)
                .await?
        };
        if ends {
            return self.end_revoked(fence).await;
        }
        let mut requeue = self.requeue(None, "claim_revoked", None, *fence);
        requeue.actor = Actor::Engine;
        match self.give_back(&engine, *fence, requeue).await {
            Ok(record) => {
                tracing::info!(
                    task_id = %record.id,
                    state = record.state.as_str(),
                    "claim revoked: the task left its worker"
                );
                Ok(true)
            }
            Err(DomainError::LeaseLost) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Ends a task whose worker lost the right to work on it, for a task
    /// that must not run again. `true` when it did.
    async fn end_revoked(&self, fence: &Fence) -> Result<bool, DomainError> {
        self.progress.forget(fence.task_id);
        let ending = Ending {
            state: TaskState::Failed,
            code: TaskResultCode::TimedOut,
            output: None,
            error: None,
            warnings: Vec::new(),
            actor: Actor::Engine,
            timed_out: Some("claim_revoked"),
            own_cancel: false,
            now: self.clock.now(),
        };
        let fence = *fence;
        let finished = retried(|| {
            let store = Arc::clone(&self.store);
            let ending = ending.clone();
            self.db.transaction(move |tx| {
                Box::pin(async move {
                    let engine = engine_scope(EngineScopeReason::Revocation);
                    store
                        .finish(tx, &engine, &engine, &fence, &ending)
                        .await
                        .map_err(DomainError::from)
                })
            })
        })
        .await;
        match finished {
            Ok(departed) => {
                tracing::info!(task_id = %departed.record.id, "claim revoked: the task ended, it cannot run again");
                self.signal_if_woken(&departed);
                Ok(true)
            }
            Err(DomainError::LeaseLost) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Refuses a call that would put a registered task in a queue.
    async fn not_registered(
        &self,
        scope: &AccessScope,
        fence: &Fence,
        what: &str,
    ) -> Result<(), DomainError> {
        let conn = self.db.conn()?;
        let record = self.store.task(&conn, scope, fence.task_id).await?;
        if record.is_some_and(|record| rule(&record, |settings| settings.registered)) {
            return Err(registered_task(what));
        }
        Ok(())
    }

    /// The most bytes of JSON a payload of a task may have.
    fn payload_limit(&self) -> usize {
        usize::try_from(self.config.max_payload_size_bytes).unwrap_or(usize::MAX)
    }

    fn requeue(
        &self,
        delay_secs: Option<u32>,
        cause: &'static str,
        reason: Option<String>,
        fence: Fence,
    ) -> Requeue {
        Requeue {
            delay_secs,
            cause,
            reason,
            actor: Actor::Subject(fence.subject),
            liveness_failure: false,
            park: None,
            retry_error: None,
            queued_limit: self.config.queue_depth.tenant_max_queue_depth,
            deferred_limit: self.config.queue_depth.tenant_max_deferred_tasks,
            now: self.clock.now(),
        }
    }

    async fn give_back(
        &self,
        scope: &AccessScope,
        fence: Fence,
        requeue: Requeue,
    ) -> Result<TaskRecord, DomainError> {
        self.progress.forget(fence.task_id);
        let departed = retried(|| {
            let store = Arc::clone(&self.store);
            let (scope, requeue) = (scope.clone(), requeue.clone());
            self.db.transaction(move |tx| {
                Box::pin(async move {
                    let counted = tenant_rows(&scope);
                    store
                        .release(tx, &scope, &counted, &fence, &requeue)
                        .await
                        .map_err(DomainError::from)
                })
            })
        })
        .await?;
        // A slot is free, or the task is queued again: parked claims look
        // again. A task that went to wait or to a later start, from a
        // queue without limits, gives them nothing to look for.
        self.signal_if_woken(&departed);
        Ok(departed.record)
    }

    /// Sends the ready signal of the queue when the write gave a waiting
    /// claim something to take (DESIGN §3.2 Signal System). A signal makes
    /// what the node knows about the queue stale and wakes parked claims,
    /// so it is not sent for nothing.
    fn signal_if_woken(&self, departed: &Departed) {
        if departed.wakes_claims() {
            self.signals.task_ready(departed.record.queue_id);
        }
    }

    /// The finished task, when this lease already completed it with the
    /// same result code.
    async fn replayed(
        &self,
        scope: &AccessScope,
        fence: &Fence,
        code: TaskResultCode,
    ) -> Result<Option<TaskRecord>, DomainError> {
        let conn = self.db.conn()?;
        let record = self.store.task(&conn, scope, fence.task_id).await?;
        Ok(record.filter(|record| replay_of(record, fence, code)))
    }

    /// Checks the output against the output schema of the task type. A
    /// type that no longer exists checks nothing.
    async fn check_output(
        &self,
        ctx: &SecurityContext,
        record: &TaskRecord,
        output: &serde_json::Value,
    ) -> Result<(), DomainError> {
        let unavailable = || DomainError::Unavailable("the types registry".to_owned());
        let name = match self.catalog.task_type_name(ctx, record.type_id).await {
            Ok(name) => name,
            Err(CatalogError::Unavailable(_)) => return Err(unavailable()),
            Err(_) => return Ok(()),
        };
        let ty = match self.catalog.task_type(ctx, &name).await {
            Ok(ty) => ty,
            Err(CatalogError::Unavailable(_)) => return Err(unavailable()),
            Err(_) => return Ok(()),
        };
        validate_payload(&ty.schema, "output", output).map_err(|violation| {
            DomainError::invalid(
                format!("result.output{}", violation.pointer),
                violation.problem,
            )
        })
    }
}

fn check_domain(domain: &DomainId) -> Result<(), DomainError> {
    if domain.as_str() == DEFAULT_DOMAIN {
        return Ok(());
    }
    Err(DomainError::invalid_with(
        "domain",
        "the task is not in this task domain",
        task_engine_sdk::Reason::TaskDomainMismatch.as_str(),
    ))
}

/// Whether a finished task was completed by this lease with this code.
/// The backoff before the next try, in seconds, when the failure may be
/// tried again: the error is retryable, its code is not one the type never
/// retries, and a retry is left. `None` when the task ends instead.
fn retry_delay(record: &TaskRecord, error: &TaskError) -> Option<u32> {
    let retry = &record.settings.as_ref()?.retry;
    let never = retry.non_retryable_codes.contains(&error.code);
    if !error.retryable || never || record.retry_count >= retry.max_retries {
        return None;
    }
    let chance = u64::from_be_bytes(Uuid::new_v4().as_bytes()[..8].try_into().unwrap_or([0; 8]));
    let delay = backoff_secs(retry, record.retry_count + 1);
    Some(jittered_secs(delay, retry.jitter_factor, chance))
}

fn replay_of(record: &TaskRecord, fence: &Fence, code: TaskResultCode) -> bool {
    let holder = record.assignment.as_ref().map(|held| held.assignee_subject);
    record.state.is_terminal()
        && record.lease_token == Some(fence.lease_token)
        && holder == Some(fence.subject)
        && record
            .result
            .as_ref()
            .is_some_and(|result| result.code == code)
}

/// What the engine knows about the task of a worker call before it asks
/// whether the call may go on.
#[domain_model]
#[derive(Debug, Clone)]
struct Placed {
    tenant_id: Uuid,
    type_id: Uuid,
    queue_id: Uuid,
    created_by: Uuid,
    owner_id: Option<Uuid>,
    assignee_subject: Option<Uuid>,
    /// GTS identifier of the type.
    task_type: String,
    /// GTS identifier of the queue.
    queue: String,
}

#[cfg(test)]
#[path = "work_tests.rs"]
mod work_tests;

#[cfg(test)]
#[path = "retry_tests.rs"]
mod retry_tests;

#[cfg(test)]
#[path = "wait_tests.rs"]
mod wait_tests;

#[cfg(test)]
#[path = "tracking_tests.rs"]
mod tracking_tests;
