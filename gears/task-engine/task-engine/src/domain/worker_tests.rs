//! The worker runtime of the SDK over the in-process client.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use task_engine_sdk::gts::DEFAULT_QUEUE;
use task_engine_sdk::worker::{Outcome, Run, TaskHandler, Worker, WorkerConfig};
use task_engine_sdk::{
    CancelMode, CancelRequest, Fault, NewTask, Progress, ReleaseRequest, Task, TaskEngineApi,
    TaskError, TaskResult, TaskResultCode, TaskState, WaitGroup,
};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::LocalClient;
use crate::test_support::ctx_of;
use crate::test_support::engine::{EXPORT_TYPE, engine};

async fn client() -> (Arc<dyn TaskEngineApi>, SecurityContext) {
    let engine = engine().await;
    let client: Arc<dyn TaskEngineApi> = Arc::new(LocalClient::new(
        Arc::new(engine.tasks),
        Arc::new(engine.claims),
        Arc::new(engine.work),
        Arc::new(engine.queues),
    ));
    (client, ctx_of(Uuid::new_v4(), Uuid::new_v4()))
}

fn config() -> WorkerConfig {
    WorkerConfig {
        concurrency: 2,
        claim_wait: Duration::from_millis(100),
        heartbeat_interval: Duration::from_millis(50),
        drain_timeout: Duration::from_millis(300),
        ..WorkerConfig::new(vec![DEFAULT_QUEUE.to_owned()], "worker-1")
    }
}

async fn create(client: &Arc<dyn TaskEngineApi>, ctx: &SecurityContext, report: &str) -> Uuid {
    let task = NewTask::new(EXPORT_TYPE, json!({"report_id": report})).idempotency_key(report);
    client
        .create_task(ctx, task)
        .await
        .expect("created")
        .task()
        .id
}

