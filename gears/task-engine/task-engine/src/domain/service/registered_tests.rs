//! Work that runs outside the engine: registered tasks, tasks that must
//! not run twice, long leases and a cancel the worker reports itself.

use std::time::Duration;

use serde_json::{Value, json};
use task_engine_sdk::gts::DEFAULT_QUEUE;
use task_engine_sdk::{
    BackoffKind, ClaimRequest, Fault, Lease, NewTask, PageRequest, Reason, RegisterRequest,
    Registered, ReleaseRequest, RetryPolicy, Task, TaskEngineError, TaskError, TaskEvent,
    TaskEventType, TaskResult, TaskResultCode, TaskState, WORKER_CANCEL_CODE, WaitGroup,
};
use time::OffsetDateTime;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::config::{TaskEngineConfig, TaskTypeOverride};
use crate::domain::error::DomainError;
use crate::test_support::ctx_of;
use crate::test_support::engine::{
    EXPORT_TYPE, Engine, OPERATOR_TENANT, engine_with, task_type_document,
};
use crate::test_support::queues::{LIMITED, seed};

/// Work that already runs when the engine hears of it.
const RUN_TYPE: &str = "gts.cf.core.tasks.task.v1~acme.app.jobs.run.v1~";
/// Work that must not run twice, with a long lease and a cancel of its own.
const ONCE_TYPE: &str = "gts.cf.core.tasks.task.v1~acme.app.jobs.once.v1~";

const LONG_LEASE_SECS: i64 = 240;

async fn seeded(config: TaskEngineConfig) -> Engine {
    let engine = engine_with(config).await;
    seed(&engine.registry);
    let input = json!({"type": "object"});
    engine.registry.seed(
        RUN_TYPE,
        task_type_document(RUN_TYPE, &input, &json!({"registered": true})),
    );
    engine.registry.seed(
        ONCE_TYPE,
        task_type_document(
            ONCE_TYPE,
            &input,
            &json!({
                "on_worker_lost": "end",
                "worker_cancel": "allowed",
                "timeouts": {"heartbeat_timeout_secs": LONG_LEASE_SECS}
            }),
        ),
    );
    engine
}

fn tenant_user() -> SecurityContext {
    ctx_of(Uuid::new_v4(), Uuid::new_v4())
}

fn run(key: &str) -> RegisterRequest {
    RegisterRequest {
        task: NewTask::new(RUN_TYPE, json!({"run": key})).idempotency_key(key),
        worker_id: "runner-1".to_owned(),
        lease: None,
    }
}

async fn register(engine: &Engine, ctx: &SecurityContext, request: RegisterRequest) -> Registered {
    engine
        .tasks
        .register(ctx, request)
        .await
        .expect("registered")
}

fn claim_from(queue: &str, session_id: Option<Uuid>) -> ClaimRequest {
    ClaimRequest {
        queues: vec![queue.to_owned()],
        max_tasks: 10,
        wait: Duration::ZERO,
        worker_id: "worker-1".to_owned(),
        domain: None,
        session_id,
    }
}

async fn read(engine: &Engine, ctx: &SecurityContext, task_id: Uuid) -> Task {
    engine.tasks.get(ctx, task_id).await.expect("read")
}

async fn events(engine: &Engine, ctx: &SecurityContext, task_id: Uuid) -> Vec<TaskEvent> {
    let page = PageRequest {
        cursor: None,
        limit: None,
    };
    engine
        .tasks
        .events(ctx, task_id, page)
        .await
        .expect("history")
        .items
}

async fn event_types(engine: &Engine, ctx: &SecurityContext, task_id: Uuid) -> Vec<TaskEventType> {
    events(engine, ctx, task_id)
        .await
        .iter()
        .map(|event| event.event_type)
        .collect()
}

fn later(secs: i64) -> OffsetDateTime {
    OffsetDateTime::now_utc() + time::Duration::seconds(secs)
}

fn status_of(error: DomainError) -> (u16, Option<Reason>) {
    let error = TaskEngineError::from(error);
    (error.status_code(), Reason::of(&error))
}

/// The state of a task, and whether it ended by a timeout.
fn timed_out(task: &Task) -> (TaskState, bool) {
    let by_timeout = task
        .result
        .as_ref()
        .is_some_and(|result| result.code == TaskResultCode::TimedOut);
    (task.state, by_timeout)
}

