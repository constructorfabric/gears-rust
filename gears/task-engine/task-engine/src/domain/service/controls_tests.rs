use std::time::Duration;

use serde_json::json;
use task_engine_sdk::gts::DEFAULT_QUEUE;
use task_engine_sdk::{
    CancelMode, CancelRequest, Claim, ClaimRequest, LeaseStatus, NewTask, PageRequest, Reason,
    ReleaseRequest, Task, TaskEngineError, TaskEventType, TaskResult, TaskResultCode, TaskState,
};
use time::OffsetDateTime;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::config::TaskEngineConfig;
use crate::domain::error::DomainError;
use crate::test_support::ctx_of;
use crate::test_support::engine::{EXPORT_TYPE, Engine, engine, engine_with};
use crate::test_support::queues::{LIMITED, seed};

fn tenant_user() -> SecurityContext {
    ctx_of(Uuid::new_v4(), Uuid::new_v4())
}

fn later(secs: i64) -> OffsetDateTime {
    OffsetDateTime::now_utc() + time::Duration::seconds(secs)
}

fn new_task(key: &str) -> NewTask {
    NewTask::new(EXPORT_TYPE, json!({"report_id": key})).idempotency_key(key)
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

async fn run(engine: &Engine, ctx: &SecurityContext, queue: &str) -> Claim {
    let mut claims = claim(engine, ctx, queue).await;
    assert_eq!(claims.len(), 1, "one task is ready");
    let claim = claims.remove(0);
    engine.work.start(ctx, &claim.lease).await.expect("started");
    claim
}

fn cancel(mode: CancelMode) -> CancelRequest {
    CancelRequest {
        mode,
        reason: Some("no longer needed".to_owned()),
    }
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

fn status(error: DomainError) -> (u16, Option<Reason>) {
    let error = TaskEngineError::from(error);
    (error.status_code(), Reason::of(&error))
}

fn result(code: TaskResultCode) -> TaskResult {
    TaskResult {
        code,
        output: None,
        error: None,
        warnings: Vec::new(),
    }
}

#[tokio::test]
async fn a_task_nobody_holds_is_cancelled_at_once() {
    let mut config = TaskEngineConfig::default();
    config.queue_depth.tenant_max_queue_depth = 1;
    let engine = engine_with(config).await;
    let ctx = tenant_user();
    let task = create(&engine, &ctx, new_task("a")).await;

    let cancelled = engine
        .tasks
        .cancel(&ctx, task.id, cancel(CancelMode::Requested))
        .await
        .expect("cancelled");
    assert_eq!(cancelled.state, TaskState::Cancelled);
    assert_eq!(
        cancelled.result.map(|result| result.code),
        Some(TaskResultCode::Cancelled)
    );
    assert_eq!(
        event_types(&engine, &ctx, task.id).await,
        vec![
            TaskEventType::TaskCreated,
            TaskEventType::TaskCancelRequested,
            TaskEventType::TaskCancelled
        ]
    );
    // No worker gets it, and its place in the queue is free.
    assert!(claim(&engine, &ctx, DEFAULT_QUEUE).await.is_empty());
    create(&engine, &ctx, new_task("b")).await;

    // A task that has ended takes no cancel.
    let error = engine
        .tasks
        .cancel(&ctx, task.id, cancel(CancelMode::Forced))
        .await
        .expect_err("ended");
    assert_eq!(status(error), (400, Some(Reason::InvalidState)));
    // Somebody from another tenant does not see the task.
    let error = engine
        .tasks
        .cancel(&tenant_user(), task.id, cancel(CancelMode::Requested))
        .await
        .expect_err("not theirs");
    assert_eq!(status(error).0, 404);
}

#[tokio::test]
async fn a_running_task_is_asked_to_stop_and_its_worker_ends_it() {
    let engine = engine().await;
    let ctx = tenant_user();
    let task = create(&engine, &ctx, new_task("a")).await;
    let lease = run(&engine, &ctx, DEFAULT_QUEUE).await.lease;

    // Before the cancel a worker cannot report `cancelled`.
    let error = engine
        .work
        .complete(&ctx, &lease, result(TaskResultCode::Cancelled))
        .await
        .expect_err("nobody asked");
    assert_eq!(status(error).0, 400);

    let asked = engine
        .tasks
        .cancel(&ctx, task.id, cancel(CancelMode::Requested))
        .await
        .expect("asked");
    assert_eq!(asked.state, TaskState::Running);
    assert!(asked.cancel_requested);
    // Asked twice, it is still one request.
    engine
        .tasks
        .cancel(&ctx, task.id, cancel(CancelMode::Requested))
        .await
        .expect("asked again");

    // The worker learns it with its heartbeat, and stops.
    let beat = engine
        .work
        .heartbeat(&ctx, &lease.domain, lease.session_id, &[&lease])
        .await
        .expect("alive");
    assert!(matches!(
        beat.leases[0].status,
        LeaseStatus::Active {
            cancel_requested: true,
            ..
        }
    ));
    let ended = engine
        .work
        .complete(&ctx, &lease, result(TaskResultCode::Cancelled))
        .await
        .expect("stopped");
    assert_eq!(ended.state, TaskState::Cancelled);
    let history = event_types(&engine, &ctx, task.id).await;
    let asks = history
        .iter()
        .filter(|event| **event == TaskEventType::TaskCancelRequested)
        .count();
    assert_eq!(asks, 1);
    assert_eq!(history.last(), Some(&TaskEventType::TaskCancelled));
}

#[tokio::test]
async fn a_graceful_cancel_ends_the_task_when_the_grace_time_is_over() {
    let engine = engine().await;
    let ctx = tenant_user();
    let slow = create(&engine, &ctx, new_task("slow")).await;
    let slow_lease = run(&engine, &ctx, DEFAULT_QUEUE).await.lease;
    let quick = create(&engine, &ctx, new_task("quick")).await;
    let quick_lease = run(&engine, &ctx, DEFAULT_QUEUE).await.lease;
    for task in [&slow, &quick] {
        let asked = engine
            .tasks
            .cancel(&ctx, task.id, cancel(CancelMode::Graceful))
            .await
            .expect("asked");
        assert_eq!(asked.state, TaskState::Running);
    }
    // One worker stops in time.
    engine
        .work
        .complete(&ctx, &quick_lease, result(TaskResultCode::Cancelled))
        .await
        .expect("stopped");

    // The default grace time is a minute.
    let fired = |at| engine.background.fire_due_timers_only(at);
    assert_eq!(fired(later(59)).await.timers_fired, 0);
    assert_eq!(fired(later(61)).await.timers_fired, 1);
    let ended = read(&engine, &ctx, slow.id).await;
    assert_eq!(ended.state, TaskState::Cancelled);
    assert_eq!(
        ended.result.map(|result| result.code),
        Some(TaskResultCode::ForciblyCancelled)
    );
    let error = engine
        .work
        .complete(&ctx, &slow_lease, result(TaskResultCode::Success))
        .await
        .expect_err("too late");
    assert_eq!(status(error).1, Some(Reason::LeaseLost));
    assert_eq!(
        read(&engine, &ctx, quick.id)
            .await
            .result
            .map(|result| result.code),
        Some(TaskResultCode::Cancelled)
    );
}

#[tokio::test]
async fn only_a_forced_cancel_ends_a_task_that_is_not_cancellable() {
    let engine = engine().await;
    seed(&engine.registry);
    let ctx = tenant_user();
    let mut task = new_task("a").queue(LIMITED);
    task.cancellable = false;
    let task = create(&engine, &ctx, task).await;
    create(&engine, &ctx, new_task("b").queue(LIMITED)).await;
    create(&engine, &ctx, new_task("c").queue(LIMITED)).await;
    // LIMITED runs two tasks of a tenant at once: "c" waits for a slot.
    let mut claimed = claim(&engine, &ctx, LIMITED).await;
    assert_eq!(claimed.len(), 2);
    let lease = claimed.remove(0).lease;
    assert_eq!(lease.task_id, task.id);
    engine.work.start(&ctx, &lease).await.expect("started");

    for mode in [CancelMode::Requested, CancelMode::Graceful] {
        let error = engine
            .tasks
            .cancel(&ctx, task.id, cancel(mode))
            .await
            .expect_err("not cancellable");
        assert_eq!(status(error), (400, Some(Reason::InvalidState)));
    }
    assert!(!read(&engine, &ctx, task.id).await.cancel_requested);

    let ended = engine
        .tasks
        .cancel(&ctx, task.id, cancel(CancelMode::Forced))
        .await
        .expect("forced");
    assert_eq!(ended.state, TaskState::Cancelled);
    assert_eq!(
        ended.result.map(|result| result.code),
        Some(TaskResultCode::ForciblyCancelled)
    );
    // The worker lost the task, and its slot went to the next one.
    let error = engine
        .work
        .complete(&ctx, &lease, result(TaskResultCode::Success))
        .await
        .expect_err("ended");
    assert_eq!(status(error).1, Some(Reason::LeaseLost));
    assert_eq!(claim(&engine, &ctx, LIMITED).await.len(), 1);
}

#[tokio::test]
async fn a_paused_task_leaves_its_queue_until_it_is_resumed() {
    let mut config = TaskEngineConfig::default();
    config.queue_depth.tenant_max_queue_depth = 1;
    let engine = engine_with(config).await;
    let ctx = tenant_user();
    let mut task = new_task("a");
    task.timeouts.queue = Some(Duration::from_mins(1));
    let task = create(&engine, &ctx, task).await;

    let paused = engine
        .tasks
        .pause(&ctx, task.id, "the customer asked".to_owned())
        .await
        .expect("paused");
    assert_eq!(paused.state, TaskState::Paused);
    let pause = paused.pause.expect("who and why");
    assert_eq!(pause.paused_by, ctx.subject_id());
    assert_eq!(pause.reason, "the customer asked");
    // Paused twice, it is still the first pause.
    let again = engine
        .tasks
        .pause(&ctx, task.id, "again".to_owned())
        .await
        .expect("still paused");
    assert_eq!(
        again.pause.map(|pause| pause.reason),
        Some("the customer asked".to_owned())
    );

    // No worker gets it, it does not time out of its queue, and its place
    // there is free for another task.
    assert!(claim(&engine, &ctx, DEFAULT_QUEUE).await.is_empty());
    let fired = |at| engine.background.fire_due_timers_only(at);
    assert_eq!(fired(later(120)).await.timers_fired, 0);
    let other = create(&engine, &ctx, new_task("b")).await;

    // A resume is never refused, even when the queue is full by now.
    let resumed = engine
        .tasks
        .resume(&ctx, task.id, "go on".to_owned())
        .await
        .expect("resumed");
    assert_eq!(resumed.state, TaskState::Queued);
    assert!(resumed.pause.is_none());
    // Resumed twice changes nothing.
    engine
        .tasks
        .resume(&ctx, task.id, "go on".to_owned())
        .await
        .expect("still queued");
    assert_eq!(
        event_types(&engine, &ctx, task.id).await,
        vec![
            TaskEventType::TaskCreated,
            TaskEventType::TaskPaused,
            TaskEventType::TaskUnpaused,
            TaskEventType::TaskQueued,
        ]
    );
    let claimed: Vec<Uuid> = claim(&engine, &ctx, DEFAULT_QUEUE)
        .await
        .iter()
        .map(|claim| claim.task.id)
        .collect();
    assert!(claimed.contains(&task.id) && claimed.contains(&other.id));
    // The queue timeout started again with the resume.
    assert_eq!(fired(later(30)).await.timers_fired, 0);
}

#[tokio::test]
async fn a_pause_needs_room_among_the_deferred_tasks() {
    let mut config = TaskEngineConfig::default();
    config.queue_depth.tenant_max_deferred_tasks = 1;
    let engine = engine_with(config).await;
    let ctx = tenant_user();
    let first = create(&engine, &ctx, new_task("a")).await;
    let second = create(&engine, &ctx, new_task("b")).await;
    engine
        .tasks
        .pause(&ctx, first.id, String::new())
        .await
        .expect("paused");
    let error = engine
        .tasks
        .pause(&ctx, second.id, String::new())
        .await
        .expect_err("full");
    assert_eq!(status(error), (429, Some(Reason::QueueDepthLimit)));
    // Nothing changed for the second task.
    let still = read(&engine, &ctx, second.id).await;
    assert_eq!(still.state, TaskState::Queued);
    assert!(still.pause.is_none());
}

#[tokio::test]
async fn a_running_task_is_paused_when_its_worker_gives_it_back() {
    let engine = engine().await;
    let ctx = tenant_user();
    let task = create(&engine, &ctx, new_task("a")).await;
    let first = run(&engine, &ctx, DEFAULT_QUEUE).await.lease;

    let flagged = engine
        .tasks
        .pause(&ctx, task.id, "maintenance".to_owned())
        .await
        .expect("flagged");
    assert_eq!(
        flagged.state,
        TaskState::Running,
        "the work is not interrupted"
    );
    assert!(flagged.pause.is_some());
    let beat = engine
        .work
        .heartbeat(&ctx, &first.domain, first.session_id, &[&first])
        .await
        .expect("alive");
    assert!(matches!(
        beat.leases[0].status,
        LeaseStatus::Active {
            pause_requested: true,
            ..
        }
    ));

    // The worker gives the task back: it is paused, not queued.
    let release = ReleaseRequest {
        delay: None,
        reason: Some("paused".to_owned()),
    };
    let back = engine
        .work
        .release(&ctx, &first, release)
        .await
        .expect("given back");
    assert_eq!(back.state, TaskState::Paused);
    assert!(claim(&engine, &ctx, DEFAULT_QUEUE).await.is_empty());

    engine
        .tasks
        .resume(&ctx, task.id, "done".to_owned())
        .await
        .expect("resumed");
    let second = run(&engine, &ctx, DEFAULT_QUEUE).await;
    assert_eq!(second.task.id, task.id);
    assert_eq!(second.lease.attempt, 1, "the work goes on in its attempt");
}

#[tokio::test]
async fn a_scheduled_task_that_is_paused_does_not_start() {
    let engine = engine().await;
    let ctx = tenant_user();
    let mut task = new_task("a");
    task.run_after = Some(later(600));
    let task = create(&engine, &ctx, task).await;
    let flagged = engine
        .tasks
        .pause(&ctx, task.id, "hold".to_owned())
        .await
        .expect("flagged");
    assert_eq!(flagged.state, TaskState::Scheduled);

    // Its start time comes: it becomes paused instead of queued.
    let report = engine.background.fire_due_timers_only(later(601)).await;
    assert_eq!((report.timers_fired, report.made_ready), (1, 0));
    assert_eq!(read(&engine, &ctx, task.id).await.state, TaskState::Paused);
    assert!(claim(&engine, &ctx, DEFAULT_QUEUE).await.is_empty());

    // A pause that ends before the start time changes nothing else.
    let mut early = new_task("b");
    early.run_after = Some(later(600));
    let early = create(&engine, &ctx, early).await;
    engine
        .tasks
        .pause(&ctx, early.id, "hold".to_owned())
        .await
        .expect("flagged");
    let resumed = engine
        .tasks
        .resume(&ctx, early.id, "go".to_owned())
        .await
        .expect("resumed");
    assert_eq!(resumed.state, TaskState::Scheduled);
    assert!(resumed.pause.is_none());

    // A paused task can still be cancelled.
    let cancelled = engine
        .tasks
        .cancel(&ctx, task.id, cancel(CancelMode::Requested))
        .await
        .expect("cancelled");
    assert_eq!(cancelled.state, TaskState::Cancelled);
}

#[tokio::test]
async fn a_control_tells_the_decision_point_whose_task_it_is() {
    let engine = engine().await;
    let ctx = tenant_user();
    let owner = Uuid::new_v4();
    let mut task = new_task("a");
    task.owner_id = Some(owner);
    let task = create(&engine, &ctx, task).await;
    // The owner subject a create names is part of its decision.
    let seen = engine.pdp.seen();
    let created = seen
        .iter()
        .find(|seen| seen.action == "create")
        .expect("asked");
    assert!(created.properties.contains(&format!("owner_id={owner}")));

    engine
        .tasks
        .pause(&ctx, task.id, "maintenance".to_owned())
        .await
        .expect("paused");
    engine
        .tasks
        .rename(&ctx, task.id, Some("report".to_owned()))
        .await
        .expect("renamed");
    engine
        .tasks
        .cancel(&ctx, task.id, cancel(CancelMode::Requested))
        .await
        .expect("cancelled");
    let seen = engine.pdp.seen();
    for action in ["pause", "update", "cancel"] {
        let asked = seen
            .iter()
            .find(|seen| seen.action == action)
            .unwrap_or_else(|| panic!("{action} was asked for"));
        assert_eq!(asked.resource_id, Some(task.id), "{action}");
        assert_eq!(asked.resource_type, EXPORT_TYPE, "{action}");
        for property in [
            format!("created_by={}", ctx.subject_id()),
            format!("owner_id={owner}"),
            format!("owner_tenant_id={}", ctx.subject_tenant_id()),
            format!("type_id={EXPORT_TYPE}"),
            format!("queue_id={}", task_engine_sdk::gts::DEFAULT_QUEUE),
        ] {
            assert!(asked.properties.contains(&property), "{action}: {property}");
        }
    }
}

/// A running task its owner asked to cancel: the worker still holds it.
async fn asked_to_cancel(engine: &Engine, ctx: &SecurityContext, task: NewTask) -> (Task, Claim) {
    // Boxed: the tests that build on this helper stay small futures.
    let task = Box::pin(create(engine, ctx, task)).await;
    let held = Box::pin(run(engine, ctx, DEFAULT_QUEUE)).await;
    let asked = engine
        .tasks
        .cancel(ctx, task.id, cancel(CancelMode::Requested))
        .await
        .expect("asked");
    assert_eq!(asked.state, TaskState::Running);
    assert!(asked.cancel_requested);
    (task, held)
}

/// The task ended as cancelled and no worker gets it again.
async fn assert_cancelled_for_good(engine: &Engine, ctx: &SecurityContext, task_id: Uuid) {
    let ended = read(engine, ctx, task_id).await;
    assert_eq!(ended.state, TaskState::Cancelled);
    assert_eq!(
        ended.result.map(|result| result.code),
        Some(TaskResultCode::Cancelled)
    );
    assert!(claim(engine, ctx, DEFAULT_QUEUE).await.is_empty());
    // Nothing comes back later either.
    engine.background.tick(later(3_600)).await.expect("a round");
    assert!(claim(engine, ctx, DEFAULT_QUEUE).await.is_empty());
    let events = event_types(engine, ctx, task_id).await;
    assert_eq!(events.last(), Some(&TaskEventType::TaskCancelled));
    assert!(!events.contains(&TaskEventType::TaskRetrying));
}

#[tokio::test]
async fn a_task_asked_to_cancel_ends_when_its_worker_gives_it_back() {
    let engine = engine().await;
    let ctx = tenant_user();
    let (task, held) = asked_to_cancel(&engine, &ctx, new_task("a")).await;

    let back = engine
        .work
        .release(
            &ctx,
            &held.lease,
            ReleaseRequest {
                delay: Some(Duration::from_secs(60)),
                reason: None,
            },
        )
        .await
        .expect("released");
    assert_eq!(back.state, TaskState::Cancelled);
    assert_cancelled_for_good(&engine, &ctx, task.id).await;
}

#[tokio::test]
async fn a_task_asked_to_cancel_is_not_tried_again_after_a_failure() {
    let engine = engine().await;
    let ctx = tenant_user();
    let mut task = new_task("a");
    task.retry_policy = Some(task_engine_sdk::RetryPolicy {
        max_retries: 3,
        backoff: task_engine_sdk::BackoffKind::Fixed,
        base_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
        jitter: false,
    });
    let (task, held) = asked_to_cancel(&engine, &ctx, task).await;

    let error = task_engine_sdk::TaskError {
        domain: "acme".to_owned(),
        code: "BROKEN_PIPE".to_owned(),
        message: "the connection broke".to_owned(),
        retryable: true,
        fault: task_engine_sdk::Fault::Task,
        details: None,
    };
    let failed = engine
        .work
        .fail(&ctx, &held.lease, error)
        .await
        .expect("answered");
    // Retries are left, but the owner does not want the task any more.
    assert_eq!(failed.state, TaskState::Cancelled);
    assert_eq!(failed.retry_count, 0);
    assert_cancelled_for_good(&engine, &ctx, task.id).await;
}

#[tokio::test]
async fn a_task_asked_to_cancel_ends_when_its_worker_is_lost() {
    let engine = engine().await;
    let ctx = tenant_user();
    let (task, held) = asked_to_cancel(&engine, &ctx, new_task("a")).await;

    // No heartbeat for longer than the lease.
    let report = engine.background.tick(later(120)).await.expect("a round");
    assert_eq!((report.sessions_expired, report.leases_ended), (1, 1));
    assert_cancelled_for_good(&engine, &ctx, task.id).await;

    // The lost worker can change nothing any more.
    let late = engine
        .work
        .complete(&ctx, &held.lease, result(TaskResultCode::Success))
        .await;
    assert!(late.is_err());
}

#[tokio::test]
async fn the_reason_of_a_pause_is_no_longer_than_its_column() {
    use crate::domain::service::tasks::PAUSE_REASON_MAX_CHARS;

    let engine = engine().await;
    let ctx = tenant_user();
    let task = create(&engine, &ctx, new_task("a")).await;

    // One character more than `pause_reason` takes: a `400`, not an
    // error of the database.
    let error = engine
        .tasks
        .pause(&ctx, task.id, "x".repeat(PAUSE_REASON_MAX_CHARS + 1))
        .await
        .expect_err("too long");
    assert_eq!(TaskEngineError::from(error).status_code(), 400);
    let seen = engine.tasks.get(&ctx, task.id).await.expect("read");
    assert!(seen.pause.is_none());

    // Characters are counted, not bytes.
    let longest = "\u{e9}".repeat(PAUSE_REASON_MAX_CHARS);
    let paused = engine
        .tasks
        .pause(&ctx, task.id, longest.clone())
        .await
        .expect("paused");
    assert_eq!(paused.pause.map(|pause| pause.reason), Some(longest));
    // The reason of a resume is only written to the history, so it may
    // be as long as any message.
    engine
        .tasks
        .resume(&ctx, task.id, "x".repeat(PAUSE_REASON_MAX_CHARS + 1))
        .await
        .expect("resumed");
}

#[tokio::test]
async fn a_cancel_wakes_a_claim_only_when_it_gives_a_slot_back() {
    let engine = engine().await;
    seed(&engine.registry);
    let ctx = tenant_user();
    // LIMITED runs two tasks of one tenant at once.
    let running = create(&engine, &ctx, new_task("r").queue(LIMITED)).await;
    let lease = run(&engine, &ctx, LIMITED).await.lease;
    let queued = create(&engine, &ctx, new_task("q").queue(LIMITED)).await;
    let before = engine.ready_signals(LIMITED).await;

    // A task no worker holds ends at once, and held no slot.
    let ended = engine
        .tasks
        .cancel(&ctx, queued.id, cancel(CancelMode::Requested))
        .await
        .expect("cancelled");
    assert_eq!(ended.state, TaskState::Cancelled);
    assert_eq!(engine.ready_signals(LIMITED).await, before);

    // A task a worker holds is only flagged: the worker keeps its slot.
    let asked = engine
        .tasks
        .cancel(&ctx, running.id, cancel(CancelMode::Requested))
        .await
        .expect("asked");
    assert_eq!(asked.state, TaskState::Running);
    assert_eq!(engine.ready_signals(LIMITED).await, before);

    // A forced cancel takes the task from its worker: the slot is free.
    let forced = engine
        .tasks
        .cancel(&ctx, running.id, cancel(CancelMode::Forced))
        .await
        .expect("ended");
    assert_eq!(forced.state, TaskState::Cancelled);
    assert_eq!(engine.ready_signals(LIMITED).await, before + 1);
    assert_eq!(lease.task_id, running.id);
}

#[tokio::test]
async fn a_policy_for_owners_gives_a_task_to_its_creator_and_hides_it_from_everybody_else() {
    let engine = engine().await;
    let tenant = Uuid::new_v4();
    let creator = ctx_of(Uuid::new_v4(), tenant);
    let colleague = ctx_of(Uuid::new_v4(), tenant);
    // The policy of the tenant: a subject reads and controls the tasks it
    // created, and no others (`created_by eq <caller>`).
    engine.pdp.limit_to_caller("created_by");
    let task = Box::pin(create(&engine, &creator, new_task("mine"))).await;
    let page = || PageRequest {
        cursor: None,
        limit: None,
    };

    // The creator reads the task and everything that hangs on it. The
    // tables of the history, the entries, the notes and the waits keep no
    // creator, so the limit is decided on the task and not in those rows.
    let read = engine.tasks.get(&creator, task.id).await.expect("read");
    assert_eq!(read.created_by, creator.subject_id());
    let history = engine
        .tasks
        .events(&creator, task.id, page())
        .await
        .expect("history");
    assert_eq!(history.items.len(), 1);
    engine
        .tasks
        .entries(&creator, task.id, page())
        .await
        .expect("entries");
    engine.tasks.notes(&creator, task.id).await.expect("notes");
    engine
        .tasks
        .wait_conditions(&creator, task.id)
        .await
        .expect("waits");

    // A colleague in the same tenant holds the same actions, and the
    // policy does not cover this task for it: the task does not exist.
    let hidden = |outcome: Result<(), DomainError>| {
        assert!(
            matches!(outcome, Err(DomainError::TaskNotFound(id)) if id == task.id),
            "{outcome:?}"
        );
    };
    hidden(engine.tasks.get(&colleague, task.id).await.map(drop));
    hidden(
        engine
            .tasks
            .events(&colleague, task.id, page())
            .await
            .map(drop),
    );
    hidden(
        engine
            .tasks
            .entries(&colleague, task.id, page())
            .await
            .map(drop),
    );
    hidden(engine.tasks.notes(&colleague, task.id).await.map(drop));
    hidden(
        engine
            .tasks
            .rename(&colleague, task.id, Some("theirs".to_owned()))
            .await
            .map(drop),
    );
    hidden(
        engine
            .tasks
            .pause(&colleague, task.id, "no".to_owned())
            .await
            .map(drop),
    );
    hidden(
        engine
            .tasks
            .cancel(&colleague, task.id, cancel(CancelMode::Requested))
            .await
            .map(drop),
    );

    // Nothing of that changed the task, and the creator controls it.
    let renamed = engine
        .tasks
        .rename(&creator, task.id, Some("mine".to_owned()))
        .await
        .expect("renamed");
    assert_eq!(renamed.name.as_deref(), Some("mine"));
    engine
        .tasks
        .pause(&creator, task.id, "wait".to_owned())
        .await
        .expect("paused");
    engine
        .tasks
        .resume(&creator, task.id, "go".to_owned())
        .await
        .expect("resumed");
    let cancelled = engine
        .tasks
        .cancel(&creator, task.id, cancel(CancelMode::Requested))
        .await
        .expect("cancelled");
    assert_eq!(cancelled.state, TaskState::Cancelled);
}

#[tokio::test]
async fn a_policy_for_one_task_type_or_one_queue_is_decided_for_one_task() {
    let engine = engine().await;
    let ctx = tenant_user();
    let task = create(&engine, &ctx, new_task("typed")).await;

    // The type and the queue of the task, as the decision point names them.
    for (property, covered) in [("type_id", EXPORT_TYPE), ("queue_id", DEFAULT_QUEUE)] {
        engine.pdp.limit(property, covered);
        engine.tasks.get(&ctx, task.id).await.expect("covered");
        engine.pdp.unlimited();
    }
    // Another type and another queue: the policy does not cover the task.
    for (property, other) in [
        (
            "type_id",
            "gts.cf.core.tasks.task.v1~acme.app.jobs.other.v1~",
        ),
        (
            "queue_id",
            "gts.cf.core.tasks.queue.v1~acme.app.jobs.other.v1",
        ),
    ] {
        engine.pdp.limit(property, other);
        let read = engine.tasks.get(&ctx, task.id).await;
        assert!(
            matches!(read, Err(DomainError::TaskNotFound(_))),
            "{property}: {read:?}"
        );
        engine.pdp.unlimited();
    }
}

#[tokio::test]
async fn one_task_is_read_before_the_decision_point_is_asked_about_it() {
    let engine = engine().await;
    let ctx = tenant_user();
    let task = create(&engine, &ctx, new_task("read")).await;

    let before = engine.pdp.seen().len();
    engine.tasks.get(&ctx, task.id).await.expect("read");
    let seen = engine.pdp.seen();
    let [asked] = &seen[before..] else {
        panic!("one question for one read: {:?}", &seen[before..]);
    };
    assert_eq!(asked.action, "read");
    assert_eq!(asked.resource_id, Some(task.id));
    assert_eq!(asked.resource_type, EXPORT_TYPE);
    for property in [
        format!("owner_tenant_id={}", ctx.subject_tenant_id()),
        format!("created_by={}", ctx.subject_id()),
        format!("type_id={EXPORT_TYPE}"),
        format!("queue_id={DEFAULT_QUEUE}"),
    ] {
        assert!(asked.properties.contains(&property), "{property}");
    }

    // A lookup for a resource gear names the task in the same way.
    let before = engine.pdp.seen().len();
    engine
        .tasks
        .lookup(
            &ctx,
            task_engine_sdk::LookupRequest {
                task_id: task.id,
                lease_epoch: 0,
                worker_subject: Uuid::new_v4(),
            },
        )
        .await
        .expect("looked up");
    let seen = engine.pdp.seen();
    assert_eq!(seen[before].action, "lookup");
    assert_eq!(seen[before].resource_id, Some(task.id));

    // A task that does not exist is not asked about; and a task of
    // another tenant is asked about with the tenant it has, so a policy
    // decides on the truth.
    let before = engine.pdp.seen().len();
    let missing = engine.tasks.get(&ctx, Uuid::now_v7()).await;
    assert!(matches!(missing, Err(DomainError::TaskNotFound(_))));
    assert_eq!(engine.pdp.seen().len(), before);

    let stranger = tenant_user();
    let foreign = engine.tasks.get(&stranger, task.id).await;
    assert!(matches!(foreign, Err(DomainError::TaskNotFound(_))));
    // A lookup too: the decision point refuses one task of another tenant
    // outright, and the answer is still that of a task that is not there.
    let request = |task_id| task_engine_sdk::LookupRequest {
        task_id,
        lease_epoch: 0,
        worker_subject: Uuid::new_v4(),
    };
    let foreign = engine.tasks.lookup(&stranger, request(task.id)).await;
    assert!(
        matches!(foreign, Err(DomainError::TaskNotFound(id)) if id == task.id),
        "{foreign:?}"
    );
    let absent = Uuid::now_v7();
    let missing = engine.tasks.lookup(&stranger, request(absent)).await;
    assert!(matches!(missing, Err(DomainError::TaskNotFound(id)) if id == absent));
    let seen = engine.pdp.seen();
    assert!(
        seen[before]
            .properties
            .contains(&format!("owner_tenant_id={}", ctx.subject_tenant_id())),
        "the tenant of the task, not of the caller"
    );
}