/// Waits until the task is in a state the test asks for.
async fn until(
    client: &Arc<dyn TaskEngineApi>,
    ctx: &SecurityContext,
    task_id: Uuid,
    wanted: impl Fn(&Task) -> bool,
) -> Task {
    for _ in 0..500 {
        let task = client.get_task(ctx, task_id).await.expect("the task");
        if wanted(&task) {
            return task;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let task = client.get_task(ctx, task_id).await.expect("the task");
    panic!("the task did not get there in time: {:?}", task.state);
}

fn done(output: serde_json::Value) -> TaskResult {
    TaskResult {
        code: TaskResultCode::Success,
        output: Some(output),
        error: None,
        warnings: Vec::new(),
    }
}

/// Does what the report of the task says.
struct ByReport {
    runs: AtomicU32,
    given_back: AtomicBool,
    /// Lets a handler that waits for the test go on.
    go: tokio::sync::Notify,
    /// What the handlers saw, in the order they saw it.
    seen: std::sync::Mutex<Vec<String>>,
}

impl ByReport {
    fn new() -> Self {
        Self {
            runs: AtomicU32::new(0),
            given_back: AtomicBool::new(false),
            go: tokio::sync::Notify::new(),
            seen: std::sync::Mutex::default(),
        }
    }

    fn note(&self, what: String) {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(what);
    }

    fn seen(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// Notes, when the runtime drops the handler, whether the lease was lost
/// by then. A handler cannot note that itself: the runtime may drop it
/// before it runs again.
struct Stopped<'a> {
    handler: &'a ByReport,
    run: &'a Run,
}

impl Drop for Stopped<'_> {
    fn drop(&mut self) {
        let lost = self.run.lost().is_cancelled();
        self.handler.note(format!("stopped lost={lost}"));
    }
}

#[async_trait]
impl TaskHandler for ByReport {
    async fn run(&self, run: &Run) -> Result<Outcome, TaskError> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        let report = run
            .task
            .input
            .as_ref()
            .and_then(|input| input["report_id"].as_str());
        match report.unwrap_or_default() {
            "fail" => Err(TaskError {
                domain: "acme".to_owned(),
                code: "NO_DATA".to_owned(),
                message: "nothing to export".to_owned(),
                retryable: false,
                fault: Fault::Task,
                details: None,
            }),
            "later" => Ok(Outcome::Wait(WaitGroup::timer(
                OffsetDateTime::now_utc() + time::Duration::hours(1),
            ))),
            // Gives the task back once. Then `busy` is done, and `again`
            // runs until it is cancelled.
            "busy" | "again" if !self.given_back.swap(true, Ordering::SeqCst) => {
                Ok(Outcome::Release(ReleaseRequest::default()))
            }
            // Its first attempt never ends on its own; the next one runs
            // until it is cancelled.
            "hear-lost" if !self.given_back.swap(true, Ordering::SeqCst) => {
                let _stopped = Stopped { handler: self, run };
                std::future::pending::<()>().await;
                Ok(Outcome::Done(done(json!({}))))
            }
            // Reports progress when the test says, and notes at once what
            // the engine answered and what the lease says then.
            "ask-progress" => {
                self.go.notified().await;
                let refused = run.progress(Progress::default()).await.is_err();
                let lost = run.lost().is_cancelled();
                self.note(format!("refused={refused} lost={lost}"));
                Ok(Outcome::Done(done(json!({}))))
            }
            "until-cancel" | "again" | "hear-lost" => {
                tokio::select! {
                    () = run.cancel_requested().cancelled() => Ok(Outcome::Done(TaskResult {
                        code: TaskResultCode::Cancelled,
                        output: None,
                        error: None,
                        warnings: Vec::new(),
                    })),
                    () = run.lost().cancelled() => Ok(Outcome::Done(done(json!({})))),
                }
            }
            // Panics once, then does the task.
            "panic" if !self.given_back.swap(true, Ordering::SeqCst) => {
                panic!("no report today");
            }
            "stuck" => {
                std::future::pending::<()>().await;
                Ok(Outcome::Done(done(json!({}))))
            }
            other => {
                let progress = Progress {
                    percent: 50,
                    ..Progress::default()
                };
                run.progress(progress).await.ok();
                Ok(Outcome::Done(done(json!({"report": other}))))
            }
        }
    }
}

struct Started {
    stop: CancellationToken,
    worker: tokio::task::JoinHandle<()>,
    handler: Arc<ByReport>,
}

fn start(client: &Arc<dyn TaskEngineApi>, ctx: &SecurityContext) -> Started {
    start_with(client, ctx, config())
}

fn start_with(
    client: &Arc<dyn TaskEngineApi>,
    ctx: &SecurityContext,
    config: WorkerConfig,
) -> Started {
    let handler = Arc::new(ByReport::new());
    let stop = CancellationToken::new();
    let worker = Worker::new(Arc::clone(client), ctx.clone(), config, handler.clone());
    let until = stop.clone();
    let worker = tokio::spawn(async move {
        worker
            .run(until)
            .await
            .expect("no claim of this worker is refused for good");
    });
    Started {
        stop,
        worker,
        handler,
    }
}

#[tokio::test]
async fn a_worker_runs_its_tasks_to_the_end() {
    let (client, ctx) = client().await;
    let mut ids = Vec::new();
    for report in ["a", "b", "c"] {
        ids.push(create(&client, &ctx, report).await);
    }
    let started = start(&client, &ctx);
    for id in &ids {
        let task = until(&client, &ctx, *id, |task| task.state.is_terminal()).await;
        assert_eq!(task.state, TaskState::Completed);
        assert_eq!(task.progress.expect("progress").percent, 50);
    }
    assert_eq!(started.handler.runs.load(Ordering::SeqCst), 3);
    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

#[tokio::test]
async fn a_handler_fails_parks_or_gives_back_a_task() {
    let (client, ctx) = client().await;
    let failing = create(&client, &ctx, "fail").await;
    let parked = create(&client, &ctx, "later").await;
    let busy = create(&client, &ctx, "busy").await;
    let started = start(&client, &ctx);

    let task = until(&client, &ctx, failing, |task| task.state.is_terminal()).await;
    assert_eq!(task.state, TaskState::Failed);
    let error = task.result.expect("a result").error.expect("an error");
    assert_eq!(error.code, "NO_DATA");
    let task = until(&client, &ctx, parked, |task| {
        task.state == TaskState::Waiting
    })
    .await;
    assert!(task.assignment.is_none());
    // A task that was given back runs again.
    let task = until(&client, &ctx, busy, |task| task.state.is_terminal()).await;
    assert_eq!(task.state, TaskState::Completed);
    assert_eq!(started.handler.runs.load(Ordering::SeqCst), 4);

    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

#[tokio::test]
async fn a_handler_hears_a_cancel_through_the_heartbeat() {
    let (client, ctx) = client().await;
    let id = create(&client, &ctx, "until-cancel").await;
    let started = start(&client, &ctx);
    until(&client, &ctx, id, |task| task.state == TaskState::Running).await;

    let request = CancelRequest {
        mode: CancelMode::Requested,
        reason: Some("not needed".to_owned()),
    };
    client.cancel_task(&ctx, id, request).await.expect("asked");
    let task = until(&client, &ctx, id, |task| task.state.is_terminal()).await;
    assert_eq!(task.state, TaskState::Cancelled);
    assert_eq!(
        task.result.expect("a result").code,
        TaskResultCode::Cancelled
    );
    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

#[tokio::test]
async fn a_worker_that_stops_gives_back_what_it_still_holds() {
    let (client, ctx) = client().await;
    let id = create(&client, &ctx, "stuck").await;
    let started = start(&client, &ctx);
    until(&client, &ctx, id, |task| task.state == TaskState::Running).await;

    // The handler never ends; after the drain time the task goes back.
    started.stop.cancel();
    started.worker.await.expect("the worker stops");
    let task = client.get_task(&ctx, id).await.expect("the task");
    assert_eq!(task.state, TaskState::Queued);
    assert!(task.assignment.is_none());
}

/// An engine whose `start`, `complete`, `release` and `heartbeat` fail on
/// demand, and which can ask for another heartbeat interval than it has.
struct FailingStarts {
    inner: Arc<dyn TaskEngineApi>,
    /// Starts that still fail with an error that may pass, as a busy
    /// database gives it.
    left: AtomicU32,
    starts: AtomicU32,
    /// Completes that still fail with an error that may pass.
    completes_left: AtomicU32,
    /// Every complete is refused for good, as a result of the wrong shape
    /// is.
    refuses_results: AtomicBool,
    completes: AtomicU32,
    /// Which heartbeats fail, and how: one of the `BEATS_` values.
    beats: AtomicU32,
    /// Every heartbeat the worker sent, also those that failed.
    beats_sent: AtomicU32,
    /// Every claim the worker sent, also those this wrapper answered.
    claims_sent: AtomicU32,
    /// How many of the next claims are refused with `permission_denied`.
    claims_denied: AtomicU32,
    /// Every claim is answered at once, with no task and no advice.
    claims_empty: AtomicBool,
    /// The next claim is shed with `503` and the advice to stay away for
    /// this many seconds; `0` sheds none.
    claim_shed_secs: AtomicU32,
    /// How many of the next claims are answered as by an engine whose
    /// tasks are all held back by a concurrency limit.
    claims_at_limit: AtomicU32,
    /// The seconds such an answer tells the worker to stay away.
    limit_advice_secs: AtomicU32,
    /// The session whose heartbeats hang, see [`BEATS_HANG_FOR_ONE`].
    hangs_for: std::sync::Mutex<Option<Uuid>>,
    /// The heartbeats of other sessions that came meanwhile.
    beats_of_others: AtomicU32,
    /// The heartbeat interval the worker is told, in milliseconds, in the
    /// place of what the engine asks for; `0` leaves the answers as they
    /// are. The engine counts in whole seconds, and a test cannot wait for
    /// a lease of seconds to run out.
    asks_for_ms: std::sync::atomic::AtomicU64,
    /// The session each claim named.
    claim_sessions: std::sync::Mutex<Vec<Option<Uuid>>>,
    /// Claims reach the engine with a session it does not know, until one
    /// of them takes a task: the engine opens a new session for that task.
    forgets_sessions: AtomicBool,
    /// The leases the worker started tasks with.
    started: std::sync::Mutex<Vec<sdk::Lease>>,
    /// Every release fails with an error that may pass.
    releases_fail: AtomicBool,
    releases: AtomicU32,
    /// How long the answer of a release that went through is held back,
    /// in milliseconds.
    release_answer_late_ms: std::sync::atomic::AtomicU64,
    /// The tasks of the heartbeats of the beat that is going on.
    beat: std::sync::Mutex<std::collections::HashSet<Uuid>>,
    beats_failed: AtomicU32,
}

/// Every heartbeat goes to the engine.
const BEATS_PASS: u32 = 0;
/// A worker that sends its leases in several heartbeats gets the first
/// of each beat through; the others fail.
const BEATS_FAIL_AFTER_THE_FIRST: u32 = 1;
/// No heartbeat gets through.
const BEATS_FAIL: u32 = 2;
/// Every heartbeat is answered as for a session that expired.
const BEATS_GONE: u32 = 3;
/// Every heartbeat panics.
const BEATS_PANIC: u32 = 4;
/// No heartbeat is answered: the call hangs, as one does that the client
/// sends again and again to an engine that is away.
const BEATS_HANG: u32 = 5;
/// The heartbeats of one session hang, those of every other session pass.
/// The session is the first a heartbeat comes for after the test chose
/// this.
const BEATS_HANG_FOR_ONE: u32 = 6;

/// A second handle on a lease, for a test that acts in the place of the
/// engine or of another worker.
fn copy_of(lease: &sdk::Lease) -> sdk::Lease {
    sdk::Lease {
        task_id: lease.task_id,
        domain: lease.domain.clone(),
        session_id: lease.session_id,
        lease_token: lease.lease_token,
        lease_epoch: lease.lease_epoch,
        attempt: lease.attempt,
        deadline: lease.deadline,
        lost: CancellationToken::new(),
    }
}

impl FailingStarts {
    fn over(inner: Arc<dyn TaskEngineApi>) -> Self {
        Self {
            inner,
            left: AtomicU32::new(0),
            starts: AtomicU32::new(0),
            completes_left: AtomicU32::new(0),
            refuses_results: AtomicBool::new(false),
            completes: AtomicU32::new(0),
            beats: AtomicU32::new(BEATS_PASS),
            beats_sent: AtomicU32::new(0),
            claims_sent: AtomicU32::new(0),
            claims_denied: AtomicU32::new(0),
            claims_empty: AtomicBool::new(false),
            claim_shed_secs: AtomicU32::new(0),
            claims_at_limit: AtomicU32::new(0),
            limit_advice_secs: AtomicU32::new(0),
            hangs_for: std::sync::Mutex::new(None),
            beats_of_others: AtomicU32::new(0),
            asks_for_ms: std::sync::atomic::AtomicU64::new(0),
            claim_sessions: std::sync::Mutex::default(),
            forgets_sessions: AtomicBool::new(false),
            started: std::sync::Mutex::default(),
            releases_fail: AtomicBool::new(false),
            releases: AtomicU32::new(0),
            release_answer_late_ms: std::sync::atomic::AtomicU64::new(0),
            beat: std::sync::Mutex::default(),
            beats_failed: AtomicU32::new(0),
        }
    }

    /// The heartbeat interval the worker is told, if not that of the
    /// engine.
    fn asks_for(&self) -> Option<Duration> {
        match self.asks_for_ms.load(Ordering::SeqCst) {
            0 => None,
            millis => Some(Duration::from_millis(millis)),
        }
    }

    /// The lease of the last start the worker asked for.
    fn last_started(&self) -> sdk::Lease {
        let started = self
            .started
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        copy_of(started.last().expect("a task was started"))
    }

    fn claim_sessions(&self) -> Vec<Option<Uuid>> {
        self.claim_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Whether this heartbeat fails. A beat of the worker is a row of
    /// heartbeats with different leases, so a heartbeat that names a
    /// lease again (or none) is the first of the next beat.
    fn beat_fails(&self, leases: &[&task_engine_sdk::Lease]) -> bool {
        let fails = match self.beats.load(Ordering::SeqCst) {
            BEATS_FAIL => true,
            BEATS_FAIL_AFTER_THE_FIRST => {
                let mut beat = self
                    .beat
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let first = beat.is_empty()
                    || leases.is_empty()
                    || leases.iter().any(|lease| beat.contains(&lease.task_id));
                if first {
                    beat.clear();
                }
                beat.extend(leases.iter().map(|lease| lease.task_id));
                !first
            }
            _ => false,
        };
        if fails {
            self.beats_failed.fetch_add(1, Ordering::SeqCst);
        }
        fails
    }
}

/// Writes `TaskEngineApi` for [`FailingStarts`]: every call goes to the
/// engine as it is, but `claim_tasks`, `start_task`, `complete_task`,
/// `release_task` and `heartbeat`.
macro_rules! failing_starts {
    ($( fn $name:ident($($arg:ident: $ty:ty),*) -> $out:ty; )+) => {
        #[async_trait]
        impl TaskEngineApi for FailingStarts {
            $(
                async fn $name(&self, ctx: &SecurityContext $(, $arg: $ty)*) -> $out {
                    self.inner.$name(ctx $(, $arg)*).await
                }
            )+

            async fn start_task(
                &self,
                ctx: &SecurityContext,
                lease: &task_engine_sdk::Lease,
            ) -> Result<Task, task_engine_sdk::TaskEngineError> {
                self.starts.fetch_add(1, Ordering::SeqCst);
                self.started
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(copy_of(lease));
                let fails = self
                    .left
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(1))
                    .is_ok();
                if fails {
                    return Err(toolkit_canonical_errors::CanonicalError::internal(
                        "the database is locked",
                    )
                    .create());
                }
                self.inner.start_task(ctx, lease).await
            }

            async fn heartbeat(
                &self,
                ctx: &SecurityContext,
                domain: &task_engine_sdk::DomainId,
                session_id: Uuid,
                leases: &[&task_engine_sdk::Lease],
            ) -> Result<task_engine_sdk::HeartbeatOutcome, task_engine_sdk::TaskEngineError> {
                self.beats_sent.fetch_add(1, Ordering::SeqCst);
                match self.beats.load(Ordering::SeqCst) {
                    // What the engine answers for a session that expired.
                    BEATS_GONE => {
                        return Err(task_engine_sdk::TaskResource::not_found(
                            "no such worker session",
                        )
                        .with_resource(session_id.to_string())
                        .create());
                    }
                    BEATS_PANIC => panic!("the heartbeat of this test panics"),
                    BEATS_HANG => std::future::pending::<()>().await,
                    BEATS_HANG_FOR_ONE => {
                        let hangs = *self
                            .hangs_for
                            .lock()
                            .expect("lock")
                            .get_or_insert(session_id);
                        if hangs == session_id {
                            std::future::pending::<()>().await;
                        }
                        self.beats_of_others.fetch_add(1, Ordering::SeqCst);
                    }
                    _ => {}
                }
                if self.beat_fails(leases) {
                    return Err(toolkit_canonical_errors::CanonicalError::internal(
                        "the database is locked",
                    )
                    .create());
                }
                let mut outcome = self.inner.heartbeat(ctx, domain, session_id, leases).await?;
                if let Some(every) = self.asks_for() {
                    outcome.heartbeat_interval = Some(every);
                }
                Ok(outcome)
            }

            async fn claim_tasks(
                &self,
                ctx: &SecurityContext,
                mut request: task_engine_sdk::ClaimRequest,
            ) -> Result<task_engine_sdk::Claimed, task_engine_sdk::TaskEngineError> {
                // A worker that asks in a loop with no pause still lets
                // the test go on, so the test fails and does not hang.
                tokio::task::yield_now().await;
                self.claims_sent.fetch_add(1, Ordering::SeqCst);
                let at_limit = self.claims_at_limit.load(Ordering::SeqCst);
                if at_limit > 0 {
                    self.claims_at_limit.store(at_limit - 1, Ordering::SeqCst);
                    // What the engine answers.
                    return Err(crate::domain::error::DomainError::ConcurrencyLimit {
                        retry_after_secs: self.limit_advice_secs.load(Ordering::SeqCst),
                    }
                    .into());
                }
                if self.claims_empty.load(Ordering::SeqCst) {
                    return Ok(task_engine_sdk::Claimed {
                        session_id: None,
                        domain: task_engine_sdk::DomainId("default".to_owned()),
                        heartbeat_interval: None,
                        claims: Vec::new(),
                        retry_after: None,
                    });
                }
                let shed = self.claim_shed_secs.swap(0, Ordering::SeqCst);
                if shed > 0 {
                    return Err(
                        toolkit_canonical_errors::CanonicalError::service_unavailable()
                            .with_retry_after_seconds(u64::from(shed))
                            .create(),
                    );
                }
                // One worker claims at a time, so this is no race.
                let denied = self.claims_denied.load(Ordering::SeqCst);
                if denied > 0 {
                    self.claims_denied.store(denied - 1, Ordering::SeqCst);
                    return Err(task_engine_sdk::TaskResource::permission_denied()
                        .with_reason("NOT_ALLOWED")
                        .create());
                }
                self.claim_sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(request.session_id);
                let forgets = self.forgets_sessions.load(Ordering::SeqCst);
                if forgets {
                    request.session_id = Some(Uuid::new_v4());
                }
                let mut claimed = self.inner.claim_tasks(ctx, request).await?;
                if forgets && !claimed.claims.is_empty() {
                    // One new session is enough: the next claim names it.
                    self.forgets_sessions.store(false, Ordering::SeqCst);
                }
                if let Some(every) = self.asks_for()
                    && claimed.heartbeat_interval.is_some()
                {
                    claimed.heartbeat_interval = Some(every);
                }
                Ok(claimed)
            }

            async fn release_task(
                &self,
                ctx: &SecurityContext,
                lease: task_engine_sdk::Lease,
                request: ReleaseRequest,
            ) -> Result<Task, task_engine_sdk::LeaseReturned> {
                self.releases.fetch_add(1, Ordering::SeqCst);
                if self.releases_fail.load(Ordering::SeqCst) {
                    return Err(task_engine_sdk::LeaseReturned {
                        lease: Some(lease),
                        error: toolkit_canonical_errors::CanonicalError::internal(
                            "the database is locked",
                        )
                        .create(),
                    });
                }
                let released = self.inner.release_task(ctx, lease, request).await;
                let late = self.release_answer_late_ms.load(Ordering::SeqCst);
                if late > 0 {
                    tokio::time::sleep(Duration::from_millis(late)).await;
                }
                released
            }

            async fn complete_task(
                &self,
                ctx: &SecurityContext,
                lease: &task_engine_sdk::Lease,
                result: TaskResult,
            ) -> Result<Task, task_engine_sdk::TaskEngineError> {
                self.completes.fetch_add(1, Ordering::SeqCst);
                if self.refuses_results.load(Ordering::SeqCst) {
                    return Err(task_engine_sdk::TaskResource::invalid_argument()
                        .with_field_violation("output", "is not what the type allows", "INVALID_VALUE")
                        .create());
                }
                let fails = self
                    .completes_left
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(1))
                    .is_ok();
                if fails {
                    return Err(toolkit_canonical_errors::CanonicalError::internal(
                        "the database is locked",
                    )
                    .create());
                }
                self.inner.complete_task(ctx, lease, result).await
            }
        }
    };
}

use task_engine_sdk as sdk;
type Answer<T> = Result<T, sdk::TaskEngineError>;

failing_starts! {
    fn create_task(task: NewTask) -> Answer<sdk::CreateTaskOutcome>;
    fn get_task(task_id: Uuid) -> Answer<Task>;
    fn register_task(request: sdk::RegisterRequest) -> Answer<sdk::Registered>;
    fn cancel_task(task_id: Uuid, request: CancelRequest) -> Answer<Task>;
    fn pause_task(task_id: Uuid, reason: String) -> Answer<Task>;
    fn resume_task(task_id: Uuid, reason: String) -> Answer<Task>;
    fn retry_task(task_id: Uuid) -> Answer<Task>;
    fn rename_task(task_id: Uuid, name: Option<String>) -> Answer<Task>;
    fn get_notes(task_id: Uuid) -> Answer<Option<sdk::TaskNotes>>;
    fn update_notes(task_id: Uuid, update: sdk::NotesUpdate) -> Answer<sdk::TaskNotes>;
    fn list_events(task_id: Uuid, page: sdk::PageRequest) -> Answer<sdk::Page<sdk::TaskEvent>>;
    fn list_entries(task_id: Uuid, page: sdk::PageRequest) -> Answer<sdk::Page<sdk::TaskEntry>>;
    fn get_entry(task_id: Uuid, entry_id: Uuid) -> Answer<sdk::TaskEntry>;
    fn list_wait_conditions(task_id: Uuid) -> Answer<Vec<sdk::WaitConditionInfo>>;
    fn search_tasks(query: sdk::SearchQuery) -> Answer<sdk::Page<Task>>;
    fn count_tasks(query: sdk::SearchQuery) -> Answer<sdk::TaskCount>;
    fn lookup_task(request: sdk::LookupRequest) -> Answer<sdk::TaskLookup>;
    fn list_queues() -> Answer<Vec<sdk::QueueInfo>>;
    fn get_queue(queue: &str) -> Answer<sdk::QueueInfo>;
    fn hold_queue(queue: &str, reason: String) -> Answer<sdk::QueueInfo>;
    fn release_queue(queue: &str, reason: String) -> Answer<sdk::QueueInfo>;
    fn report_progress(lease: &sdk::Lease, progress: Progress) -> Answer<()>;
    fn create_entry(lease: &sdk::Lease, entry: sdk::NewEntry) -> Answer<sdk::TaskEntry>;
    fn fail_task(lease: &sdk::Lease, error: TaskError) -> Answer<Task>;
    fn set_wait(lease: sdk::Lease, group: WaitGroup) -> Result<Task, sdk::LeaseReturned>;
}

/// Runs one task on an engine whose first `failures` starts fail; returns
/// how often a start was asked for.
async fn run_with_failing_starts(failures: u32) -> u32 {
    let (inner, ctx) = client().await;
    let engine = Arc::new(FailingStarts::over(inner));
    engine.left.store(failures, Ordering::SeqCst);
    let client: Arc<dyn TaskEngineApi> = engine.clone();
    let id = create(&client, &ctx, "a").await;
    let started = start(&client, &ctx);
    let task = until(&client, &ctx, id, |task| task.state.is_terminal()).await;
    assert_eq!(task.state, TaskState::Completed);
    started.stop.cancel();
    started.worker.await.expect("the worker stops");
    engine.starts.load(Ordering::SeqCst)
}

#[tokio::test]
async fn a_start_that_fails_for_a_moment_is_tried_again() {
    // Two failures, then the third try of the same lease starts the task.
    assert_eq!(run_with_failing_starts(2).await, 3);
}

#[tokio::test]
async fn a_task_that_cannot_be_started_is_given_back_not_left_claimed() {
    // Every try of the first lease fails: the worker gives the task back,
    // claims it again and starts it.
    assert_eq!(run_with_failing_starts(3).await, 4);
}

#[tokio::test]
async fn a_worker_that_only_checks_in_comes_back_when_the_engine_says() {
    let settings = crate::config::TaskEngineConfig {
        claim_idle_retry_after_secs: 1,
        ..crate::config::TaskEngineConfig::default()
    };
    let engine = crate::test_support::engine::engine_with(settings).await;
    let claims = Arc::new(engine.claims);
    let client: Arc<dyn TaskEngineApi> = Arc::new(LocalClient::new(
        Arc::new(engine.tasks),
        Arc::clone(&claims),
        Arc::new(engine.work),
        Arc::new(engine.queues),
    ));
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    // It does not wait at the engine: every claim is a check-in.
    let worker = Worker::new(
        Arc::clone(&client),
        ctx,
        WorkerConfig {
            claim_wait: Duration::ZERO,
            ..config()
        },
        Arc::new(ByReport::new()),
    );
    let stop = CancellationToken::new();
    let running = tokio::spawn(worker.run(stop.clone()));

    tokio::time::sleep(Duration::from_millis(500)).await;
    stop.cancel();
    running
        .await
        .expect("the worker ends")
        .expect("no claim was refused for good");

    // Without the advice it would have claimed thousands of times.
    let load = claims.load();
    assert!(
        load.requests <= 2,
        "{} claims in half a second",
        load.requests
    );
    assert_eq!(load.rounds, 0);
}

/// A worker that runs one task at a time: a place it loses shows at once.
fn one_at_a_time() -> WorkerConfig {
    WorkerConfig {
        concurrency: 1,
        ..config()
    }
}

#[tokio::test]
async fn a_handler_that_panics_fails_its_attempt_and_keeps_the_worker_whole() {
    let (client, ctx) = client().await;
    let panicking = create(&client, &ctx, "panic").await;
    let started = start_with(&client, &ctx, one_at_a_time());

    // The panic is reported as a failure that may be tried again: the task
    // does not stay `running` until its execution timeout.
    let task = until(&client, &ctx, panicking, |task| {
        task.retry_count == 1 || task.state.is_terminal()
    })
    .await;
    assert_eq!(task.retry_count, 1, "{:?}", task.state);
    assert!(task.assignment.is_none());
    let events = client
        .list_events(&ctx, panicking, sdk::PageRequest::default())
        .await
        .expect("the history");
    let history = format!("{:?}", events.items);
    assert!(history.contains("HANDLER_DROPPED"), "{history}");
    assert_eq!(task.state, TaskState::Scheduled);

    // The only place of the worker is free again: it runs the next task.
    let next = create(&client, &ctx, "b").await;
    let task = until(&client, &ctx, next, |task| task.state.is_terminal()).await;
    assert_eq!(task.state, TaskState::Completed);

    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

#[tokio::test]
async fn an_end_that_is_not_reported_at_first_is_reported_again() {
    let (inner, ctx) = client().await;
    let engine = Arc::new(FailingStarts::over(inner));
    // Two completes fail with an error that may pass.
    engine.completes_left.store(2, Ordering::SeqCst);
    let client: Arc<dyn TaskEngineApi> = engine.clone();
    let id = create(&client, &ctx, "a").await;
    let started = start_with(&client, &ctx, one_at_a_time());

    let task = until(&client, &ctx, id, |task| task.state.is_terminal()).await;
    assert_eq!(task.state, TaskState::Completed);
    assert_eq!(engine.completes.load(Ordering::SeqCst), 3);
    // The handler ran once: its result was sent again, not made again.
    assert_eq!(started.handler.runs.load(Ordering::SeqCst), 1);

    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

#[tokio::test]
async fn a_result_the_engine_refuses_fails_the_attempt() {
    let (inner, ctx) = client().await;
    let engine = Arc::new(FailingStarts::over(inner));
    engine.refuses_results.store(true, Ordering::SeqCst);
    let client: Arc<dyn TaskEngineApi> = engine.clone();
    let id = create(&client, &ctx, "a").await;
    let started = start_with(&client, &ctx, one_at_a_time());

    // The task does not stay `running` under the live session of the
    // worker: the attempt is failed, and the retry rule decides the rest.
    let task = until(&client, &ctx, id, |task| {
        task.retry_count >= 1 || task.state.is_terminal()
    })
    .await;
    assert_ne!(task.state, TaskState::Running);
    let events = client
        .list_events(&ctx, id, sdk::PageRequest::default())
        .await
        .expect("the history");
    let history = format!("{:?}", events.items);
    assert!(history.contains("HANDLER_DROPPED"), "{history}");

    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

#[tokio::test]
async fn a_worker_with_more_leases_than_one_heartbeat_takes_keeps_them_all() {
    // The engine takes one lease in a heartbeat; the worker holds three.
    let limits = crate::config::TaskEngineConfig {
        heartbeat_batch_max: 1,
        ..crate::config::TaskEngineConfig::default()
    };
    let engine = crate::test_support::engine::engine_with(limits).await;
    let client: Arc<dyn TaskEngineApi> = Arc::new(LocalClient::new(
        Arc::new(engine.tasks),
        Arc::new(engine.claims),
        Arc::new(engine.work),
        Arc::new(engine.queues),
    ));
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let mut ids = Vec::new();
    for report in ["until-cancel", "until-cancel-2", "until-cancel-3"] {
        let task =
            NewTask::new(EXPORT_TYPE, json!({"report_id": "until-cancel"})).idempotency_key(report);
        ids.push(
            client
                .create_task(&ctx, task)
                .await
                .expect("created")
                .task()
                .id,
        );
    }
    let started = start_with(
        &client,
        &ctx,
        WorkerConfig {
            concurrency: 3,
            heartbeat_batch: 1,
            ..config()
        },
    );
    for id in &ids {
        until(&client, &ctx, *id, |task| task.state == TaskState::Running).await;
    }
    // Many heartbeats later the worker still has every task: none of its
    // heartbeats was refused for its length.
    tokio::time::sleep(Duration::from_millis(400)).await;
    for id in &ids {
        let task = client.get_task(&ctx, *id).await.expect("read");
        assert_eq!(task.state, TaskState::Running);
    }
    // And what the engine says about a lease reaches its handler, in
    // whichever heartbeat the lease was sent.
    for id in &ids {
        let request = CancelRequest {
            mode: CancelMode::Requested,
            reason: None,
        };
        client.cancel_task(&ctx, *id, request).await.expect("asked");
    }
    for id in &ids {
        let task = until(&client, &ctx, *id, |task| task.state.is_terminal()).await;
        assert_eq!(task.state, TaskState::Cancelled);
    }
    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

/// Three tasks that run until they are cancelled, held by a worker that
/// sends one lease in a heartbeat, on an engine whose heartbeats fail as
/// `beats` says.
async fn three_held_with(
    beats: u32,
) -> (
    Arc<FailingStarts>,
    Arc<dyn TaskEngineApi>,
    SecurityContext,
    Vec<Uuid>,
    Started,
) {
    let (inner, ctx) = client().await;
    let engine = Arc::new(FailingStarts::over(inner));
    let client: Arc<dyn TaskEngineApi> = engine.clone();
    let mut ids = Vec::new();
    for report in ["until-cancel", "until-cancel-2", "until-cancel-3"] {
        let task =
            NewTask::new(EXPORT_TYPE, json!({"report_id": "until-cancel"})).idempotency_key(report);
        ids.push(
            client
                .create_task(&ctx, task)
                .await
                .expect("created")
                .task()
                .id,
        );
    }
    let started = start_with(
        &client,
        &ctx,
        WorkerConfig {
            concurrency: 3,
            heartbeat_batch: 1,
            ..config()
        },
    );
    for id in &ids {
        until(&client, &ctx, *id, |task| task.state == TaskState::Running).await;
    }
    engine.beats.store(beats, Ordering::SeqCst);
    (engine, client, ctx, ids, started)
}

#[tokio::test]
async fn a_heartbeat_of_which_one_part_fails_is_not_a_missed_heartbeat() {
    let (engine, client, ctx, ids, started) = three_held_with(BEATS_FAIL_AFTER_THE_FIRST).await;

    // Eight beats, and in each of them a part failed. The first part got
    // through and renewed the session, which keeps every lease: the
    // worker must not take its tasks for lost.
    tokio::time::sleep(Duration::from_millis(400)).await;
    for id in &ids {
        let task = client.get_task(&ctx, *id).await.expect("read");
        assert_eq!(task.state, TaskState::Running, "the handler went on");
    }
    // A failed part does not end the beat: the parts after it were sent.
    // With three leases that is two failures a beat.
    assert!(
        engine.beats_failed.load(Ordering::SeqCst) >= 8,
        "parts failed {} times",
        engine.beats_failed.load(Ordering::SeqCst)
    );

    // The engine answers again: what it says about a lease that was in a
    // failed part reaches its handler.
    engine.beats.store(BEATS_PASS, Ordering::SeqCst);
    for id in &ids {
        let request = CancelRequest {
            mode: CancelMode::Requested,
            reason: None,
        };
        client.cancel_task(&ctx, *id, request).await.expect("asked");
    }
    for id in &ids {
        let task = until(&client, &ctx, *id, |task| task.state.is_terminal()).await;
        assert_eq!(task.state, TaskState::Cancelled);
    }
    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

#[tokio::test]
async fn heartbeats_that_fail_do_not_stop_the_handlers_while_the_session_lives() {
    let (engine, client, ctx, ids, started) = three_held_with(BEATS_FAIL).await;

    // Eight beats, and none gets through. The session has a lease of 30
    // seconds at the engine, so nobody else can have the tasks: the
    // handlers go on.
    tokio::time::sleep(Duration::from_millis(400)).await;
    // The first part of a beat failed, so the engine is taken to be away
    // and the other two parts are not sent into the same failure.
    let failed = engine.beats_failed.load(Ordering::SeqCst);
    assert!(
        (3..=10).contains(&failed),
        "heartbeats failed {failed} times"
    );
    assert_eq!(engine.releases.load(Ordering::SeqCst), 0);

    // The engine answers again: every handler is still there to hear it.
    engine.beats.store(BEATS_PASS, Ordering::SeqCst);
    for id in &ids {
        let request = CancelRequest {
            mode: CancelMode::Requested,
            reason: None,
        };
        client.cancel_task(&ctx, *id, request).await.expect("asked");
    }
    for id in &ids {
        let task = until(&client, &ctx, *id, |task| task.state.is_terminal()).await;
        assert_eq!(task.state, TaskState::Cancelled);
    }
    assert_eq!(started.handler.runs.load(Ordering::SeqCst), 3);
    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

/// One task whose handler never ends, run by a worker with one place on an
/// engine that asks for a heartbeat every 100 ms: the worker takes the
/// lease of its session to be 300 ms. The real session lives for 30
/// seconds. With an own interval of 50 ms the worker sends six heartbeats
/// in that time, so a test that is held up for a moment does not run out
/// of it.
async fn one_stuck_with(
    own_interval: Duration,
) -> (
    Arc<FailingStarts>,
    Arc<dyn TaskEngineApi>,
    SecurityContext,
    Uuid,
    Started,
) {
    one_with("stuck", 1, own_interval, 100).await
}

async fn one_with(
    report: &str,
    concurrency: u32,
    own_interval: Duration,
    asks_for_ms: u64,
) -> (
    Arc<FailingStarts>,
    Arc<dyn TaskEngineApi>,
    SecurityContext,
    Uuid,
    Started,
) {
    let (inner, ctx) = client().await;
    let engine = Arc::new(FailingStarts::over(inner));
    engine.asks_for_ms.store(asks_for_ms, Ordering::SeqCst);
    let client: Arc<dyn TaskEngineApi> = engine.clone();
    let id = create(&client, &ctx, report).await;
    let started = start_with(
        &client,
        &ctx,
        WorkerConfig {
            concurrency,
            heartbeat_interval: own_interval,
            ..config()
        },
    );
    until(&client, &ctx, id, |task| task.state == TaskState::Running).await;
    (engine, client, ctx, id, started)
}

/// Waits until the handler ran this often.
async fn until_runs(started: &Started, runs: u32) {
    for _ in 0..300 {
        if started.handler.runs.load(Ordering::SeqCst) >= runs {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "the handler ran {} times, not {runs}",
        started.handler.runs.load(Ordering::SeqCst)
    );
}

#[tokio::test]
async fn a_task_whose_handler_the_worker_stopped_is_given_back_until_the_engine_has_it() {
    let (engine, client, ctx, id, started) = one_stuck_with(Duration::from_millis(50)).await;

    // The engine is away: no heartbeat and no release gets through.
    engine.releases_fail.store(true, Ordering::SeqCst);
    engine.beats.store(BEATS_FAIL, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(900)).await;
    // The time of the session ran out on the clock of the worker, so it
    // stopped the handler and tried to give the task back.
    assert!(
        engine.releases.load(Ordering::SeqCst) >= 1,
        "the worker did not try to give the task back"
    );
    // The engine heard nothing: for it the session lives and the task
    // runs. A worker that dropped the task here would leave it so until
    // the execution timeout ends it for good.
    let task = client.get_task(&ctx, id).await.expect("read");
    assert_eq!(task.state, TaskState::Running);
    assert_eq!(started.handler.runs.load(Ordering::SeqCst), 1);

    // The engine takes a release again, and still no heartbeat: the
    // worker goes on until the task is back in its queue. It is claimed
    // and run again.
    engine.releases_fail.store(false, Ordering::SeqCst);
    until_runs(&started, 2).await;
    let events = client
        .list_events(&ctx, id, sdk::PageRequest::default())
        .await
        .expect("the history");
    let history = format!("{:?}", events.items);
    assert!(history.contains("lost touch with the engine"), "{history}");

    engine.beats.store(BEATS_PASS, Ordering::SeqCst);
    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

#[tokio::test]
async fn the_time_of_a_session_runs_out_while_a_heartbeat_is_on_its_way() {
    let (engine, _client, _ctx, _id, started) = one_stuck_with(Duration::from_millis(50)).await;

    // The next heartbeat never comes back. The worker does not wait for
    // it: when the time of the session is over, it stops the handler and
    // gives the task back, which the engine takes. The task runs again.
    engine.beats.store(BEATS_HANG, Ordering::SeqCst);
    until_runs(&started, 2).await;
    assert!(engine.releases.load(Ordering::SeqCst) >= 1);

    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

#[tokio::test]
async fn a_worker_beats_as_often_as_the_engine_asks_whatever_its_config_says() {
    // The config asks for a heartbeat every ten seconds; the engine for
    // one every 200 ms.
    let (engine, client, ctx, id, started) =
        one_with("until-cancel", 1, Duration::from_secs(10), 200).await;

    let before = engine.beats_sent.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let sent = engine.beats_sent.load(Ordering::SeqCst) - before;
    assert!((4..=9).contains(&sent), "{sent} heartbeats in 1500 ms");
    // None of them was late: the worker did not take its lease for lost.
    assert_eq!(engine.releases.load(Ordering::SeqCst), 0);

    // And the handler hears a cancel through them.
    let request = CancelRequest {
        mode: CancelMode::Requested,
        reason: None,
    };
    client.cancel_task(&ctx, id, request).await.expect("asked");
    let task = until(&client, &ctx, id, |task| task.state.is_terminal()).await;
    assert_eq!(task.state, TaskState::Cancelled);
    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

#[tokio::test]
async fn a_worker_whose_session_the_engine_does_not_know_stops_its_handlers_and_opens_a_new_one() {
    // The engine asks for a heartbeat every ten seconds, so the time of
    // the session does not run out in this test: only the answer of the
    // engine can stop the handler.
    let (engine, _client, _ctx, _id, started) =
        one_with("stuck", 1, Duration::from_millis(50), 0).await;

    engine.beats.store(BEATS_GONE, Ordering::SeqCst);
    // The handler is stopped at the first such answer and the task is
    // given back; the worker claims it again.
    until_runs(&started, 2).await;
    engine.beats.store(BEATS_PASS, Ordering::SeqCst);
    // No claim named the session the engine does not know: the worker
    // dropped it, and the claim after it opened a new one.
    let sessions = engine.claim_sessions();
    assert!(sessions.len() >= 2, "{sessions:?}");
    assert!(sessions.iter().all(Option::is_none), "{sessions:?}");

    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

#[tokio::test]
async fn the_tasks_of_a_session_the_engine_replaced_are_stopped_and_given_back() {
    // Two places, and a heartbeat every ten seconds: none comes in this
    // test.
    let (engine, client, ctx, _id, started) =
        one_with("stuck", 2, Duration::from_secs(10), 0).await;

    // The next claim is answered in a new session, as the engine does when
    // the session the worker named is over.
    engine.forgets_sessions.store(true, Ordering::SeqCst);
    // The claim that waits at the engine now still names the old session;
    // the task must not go to that one.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let second = NewTask::new(EXPORT_TYPE, json!({"report_id": "stuck"})).idempotency_key("second");
    client.create_task(&ctx, second).await.expect("created");

    // The handler of the first task is stopped though no heartbeat said
    // so, and its task is given back: it runs a second time, which is the
    // third run of the handler.
    until_runs(&started, 3).await;
    // The second task is in the new session: its handler goes on.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(started.handler.runs.load(Ordering::SeqCst), 3);
    assert_eq!(engine.releases.load(Ordering::SeqCst), 1);

    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

#[tokio::test]
async fn a_heartbeat_that_hangs_for_a_session_the_worker_left_does_not_keep_the_new_one_waiting() {
    let (engine, client, ctx, _id, started) =
        one_with("stuck", 2, Duration::from_millis(50), 0).await;

    // A heartbeat of the first session is on its way and stays there, as
    // a call does that the client sends again and again.
    engine.beats.store(BEATS_HANG_FOR_ONE, Ordering::SeqCst);
    let sent = engine.beats_sent.load(Ordering::SeqCst);
    for _ in 0..200 {
        if engine.beats_sent.load(Ordering::SeqCst) > sent {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(engine.beats_sent.load(Ordering::SeqCst) > sent);

    // Meanwhile the engine opens a new session for a second task. The
    // first task is given back and claimed again, in the new session.
    engine.forgets_sessions.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let second = NewTask::new(EXPORT_TYPE, json!({"report_id": "stuck"})).idempotency_key("second");
    client.create_task(&ctx, second).await.expect("created");
    until_runs(&started, 3).await;

    // The new session gets its heartbeats: the worker does not wait for
    // the call of the session it left. A worker that did would send none,
    // and would not see the time of the new session run out either.
    for _ in 0..200 {
        if engine.beats_of_others.load(Ordering::SeqCst) >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let of_the_new = engine.beats_of_others.load(Ordering::SeqCst);
    assert!(
        of_the_new >= 3,
        "{of_the_new} heartbeats of the new session"
    );
    // Both handlers go on, and nothing more was given back.
    assert_eq!(started.handler.runs.load(Ordering::SeqCst), 3);
    assert_eq!(engine.releases.load(Ordering::SeqCst), 1);

    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

#[tokio::test]
async fn a_handler_whose_call_is_refused_for_a_lost_lease_is_told_at_once() {
    // A heartbeat every ten seconds: none comes in this test.
    let (engine, client, ctx, id, started) =
        one_with("ask-progress", 1, Duration::from_secs(10), 0).await;

    // The task is taken from the worker behind its back.
    let lease = engine.last_started();
    client
        .release_task(&ctx, lease, ReleaseRequest::default())
        .await
        .expect("released");
    let task = client.get_task(&ctx, id).await.expect("read");
    assert_eq!(task.state, TaskState::Queued);

    // The handler reports progress and is refused. `lost` of its lease
    // has fired when the call returns, not at the next heartbeat.
    started.handler.go.notify_one();
    for _ in 0..200 {
        if !started.handler.seen().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(started.handler.seen(), ["refused=true lost=true"]);

    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

#[tokio::test]
async fn the_end_of_an_older_attempt_does_not_take_the_place_of_a_newer_one() {
    // The worker has two places. The first attempt gives the task back,
    // and the answer of the engine to that is late: the worker claims the
    // task again and runs it before the first attempt is over here.
    let (inner, ctx) = client().await;
    let engine = Arc::new(FailingStarts::over(inner));
    engine.release_answer_late_ms.store(300, Ordering::SeqCst);
    let client: Arc<dyn TaskEngineApi> = engine.clone();
    let id = create(&client, &ctx, "again").await;
    let started = start(&client, &ctx);
    until_runs(&started, 2).await;
    until(&client, &ctx, id, |task| task.state == TaskState::Running).await;
    // The first attempt is over now.
    tokio::time::sleep(Duration::from_millis(500)).await;

    // The second attempt is still among the tasks the worker holds: its
    // lease is in the heartbeat, so the handler hears a cancel.
    let request = CancelRequest {
        mode: CancelMode::Requested,
        reason: None,
    };
    client.cancel_task(&ctx, id, request).await.expect("asked");
    let task = until(&client, &ctx, id, |task| task.state.is_terminal()).await;
    assert_eq!(task.state, TaskState::Cancelled);
    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

#[tokio::test]
async fn an_attempt_whose_task_the_worker_claims_again_is_stopped() {
    // Two places, and a heartbeat every ten seconds: none comes in this
    // test, so no heartbeat tells the handler.
    let (engine, client, ctx, _id, started) =
        one_with("hear-lost", 2, Duration::from_secs(10), 0).await;

    // The task goes back to its queue behind the back of the worker, as
    // when its session ended. The worker claims it again.
    let lease = engine.last_started();
    client
        .release_task(&ctx, lease, ReleaseRequest::default())
        .await
        .expect("released");
    until_runs(&started, 2).await;

    // The first handler never ends on its own. It was stopped, and its
    // lease said why.
    for _ in 0..200 {
        if !started.handler.seen().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(started.handler.seen(), ["stopped lost=true"]);

    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

#[tokio::test]
async fn a_worker_whose_run_is_dropped_sends_no_more_heartbeats() {
    let (engine, _client, _ctx, _id, started) =
        one_with("stuck", 1, Duration::from_millis(50), 0).await;
    for _ in 0..200 {
        if engine.beats_sent.load(Ordering::SeqCst) >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(engine.beats_sent.load(Ordering::SeqCst) >= 2);

    // The host drops `run`, as the lifecycle does after its stop timeout.
    started.worker.abort();
    assert!(started.worker.await.expect_err("aborted").is_cancelled());
    // Nothing keeps the session of the dropped handlers alive.
    let sent = engine.beats_sent.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(engine.beats_sent.load(Ordering::SeqCst), sent);
}

#[tokio::test]
async fn a_heartbeat_that_panics_ends_the_worker_and_does_not_leave_it_without_heartbeats() {
    let (engine, _client, _ctx, _id, started) =
        one_with("stuck", 1, Duration::from_millis(50), 0).await;

    engine.beats.store(BEATS_PANIC, Ordering::SeqCst);
    let ended = tokio::time::timeout(Duration::from_secs(5), started.worker)
        .await
        .expect("the worker ends");
    assert!(ended.expect_err("a panic").is_panic());
}

#[tokio::test]
async fn a_worker_with_a_config_it_cannot_run_with_still_does_its_tasks() {
    let (client, ctx) = client().await;
    let id = create(&client, &ctx, "a").await;
    let started = start_with(
        &client,
        &ctx,
        WorkerConfig {
            // No place for a task, and no time between two heartbeats.
            concurrency: 0,
            heartbeat_interval: Duration::ZERO,
            ..config()
        },
    );
    let task = until(&client, &ctx, id, |task| task.state.is_terminal()).await;
    assert_eq!(task.state, TaskState::Completed);
    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

#[tokio::test]
async fn a_worker_whose_claims_can_never_work_ends_with_the_error() {
    let (inner, ctx) = client().await;
    let engine = Arc::new(FailingStarts::over(inner));
    let client: Arc<dyn TaskEngineApi> = engine.clone();
    // The engine takes no worker id with a space in it, and the id is the
    // same in every claim of this worker.
    let worker = Worker::new(
        client,
        ctx,
        WorkerConfig {
            ..WorkerConfig::new(vec![DEFAULT_QUEUE.to_owned()], "worker 1")
        },
        Arc::new(ByReport::new()),
    );
    let stop = CancellationToken::new();

    let ended = tokio::time::timeout(Duration::from_secs(5), worker.run(stop))
        .await
        .expect("the worker ends by itself: nobody stopped it");

    let error = ended.expect_err("the worker says why it ended");
    assert!(
        matches!(
            error,
            task_engine_sdk::TaskEngineError::InvalidArgument { .. }
        ),
        "{error:?}"
    );
    // It did not go on asking.
    assert_eq!(engine.claims_sent.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_worker_whose_claims_are_denied_waits_longer_each_time_and_goes_on() {
    let (inner, ctx) = client().await;
    let engine = Arc::new(FailingStarts::over(inner));
    engine.claims_denied.store(2, Ordering::SeqCst);
    let client: Arc<dyn TaskEngineApi> = engine.clone();
    let id = create(&client, &ctx, "ok").await;

    let begun = std::time::Instant::now();
    let started = start(&client, &ctx);
    // A policy can come later: the worker does not end, and does the task
    // as soon as its claim is let through.
    let task = until(&client, &ctx, id, |task| task.state.is_terminal()).await;
    assert_eq!(task.state, TaskState::Completed);
    assert_eq!(engine.claims_denied.load(Ordering::SeqCst), 0);
    // It waited about one second after the first refusal and about two
    // after the second, each a fifth more or less: 2.4 seconds at least.
    // A fixed wait of one second would make two.
    let took = begun.elapsed();
    assert!(took >= Duration::from_millis(2_350), "{took:?}");
    assert!(took <= Duration::from_secs(6), "{took:?}");

    // A claim that worked ends the row of failures: the next refusal is
    // waited out for about one second again, not for four.
    engine.claims_denied.store(1, Ordering::SeqCst);
    for _ in 0..500 {
        if engine.claims_denied.load(Ordering::SeqCst) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(engine.claims_denied.load(Ordering::SeqCst), 0);
    let refused = std::time::Instant::now();
    let next = create(&client, &ctx, "ok-2").await;
    let task = until(&client, &ctx, next, |task| task.state.is_terminal()).await;
    assert_eq!(task.state, TaskState::Completed);
    assert!(
        refused.elapsed() <= Duration::from_secs(3),
        "{:?}",
        refused.elapsed()
    );

    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

#[tokio::test]
async fn an_engine_that_answers_at_once_with_nothing_is_not_asked_without_a_pause() {
    let (inner, ctx) = client().await;
    let engine = Arc::new(FailingStarts::over(inner));
    // No task, no wait at the engine and no word on when to come back: an
    // engine set to give no advice does this for a claim it cannot park.
    engine.claims_empty.store(true, Ordering::SeqCst);
    let client: Arc<dyn TaskEngineApi> = engine.clone();
    let started = start_with(
        &client,
        &ctx,
        WorkerConfig {
            claim_wait: Duration::from_secs(20),
            ..config()
        },
    );

    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let sent = engine.claims_sent.load(Ordering::SeqCst);
    // One turn of the loop takes about a second. Without the pause the
    // worker would have asked many thousand times.
    assert!((1..=3).contains(&sent), "{sent} claims in 1.5 seconds");

    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

#[tokio::test]
async fn a_worker_stays_away_for_as_long_as_an_engine_that_sheds_its_claim_asks() {
    let (inner, ctx) = client().await;
    let engine = Arc::new(FailingStarts::over(inner));
    // The first claim is shed: come back in two seconds.
    engine.claim_shed_secs.store(2, Ordering::SeqCst);
    let client: Arc<dyn TaskEngineApi> = engine.clone();
    let id = create(&client, &ctx, "ok").await;

    let begun = std::time::Instant::now();
    let started = start(&client, &ctx);
    let task = until(&client, &ctx, id, |task| task.state.is_terminal()).await;
    assert_eq!(task.state, TaskState::Completed);
    // Its own wait after one failure is about one second. The engine
    // asked for two, and that counts.
    let took = begun.elapsed();
    assert!(took >= Duration::from_millis(1_950), "{took:?}");
    assert!(took <= Duration::from_secs(4), "{took:?}");

    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

#[tokio::test]
async fn a_worker_goes_on_asking_for_a_queue_the_engine_does_not_know_yet() {
    let (inner, ctx) = client().await;
    let engine = Arc::new(FailingStarts::over(inner));
    let client: Arc<dyn TaskEngineApi> = engine.clone();
    // A queue can be registered after the worker started: this refusal
    // can pass, so it must not leave the gear with no worker for good.
    let started = start_with(
        &client,
        &ctx,
        WorkerConfig {
            ..WorkerConfig::new(vec!["no-such-queue".to_owned()], "worker-1")
        },
    );

    tokio::time::sleep(Duration::from_millis(1_600)).await;
    // The second claim came about a second after the first, the third
    // comes about two seconds after that.
    let sent = engine.claims_sent.load(Ordering::SeqCst);
    assert_eq!(sent, 2, "{sent} claims in 1.6 seconds");
    assert!(!started.worker.is_finished());

    started.stop.cancel();
    // `start_with` panics in the task of the worker if `run` gave an error.
    started
        .worker
        .await
        .expect("the worker stops with no error");
}

#[tokio::test]
async fn a_worker_at_a_concurrency_limit_comes_back_soon_and_not_later_each_time() {
    let (inner, ctx) = client().await;
    let engine = Arc::new(FailingStarts::over(inner));
    // Four claims in a row find only tasks that a limit holds back.
    engine.claims_at_limit.store(4, Ordering::SeqCst);
    let client: Arc<dyn TaskEngineApi> = engine.clone();
    let id = create(&client, &ctx, "ok").await;

    let begun = std::time::Instant::now();
    let started = start(&client, &ctx);
    let task = until(&client, &ctx, id, |task| task.state.is_terminal()).await;
    assert_eq!(task.state, TaskState::Completed);
    assert_eq!(engine.claims_at_limit.load(Ordering::SeqCst), 0);
    // A place can get free at any moment. Counted as failures, the four
    // answers would keep the worker away for 0.8, 1.6, 3.2 and 6.4
    // seconds at least; as claims that found nothing they cost one claim
    // wait of this worker each, a tenth of a second.
    let took = begun.elapsed();
    assert!(took <= Duration::from_secs(3), "{took:?}");
    // And not in a loop with no pause: advice of no time is no advice.
    assert!(took >= Duration::from_millis(300), "{took:?}");

    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}

#[tokio::test]
async fn a_worker_at_a_concurrency_limit_stays_away_for_as_long_as_the_engine_says() {
    let (inner, ctx) = client().await;
    let engine = Arc::new(FailingStarts::over(inner));
    engine.claims_at_limit.store(1, Ordering::SeqCst);
    engine.limit_advice_secs.store(1, Ordering::SeqCst);
    let client: Arc<dyn TaskEngineApi> = engine.clone();
    let id = create(&client, &ctx, "ok").await;

    let begun = std::time::Instant::now();
    let started = start(&client, &ctx);
    let task = until(&client, &ctx, id, |task| task.state.is_terminal()).await;
    assert_eq!(task.state, TaskState::Completed);
    // Its own pace would be a tenth of a second.
    let took = begun.elapsed();
    assert!(took >= Duration::from_millis(950), "{took:?}");

    started.stop.cancel();
    started.worker.await.expect("the worker stops");
}