fn retryable() -> TaskError {
    TaskError {
        domain: "acme".to_owned(),
        code: "FLAKY".to_owned(),
        message: "try again".to_owned(),
        retryable: true,
        fault: Fault::Worker,
        details: None,
    }
}

fn retries() -> RetryPolicy {
    RetryPolicy {
        max_retries: 5,
        backoff: BackoffKind::Fixed,
        base_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
        jitter: false,
    }
}

// ---------------------------------------------------------------- register

#[tokio::test]
async fn a_registered_task_begins_running_and_held() {
    let engine = seeded(TaskEngineConfig::default()).await;
    let ctx = tenant_user();
    let registered = register(&engine, &ctx, run("a")).await;

    assert!(!registered.replayed);
    let task = &registered.task;
    assert_eq!(task.state, TaskState::Running);
    assert_eq!(task.attempt, 1);
    let assignment = task.assignment.as_ref().expect("held from the start");
    assert_eq!(assignment.worker_id, "runner-1");
    let lease = registered.lease.expect("a lease");
    assert_eq!(lease.task_id, task.id);
    assert_eq!(lease.attempt, 1);
    assert!(lease.deadline > OffsetDateTime::now_utc());

    // It never was in a queue: no claim finds it, and its history has no
    // `queued`.
    let claimed = engine
        .claims
        .claim(&ctx, claim_from(DEFAULT_QUEUE, None))
        .await
        .expect("a round");
    assert!(claimed.claims.is_empty());
    assert_eq!(
        event_types(&engine, &ctx, task.id).await,
        vec![
            TaskEventType::TaskCreated,
            TaskEventType::TaskClaimed,
            TaskEventType::TaskStarted
        ]
    );

    // The caller is its worker: it keeps the lease alive and ends the task.
    let beat = engine
        .work
        .heartbeat(&ctx, &lease.domain, lease.session_id, &[&lease])
        .await
        .expect("renewed");
    assert!(beat.session_deadline > lease.deadline - time::Duration::seconds(1));
    let done = engine
        .work
        .complete(&ctx, &lease, TaskResult::success(Some(json!({"ok": true}))))
        .await
        .expect("completed");
    assert_eq!(done.state, TaskState::Completed);
}

#[tokio::test]
async fn a_repeated_register_returns_the_task_and_its_lease() {
    let engine = seeded(TaskEngineConfig::default()).await;
    let ctx = tenant_user();
    let first = register(&engine, &ctx, run("a")).await;
    let lease = first.lease.expect("a lease");

    let again = register(&engine, &ctx, run("a")).await;
    assert!(again.replayed);
    assert_eq!(again.task.id, first.task.id);
    assert_eq!(again.task.state, TaskState::Running);
    let same = again.lease.expect("the caller still holds it");
    assert_eq!(
        (same.lease_token, same.session_id, same.lease_epoch),
        (lease.lease_token, lease.session_id, lease.lease_epoch)
    );
    // Nothing happened twice.
    assert_eq!(event_types(&engine, &ctx, first.task.id).await.len(), 3);

    // The same key with another request is refused, as for a create.
    let mut other = run("a");
    other.task.input = json!({"run": "b"});
    let error = engine
        .tasks
        .register(&ctx, other)
        .await
        .expect_err("another request");
    assert_eq!(status_of(error).0, 400);

    // Once the task has ended there is no lease to give.
    engine
        .work
        .complete(&ctx, &lease, TaskResult::success(None))
        .await
        .expect("completed");
    let ended = register(&engine, &ctx, run("a")).await;
    assert!(ended.replayed);
    assert_eq!(ended.task.state, TaskState::Completed);
    assert!(ended.lease.is_none());
}

