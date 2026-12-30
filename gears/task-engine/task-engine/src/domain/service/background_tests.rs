use serde_json::json;
use task_engine_sdk::gts::DEFAULT_QUEUE;
use task_engine_sdk::{
    BackoffKind, Claim, ClaimRequest, NewTask, PageRequest, Reason, RetryPolicy, Task,
    TaskEngineError, TaskEventType, TaskResult, TaskResultCode, TaskState,
};
use toolkit_security::SecurityContext;

use super::*;
use crate::test_support::ctx_of;
use crate::test_support::engine::{EXPORT_TYPE, Engine, engine, engine_with};
use crate::test_support::queues::{LIMITED, seed};

fn tenant_user() -> SecurityContext {
    ctx_of(Uuid::new_v4(), Uuid::new_v4())
}

fn new_task(key: &str) -> NewTask {
    NewTask::new(EXPORT_TYPE, json!({"report_id": key})).idempotency_key(key)
}

/// A policy that puts a task back at once after a lost worker.
fn no_backoff(max_retries: u32) -> RetryPolicy {
    RetryPolicy {
        max_retries,
        backoff: BackoffKind::Fixed,
        base_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
        jitter: false,
    }
}

async fn create(engine: &Engine, ctx: &SecurityContext, task: NewTask) -> Task {
    engine
        .tasks
        .create(ctx, task)
        .await
        .expect("created")
        .task()
        .clone()
}

async fn claim(engine: &Engine, ctx: &SecurityContext, queue: &str) -> Vec<Claim> {
    let request = ClaimRequest {
        queues: vec![queue.to_owned()],
        max_tasks: 10,
        wait: Duration::ZERO,
        worker_id: "worker-1".to_owned(),
        domain: None,
        session_id: None,
    };
    engine
        .claims
        .claim(ctx, request)
        .await
        .expect("claimed")
        .claims
}

async fn read(engine: &Engine, ctx: &SecurityContext, task_id: Uuid) -> Task {
    engine.tasks.get(ctx, task_id).await.expect("read")
}

async fn event_types(engine: &Engine, ctx: &SecurityContext, task_id: Uuid) -> Vec<TaskEventType> {
    let page = PageRequest {
        cursor: None,
        limit: None,
    };
    let history = engine
        .tasks
        .events(ctx, task_id, page)
        .await
        .expect("history");
    history.items.iter().map(|event| event.event_type).collect()
}

fn later(secs: i64) -> OffsetDateTime {
    OffsetDateTime::now_utc() + time::Duration::seconds(secs)
}

async fn tick(engine: &Engine, at: OffsetDateTime) -> TickReport {
    engine.background.tick(at).await.expect("a round")
}

fn done() -> TaskResult {
    TaskResult {
        code: TaskResultCode::Success,
        output: None,
        error: None,
        warnings: Vec::new(),
    }
}

#[tokio::test]
async fn a_scheduled_task_is_queued_when_its_time_comes() {
    let engine = engine().await;
    let ctx = tenant_user();
    let mut task = new_task("a");
    task.run_after = Some(later(600));
    let task = create(&engine, &ctx, task).await;
    assert_eq!(task.state, TaskState::Scheduled);

    // Before its time nothing happens, and no worker gets it.
    assert_eq!(tick(&engine, later(60)).await, TickReport::default());
    assert!(claim(&engine, &ctx, DEFAULT_QUEUE).await.is_empty());

    let report = tick(&engine, later(601)).await;
    assert_eq!((report.timers_fired, report.made_ready), (1, 1));
    assert_eq!(read(&engine, &ctx, task.id).await.state, TaskState::Queued);
    assert_eq!(
        event_types(&engine, &ctx, task.id).await,
        vec![TaskEventType::TaskCreated, TaskEventType::TaskQueued]
    );
    // The timer is gone: another round does nothing.
    assert_eq!(tick(&engine, later(700)).await, TickReport::default());
    let claimed = claim(&engine, &ctx, DEFAULT_QUEUE).await;
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].lease.attempt, 1);
}

#[tokio::test]
async fn a_task_nobody_claims_times_out_of_its_queue() {
    let mut config = TaskEngineConfig::default();
    config.queue_depth.tenant_max_queue_depth = 1;
    let engine = engine_with(config).await;
    let ctx = tenant_user();
    let mut waiting = new_task("a");
    waiting.timeouts.queue = Some(Duration::from_secs(120));
    let waiting = create(&engine, &ctx, waiting).await;

    assert_eq!(tick(&engine, later(60)).await.timers_fired, 0);
    let report = tick(&engine, later(121)).await;
    assert_eq!(report.timers_fired, 1);
    let ended = read(&engine, &ctx, waiting.id).await;
    assert_eq!(ended.state, TaskState::Failed);
    assert_eq!(
        ended.result.map(|result| result.code),
        Some(TaskResultCode::TimedOut)
    );
    assert_eq!(
        event_types(&engine, &ctx, waiting.id).await,
        vec![
            TaskEventType::TaskCreated,
            TaskEventType::TaskTimedOut,
            TaskEventType::TaskFailed
        ]
    );
    // Its place in the queue is free again.
    create(&engine, &ctx, new_task("b")).await;

    // A task that was claimed in time has no queue timeout any more.
    let mut in_time = new_task("c");
    in_time.timeouts.queue = Some(Duration::from_secs(120));
    assert!(
        engine.tasks.create(&ctx, in_time).await.is_err(),
        "the queue is full"
    );
    let claimed = claim(&engine, &ctx, DEFAULT_QUEUE).await;
    assert_eq!(claimed.len(), 1);
    assert_eq!(tick(&engine, later(20)).await.timers_fired, 0);
}

#[tokio::test]
async fn the_lifetime_timeout_ends_a_task_wherever_it_is() {
    let engine = engine().await;
    seed(&engine.registry);
    let ctx = tenant_user();
    let mut task = new_task("a").queue(LIMITED);
    task.timeouts.lifetime = Some(Duration::from_mins(15));
    let task = create(&engine, &ctx, task).await;
    create(&engine, &ctx, new_task("b").queue(LIMITED)).await;
    create(&engine, &ctx, new_task("c").queue(LIMITED)).await;
    // LIMITED runs two tasks of a tenant at once: "a" and "b" run, "c" waits.
    let mut claimed = claim(&engine, &ctx, LIMITED).await;
    assert_eq!(claimed.len(), 2);
    let running = claimed.remove(0);
    assert_eq!(running.task.id, task.id);
    engine
        .work
        .start(&ctx, &running.lease)
        .await
        .expect("started");
    let domain = running.lease.domain.clone();
    let session = running.lease.session_id;

    // The worker is alive, and still the task ends when its life is over.
    for minute in 1..=15 {
        engine
            .work
            .heartbeat(&ctx, &domain, session, &[&running.lease])
            .await
            .unwrap_or_else(|error| panic!("alive in minute {minute}: {error:?}"));
        if minute < 15 {
            assert_eq!(tick(&engine, later(0)).await, TickReport::default());
        }
    }
    // Only the lifetime timer is due; the session was renewed just now.
    let now = OffsetDateTime::now_utc();
    let report = engine
        .background
        .fire_due_timers_only(now + time::Duration::seconds(901))
        .await;
    assert_eq!(report.timers_fired, 1);
    let ended = read(&engine, &ctx, task.id).await;
    assert_eq!(ended.state, TaskState::Failed);
    assert_eq!(
        ended.result.map(|result| result.code),
        Some(TaskResultCode::TimedOut)
    );
    // The worker learns it at its next write, and the slot is free for "c".
    let error = engine
        .work
        .complete(&ctx, &running.lease, done())
        .await
        .expect_err("ended");
    assert_eq!(
        Reason::of(&TaskEngineError::from(error)),
        Some(Reason::LeaseLost)
    );
    assert_eq!(claim(&engine, &ctx, LIMITED).await.len(), 1);
}

#[tokio::test]
async fn the_tasks_of_a_silent_worker_run_again() {
    let engine = engine().await;
    let ctx = tenant_user();
    let mut task = new_task("a");
    task.retry_policy = Some(no_backoff(0));
    let task = create(&engine, &ctx, task).await;
    let mut claimed = claim(&engine, &ctx, DEFAULT_QUEUE).await;
    let first = claimed.remove(0);
    engine
        .work
        .start(&ctx, &first.lease)
        .await
        .expect("started");

    // While heartbeats could still come, nothing happens.
    assert_eq!(tick(&engine, later(5)).await, TickReport::default());
    // No heartbeat for longer than the lease: the session is expired and
    // its task goes back to the queue.
    let report = tick(&engine, later(120)).await;
    assert_eq!((report.sessions_expired, report.leases_ended), (1, 1));
    let back = read(&engine, &ctx, task.id).await;
    assert_eq!(back.state, TaskState::Queued);
    assert!(back.assignment.is_none());
    // The retry budget of the task's own failures is untouched.
    assert_eq!(back.retry_count, 0);

    // The lost worker can change nothing any more.
    let error = engine
        .work
        .complete(&ctx, &first.lease, done())
        .await
        .expect_err("lost");
    assert_eq!(
        Reason::of(&TaskEngineError::from(error)),
        Some(Reason::LeaseLost)
    );
    let error = engine
        .work
        .heartbeat(
            &ctx,
            &first.lease.domain,
            first.lease.session_id,
            &[&first.lease],
        )
        .await
        .expect_err("expired");
    assert_eq!(TaskEngineError::from(error).status_code(), 404);

    // The expired session is cleaned up once nothing depends on it.
    assert_eq!(tick(&engine, later(121)).await, TickReport::default());

    // The next worker starts a new attempt.
    let mut claimed = claim(&engine, &ctx, DEFAULT_QUEUE).await;
    let second = claimed.remove(0);
    assert_eq!(second.task.id, task.id);
    assert_eq!(second.lease.attempt, 2);
    assert!(second.lease.lease_epoch > first.lease.lease_epoch);
    engine
        .work
        .complete(&ctx, &second.lease, done())
        .await
        .expect("completed");
}