#[tokio::test]
async fn only_a_registered_type_is_registered_and_it_is_never_created() {
    let engine = seeded(TaskEngineConfig::default()).await;
    let ctx = tenant_user();
    let field = |error: DomainError| match error {
        DomainError::Invalid { field, .. } => field,
        other => panic!("expected a refused field, got {other:?}"),
    };

    let create = NewTask::new(RUN_TYPE, json!({})).idempotency_key("c");
    let error = engine
        .tasks
        .create(&ctx, create)
        .await
        .expect_err("refused");
    assert_eq!(field(error), "task_type");

    let mut plain = run("p");
    plain.task = NewTask::new(EXPORT_TYPE, json!({"report_id": "p"})).idempotency_key("p");
    let error = engine
        .tasks
        .register(&ctx, plain)
        .await
        .expect_err("refused");
    assert_eq!(field(error), "task_type");

    let mut scheduled = run("s");
    scheduled.task.run_after = Some(later(60));
    let error = engine
        .tasks
        .register(&ctx, scheduled)
        .await
        .expect_err("refused");
    assert_eq!(field(error), "run_after");

    let mut unnamed = run("w");
    unnamed.worker_id = "not a name".to_owned();
    let error = engine
        .tasks
        .register(&ctx, unnamed)
        .await
        .expect_err("refused");
    assert_eq!(field(error), "worker_id");

    let mut keyless = run("k");
    keyless.task.idempotency_key = None;
    assert!(engine.tasks.register(&ctx, keyless).await.is_err());
}

#[tokio::test]
async fn the_operator_makes_a_type_registered_in_the_configuration() {
    let config = TaskEngineConfig {
        task_types: vec![TaskTypeOverride {
            pattern: "gts.cf.core.tasks.task.v1~acme.app.jobs.exp*".to_owned(),
            registered: Some(true),
            ..TaskTypeOverride::default()
        }],
        ..TaskEngineConfig::default()
    };
    let engine = seeded(config).await;
    let ctx = tenant_user();
    let task = NewTask::new(EXPORT_TYPE, json!({"report_id": "r"})).idempotency_key("r");
    assert!(engine.tasks.create(&ctx, task.clone()).await.is_err());
    let request = RegisterRequest {
        task,
        worker_id: "runner-1".to_owned(),
        lease: None,
    };
    let registered = register(&engine, &ctx, request).await;
    assert_eq!(registered.task.state, TaskState::Running);
}

#[tokio::test]
async fn a_register_needs_the_right_to_create_and_to_claim() {
    let engine = seeded(TaskEngineConfig::default()).await;
    let ctx = tenant_user();
    engine.pdp.refuse("claim");
    let error = engine
        .tasks
        .register(&ctx, run("a"))
        .await
        .expect_err("refused");
    assert_eq!(status_of(error).0, 403);
    engine.pdp.allow_again();
    engine.pdp.refuse("create");
    let error = engine
        .tasks
        .register(&ctx, run("a"))
        .await
        .expect_err("refused");
    assert_eq!(status_of(error).0, 403);
    engine.pdp.allow_again();
    // A refused call left nothing behind.
    assert!(!register(&engine, &ctx, run("a")).await.replayed);
}

#[tokio::test]
async fn a_registered_task_takes_a_slot_or_fails_at_once() {
    let engine = seeded(TaskEngineConfig::default()).await;
    let ctx = tenant_user();
    let on_limited = |key: &str| {
        let mut request = run(key);
        request.task = request.task.queue(LIMITED);
        request
    };
    // The queue lets a tenant run two tasks at once.
    let first = register(&engine, &ctx, on_limited("a")).await;
    register(&engine, &ctx, on_limited("b")).await;
    let error = engine
        .tasks
        .register(&ctx, on_limited("c"))
        .await
        .expect_err("no slot");
    assert_eq!(status_of(error), (429, Some(Reason::ConcurrencyLimit)));

    // The registered tasks count for claims too: a queued task waits.
    let queued = NewTask::new(EXPORT_TYPE, json!({"report_id": "q"}))
        .idempotency_key("q")
        .queue(LIMITED);
    engine.tasks.create(&ctx, queued).await.expect("created");
    let round = engine.claims.claim(&ctx, claim_from(LIMITED, None)).await;
    assert!(round.map_or(true, |claimed| claimed.claims.is_empty()));

    // An ended task gives its slot back.
    let lease = first.lease.expect("a lease");
    engine
        .work
        .complete(&ctx, &lease, TaskResult::success(None))
        .await
        .expect("completed");
    // The refused call is not remembered: the same key works now.
    let third = register(&engine, &ctx, on_limited("c")).await;
    assert!(!third.replayed);
}

#[tokio::test]
async fn nothing_is_registered_in_a_queue_on_hold() {
    let engine = seeded(TaskEngineConfig::default()).await;
    let operator = ctx_of(Uuid::new_v4(), OPERATOR_TENANT);
    engine
        .queues
        .hold(&operator, DEFAULT_QUEUE, "maintenance".to_owned())
        .await
        .expect("held");
    let error = engine
        .tasks
        .register(&operator, run("a"))
        .await
        .expect_err("on hold");
    assert!(
        matches!(error, DomainError::InvalidState { .. }),
        "{error:?}"
    );
    engine
        .queues
        .release(&operator, DEFAULT_QUEUE, "done".to_owned())
        .await
        .expect("released");
    register(&engine, &operator, run("a")).await;
}

#[tokio::test]
async fn the_session_of_a_registered_task_holds_that_task_only() {
    let engine = seeded(TaskEngineConfig::default()).await;
    let ctx = tenant_user();
    let first = register(&engine, &ctx, run("a"))
        .await
        .lease
        .expect("a lease");
    let second = register(&engine, &ctx, run("b"))
        .await
        .lease
        .expect("a lease");
    assert_ne!(first.session_id, second.session_id);

    // A claim that names the session does not put its tasks there.
    let task = NewTask::new(EXPORT_TYPE, json!({"report_id": "q"})).idempotency_key("q");
    engine.tasks.create(&ctx, task).await.expect("created");
    let round = engine
        .claims
        .claim(&ctx, claim_from(DEFAULT_QUEUE, Some(first.session_id)))
        .await;
    if let Ok(claimed) = round {
        assert!(claimed.claims.is_empty() || claimed.session_id != Some(first.session_id));
    }
    // The registered task is untouched.
    assert_eq!(
        read(&engine, &ctx, first.task_id).await.state,
        TaskState::Running
    );
    engine
        .work
        .heartbeat(&ctx, &first.domain, first.session_id, &[&first])
        .await
        .expect("renewed");
}

// --------------------------------------------------------------- never rerun

#[tokio::test]
async fn a_registered_task_whose_worker_is_lost_ends() {
    let engine = seeded(TaskEngineConfig::default()).await;
    let ctx = tenant_user();
    let mut request = run("a");
    // Even a task that asks for retries.
    request.task.retry_policy = Some(retries());
    let registered = register(&engine, &ctx, request).await;
    let lease = registered.lease.expect("a lease");

    engine.background.tick(later(5)).await.expect("a round");
    assert_eq!(
        read(&engine, &ctx, lease.task_id).await.state,
        TaskState::Running
    );
    // No heartbeat for longer than the lease.
    let report = engine.background.tick(later(120)).await.expect("a round");
    assert_eq!(report.leases_ended, 1);
    let ended = read(&engine, &ctx, lease.task_id).await;
    assert_eq!(timed_out(&ended), (TaskState::Failed, true));
    let history = event_types(&engine, &ctx, lease.task_id).await;
    assert!(!history.contains(&TaskEventType::TaskQueued));
    assert!(history.contains(&TaskEventType::TaskTimedOut));
    assert_eq!(history.last(), Some(&TaskEventType::TaskFailed));

    // The lost worker cannot finish it any more.
    let error = engine
        .work
        .complete(&ctx, &lease, TaskResult::success(None))
        .await
        .expect_err("lost");
    assert_eq!(status_of(error).1, Some(Reason::LeaseLost));
}

#[tokio::test]
async fn a_registered_task_is_never_put_back() {
    let engine = seeded(TaskEngineConfig::default()).await;
    let ctx = tenant_user();
    let refused = |error: DomainError| {
        assert!(
            matches!(error, DomainError::InvalidState { .. }),
            "{error:?}"
        );
    };

    let mut request = run("a");
    request.task.retry_policy = Some(retries());
    let held = register(&engine, &ctx, request).await;
    let lease = held.lease.expect("a lease");
    let task_id = lease.task_id;

    refused(
        engine
            .tasks
            .pause(&ctx, task_id, "wait".to_owned())
            .await
            .expect_err("no pause"),
    );
    refused(
        engine
            .work
            .park(&ctx, &lease, &WaitGroup::timer(later(60)))
            .await
            .expect_err("no wait"),
    );
    let release = ReleaseRequest {
        reason: Some("later".to_owned()),
        ..ReleaseRequest::default()
    };
    refused(
        engine
            .work
            .release(&ctx, &lease, release)
            .await
            .expect_err("no release"),
    );
    assert_eq!(read(&engine, &ctx, task_id).await.state, TaskState::Running);

    // A failure the worker calls retryable ends the task all the same.
    let failed = engine
        .work
        .fail(&ctx, &lease, retryable())
        .await
        .expect("failed");
    assert_eq!(failed.state, TaskState::Failed);
    assert_eq!(failed.retry_count, 0);
    refused(
        engine
            .tasks
            .retry(&ctx, task_id)
            .await
            .expect_err("no retry"),
    );
    let history = event_types(&engine, &ctx, task_id).await;
    assert!(!history.contains(&TaskEventType::TaskQueued));
}