#[tokio::test]
async fn a_task_that_keeps_losing_its_worker_ends_as_timed_out() {
    let engine = engine().await;
    let ctx = tenant_user();
    // The type sets a budget of one requeue after a lost worker.
    let tight = "gts.cf.core.tasks.task.v1~acme.app.jobs.tight.v1~";
    engine.registry.seed(
        tight,
        crate::test_support::engine::task_type_document(
            tight,
            &json!({"type": "object"}),
            &json!({"retry_policy": {
                "max_retries": 0,
                "max_liveness_requeues": 1,
                "strategy": "fixed",
                "base_interval_secs": 0,
                "max_interval_secs": 0
            }}),
        ),
    );
    let task = NewTask::new(tight, json!({})).idempotency_key("a");
    let task = create(&engine, &ctx, task).await;

    claim(&engine, &ctx, DEFAULT_QUEUE).await;
    assert_eq!(tick(&engine, later(120)).await.leases_ended, 1);
    assert_eq!(read(&engine, &ctx, task.id).await.state, TaskState::Queued);
    // The second loss is one too many.
    assert_eq!(claim(&engine, &ctx, DEFAULT_QUEUE).await.len(), 1);
    assert_eq!(tick(&engine, later(240)).await.leases_ended, 1);
    let ended = read(&engine, &ctx, task.id).await;
    assert_eq!(ended.state, TaskState::Failed);
    assert_eq!(
        ended.result.map(|result| result.code),
        Some(TaskResultCode::TimedOut)
    );
    assert_eq!(
        event_types(&engine, &ctx, task.id).await.last(),
        Some(&TaskEventType::TaskFailed)
    );
}

#[tokio::test]
async fn a_run_past_its_execution_timeout_is_never_tried_again() {
    let engine = engine().await;
    let ctx = tenant_user();
    let mut task = new_task("a");
    task.timeouts.execution = Some(Duration::from_secs(40));
    task.retry_policy = Some(no_backoff(5));
    let task = create(&engine, &ctx, task).await;
    let mut claimed = claim(&engine, &ctx, DEFAULT_QUEUE).await;
    let lease = claimed.remove(0).lease;
    engine.work.start(&ctx, &lease).await.expect("started");

    // Far in the future both the session and the execution deadline have
    // passed. Whichever scan finds the task, it is the run that was too long.
    let report = tick(&engine, later(3_000)).await;
    assert_eq!(report.leases_ended, 1);
    let ended = read(&engine, &ctx, task.id).await;
    assert_eq!(ended.state, TaskState::Failed);
    assert_eq!(
        ended.result.map(|result| result.code),
        Some(TaskResultCode::TimedOut)
    );
    assert!(claim(&engine, &ctx, DEFAULT_QUEUE).await.is_empty());
}

#[tokio::test]
async fn a_task_that_is_not_started_in_time_is_offered_again() {
    let engine = engine().await;
    let ctx = tenant_user();
    let mut task = new_task("a");
    task.timeouts.assignment = Some(Duration::from_secs(10));
    task.retry_policy = Some(no_backoff(0));
    let task = create(&engine, &ctx, task).await;
    let mut claimed = claim(&engine, &ctx, DEFAULT_QUEUE).await;
    let lease = claimed.remove(0).lease;

    // The session is alive; only the assignment deadline has passed.
    let report = tick(&engine, later(11)).await;
    assert_eq!((report.sessions_expired, report.leases_ended), (0, 1));
    assert_eq!(read(&engine, &ctx, task.id).await.state, TaskState::Queued);
    let error = engine.work.start(&ctx, &lease).await.expect_err("too late");
    assert_eq!(
        Reason::of(&TaskEngineError::from(error)),
        Some(Reason::LeaseLost)
    );

    // A task that was started in time has no assignment deadline.
    let mut claimed = claim(&engine, &ctx, DEFAULT_QUEUE).await;
    let lease = claimed.remove(0).lease;
    engine.work.start(&ctx, &lease).await.expect("started");
    assert_eq!(tick(&engine, later(25)).await.leases_ended, 0);
}

#[tokio::test]
async fn a_missed_sla_is_reported_and_the_task_goes_on() {
    let engine = engine().await;
    let ctx = tenant_user();
    let mut task = new_task("a");
    task.sla_deadline = Some(later(300));
    let task = create(&engine, &ctx, task).await;

    assert_eq!(tick(&engine, later(301)).await.timers_fired, 1);
    assert_eq!(read(&engine, &ctx, task.id).await.state, TaskState::Queued);
    assert_eq!(
        event_types(&engine, &ctx, task.id).await,
        vec![TaskEventType::TaskCreated, TaskEventType::SlaBreached]
    );
    // Reported once.
    assert_eq!(tick(&engine, later(400)).await.timers_fired, 0);
    assert_eq!(claim(&engine, &ctx, DEFAULT_QUEUE).await.len(), 1);
}

/// A store whose cleanup stands still, as a cleanup with a long backlog
/// does for the rounds: the read of expired tasks does not return before
/// the test opens the gate.
struct StuckCleanup {
    inner: crate::infra::storage::background_store::SqlBackgroundStore,
    gate: tokio::sync::Semaphore,
    cleanups: std::sync::atomic::AtomicU32,
    rounds: std::sync::atomic::AtomicU32,
    /// While set, the end of a stale task loses its race at the last
    /// write, after everything before it was written.
    lost_ends: std::sync::atomic::AtomicBool,
    /// While set, the read of expired tasks fails.
    broken: std::sync::atomic::AtomicBool,
    /// The check of this counter fails.
    bad_counter: std::sync::Mutex<Option<crate::domain::repos::CounterRef>>,
    /// What else goes wrong in this store.
    faults: Faults,
}

/// What goes wrong in the rounds of a [`StuckCleanup`]. Nothing, unless
/// a test sets it.
#[derive(Default)]
struct Faults {
    /// Firing a timer of this task never ends, as a statement that waits
    /// for a lock nobody gives up.
    hung_timer: std::sync::Mutex<Option<Uuid>>,
    /// While set, taking the due timers never ends.
    hung_claim: std::sync::atomic::AtomicBool,
    /// So many of the next fires find that their task changed.
    lost_races: std::sync::atomic::AtomicU32,
    /// So many of the next fires fail as a busy database makes them.
    failures: std::sync::atomic::AtomicU32,
    /// How often a timer was fired.
    fires: std::sync::atomic::AtomicU32,
    /// Ending the lease of this task never ends.
    hung_lease: std::sync::Mutex<Option<Uuid>>,
    /// How often the end of a lease was tried.
    lease_ends: std::sync::atomic::AtomicU32,
    /// How far the clock of the database is ahead of the clock of the
    /// node, when the database has a clock of its own.
    database_ahead: std::sync::Mutex<Option<time::Duration>>,
    /// How many times the tasks of one session were asked for.
    session_looks: std::sync::atomic::AtomicU32,
}

/// One less of `left`, while there are some.
fn one_of(left: &std::sync::atomic::AtomicU32) -> bool {
    use std::sync::atomic::Ordering::SeqCst;
    left.fetch_update(SeqCst, SeqCst, |left| left.checked_sub(1))
        .is_ok()
}

impl StuckCleanup {
    /// A store whose cleanup does not stand still.
    fn open(engine: &Engine) -> Self {
        Self {
            inner: crate::infra::storage::background_store::SqlBackgroundStore::new(&engine.config),
            gate: tokio::sync::Semaphore::new(1),
            cleanups: std::sync::atomic::AtomicU32::new(0),
            rounds: std::sync::atomic::AtomicU32::new(0),
            lost_ends: std::sync::atomic::AtomicBool::new(false),
            broken: std::sync::atomic::AtomicBool::new(false),
            bad_counter: std::sync::Mutex::new(None),
            faults: Faults::default(),
        }
    }

    /// The background work of one instance over this store.
    fn service(self: &Arc<Self>, engine: &Engine) -> BackgroundService<Self> {
        BackgroundService::new(
            Arc::clone(&engine.db),
            Arc::clone(self),
            Arc::new(crate::test_support::engine::EveryShard),
            Arc::clone(&engine.config),
            Arc::clone(&engine.signals),
        )
    }
}