#[tokio::test]
async fn a_type_that_must_not_run_twice_ends_when_its_worker_is_lost() {
    let engine = seeded(TaskEngineConfig::default()).await;
    let ctx = tenant_user();
    let mut task = NewTask::new(ONCE_TYPE, json!({})).idempotency_key("a");
    task.retry_policy = Some(retries());
    let task = engine.tasks.create(&ctx, task).await.expect("created");
    let task_id = task.task().id;
    let mut claimed = engine
        .claims
        .claim(&ctx, claim_from(DEFAULT_QUEUE, None))
        .await
        .expect("claimed");
    let lease = claimed.claims.remove(0).lease;
    engine.work.start(&ctx, &lease).await.expect("started");

    let report = engine
        .background
        .tick(later(LONG_LEASE_SECS + 60))
        .await
        .expect("a round");
    assert_eq!(report.leases_ended, 1);
    assert_eq!(
        timed_out(&read(&engine, &ctx, task_id).await),
        (TaskState::Failed, true)
    );
    // Its own failures are still retried: only a lost worker ends it.
    let mut task = NewTask::new(ONCE_TYPE, json!({})).idempotency_key("b");
    task.retry_policy = Some(retries());
    let second = engine.tasks.create(&ctx, task).await.expect("created");
    let mut claimed = engine
        .claims
        .claim(&ctx, claim_from(DEFAULT_QUEUE, None))
        .await
        .expect("claimed");
    let lease = claimed.claims.remove(0).lease;
    engine.work.start(&ctx, &lease).await.expect("started");
    engine
        .work
        .fail(&ctx, &lease, retryable())
        .await
        .expect("failed");
    let back = read(&engine, &ctx, second.task().id).await;
    assert!(
        matches!(back.state, TaskState::Queued | TaskState::Scheduled),
        "{:?}",
        back.state
    );
}

#[tokio::test]
async fn a_revoked_worker_ends_a_task_that_must_not_run_twice() {
    let engine = seeded(TaskEngineConfig::default()).await;
    let ctx = tenant_user();
    let lease = register(&engine, &ctx, run("a"))
        .await
        .lease
        .expect("a lease");
    engine.pdp.refuse("claim");
    let error = engine
        .work
        .complete(&ctx, &lease, TaskResult::success(None))
        .await
        .expect_err("refused");
    assert_eq!(status_of(error), (403, Some(Reason::ClaimRevoked)));
    engine.pdp.allow_again();
    let ended = read(&engine, &ctx, lease.task_id).await;
    assert_eq!(timed_out(&ended), (TaskState::Failed, true));
    let history = event_types(&engine, &ctx, lease.task_id).await;
    assert!(!history.contains(&TaskEventType::TaskQueued));
}

// ---------------------------------------------------------------- long lease

#[tokio::test]
async fn a_long_lease_of_a_type_outlives_the_default_lease() {
    let engine = seeded(TaskEngineConfig::default()).await;
    let ctx = tenant_user();
    let default = i64::from(engine.config.default_lease_duration_secs);
    assert!(LONG_LEASE_SECS > 2 * default);
    let task = NewTask::new(ONCE_TYPE, json!({})).idempotency_key("a");
    let task_id = engine
        .tasks
        .create(&ctx, task)
        .await
        .expect("created")
        .task()
        .id;
    let mut claimed = engine
        .claims
        .claim(&ctx, claim_from(DEFAULT_QUEUE, None))
        .await
        .expect("claimed");
    let session = claimed.session_id;
    let lease = claimed.claims.remove(0).lease;
    assert!(lease.deadline > later(LONG_LEASE_SECS - 10));
    engine.work.start(&ctx, &lease).await.expect("started");

    // Well past the default lease, without a heartbeat: still held.
    let report = engine
        .background
        .tick(later(2 * default))
        .await
        .expect("a round");
    assert_eq!(report.leases_ended, 0);
    assert_eq!(read(&engine, &ctx, task_id).await.state, TaskState::Running);

    // A task with a shorter lease in the same session shortens it: the
    // engine must notice the loss of that task in time.
    let short = NewTask::new(EXPORT_TYPE, json!({"report_id": "s"})).idempotency_key("s");
    engine.tasks.create(&ctx, short).await.expect("created");
    let more = engine
        .claims
        .claim(&ctx, claim_from(DEFAULT_QUEUE, session))
        .await
        .expect("claimed");
    assert_eq!(more.session_id, session);
    assert_eq!(more.claims.len(), 1);
    assert!(more.claims[0].lease.deadline < later(default + 10));
}