/// Writes `BackgroundStore` for [`StuckCleanup`]: every call goes to the
/// store as it is; two of them are counted, and one of the two waits.
macro_rules! stuck_cleanup {
    ($( fn $name:ident($($arg:ident: $ty:ty),*) -> $out:ty; )+) => {
        #[async_trait::async_trait]
        impl BackgroundStore for StuckCleanup {
            $(
                async fn $name<C: toolkit_db::secure::DBRunner>(
                    &self,
                    conn: &C,
                    engine: &toolkit_security::AccessScope
                    $(, $arg: $ty)*
                ) -> Result<$out, crate::domain::repos::StoreError> {
                    self.inner.$name(conn, engine $(, $arg)*).await
                }
            )+

            async fn claim_due_timers<C: toolkit_db::secure::DBRunner>(
                &self,
                conn: &C,
                engine: &toolkit_security::AccessScope,
                claim: TimerClaim<'_>,
                now: OffsetDateTime,
            ) -> Result<Vec<DueTimer>, crate::domain::repos::StoreError> {
                self.rounds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if self.faults.hung_claim.load(std::sync::atomic::Ordering::SeqCst) {
                    std::future::pending::<()>().await;
                }
                self.inner.claim_due_timers(conn, engine, claim, now).await
            }

            async fn fire_timer<C: toolkit_db::secure::DBRunner>(
                &self,
                conn: &C,
                engine: &toolkit_security::AccessScope,
                timer: &DueTimer,
                token: &str,
                rules: &ScanRules,
                now: OffsetDateTime,
            ) -> Result<Outcome, crate::domain::repos::StoreError> {
                self.faults.fires.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let hung = *self.faults.hung_timer.lock().expect("the hung timer");
                if hung == Some(timer.task_id) {
                    std::future::pending::<()>().await;
                }
                if one_of(&self.faults.lost_races) {
                    return Err(crate::domain::repos::StoreError::LostRace);
                }
                if one_of(&self.faults.failures) {
                    return Err(crate::domain::repos::StoreError::Failed(
                        "a deadlock was found".into(),
                    ));
                }
                self.inner.fire_timer(conn, engine, timer, token, rules, now).await
            }

            async fn end_lease<C: toolkit_db::secure::DBRunner>(
                &self,
                conn: &C,
                engine: &toolkit_security::AccessScope,
                task_id: Uuid,
                cause: crate::domain::timers::LeaseEndCause,
                rules: &ScanRules,
                now: OffsetDateTime,
            ) -> Result<Outcome, crate::domain::repos::StoreError> {
                self.faults.lease_ends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let hung = *self.faults.hung_lease.lock().expect("the hung lease");
                if hung == Some(task_id) {
                    std::future::pending::<()>().await;
                }
                self.inner.end_lease(conn, engine, task_id, cause, rules, now).await
            }

            async fn session_tasks<C: toolkit_db::secure::DBRunner>(
                &self,
                conn: &C,
                engine: &toolkit_security::AccessScope,
                session_id: Uuid,
                limit: u64,
            ) -> Result<Vec<Uuid>, crate::domain::repos::StoreError> {
                self.faults.session_looks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.inner.session_tasks(conn, engine, session_id, limit).await
            }

            async fn database_now<C: toolkit_db::secure::DBRunner>(
                &self,
                _conn: &C,
                _engine: &toolkit_security::AccessScope,
                _db_engine: &str,
            ) -> Result<Option<OffsetDateTime>, crate::domain::repos::StoreError> {
                let ahead = *self.faults.database_ahead.lock().expect("the clock");
                Ok(ahead.map(|ahead| OffsetDateTime::now_utc() + ahead))
            }

            async fn expired_tasks<C: toolkit_db::secure::DBRunner>(
                &self,
                conn: &C,
                engine: &toolkit_security::AccessScope,
                now: OffsetDateTime,
                limit: u64,
            ) -> Result<Vec<Uuid>, crate::domain::repos::StoreError> {
                self.cleanups.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _open = self.gate.acquire().await;
                if self.broken.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(crate::domain::repos::StoreError::Failed(
                        "the database is away".into(),
                    ));
                }
                self.inner.expired_tasks(conn, engine, now, limit).await
            }

            async fn end_stale<C: toolkit_db::secure::DBRunner>(
                &self,
                conn: &C,
                engine: &toolkit_security::AccessScope,
                task_id: Uuid,
                now: OffsetDateTime,
            ) -> Result<bool, crate::domain::repos::StoreError> {
                let ended = self.inner.end_stale(conn, engine, task_id, now).await?;
                if self.lost_ends.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(crate::domain::repos::StoreError::LostRace);
                }
                Ok(ended)
            }

            async fn reconcile<C: toolkit_db::secure::DBRunner>(
                &self,
                conn: &C,
                engine: &toolkit_security::AccessScope,
                counter: &crate::domain::repos::CounterRef,
                now: OffsetDateTime,
            ) -> Result<bool, crate::domain::repos::StoreError> {
                let bad = *self.bad_counter.lock().expect("the bad counter");
                if bad == Some(*counter) {
                    return Err(crate::domain::repos::StoreError::Failed(
                        "this counter cannot be read".into(),
                    ));
                }
                self.inner.reconcile(conn, engine, counter, now).await
            }
        }
    };
}

stuck_cleanup! {
    fn retry_timer(timer_id: Uuid, token: &str, at: OffsetDateTime) -> ();
    fn expire_sessions(slots: SlotRange, limit: u64, now: OffsetDateTime) -> u64;
    fn expired_sessions(slots: SlotRange, limit: u64) -> Vec<Uuid>;
    fn drop_session(session_id: Uuid) -> ();
    fn drop_empty_sessions(slots: SlotRange) -> u64;
    fn overdue_tasks(slots: SlotRange, limit: u64, now: OffsetDateTime) -> Vec<(Uuid, LeaseEndCause)>;
    fn purge_tasks(task_ids: &[Uuid], now: OffsetDateTime) -> u64;
    fn stale_tasks(created_before: OffsetDateTime, limit: u64) -> Vec<Uuid>;
    fn last_cleanup() -> Option<OffsetDateTime>;
    fn finish_cleanup(now: OffsetDateTime) -> ();
    fn purge_keys(now: OffsetDateTime, limit: u64) -> u64;
    fn next_counters(kind: crate::domain::repos::CounterKind, limit: u64) -> Vec<crate::domain::repos::CounterRef>;
    fn counters_checked(kind: crate::domain::repos::CounterKind, last: Option<crate::domain::repos::CounterRef>, now: OffsetDateTime) -> ();
}