#[tokio::test]
async fn a_register_call_asks_for_its_own_lease() {
    let engine = seeded(TaskEngineConfig::default()).await;
    let ctx = tenant_user();
    let mut request = run("a");
    request.lease = Some(Duration::from_secs(200));
    let lease = register(&engine, &ctx, request)
        .await
        .lease
        .expect("a lease");
    assert!(lease.deadline > later(190) && lease.deadline < later(210));
    let report = engine.background.tick(later(120)).await.expect("a round");
    assert_eq!(report.leases_ended, 0);
    let report = engine.background.tick(later(260)).await.expect("a round");
    assert_eq!(report.leases_ended, 1);

    // A lease outside the limits of the type is refused, not cut.
    let mut request = run("b");
    request.lease = Some(Duration::from_hours(720));
    let error = engine
        .tasks
        .register(&ctx, request)
        .await
        .expect_err("too long");
    assert_eq!(status_of(error).0, 400);
    let mut request = run("c");
    request.lease = Some(Duration::ZERO);
    assert!(engine.tasks.register(&ctx, request).await.is_err());
}

#[tokio::test]
async fn the_operator_sets_the_lease_of_a_type() {
    let mut config = TaskEngineConfig::default();
    let mut entry = TaskTypeOverride {
        pattern: RUN_TYPE.to_owned(),
        ..TaskTypeOverride::default()
    };
    entry.timeouts.heartbeat_timeout_secs = Some(3_600);
    config.task_types = vec![entry];
    let engine = seeded(config).await;
    let ctx = tenant_user();
    let lease = register(&engine, &ctx, run("a"))
        .await
        .lease
        .expect("a lease");
    assert!(lease.deadline > later(3_500));
    let report = engine.background.tick(later(1_800)).await.expect("a round");
    assert_eq!(report.leases_ended, 0);
}

// -------------------------------------------------------------- worker cancel

async fn started(engine: &Engine, ctx: &SecurityContext, task_type: &str, input: Value) -> Lease {
    let task = NewTask::new(task_type, input).idempotency_key("a");
    engine.tasks.create(ctx, task).await.expect("created");
    let mut claimed = engine
        .claims
        .claim(ctx, claim_from(DEFAULT_QUEUE, None))
        .await
        .expect("claimed");
    let lease = claimed.claims.remove(0).lease;
    engine.work.start(ctx, &lease).await.expect("started");
    lease
}

#[tokio::test]
async fn a_worker_reports_its_own_cancel_where_the_type_allows_it() {
    let engine = seeded(TaskEngineConfig::default()).await;
    let ctx = tenant_user();
    let lease = started(&engine, &ctx, ONCE_TYPE, json!({})).await;
    let before = read(&engine, &ctx, lease.task_id).await;
    assert!(!before.cancel_requested);

    let ended = engine
        .work
        .complete(
            &ctx,
            &lease,
            TaskResult::cancelled_by_worker("stopped in the lab"),
        )
        .await
        .expect("cancelled");
    assert_eq!(ended.state, TaskState::Cancelled);
    let result = ended.result.expect("a result");
    assert_eq!(result.code, TaskResultCode::Cancelled);
    assert_eq!(result.warnings[0].code, WORKER_CANCEL_CODE);

    // The history says who cancelled it and why.
    let history = events(&engine, &ctx, lease.task_id).await;
    let last = history.last().expect("an event");
    assert_eq!(last.event_type, TaskEventType::TaskCancelled);
    assert_eq!(last.data["cancelled_by"], "worker");
    assert_eq!(last.data["reason"], "stopped in the lab");
}

#[tokio::test]
async fn a_worker_cannot_cancel_a_task_nobody_asked_to_cancel() {
    let engine = seeded(TaskEngineConfig::default()).await;
    let ctx = tenant_user();
    let lease = started(&engine, &ctx, EXPORT_TYPE, json!({"report_id": "a"})).await;
    let error = engine
        .work
        .complete(&ctx, &lease, TaskResult::cancelled_by_worker("no"))
        .await
        .expect_err("forbidden");
    assert_eq!(status_of(error).0, 400);
    assert_eq!(
        read(&engine, &ctx, lease.task_id).await.state,
        TaskState::Running
    );
}

#[tokio::test]
async fn the_operator_allows_the_cancel_of_a_worker_for_a_type() {
    let config = TaskEngineConfig {
        task_types: vec![TaskTypeOverride {
            pattern: EXPORT_TYPE.to_owned(),
            worker_cancel: Some(crate::config::WorkerCancel::Allowed),
            ..TaskTypeOverride::default()
        }],
        ..TaskEngineConfig::default()
    };
    let engine = seeded(config).await;
    let ctx = tenant_user();
    let lease = started(&engine, &ctx, EXPORT_TYPE, json!({"report_id": "a"})).await;
    let ended = engine
        .work
        .complete(&ctx, &lease, TaskResult::cancelled_by_worker("stopped"))
        .await
        .expect("cancelled");
    assert_eq!(ended.state, TaskState::Cancelled);
}

#[tokio::test]
async fn a_registered_task_that_cannot_be_cancelled_is_still_cancelled_by_its_worker() {
    let config = TaskEngineConfig {
        task_types: vec![TaskTypeOverride {
            pattern: RUN_TYPE.to_owned(),
            worker_cancel: Some(crate::config::WorkerCancel::Allowed),
            ..TaskTypeOverride::default()
        }],
        ..TaskEngineConfig::default()
    };
    let engine = seeded(config).await;
    let ctx = tenant_user();
    let mut request = run("a");
    request.task.cancellable = false;
    let lease = register(&engine, &ctx, request)
        .await
        .lease
        .expect("a lease");
    let ended = engine
        .work
        .complete(&ctx, &lease, TaskResult::cancelled_by_worker("stopped"))
        .await
        .expect("cancelled");
    assert_eq!(ended.state, TaskState::Cancelled);
}

#[tokio::test]
async fn a_registered_task_counts_the_places_held_in_an_old_layout() {
    let engine = seeded(TaskEngineConfig::default()).await;
    let ctx = tenant_user();
    let on_limited = |key: &str| {
        let mut request = run(key);
        request.task = request.task.queue(LIMITED);
        request
    };
    // Two tasks of the queue still run in a shard that its counter had
    // before the limit was lowered. The queue lets three run at once.
    engine.hold_places(LIMITED, 5, 2).await;
    register(&engine, &ctx, on_limited("a")).await;
    let error = engine
        .tasks
        .register(&ctx, on_limited("b"))
        .await
        .expect_err("no slot");
    assert_eq!(status_of(error), (429, Some(Reason::ConcurrencyLimit)));
}

#[tokio::test]
async fn the_right_to_claim_must_hold_in_the_tenant_of_a_registered_task() {
    // A registered task is held from its first moment, so its creator
    // needs the right to claim as well as the right to create. The
    // decision point allows `claim` in another tenant only: no statement
    // is run under that answer, and the engine must decide it.
    let engine = seeded(TaskEngineConfig::default()).await;
    let ctx = tenant_user();
    engine.pdp.elsewhere_only_for("claim");

    let refused = engine.tasks.register(&ctx, run("a")).await;
    assert!(matches!(refused, Err(DomainError::Denied)), "{refused:?}");
    let found = engine
        .tasks
        .search(&ctx, task_engine_sdk::SearchQuery::default())
        .await
        .expect("a search");
    assert!(found.items.is_empty(), "nothing was written");

    // With the right in its own tenant the same call goes through.
    let engine = seeded(TaskEngineConfig::default()).await;
    let registered = register(&engine, &ctx, run("a")).await;
    assert_eq!(registered.task.state, TaskState::Running);
}