#[tokio::test]
async fn a_cleanup_that_takes_long_does_not_hold_up_the_rounds() {
    use std::sync::atomic::Ordering;

    // The cleanup is due from the first moment of the day.
    let mut config = crate::config::TaskEngineConfig {
        lease_scan_interval_ms: 10,
        ..crate::config::TaskEngineConfig::default()
    };
    config.retention.cleanup_time = "00:00".to_owned();
    let engine = engine_with(config).await;
    let store = Arc::new(StuckCleanup {
        inner: crate::infra::storage::background_store::SqlBackgroundStore::new(&engine.config),
        gate: tokio::sync::Semaphore::new(0),
        cleanups: std::sync::atomic::AtomicU32::new(0),
        rounds: std::sync::atomic::AtomicU32::new(0),
        lost_ends: std::sync::atomic::AtomicBool::new(false),
        broken: std::sync::atomic::AtomicBool::new(false),
        bad_counter: std::sync::Mutex::new(None),
        faults: Faults::default(),
    });
    let background = Arc::new(BackgroundService::new(
        Arc::clone(&engine.db),
        Arc::clone(&store),
        Arc::new(crate::test_support::engine::EveryShard),
        Arc::clone(&engine.config),
        Arc::clone(&engine.signals),
    ));
    let cancel = CancellationToken::new();
    let running = {
        let background = Arc::clone(&background);
        let cancel = cancel.clone();
        tokio::spawn(async move { background.run(cancel).await })
    };

    // The cleanup started and stands still.
    for _ in 0..200 {
        if store.cleanups.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(store.cleanups.load(Ordering::SeqCst), 1);

    // The rounds go on beside it: timers fire, lost workers are found.
    let before = store.rounds.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let during = store.rounds.load(Ordering::SeqCst) - before;
    assert!(
        during >= 16,
        "{during} reads of due timers while the cleanup ran"
    );

    // A stop ends the cleanup at its next batch, and the loop with it.
    cancel.cancel();
    store.gate.add_permits(100);
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .expect("the background work stops")
        .expect("no panic");
    // One cleanup a day: it was not started a second time.
    assert_eq!(store.cleanups.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_stopped_cleanup_leaves_the_rest_for_the_next_one() {
    let engine = engine().await;
    let ctx = tenant_user();
    let task = create(&engine, &ctx, new_task("k1")).await;
    let claims = claim(&engine, &ctx, DEFAULT_QUEUE).await;
    engine
        .work
        .start(&ctx, &claims[0].lease)
        .await
        .expect("started");
    engine
        .work
        .complete(&ctx, &claims[0].lease, done())
        .await
        .expect("completed");
    // Long after any retention.
    let at = OffsetDateTime::now_utc() + time::Duration::days(4_000);

    let stopped = CancellationToken::new();
    stopped.cancel();
    let report = engine
        .background
        .cleanup_until(at, &stopped)
        .await
        .expect("a cleanup");
    assert_eq!(report, CleanupReport::default());
    assert_eq!(
        read(&engine, &ctx, task.id).await.state,
        TaskState::Completed
    );

    let report = engine.background.cleanup(at).await.expect("a cleanup");
    assert_eq!(report.tasks_removed, 1);
}

#[tokio::test]
async fn the_end_of_a_stale_task_that_loses_its_race_keeps_nothing() {
    use std::sync::atomic::Ordering;

    let mut config = crate::config::TaskEngineConfig::default();
    config.retention.max_unfinished_age_days = 10;
    config.queue_depth.tenant_max_queue_depth = 1;
    let engine = engine_with(config).await;
    let ctx = tenant_user();
    let stuck = create(&engine, &ctx, new_task("stuck")).await;
    let store = Arc::new(StuckCleanup {
        inner: crate::infra::storage::background_store::SqlBackgroundStore::new(&engine.config),
        gate: tokio::sync::Semaphore::new(1),
        cleanups: std::sync::atomic::AtomicU32::new(0),
        rounds: std::sync::atomic::AtomicU32::new(0),
        lost_ends: std::sync::atomic::AtomicBool::new(true),
        broken: std::sync::atomic::AtomicBool::new(false),
        bad_counter: std::sync::Mutex::new(None),
        faults: Faults::default(),
    });
    let background = BackgroundService::new(
        Arc::clone(&engine.db),
        Arc::clone(&store),
        Arc::new(crate::test_support::engine::EveryShard),
        Arc::clone(&engine.config),
        Arc::clone(&engine.signals),
    );
    let at = OffsetDateTime::now_utc() + time::Duration::days(11);

    // The end gave back the place of the task and then lost its race.
    let report = background.cleanup(at).await.expect("a cleanup");
    assert_eq!(report.tasks_ended, 0);
    // Nothing of it was kept. The task is still in its queue...
    assert_eq!(read(&engine, &ctx, stuck.id).await.state, TaskState::Queued);
    // ...and still counts: the one place of the tenant is taken.
    assert!(
        engine.tasks.create(&ctx, new_task("b")).await.is_err(),
        "the place of a task that is still there was given back"
    );

    // The next cleanup looks at the task again and ends it.
    store.lost_ends.store(false, Ordering::SeqCst);
    let report = background.cleanup(at).await.expect("a cleanup");
    assert_eq!(report.tasks_ended, 1);
    assert_eq!(
        read(&engine, &ctx, stuck.id).await.state,
        TaskState::Cancelled
    );
    create(&engine, &ctx, new_task("c")).await;
}

#[tokio::test]
async fn the_store_reports_a_lost_end_of_a_stale_task_as_an_error() {
    let engine = engine().await;
    let store = crate::infra::storage::background_store::SqlBackgroundStore::new(&engine.config);
    let conn = engine.db.conn().expect("a connection");
    let all = toolkit_security::AccessScope::allow_all();

    // The task is gone by the time its end is written. An `Ok` would let
    // the caller commit what the end wrote before it lost.
    let lost = store
        .end_stale(&conn, &all, Uuid::new_v4(), OffsetDateTime::now_utc())
        .await;
    assert!(matches!(
        lost,
        Err(crate::domain::repos::StoreError::LostRace)
    ));
}

fn operator() -> SecurityContext {
    ctx_of(Uuid::new_v4(), crate::test_support::engine::OPERATOR_TENANT)
}

/// A task that may wait two minutes in its queue.
async fn waits_two_minutes(engine: &Engine, ctx: &SecurityContext, key: &str) -> Task {
    let mut task = new_task(key);
    task.timeouts.queue = Some(Duration::from_secs(120));
    create(engine, ctx, task).await
}

/// Writes the hold of the one queue that was held: `in_force` for a hold
/// that goes on, and the time of the holds that ended. The services stamp
/// a hold with the time of the call, so a test that needs a hold of a
/// given length writes it.
async fn set_hold(engine: &Engine, in_force: bool, held_total_secs: i64) {
    use sea_orm::sea_query::Expr;
    use sea_orm::{EntityTrait, QueryFilter};
    use toolkit_db::secure::SecureUpdateExt;

    use crate::infra::storage::entity::queue_hold::{Column, Entity};

    let held_at = in_force.then(OffsetDateTime::now_utc);
    let conn = engine.db.conn().expect("a connection");
    let written = Entity::update_many()
        .col_expr(Column::HeldAt, Expr::value(held_at))
        .col_expr(Column::HeldTotalMs, Expr::value(held_total_secs * 1_000))
        .filter(sea_orm::Condition::all())
        .secure()
        .scope_with(&toolkit_security::AccessScope::allow_all())
        .exec(&conn)
        .await
        .expect("an update");
    assert_eq!(written.rows_affected, 1, "one queue was held");
}

async fn hold_and_release(engine: &Engine) {
    let operator = operator();
    engine
        .queues
        .hold(&operator, DEFAULT_QUEUE, "maintenance".to_owned())
        .await
        .expect("held");
    engine
        .queues
        .release(&operator, DEFAULT_QUEUE, "done".to_owned())
        .await
        .expect("released");
}

fn timed_out(task: &Task) -> bool {
    task.state == TaskState::Failed
        && task.result.as_ref().map(|result| result.code) == Some(TaskResultCode::TimedOut)
}

#[tokio::test]
async fn time_its_queue_was_on_hold_is_not_counted_against_a_waiting_task() {
    let engine = engine().await;
    let ctx = tenant_user();
    let task = waits_two_minutes(&engine, &ctx, "a").await;

    // After the task came, the queue was on hold for 100 seconds.
    hold_and_release(&engine).await;
    set_hold(&engine, false, 100).await;

    // Two minutes after the task came it could be claimed for 20 seconds
    // only: it stays, and its timer is set to the end of its time.
    assert_eq!(tick(&engine, later(121)).await.timers_fired, 0);
    assert_eq!(read(&engine, &ctx, task.id).await.state, TaskState::Queued);
    assert_eq!(tick(&engine, later(218)).await.timers_fired, 0);
    assert_eq!(read(&engine, &ctx, task.id).await.state, TaskState::Queued);

    // 120 seconds of waiting and 100 of hold are over.
    assert_eq!(tick(&engine, later(222)).await.timers_fired, 1);
    assert!(timed_out(&read(&engine, &ctx, task.id).await));
}

#[tokio::test]
async fn a_hold_that_ended_before_a_task_came_gives_it_no_extra_time() {
    let engine = engine().await;
    let ctx = tenant_user();
    // The queue was on hold for 100 seconds, some time ago.
    hold_and_release(&engine).await;
    set_hold(&engine, false, 100).await;

    let task = waits_two_minutes(&engine, &ctx, "a").await;
    assert_eq!(tick(&engine, later(60)).await.timers_fired, 0);
    assert_eq!(tick(&engine, later(121)).await.timers_fired, 1);
    assert!(timed_out(&read(&engine, &ctx, task.id).await));
}

#[tokio::test]
async fn a_queue_timeout_that_fires_during_a_hold_ends_at_the_time_the_hold_added() {
    let engine = engine().await;
    let ctx = tenant_user();
    let task = waits_two_minutes(&engine, &ctx, "a").await;
    engine
        .queues
        .hold(&operator(), DEFAULT_QUEUE, "maintenance".to_owned())
        .await
        .expect("held");

    // The timer fires while the queue is on hold: it only looks again.
    assert_eq!(tick(&engine, later(121)).await.timers_fired, 0);
    assert_eq!(read(&engine, &ctx, task.id).await.state, TaskState::Queued);

    // The hold ended after 200 seconds.
    set_hold(&engine, false, 200).await;
    // At the next look the task has 120 + 200 seconds in all: it stays.
    assert_eq!(tick(&engine, later(245)).await.timers_fired, 0);
    assert_eq!(read(&engine, &ctx, task.id).await.state, TaskState::Queued);
    assert_eq!(tick(&engine, later(318)).await.timers_fired, 0);
    assert_eq!(read(&engine, &ctx, task.id).await.state, TaskState::Queued);

    assert_eq!(tick(&engine, later(322)).await.timers_fired, 1);
    assert!(timed_out(&read(&engine, &ctx, task.id).await));
}

/// The given time of this day; the cleanup is due from 02:00.
fn today_at(hour: u8, minute: u8) -> OffsetDateTime {
    OffsetDateTime::now_utc()
        .replace_time(time::Time::from_hms(hour, minute, 0).expect("a time of day"))
}

#[tokio::test]
async fn a_cleanup_that_finished_today_is_not_run_again_after_a_restart() {
    use std::sync::atomic::Ordering;

    let engine = engine().await;
    let store = Arc::new(StuckCleanup::open(&engine));
    let never = CancellationToken::new();

    // Before its time of day nothing runs.
    let first = store.service(&engine);
    first.cleanup_if_due(today_at(1, 59), &never).await;
    assert_eq!(store.cleanups.load(Ordering::SeqCst), 0);
    // At its time the cleanup runs, once.
    // The first pass after the start time is never on the full minute.
    let first_pass = today_at(2, 0) + time::Duration::milliseconds(400);
    first.cleanup_if_due(first_pass, &never).await;
    first.cleanup_if_due(today_at(2, 1), &never).await;
    assert_eq!(store.cleanups.load(Ordering::SeqCst), 1);

    // The process restarts in the afternoon, or another instance takes
    // the first shard: it knows nothing, but the database does. The
    // restart is not on the full minute either.
    let restarted = store.service(&engine);
    let after_restart = today_at(14, 0) + time::Duration::seconds(37);
    restarted.cleanup_if_due(after_restart, &never).await;
    assert_eq!(store.cleanups.load(Ordering::SeqCst), 1);

    // The next day has its own cleanup.
    let tomorrow = today_at(2, 0) + time::Duration::days(1);
    restarted.cleanup_if_due(tomorrow, &never).await;
    assert_eq!(store.cleanups.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_cleanup_that_failed_is_tried_again_the_same_day() {
    use std::sync::atomic::Ordering;

    let engine = engine().await;
    let store = Arc::new(StuckCleanup::open(&engine));
    let never = CancellationToken::new();
    let service = store.service(&engine);

    // The database is away for one part of the cleanup.
    store.broken.store(true, Ordering::SeqCst);
    service.cleanup_if_due(today_at(2, 0), &never).await;
    assert_eq!(store.cleanups.load(Ordering::SeqCst), 1);
    // The cleanup is not marked as done, here or in the database.
    let conn = engine.db.conn().expect("a connection");
    let all = toolkit_security::AccessScope::allow_all();
    assert_eq!(store.last_cleanup(&conn, &all).await.expect("a read"), None);

    // It is not tried on every round...
    store.broken.store(false, Ordering::SeqCst);
    service.cleanup_if_due(today_at(2, 5), &never).await;
    assert_eq!(store.cleanups.load(Ordering::SeqCst), 1);
    // ...but again after a while, and then it goes through.
    service.cleanup_if_due(today_at(2, 11), &never).await;
    assert_eq!(store.cleanups.load(Ordering::SeqCst), 2);
    assert!(
        store
            .last_cleanup(&conn, &all)
            .await
            .expect("a read")
            .is_some()
    );
    service.cleanup_if_due(today_at(2, 30), &never).await;
    assert_eq!(store.cleanups.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn one_part_of_the_cleanup_that_fails_does_not_stop_the_others() {
    use std::sync::atomic::Ordering;

    let engine = engine().await;
    let ctx = tenant_user();
    // A task that ended: its idempotency key is free again after its
    // window. The last part of the cleanup removes such keys.
    let first = create(&engine, &ctx, new_task("a")).await;
    let claims = claim(&engine, &ctx, DEFAULT_QUEUE).await;
    engine
        .work
        .complete(&ctx, &claims[0].lease, done())
        .await
        .expect("completed");
    let again = create(&engine, &ctx, new_task("a")).await;
    assert_eq!(
        again.id, first.id,
        "inside its window the key names the task"
    );

    let store = Arc::new(StuckCleanup::open(&engine));
    store.broken.store(true, Ordering::SeqCst);
    let service = store.service(&engine);

    // An earlier part, the removal of expired tasks, fails; the cleanup
    // says so...
    let after_the_window = OffsetDateTime::now_utc() + time::Duration::days(8);
    assert!(service.cleanup(after_the_window).await.is_err());
    // ...and the part after it ran all the same: the key is free.
    let second = create(&engine, &ctx, new_task("a")).await;
    assert_ne!(second.id, first.id);
}

/// Somebody breaks the counters of queued tasks: each counts 40 too many.
async fn break_counters(engine: &Engine) -> u64 {
    use sea_orm::sea_query::{Expr, ExprTrait};
    use sea_orm::{EntityTrait, QueryFilter};
    use toolkit_db::secure::SecureUpdateExt;

    use crate::infra::storage::entity::tenant_queue_backlog::{Column, Entity};

    let conn = engine.db.conn().expect("a connection");
    let broken = Entity::update_many()
        .col_expr(Column::Used, Expr::col(Column::Used).add(40))
        .filter(sea_orm::Condition::all())
        .secure()
        .scope_with(&toolkit_security::AccessScope::allow_all())
        .exec(&conn)
        .await
        .expect("an update");
    broken.rows_affected
}

#[tokio::test]
async fn a_counter_whose_check_fails_does_not_keep_the_others_from_their_turn() {
    use crate::domain::repos::CounterKind;

    let mut config = crate::config::TaskEngineConfig::default();
    config.retention.cleanup_batch_size = 2;
    let engine = crate::test_support::engine::engine_with(config).await;
    for _ in 0..3 {
        create(&engine, &tenant_user(), new_task("a")).await;
    }
    assert_eq!(break_counters(&engine).await, 3);
    let store = Arc::new(StuckCleanup::open(&engine));
    let service = store.service(&engine);
    // The first counter of the walk cannot be checked, now or later.
    let first = {
        let conn = engine.db.conn().expect("a connection");
        let all = toolkit_security::AccessScope::allow_all();
        store
            .next_counters(&conn, &all, CounterKind::Backlog, 1)
            .await
            .expect("the counters")
            .remove(0)
    };
    *store.bad_counter.lock().expect("the bad counter") = Some(first);

    let now = OffsetDateTime::now_utc();
    // The check says that it failed...
    assert!(service.reconcile_counters(now).await.is_err());
    // ...and the next one goes on behind the counter that failed: the two
    // others are corrected. It does not try the same counter for ever.
    assert_eq!(service.reconcile_counters(now).await.expect("a check"), 2);
}

/// An instance that leads other shards than the first.
struct NotTheFirstShard;

#[async_trait::async_trait]
impl crate::domain::repos::Leadership for NotTheFirstShard {
    async fn held(&self, _shards: u16) -> Vec<u16> {
        vec![1, 2]
    }
}

#[tokio::test]
async fn the_counters_are_checked_from_the_start_by_the_leader_of_the_first_shard() {
    use crate::infra::storage::background_store::SqlBackgroundStore;

    let engine = engine().await;
    create(&engine, &tenant_user(), new_task("a")).await;
    assert_eq!(break_counters(&engine).await, 1);
    let service_of = |leadership: Arc<dyn crate::domain::repos::Leadership>| {
        BackgroundService::new(
            Arc::clone(&engine.db),
            Arc::new(SqlBackgroundStore::new(&engine.config)),
            leadership,
            Arc::clone(&engine.config),
            Arc::clone(&engine.signals),
        )
    };
    let now = OffsetDateTime::now_utc();
    let never = CancellationToken::new();

    // An instance that does not lead the first shard leaves the counters
    // to the one that does.
    let other = service_of(Arc::new(NotTheFirstShard));
    assert!(!other.reconcile_if_leading(now, &never).await);
    assert_eq!(break_counters(&engine).await, 1, "still one counter");

    // The leader checks at once when it starts, not after the first
    // interval (five minutes by default).
    let leader = service_of(Arc::new(crate::test_support::engine::EveryShard));
    let stop = CancellationToken::new();
    let checks = {
        let stop = stop.clone();
        tokio::spawn(async move { leader.reconciles(&stop).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    stop.cancel();
    checks.await.expect("the checks end");
    assert_eq!(
        engine
            .background
            .reconcile_counters(now)
            .await
            .expect("a check"),
        0
    );
}

#[tokio::test]
async fn an_interval_of_zero_turns_the_check_of_the_counters_off() {
    let config = crate::config::TaskEngineConfig {
        slot_reconcile_interval_secs: 0,
        ..crate::config::TaskEngineConfig::default()
    };
    let engine = crate::test_support::engine::engine_with(config).await;
    create(&engine, &tenant_user(), new_task("a")).await;
    assert_eq!(break_counters(&engine).await, 1);

    // Nothing to wait for: the loop ends at once, and nothing was checked.
    let never = CancellationToken::new();
    tokio::time::timeout(Duration::from_secs(1), engine.background.reconciles(&never))
        .await
        .expect("no loop");
    let now = OffsetDateTime::now_utc();
    assert_eq!(
        engine
            .background
            .reconcile_counters(now)
            .await
            .expect("a check"),
        1
    );
}

/// Damages the stored input of a task: it says it is compressed, and what
/// follows is not.
async fn damage_input(engine: &Engine, task_id: Uuid) {
    use sea_orm::sea_query::Expr;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use toolkit_db::secure::SecureUpdateExt;

    use crate::infra::storage::entity::task;
    use crate::infra::storage::payload::{CODEC_ZSTD, MAGIC};

    let mut bytes = MAGIC.to_vec();
    bytes.push(CODEC_ZSTD);
    bytes.extend_from_slice(b"not zstd");
    let conn = engine.db.conn().expect("a connection");
    let written = task::Entity::update_many()
        .col_expr(task::Column::Input, Expr::value(bytes))
        .filter(task::Column::Id.eq(task_id))
        .secure()
        .scope_with(&toolkit_security::AccessScope::allow_all())
        .exec(&conn)
        .await
        .expect("an update");
    assert_eq!(written.rows_affected, 1);
}

/// The state and the result code of a task that ended, read from its
/// result row: the record of a damaged task cannot be built.
async fn ended_as(engine: &Engine, task_id: Uuid) -> Option<(TaskState, Option<i16>)> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use toolkit_db::secure::SecureEntityExt;

    use crate::infra::storage::entity::task_result;

    let conn = engine.db.conn().expect("a connection");
    let row = task_result::Entity::find()
        .filter(task_result::Column::TaskId.eq(task_id))
        .secure()
        .scope_with(&toolkit_security::AccessScope::allow_all())
        .one(&conn)
        .await
        .expect("a read")?;
    let state = TaskState::from_code(u8::try_from(row.state_code).expect("a state code"));
    Some((state, row.result_code))
}

#[tokio::test]
async fn a_queued_task_that_cannot_be_read_still_ends_at_its_queue_timeout() {
    let engine = engine().await;
    let ctx = tenant_user();
    let task = waits_two_minutes(&engine, &ctx, "a").await;
    damage_input(&engine, task.id).await;

    // Nobody claims from the queue. The timer must not fail for ever on a
    // payload it does not need.
    assert_eq!(tick(&engine, later(60)).await.timers_fired, 0);
    assert_eq!(ended_as(&engine, task.id).await, None);
    assert_eq!(tick(&engine, later(121)).await.timers_fired, 1);
    let timed_out = i16::from(TaskResultCode::TimedOut.code().expect("a code"));
    assert_eq!(
        ended_as(&engine, task.id).await,
        Some((TaskState::Failed, Some(timed_out)))
    );
}

#[tokio::test]
async fn the_tasks_of_a_lost_worker_are_given_back_a_batch_at_a_time() {
    let config = crate::config::TaskEngineConfig {
        session_requeue_batch: 2,
        ..crate::config::TaskEngineConfig::default()
    };
    let engine = engine_with(config).await;
    let ctx = tenant_user();
    for key in ["a", "b", "c", "d", "e"] {
        create(&engine, &ctx, new_task(key)).await;
    }
    // One worker holds all five in one session.
    assert_eq!(claim(&engine, &ctx, DEFAULT_QUEUE).await.len(), 5);

    // It falls silent. Each scan gives back two of its tasks, not all of
    // them: the rest of the scan is for the other sessions.
    let mut given_back = Vec::new();
    for _ in 0..4 {
        given_back.push(tick(&engine, later(120)).await.leases_ended);
    }
    assert_eq!(given_back, vec![2, 2, 1, 0]);
}

/// An engine whose background steps are cut off after 200 ms, and which
/// fires its timers one after another, in the order of their times.
async fn engine_with_short_steps() -> Engine {
    engine_with(crate::config::TaskEngineConfig {
        timer_workers: 1,
        background_step_timeout_ms: 200,
        ..crate::config::TaskEngineConfig::default()
    })
    .await
}

/// A task that is to start `secs` from now.
async fn scheduled(engine: &Engine, ctx: &SecurityContext, key: &str, secs: i64) -> Task {
    let mut task = new_task(key);
    task.run_after = Some(later(secs));
    create(engine, ctx, task).await
}

/// How many timers the round at `secs` from now fired.
async fn fired(background: &BackgroundService<StuckCleanup>, secs: i64) -> u32 {
    round(background, later(secs))
        .await
        .expect("a round")
        .timers_fired
}

/// A round that must end: a test must fail, not hang, when it does not.
async fn round(
    background: &BackgroundService<StuckCleanup>,
    at: OffsetDateTime,
) -> Result<TickReport, DomainError> {
    tokio::time::timeout(Duration::from_secs(10), background.tick(at))
        .await
        .expect("a round ends, whatever one of its steps does")
}

#[tokio::test]
async fn a_timer_that_hangs_is_cut_off_and_the_other_timers_fire() {
    let engine = engine_with_short_steps().await;
    let ctx = tenant_user();
    let before = scheduled(&engine, &ctx, "before", 590).await;
    let hung = scheduled(&engine, &ctx, "hung", 600).await;
    let after = scheduled(&engine, &ctx, "after", 610).await;
    let store = Arc::new(StuckCleanup::open(&engine));
    *store.faults.hung_timer.lock().expect("the hung timer") = Some(hung.id);
    let background = store.service(&engine);

    // The timer in the middle never ends. The round does, and the timer
    // after it is fired too.
    let report = round(&background, later(620)).await.expect("a round");
    assert_eq!(report.timers_fired, 2);
    assert_eq!(
        read(&engine, &ctx, before.id).await.state,
        TaskState::Queued
    );
    assert_eq!(read(&engine, &ctx, after.id).await.state, TaskState::Queued);
    assert_eq!(
        read(&engine, &ctx, hung.id).await.state,
        TaskState::Scheduled
    );

    // What hung has passed. A statement that was cut off may still hold
    // its connection, so the task is left alone for a minute: the next
    // rounds do not try the timer, and are not held up by it.
    *store.faults.hung_timer.lock().expect("the hung timer") = None;
    let fires = store.faults.fires.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(fired(&background, 622).await, 0);
    assert_eq!(fired(&background, 670).await, 0);
    assert_eq!(
        store.faults.fires.load(std::sync::atomic::Ordering::SeqCst),
        fires
    );
    assert_eq!(fired(&background, 682).await, 1);
    assert_eq!(read(&engine, &ctx, hung.id).await.state, TaskState::Queued);
}

#[tokio::test]
async fn a_lease_end_that_hangs_is_not_tried_again_in_every_round() {
    use std::sync::atomic::Ordering;

    let engine = engine_with_short_steps().await;
    let ctx = tenant_user();
    let mut task = new_task("a");
    task.timeouts.execution = Some(Duration::from_secs(40));
    let task = create(&engine, &ctx, task).await;
    let lease = claim(&engine, &ctx, DEFAULT_QUEUE).await.remove(0).lease;
    engine.work.start(&ctx, &lease).await.expect("started");
    let store = Arc::new(StuckCleanup::open(&engine));
    *store.faults.hung_lease.lock().expect("the hung lease") = Some(task.id);
    let background = store.service(&engine);

    // The end of the lease waits for a lock nobody gives up. It is cut
    // off, and the round goes on.
    round(&background, later(3_000)).await.expect("a round");
    let tried = store.faults.lease_ends.load(Ordering::SeqCst);
    assert!(tried >= 1);
    assert_eq!(read(&engine, &ctx, task.id).await.state, TaskState::Running);

    // Each try that is cut off may leave a connection waiting for the
    // database. So the scans still find the task, but the next rounds
    // do not try it, and so do not wait for it either.
    for secs in [3_001, 3_010, 3_050] {
        round(&background, later(secs)).await.expect("a round");
    }
    assert_eq!(store.faults.lease_ends.load(Ordering::SeqCst), tried);

    // A minute later it is tried again; by then the lock is gone.
    *store.faults.hung_lease.lock().expect("the hung lease") = None;
    round(&background, later(3_062)).await.expect("a round");
    assert_eq!(read(&engine, &ctx, task.id).await.state, TaskState::Failed);
}
#[tokio::test]
async fn a_scan_that_hangs_does_not_keep_the_other_scans_from_their_work() {
    use std::sync::atomic::Ordering;

    let engine = engine_with_short_steps().await;
    let ctx = tenant_user();
    // A run that is past its execution timeout: work for the deadline
    // scan, which comes after the timers in a round.
    let mut task = new_task("a");
    task.timeouts.execution = Some(Duration::from_secs(40));
    let task = create(&engine, &ctx, task).await;
    let lease = claim(&engine, &ctx, DEFAULT_QUEUE).await.remove(0).lease;
    engine.work.start(&ctx, &lease).await.expect("started");

    let store = Arc::new(StuckCleanup::open(&engine));
    store.faults.hung_claim.store(true, Ordering::SeqCst);
    let background = store.service(&engine);

    // The read of the due timers never answers. The round says so, and
    // has done the rest of its work.
    let error = round(&background, later(3_000))
        .await
        .expect_err("a scan that was cut off is reported");
    assert!(
        matches!(&error, DomainError::Internal(text) if text.contains("claim_timers")),
        "{error:?}"
    );
    let ended = read(&engine, &ctx, task.id).await;
    assert_eq!(ended.state, TaskState::Failed);
    assert_eq!(
        ended.result.map(|result| result.code),
        Some(TaskResultCode::TimedOut)
    );
}

#[tokio::test]
async fn a_stop_ends_background_work_that_hangs() {
    use std::sync::atomic::Ordering;

    // A step may take a minute here, so nothing but the stop ends it.
    let engine = engine_with(crate::config::TaskEngineConfig {
        lease_scan_interval_ms: 10,
        background_step_timeout_ms: 60_000,
        ..crate::config::TaskEngineConfig::default()
    })
    .await;
    let store = Arc::new(StuckCleanup::open(&engine));
    store.faults.hung_claim.store(true, Ordering::SeqCst);
    let background = Arc::new(
        store
            .service(&engine)
            .with_stop_grace(Duration::from_millis(50)),
    );
    let cancel = CancellationToken::new();
    let running = {
        let (background, cancel) = (Arc::clone(&background), cancel.clone());
        tokio::spawn(async move { background.run(cancel).await })
    };
    // The first round is in its read of the timers, which never answers.
    for _ in 0..500 {
        if store.rounds.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(store.rounds.load(Ordering::SeqCst), 1);

    cancel.cancel();
    // The instance stops all the same, and so gives its shards back.
    tokio::time::timeout(Duration::from_secs(5), running)
        .await
        .expect("the background work ends after a stop")
        .expect("the background work did not panic");
}

#[tokio::test]
async fn a_timer_whose_task_changed_is_fired_again_in_the_same_round() {
    use std::sync::atomic::Ordering;

    let engine = engine().await;
    let ctx = tenant_user();
    let task = scheduled(&engine, &ctx, "a", 600).await;
    let store = Arc::new(StuckCleanup::open(&engine));
    // Another change of the task comes first, once.
    store.faults.lost_races.store(1, Ordering::SeqCst);
    let background = store.service(&engine);

    let report = round(&background, later(601)).await.expect("a round");
    assert_eq!(report.timers_fired, 1);
    assert_eq!(store.faults.fires.load(Ordering::SeqCst), 2);
    assert_eq!(read(&engine, &ctx, task.id).await.state, TaskState::Queued);
}

#[tokio::test]
async fn a_timer_that_lost_its_race_twice_is_taken_by_the_next_round() {
    use std::sync::atomic::Ordering;

    let engine = engine().await;
    let ctx = tenant_user();
    let task = scheduled(&engine, &ctx, "a", 600).await;
    let store = Arc::new(StuckCleanup::open(&engine));
    store.faults.lost_races.store(2, Ordering::SeqCst);
    let background = store.service(&engine);

    assert_eq!(
        round(&background, later(601))
            .await
            .expect("a round")
            .timers_fired,
        0
    );
    assert_eq!(
        read(&engine, &ctx, task.id).await.state,
        TaskState::Scheduled
    );
    // One second later, not the minute an instance may keep a timer.
    assert_eq!(
        round(&background, later(602))
            .await
            .expect("a round")
            .timers_fired,
        1
    );
    assert_eq!(read(&engine, &ctx, task.id).await.state, TaskState::Queued);
}

#[tokio::test]
async fn a_timer_that_loses_every_race_is_not_fired_in_every_round_for_ever() {
    use std::sync::atomic::Ordering;

    let engine = engine().await;
    let ctx = tenant_user();
    let task = scheduled(&engine, &ctx, "a", 600).await;
    let store = Arc::new(StuckCleanup::open(&engine));
    // A task whose timer can never win: its row is damaged, say.
    store.faults.lost_races.store(1_000, Ordering::SeqCst);
    let background = store.service(&engine);

    // Sixty rounds, one a second. Tried in every round the timer would
    // be fired 120 times; with a pause that doubles it is far fewer.
    for secs in 601..661 {
        round(&background, later(secs)).await.expect("a round");
    }
    let fires = store.faults.fires.load(Ordering::SeqCst);
    assert!((8..=20).contains(&fires), "{fires}");

    // When the reason is gone, the timer fires at its next try.
    store.faults.lost_races.store(0, Ordering::SeqCst);
    let mut all = 0;
    for secs in 661..730 {
        all += fired(&background, secs).await;
    }
    assert_eq!(all, 1);
    assert_eq!(read(&engine, &ctx, task.id).await.state, TaskState::Queued);
}
#[tokio::test]
async fn a_timer_that_failed_is_tried_again_after_seconds_and_not_in_every_round() {
    use std::sync::atomic::Ordering;

    let engine = engine().await;
    let ctx = tenant_user();
    let task = scheduled(&engine, &ctx, "a", 600).await;
    let store = Arc::new(StuckCleanup::open(&engine));
    store.faults.failures.store(2, Ordering::SeqCst);
    let background = store.service(&engine);

    // A failure that passes at once (a deadlock) costs no time: the
    // timer is fired again in the same round. This one fails twice.
    assert_eq!(fired(&background, 601).await, 0);
    assert_eq!(store.faults.fires.load(Ordering::SeqCst), 2);
    // The reason may stay: the next rounds leave the timer alone.
    assert_eq!(fired(&background, 602).await, 0);
    assert_eq!(fired(&background, 604).await, 0);
    assert_eq!(store.faults.fires.load(Ordering::SeqCst), 2);
    // Five seconds after the failure it is tried again.
    assert_eq!(fired(&background, 607).await, 1);
    assert_eq!(read(&engine, &ctx, task.id).await.state, TaskState::Queued);
}

#[tokio::test]
async fn a_timer_whose_transaction_fails_once_is_fired_again_in_the_same_round() {
    use std::sync::atomic::Ordering;

    let engine = engine().await;
    let ctx = tenant_user();
    let task = scheduled(&engine, &ctx, "a", 600).await;
    let store = Arc::new(StuckCleanup::open(&engine));
    store.faults.failures.store(1, Ordering::SeqCst);
    let background = store.service(&engine);

    assert_eq!(fired(&background, 601).await, 1);
    assert_eq!(store.faults.fires.load(Ordering::SeqCst), 2);
    assert_eq!(read(&engine, &ctx, task.id).await.state, TaskState::Queued);
}

#[tokio::test]
async fn the_first_reading_of_the_clock_is_taken_before_the_node_serves() {
    use crate::domain::clock::Clock;

    let engine = engine().await;
    let store = Arc::new(StuckCleanup::open(&engine));
    *store.faults.database_ahead.lock().expect("the clock") = Some(time::Duration::seconds(-8));
    let clock = Arc::new(Clock::node());
    let background = store.service(&engine).with_clock(Arc::clone(&clock));

    background.sync_clock_at_start().await;
    let offset = clock.offset();
    assert!(
        (offset + time::Duration::seconds(8)).abs() < time::Duration::milliseconds(300),
        "{offset}"
    );
}
#[tokio::test]
async fn the_rounds_go_by_the_clock_of_the_database() {
    use crate::domain::clock::Clock;

    let engine = engine_with(crate::config::TaskEngineConfig {
        lease_scan_interval_ms: 10,
        ..crate::config::TaskEngineConfig::default()
    })
    .await;
    let ctx = tenant_user();
    // By the clock of this node the task starts in a minute.
    let task = scheduled(&engine, &ctx, "a", 60).await;
    let store = Arc::new(StuckCleanup::open(&engine));
    let clock = Arc::new(Clock::node());
    let background = Arc::new(store.service(&engine).with_clock(Arc::clone(&clock)));

    // A database without a clock of its own changes nothing.
    assert_eq!(background.sync_clock().await.expect("a reading"), None);
    assert_eq!(clock.offset(), time::Duration::ZERO);

    // The database says it is two minutes later than the node thinks.
    *store.faults.database_ahead.lock().expect("the clock") = Some(time::Duration::minutes(2));
    let offset = background
        .sync_clock()
        .await
        .expect("a reading")
        .expect("the database has a clock");
    assert!(
        (offset - time::Duration::minutes(2)).abs() < time::Duration::milliseconds(300),
        "{offset}"
    );
    assert_eq!(clock.offset(), offset);

    // So the time of the task has come, and the rounds start it.
    let cancel = CancellationToken::new();
    let running = {
        let (background, cancel) = (Arc::clone(&background), cancel.clone());
        tokio::spawn(async move { background.run(cancel).await })
    };
    let mut state = TaskState::Scheduled;
    for _ in 0..400 {
        state = read(&engine, &ctx, task.id).await.state;
        if state == TaskState::Queued {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    cancel.cancel();
    running.await.expect("the background work stops");
    assert_eq!(state, TaskState::Queued);
}

#[tokio::test]
async fn a_service_writes_the_time_of_the_shared_clock() {
    use crate::domain::clock::{Clock, Reading};

    let engine = engine().await;
    let ctx = tenant_user();
    // The clock of this node is an hour behind the database.
    let clock = Arc::new(Clock::node());
    let node = OffsetDateTime::now_utc();
    assert!(clock.correct(&Reading {
        asked_at: node,
        round_trip: Duration::ZERO,
        database: node + time::Duration::hours(1),
    }));
    let tasks = engine.tasks.with_clock(Arc::clone(&clock));

    let created = tasks
        .create(&ctx, new_task("a"))
        .await
        .expect("created")
        .task()
        .clone();
    let ahead = created.created_at - OffsetDateTime::now_utc();
    assert!(
        (ahead - time::Duration::hours(1)).abs() < time::Duration::seconds(5),
        "{ahead}"
    );
}

/// How many worker sessions the database holds.
async fn session_count(engine: &Engine) -> usize {
    use sea_orm::EntityTrait;
    use toolkit_db::secure::SecureEntityExt;

    use crate::infra::storage::entity::worker_session;

    let conn = engine.db.conn().expect("a connection");
    worker_session::Entity::find()
        .secure()
        .scope_with(&toolkit_security::AccessScope::allow_all())
        .all(&conn)
        .await
        .expect("sessions")
        .len()
}

#[tokio::test]
async fn sessions_that_hold_no_task_go_without_a_look_at_each() {
    use std::sync::atomic::Ordering::SeqCst;

    let engine = engine().await;
    let store = Arc::new(StuckCleanup::open(&engine));
    let background = store.service(&engine);
    // Six workers took a task each, and five of them finished theirs.
    let mut unfinished = None;
    for n in 0..6 {
        let ctx = tenant_user();
        let task = create(&engine, &ctx, new_task(&format!("t{n}"))).await;
        let lease = claim(&engine, &ctx, DEFAULT_QUEUE).await.remove(0).lease;
        engine.work.start(&ctx, &lease).await.expect("started");
        if n < 5 {
            engine
                .work
                .complete(&ctx, &lease, done())
                .await
                .expect("completed");
        } else {
            unfinished = Some((ctx, task.id));
        }
    }
    assert_eq!(session_count(&engine).await, 6);

    // No heartbeat for longer than the lease: all six are expired. The
    // five that hold nothing go with one statement; only the session that
    // holds a task is looked at.
    let report = background.tick(later(120)).await.expect("a round");
    assert_eq!((report.sessions_expired, report.leases_ended), (6, 1));
    assert_eq!(store.faults.session_looks.load(SeqCst), 1);
    assert_eq!(session_count(&engine).await, 1);
    let (ctx, task_id) = unfinished.expect("the sixth task");
    // Its task waits for its next attempt and belongs to no session.
    let back = read(&engine, &ctx, task_id).await;
    assert!(
        matches!(back.state, TaskState::Queued | TaskState::Scheduled),
        "{:?}",
        back.state
    );
    assert!(back.assignment.is_none());

    // So the next round removes the last session too.
    background.tick(later(121)).await.expect("a round");
    assert_eq!(store.faults.session_looks.load(SeqCst), 1);
    assert_eq!(session_count(&engine).await, 0);
}

#[tokio::test]
async fn a_session_that_is_alive_or_holds_a_task_is_not_removed() {
    use crate::domain::repos::BackgroundStore;

    let engine = engine().await;
    let ctx = tenant_user();
    create(&engine, &ctx, new_task("a")).await;
    let lease = claim(&engine, &ctx, DEFAULT_QUEUE).await.remove(0).lease;
    engine.work.start(&ctx, &lease).await.expect("started");
    // A second worker has a session and no task.
    let idle = tenant_user();
    create(&engine, &idle, new_task("b")).await;
    let done_lease = claim(&engine, &idle, DEFAULT_QUEUE).await.remove(0).lease;
    engine
        .work
        .complete(&idle, &done_lease, done())
        .await
        .expect("completed");

    let store = crate::infra::storage::background_store::SqlBackgroundStore::new(&engine.config);
    let scope = toolkit_security::AccessScope::allow_all();
    let conn = engine.db.conn().expect("a connection");
    let every_slot = (0, i16::MAX);
    // Both sessions are alive: nothing goes.
    let gone = store
        .drop_empty_sessions(&conn, &scope, every_slot)
        .await
        .expect("a delete");
    assert_eq!((gone, session_count(&engine).await), (0, 2));
    // Both are expired: the one that holds a task stays.
    let marked = store
        .expire_sessions(&conn, &scope, every_slot, 100, later(120))
        .await
        .expect("a scan");
    assert_eq!(marked, 2);
    let gone = store
        .drop_empty_sessions(&conn, &scope, every_slot)
        .await
        .expect("a delete");
    assert_eq!((gone, session_count(&engine).await), (1, 1));
    let left = store
        .expired_sessions(&conn, &scope, every_slot, 100)
        .await
        .expect("a scan");
    assert_eq!(left, vec![lease.session_id]);
}

#[tokio::test]
async fn the_slot_of_a_lost_worker_wakes_claims_also_when_its_task_comes_back_later() {
    let engine = engine().await;
    seed(&engine.registry);
    let ctx = tenant_user();
    // The task of a lost worker comes back after a pause. In a queue with
    // a limit its slot is free at once.
    let after_a_pause = || RetryPolicy {
        max_retries: 3,
        backoff: BackoffKind::Fixed,
        base_delay: Duration::from_secs(600),
        max_delay: Duration::from_secs(600),
        jitter: false,
    };
    let mut limited = new_task("l").queue(LIMITED);
    limited.retry_policy = Some(after_a_pause());
    create(&engine, &ctx, limited).await;
    let mut unlimited = new_task("d");
    unlimited.retry_policy = Some(after_a_pause());
    create(&engine, &ctx, unlimited).await;
    let held = claim(&engine, &ctx, LIMITED).await.remove(0);
    engine.work.start(&ctx, &held.lease).await.expect("started");
    let report = tick(&engine, later(120)).await;
    assert_eq!((report.leases_ended, report.made_ready), (1, 1));
    assert_eq!(
        read(&engine, &ctx, held.task.id).await.state,
        TaskState::Scheduled
    );

    // In a queue without limits nothing is there to take before the pause
    // is over.
    let free = claim(&engine, &ctx, DEFAULT_QUEUE).await.remove(0);
    engine.work.start(&ctx, &free.lease).await.expect("started");
    let report = tick(&engine, later(240)).await;
    assert_eq!(report.leases_ended, 1);
    assert_eq!(
        read(&engine, &ctx, free.task.id).await.state,
        TaskState::Scheduled
    );
    assert_eq!(report.made_ready, 0);
}

/// A timer of a kind this version does not fire, as a newer version of
/// the engine would arm it. Returns its identifier.
async fn arm_unknown_timer(engine: &Engine, task: &Task, fires_at: OffsetDateTime) -> Uuid {
    use sea_orm::ActiveValue::Set;
    use toolkit_db::secure::secure_insert;

    use crate::domain::timers::TIMER_PENDING;
    use crate::infra::storage::entity::timer;

    let id = crate::domain::ids::next_v7();
    let row = timer::ActiveModel {
        id: Set(id),
        task_id: Set(task.id),
        owner_tenant_id: Set(task.owner_tenant_id),
        // The SDK keeps codes from 10 for later phases.
        timer_type_code: Set(12),
        bg_slot: Set(crate::domain::slots::bg_slot(task.id)),
        fires_at: Set(fires_at),
        expected_state_code: Set(None),
        status_code: Set(TIMER_PENDING),
        claimed_by: Set(None),
        claim_until: Set(None),
        held_base_ms: Set(None),
        cascade_kind: Set(None),
        cascade_generation: Set(None),
        cascade_after_task_id: Set(None),
        created_at: Set(OffsetDateTime::now_utc()),
    };
    let conn = engine.db.conn().expect("a connection");
    secure_insert::<timer::Entity>(row, &toolkit_security::AccessScope::allow_all(), &conn)
        .await
        .expect("a timer");
    id
}

/// The stored timer, if it is still there.
async fn stored_timer(
    engine: &Engine,
    timer_id: Uuid,
) -> Option<crate::infra::storage::entity::timer::Model> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use toolkit_db::secure::SecureEntityExt;

    use crate::infra::storage::entity::timer;

    let conn = engine.db.conn().expect("a connection");
    timer::Entity::find()
        .filter(timer::Column::Id.eq(timer_id))
        .secure()
        .scope_with(&toolkit_security::AccessScope::allow_all())
        .one(&conn)
        .await
        .expect("a read")
}

#[tokio::test]
async fn a_timer_of_a_kind_this_version_does_not_know_stays_for_one_that_does() {
    use crate::domain::timers::TIMER_PENDING;

    let engine = engine().await;
    let ctx = tenant_user();
    let task = scheduled(&engine, &ctx, "a", 600).await;
    let fires_at = later(10);
    let unknown = arm_unknown_timer(&engine, &task, fires_at).await;

    // Its time came. The read of due timers passes it over...
    let conn = engine.db.conn().expect("a connection");
    let everything = crate::domain::repos::TimerClaim {
        slots: (0, 1023),
        limit: 100,
        token: "node-a",
        claim_secs: 60,
    };
    let due = engine
        .background
        .store
        .claim_due_timers(
            &conn,
            &toolkit_security::AccessScope::allow_all(),
            everything,
            later(20),
        )
        .await
        .expect("a scan");
    assert!(due.iter().all(|timer| timer.id != unknown), "{due:?}");
    // ...so this version takes it in no round, and does not delete it:
    // an instance that knows the kind finds it as it was.
    for secs in [30, 60, 90] {
        assert_eq!(tick(&engine, later(secs)).await.timers_fired, 0);
    }
    let kept = stored_timer(&engine, unknown).await.expect("still there");
    assert_eq!(kept.status_code, TIMER_PENDING);
    assert_eq!(kept.claimed_by, None);
    assert_eq!(kept.fires_at.unix_timestamp(), fires_at.unix_timestamp());

    // It does not keep the timers this version knows from their work.
    let report = tick(&engine, later(601)).await;
    assert_eq!((report.timers_fired, report.made_ready), (1, 1));
    assert_eq!(read(&engine, &ctx, task.id).await.state, TaskState::Queued);
    assert!(stored_timer(&engine, unknown).await.is_some());

    // The timers of a task go with the task, whatever their kind.
    let done_by = claim(&engine, &ctx, DEFAULT_QUEUE).await.remove(0);
    engine
        .work
        .complete(&ctx, &done_by.lease, done())
        .await
        .expect("completed");
    assert!(stored_timer(&engine, unknown).await.is_none());
}

#[tokio::test]
async fn a_timer_of_an_unknown_kind_that_was_taken_is_given_back_and_not_deleted() {
    use sea_orm::sea_query::Expr;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use toolkit_db::secure::SecureUpdateExt;

    use crate::domain::timers::{DueTimer, TIMER_CLAIMED, TIMER_PENDING};
    use crate::infra::storage::entity::timer;

    let engine = engine().await;
    let ctx = tenant_user();
    let task = create(&engine, &ctx, new_task("a")).await;
    let fires_at = later(-10);
    let unknown = arm_unknown_timer(&engine, &task, fires_at).await;
    // As if an instance had taken it: by a version that read all kinds, or
    // in a round that began before the kinds were told apart.
    let all = toolkit_security::AccessScope::allow_all();
    let conn = engine.db.conn().expect("a connection");
    timer::Entity::update_many()
        .col_expr(timer::Column::StatusCode, Expr::value(TIMER_CLAIMED))
        .col_expr(timer::Column::ClaimedBy, Expr::value(Some("node-a")))
        .col_expr(timer::Column::ClaimUntil, Expr::value(Some(later(-1))))
        .filter(timer::Column::Id.eq(unknown))
        .secure()
        .scope_with(&all)
        .exec(&conn)
        .await
        .expect("an update");

    // Its claim ran out. A round of this version does not take it over.
    assert_eq!(tick(&engine, later(30)).await.timers_fired, 0);
    let left = stored_timer(&engine, unknown).await.expect("still there");
    assert_eq!(left.claimed_by.as_deref(), Some("node-a"));

    // The instance that holds it cannot fire it: it gives it back. Also
    // when the timer names a state the task is not in: what that means
    // for this kind, this version does not know.
    let due = DueTimer {
        id: unknown,
        task_id: task.id,
        kind_code: 12,
        expected_state_code: Some(99),
    };
    let rules = engine.background.rules();
    let outcome = engine
        .background
        .store
        .fire_timer(&conn, &all, &due, "node-a", &rules, later(30))
        .await
        .expect("fired");
    assert_eq!(outcome, Outcome::Nothing);
    let back = stored_timer(&engine, unknown).await.expect("not deleted");
    assert_eq!(back.status_code, TIMER_PENDING);
    assert_eq!((back.claimed_by, back.claim_until), (None, None));
    assert_eq!(back.fires_at.unix_timestamp(), fires_at.unix_timestamp());
}
