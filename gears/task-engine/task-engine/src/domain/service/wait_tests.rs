use std::time::Duration;

use serde_json::json;
use task_engine_sdk::gts::DEFAULT_QUEUE;
use task_engine_sdk::wait::{WaitCondition, WaitGroup, WaitSpec, WaitTimeout};
use task_engine_sdk::{
    Claim, ClaimRequest, NewTask, PageRequest, Reason, Task, TaskEngineError, TaskEventType,
    TaskResult, TaskResultCode, TaskState, WaitConditionState, WaitKind, WaitMode,
    WaitTimeoutAction,
};
use time::OffsetDateTime;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::config::TaskEngineConfig;
use crate::domain::service::TickReport;
use crate::test_support::ctx_of;
use crate::test_support::engine::{EXPORT_TYPE, Engine, engine, engine_with};
use crate::test_support::queues::{LIMITED, seed};

fn tenant_user() -> SecurityContext {
    ctx_of(Uuid::new_v4(), Uuid::new_v4())
}

fn later(secs: i64) -> OffsetDateTime {
    OffsetDateTime::now_utc() + time::Duration::seconds(secs)
}

fn timer(resume_at: OffsetDateTime) -> WaitCondition {
    WaitCondition {
        key: None,
        spec: WaitSpec::Timer { resume_at },
    }
}

async fn create(engine: &Engine, ctx: &SecurityContext, key: &str, queue: &str) -> Task {
    let task = NewTask::new(EXPORT_TYPE, json!({"report_id": key}))
        .idempotency_key(key)
        .queue(queue);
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

/// Claims the one task that is ready and starts it.
async fn run(engine: &Engine, ctx: &SecurityContext, queue: &str) -> Claim {
    let mut claims = claim(engine, ctx, queue).await;
    assert_eq!(claims.len(), 1, "one task is ready");
    let claim = claims.remove(0);
    engine.work.start(ctx, &claim.lease).await.expect("started");
    claim
}

async fn tick(engine: &Engine, at: OffsetDateTime) -> TickReport {
    engine.background.fire_due_timers_only(at).await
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

async fn states(engine: &Engine, ctx: &SecurityContext, task_id: Uuid) -> Vec<WaitConditionState> {
    let conditions = engine
        .tasks
        .wait_conditions(ctx, task_id)
        .await
        .expect("conditions");
    conditions.iter().map(|condition| condition.state).collect()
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
async fn a_parked_task_frees_its_worker_and_goes_on_in_the_same_attempt() {
    let engine = engine().await;
    seed(&engine.registry);
    let ctx = tenant_user();
    // LIMITED runs two tasks of a tenant at once.
    let task = create(&engine, &ctx, "a", LIMITED).await;
    create(&engine, &ctx, "b", LIMITED).await;
    create(&engine, &ctx, "c", LIMITED).await;
    let mut claimed = claim(&engine, &ctx, LIMITED).await;
    assert_eq!(claimed.len(), 2);
    let first = claimed.remove(0);
    assert_eq!(first.task.id, task.id);
    engine
        .work
        .start(&ctx, &first.lease)
        .await
        .expect("started");

    let parked = engine
        .work
        .park(&ctx, &first.lease, &WaitGroup::timer(later(300)))
        .await
        .expect("parked");
    assert_eq!(parked.state, TaskState::Waiting);
    assert!(parked.assignment.is_none());
    // The lease is over, and the slot is free for the third task.
    let error = engine
        .work
        .complete(&ctx, &first.lease, done())
        .await
        .expect_err("the lease ended");
    assert_eq!(
        Reason::of(&TaskEngineError::from(error)),
        Some(Reason::LeaseLost)
    );
    assert_eq!(claim(&engine, &ctx, LIMITED).await.len(), 1);

    let conditions = engine
        .tasks
        .wait_conditions(&ctx, task.id)
        .await
        .expect("conditions");
    assert_eq!(conditions.len(), 1);
    assert_eq!(conditions[0].kind, WaitKind::Timer);
    assert_eq!(conditions[0].state, WaitConditionState::Pending);

    // Before its time nothing happens.
    assert_eq!(tick(&engine, later(299)).await.timers_fired, 0);
    let report = tick(&engine, later(301)).await;
    assert_eq!((report.timers_fired, report.made_ready), (1, 1));
    let back = engine.tasks.get(&ctx, task.id).await.expect("read");
    assert_eq!(back.state, TaskState::Queued);
    assert_eq!(
        states(&engine, &ctx, task.id).await,
        vec![WaitConditionState::Satisfied]
    );

    // Both slots are taken by "b" and "c": the task waits for one.
    let request = ClaimRequest {
        queues: vec![LIMITED.to_owned()],
        max_tasks: 10,
        wait: Duration::ZERO,
        worker_id: "worker-1".to_owned(),
        domain: None,
        session_id: None,
    };
    let error = engine
        .claims
        .claim(&ctx, request)
        .await
        .expect_err("no slot");
    assert_eq!(
        Reason::of(&TaskEngineError::from(error)),
        Some(Reason::ConcurrencyLimit)
    );
    assert_eq!(
        event_types(&engine, &ctx, task.id).await,
        vec![
            TaskEventType::TaskCreated,
            TaskEventType::TaskClaimed,
            TaskEventType::TaskStarted,
            TaskEventType::TaskWaiting,
            TaskEventType::WaitConditionSet,
            TaskEventType::WaitConditionSatisfied,
            TaskEventType::TaskResumed,
        ]
    );
}

#[tokio::test]
async fn the_work_goes_on_with_the_attempt_it_parked_in() {
    let engine = engine().await;
    let ctx = tenant_user();
    let task = create(&engine, &ctx, "a", DEFAULT_QUEUE).await;
    let first = run(&engine, &ctx, DEFAULT_QUEUE).await;
    engine
        .work
        .park(&ctx, &first.lease, &WaitGroup::timer(later(60)))
        .await
        .expect("parked");
    tick(&engine, later(61)).await;

    let second = run(&engine, &ctx, DEFAULT_QUEUE).await;
    assert_eq!(second.task.id, task.id);
    assert_eq!(second.lease.attempt, 1, "a wait is not a new attempt");
    assert!(second.lease.lease_epoch > first.lease.lease_epoch);
    // It can wait again, and then end.
    engine
        .work
        .park(&ctx, &second.lease, &WaitGroup::timer(later(60)))
        .await
        .expect("parked again");
    assert_eq!(
        states(&engine, &ctx, task.id).await,
        vec![WaitConditionState::Pending],
        "the conditions of the earlier wait are gone"
    );
    tick(&engine, later(61)).await;
    let third = run(&engine, &ctx, DEFAULT_QUEUE).await;
    let ended = engine
        .work
        .complete(&ctx, &third.lease, done())
        .await
        .expect("completed");
    assert_eq!(ended.state, TaskState::Completed);
}

#[tokio::test]
async fn all_waits_for_the_last_timer_and_any_for_the_first() {
    let engine = engine().await;
    let ctx = tenant_user();
    let every = create(&engine, &ctx, "all", DEFAULT_QUEUE).await;
    let lease = run(&engine, &ctx, DEFAULT_QUEUE).await.lease;
    let group = WaitGroup {
        mode: WaitMode::All,
        conditions: vec![timer(later(100)), timer(later(200))],
        timeout: None,
    };
    engine
        .work
        .park(&ctx, &lease, &group)
        .await
        .expect("parked");
    let first = create(&engine, &ctx, "any", DEFAULT_QUEUE).await;
    let lease = run(&engine, &ctx, DEFAULT_QUEUE).await.lease;
    let group = WaitGroup {
        mode: WaitMode::Any,
        ..group
    };
    engine
        .work
        .park(&ctx, &lease, &group)
        .await
        .expect("parked");

    // The first timer: `any` goes on, `all` keeps waiting for the second.
    let report = tick(&engine, later(101)).await;
    assert_eq!((report.timers_fired, report.made_ready), (2, 1));
    let read = |id| engine.tasks.get(&ctx, id);
    assert_eq!(read(first.id).await.expect("read").state, TaskState::Queued);
    assert_eq!(
        read(every.id).await.expect("read").state,
        TaskState::Waiting
    );
    assert_eq!(
        states(&engine, &ctx, first.id).await,
        vec![WaitConditionState::Satisfied, WaitConditionState::Cancelled]
    );
    assert_eq!(
        states(&engine, &ctx, every.id).await,
        vec![WaitConditionState::Satisfied, WaitConditionState::Pending]
    );
    assert_eq!(tick(&engine, later(150)).await.timers_fired, 0);
    let report = tick(&engine, later(201)).await;
    assert_eq!((report.timers_fired, report.made_ready), (1, 1));
    assert_eq!(read(every.id).await.expect("read").state, TaskState::Queued);
}

#[tokio::test]
async fn a_wait_that_takes_too_long_fails_or_resumes_the_task() {
    let engine = engine().await;
    let ctx = tenant_user();
    let group = |action| WaitGroup {
        mode: WaitMode::All,
        conditions: vec![timer(later(500))],
        timeout: Some(WaitTimeout {
            at: later(100),
            action,
        }),
    };
    let failing = create(&engine, &ctx, "fail", DEFAULT_QUEUE).await;
    let lease = run(&engine, &ctx, DEFAULT_QUEUE).await.lease;
    engine
        .work
        .park(&ctx, &lease, &group(WaitTimeoutAction::Fail))
        .await
        .expect("parked");
    let resuming = create(&engine, &ctx, "resume", DEFAULT_QUEUE).await;
    let lease = run(&engine, &ctx, DEFAULT_QUEUE).await.lease;
    engine
        .work
        .park(&ctx, &lease, &group(WaitTimeoutAction::Resume))
        .await
        .expect("parked");

    let report = tick(&engine, later(101)).await;
    assert_eq!(report.timers_fired, 2);
    let failed = engine.tasks.get(&ctx, failing.id).await.expect("read");
    assert_eq!(failed.state, TaskState::Failed);
    assert_eq!(
        failed.result.map(|result| result.code),
        Some(TaskResultCode::TimedOut)
    );
    let history = event_types(&engine, &ctx, failing.id).await;
    assert!(history.contains(&TaskEventType::WaitTimedOut));
    assert_eq!(history.last(), Some(&TaskEventType::TaskFailed));
    assert_eq!(
        states(&engine, &ctx, failing.id).await,
        vec![WaitConditionState::TimedOut]
    );

    let resumed = engine.tasks.get(&ctx, resuming.id).await.expect("read");
    assert_eq!(resumed.state, TaskState::Queued);
    assert_eq!(
        states(&engine, &ctx, resuming.id).await,
        vec![WaitConditionState::TimedOut]
    );
    // The timer of the condition itself no longer does anything.
    assert_eq!(tick(&engine, later(501)).await.timers_fired, 0);
    let again = run(&engine, &ctx, DEFAULT_QUEUE).await;
    assert_eq!(again.task.id, resuming.id);
    // The handler learns that its wait was not met in time.
    let ended: Vec<WaitConditionState> = again
        .resolved_waits
        .iter()
        .map(|condition| condition.state)
        .collect();
    assert_eq!(ended, vec![WaitConditionState::TimedOut]);
}

fn named(key: &str, resume_at: OffsetDateTime) -> WaitCondition {
    WaitCondition {
        key: Some(key.to_owned()),
        spec: WaitSpec::Timer { resume_at },
    }
}

#[tokio::test]
async fn a_task_that_goes_on_after_a_wait_brings_what_it_waited_for() {
    let engine = engine().await;
    let ctx = tenant_user();
    let task = create(&engine, &ctx, "a", DEFAULT_QUEUE).await;
    let first = run(&engine, &ctx, DEFAULT_QUEUE).await;
    assert!(
        first.resolved_waits.is_empty(),
        "a task that never waited brings nothing"
    );
    let (reminder_at, deadline_at) = (later(100), later(200));
    let group = WaitGroup {
        mode: WaitMode::Any,
        conditions: vec![
            named("reminder", reminder_at),
            named("deadline", deadline_at),
        ],
        timeout: None,
    };
    engine
        .work
        .park(&ctx, &first.lease, &group)
        .await
        .expect("parked");
    // The names are stored with the conditions.
    let stored = engine
        .tasks
        .wait_conditions(&ctx, task.id)
        .await
        .expect("conditions");
    let keys: Vec<Option<&str>> = stored
        .iter()
        .map(|condition| condition.key.as_deref())
        .collect();
    assert_eq!(keys, vec![Some("reminder"), Some("deadline")]);

    assert_eq!(tick(&engine, later(101)).await.timers_fired, 1);
    let again = run(&engine, &ctx, DEFAULT_QUEUE).await;
    assert_eq!(again.task.id, task.id);
    let brought: Vec<(Option<&str>, WaitConditionState, WaitKind)> = again
        .resolved_waits
        .iter()
        .map(|condition| (condition.key.as_deref(), condition.state, condition.kind))
        .collect();
    assert_eq!(
        brought,
        vec![
            (
                Some("reminder"),
                WaitConditionState::Satisfied,
                WaitKind::Timer
            ),
            (
                Some("deadline"),
                WaitConditionState::Cancelled,
                WaitKind::Timer
            ),
        ]
    );
    assert!(again.resolved_waits[0].resolved_at.is_some());
    assert!(
        again
            .resolved_waits
            .iter()
            .all(|condition| condition.task_id == task.id)
    );

    // A worker that gives the task back did not finish the attempt: the
    // worker that goes on with it gets the same answer.
    engine
        .work
        .release(
            &ctx,
            &again.lease,
            task_engine_sdk::ReleaseRequest::default(),
        )
        .await
        .expect("released");
    let goes_on = run(&engine, &ctx, DEFAULT_QUEUE).await;
    assert_eq!(goes_on.task.id, task.id);
    assert_eq!(goes_on.task.attempt, again.task.attempt);
    let keys: Vec<Option<&str>> = goes_on
        .resolved_waits
        .iter()
        .map(|condition| condition.key.as_deref())
        .collect();
    assert_eq!(keys, vec![Some("reminder"), Some("deadline")]);
}

#[tokio::test]
async fn each_task_of_a_claim_brings_its_own_waits_and_no_other() {
    let engine = engine().await;
    let ctx = tenant_user();
    let waited = create(&engine, &ctx, "waited", DEFAULT_QUEUE).await;
    let lease = run(&engine, &ctx, DEFAULT_QUEUE).await.lease;
    let group = WaitGroup {
        mode: WaitMode::All,
        conditions: vec![named("only", later(100))],
        timeout: None,
    };
    engine
        .work
        .park(&ctx, &lease, &group)
        .await
        .expect("parked");
    assert_eq!(tick(&engine, later(101)).await.timers_fired, 1);
    let fresh = create(&engine, &ctx, "fresh", DEFAULT_QUEUE).await;

    let claims = claim(&engine, &ctx, DEFAULT_QUEUE).await;
    assert_eq!(claims.len(), 2);
    for claim in claims {
        let keys: Vec<Option<&str>> = claim
            .resolved_waits
            .iter()
            .map(|condition| condition.key.as_deref())
            .collect();
        if claim.task.id == waited.id {
            assert_eq!(keys, vec![Some("only")]);
        } else {
            assert_eq!(claim.task.id, fresh.id);
            assert!(keys.is_empty());
        }
    }
}

#[tokio::test]
async fn a_wait_with_a_name_that_cannot_be_stored_is_refused_and_the_lease_stays() {
    let engine = engine().await;
    let ctx = tenant_user();
    create(&engine, &ctx, "a", DEFAULT_QUEUE).await;
    let lease = run(&engine, &ctx, DEFAULT_QUEUE).await.lease;
    let group = WaitGroup {
        mode: WaitMode::All,
        conditions: vec![named(&"k".repeat(129), later(100))],
        timeout: None,
    };
    let error = engine
        .work
        .park(&ctx, &lease, &group)
        .await
        .expect_err("refused");
    assert_eq!(TaskEngineError::from(error).status_code(), 400);
    engine
        .work
        .complete(&ctx, &lease, done())
        .await
        .expect("the lease is still good");
}

#[tokio::test]
async fn a_wait_the_engine_cannot_keep_is_refused_and_the_lease_stays() {
    let mut config = TaskEngineConfig::default();
    config.queue_depth.tenant_max_deferred_tasks = 1;
    let engine = engine_with(config).await;
    let ctx = tenant_user();
    let task = create(&engine, &ctx, "a", DEFAULT_QUEUE).await;
    let mut claimed = claim(&engine, &ctx, DEFAULT_QUEUE).await;
    let lease = claimed.remove(0).lease;

    // Not started yet.
    let error = engine
        .work
        .park(&ctx, &lease, &WaitGroup::timer(later(60)))
        .await
        .expect_err("not started");
    assert_eq!(TaskEngineError::from(error).status_code(), 400);
    engine.work.start(&ctx, &lease).await.expect("started");

    // A kind of a later phase.
    let mut group = WaitGroup::timer(later(60));
    group.conditions.push(WaitCondition {
        key: None,
        spec: WaitSpec::Input {
            schema: None,
            prompt: Some("approve?".to_owned()),
        },
    });
    let error = engine
        .work
        .park(&ctx, &lease, &group)
        .await
        .expect_err("a later phase");
    assert_eq!(
        Reason::of(&TaskEngineError::from(error)),
        Some(Reason::FeatureNotAvailable)
    );

    // The tenant's deferred tasks are at their limit.
    let mut scheduled = NewTask::new(EXPORT_TYPE, json!({"report_id": "b"})).idempotency_key("b");
    scheduled.run_after = Some(later(3_600));
    engine.tasks.create(&ctx, scheduled).await.expect("created");
    let error = engine
        .work
        .park(&ctx, &lease, &WaitGroup::timer(later(60)))
        .await
        .expect_err("full");
    assert_eq!(TaskEngineError::from(error).status_code(), 429);

    // After every refusal the worker still holds the task.
    assert_eq!(
        engine.tasks.get(&ctx, task.id).await.expect("read").state,
        TaskState::Running
    );
    assert!(states(&engine, &ctx, task.id).await.is_empty());
    engine
        .work
        .complete(&ctx, &lease, done())
        .await
        .expect("completed");
}

#[tokio::test]
async fn a_waiting_task_still_ends_when_its_life_is_over() {
    let engine = engine().await;
    let ctx = tenant_user();
    let mut task = NewTask::new(EXPORT_TYPE, json!({"report_id": "a"})).idempotency_key("a");
    task.timeouts.lifetime = Some(Duration::from_mins(10));
    let task = engine
        .tasks
        .create(&ctx, task)
        .await
        .expect("created")
        .task()
        .clone();
    let lease = run(&engine, &ctx, DEFAULT_QUEUE).await.lease;
    engine
        .work
        .park(&ctx, &lease, &WaitGroup::timer(later(3_600)))
        .await
        .expect("parked");

    assert_eq!(tick(&engine, later(601)).await.timers_fired, 1);
    let ended = engine.tasks.get(&ctx, task.id).await.expect("read");
    assert_eq!(ended.state, TaskState::Failed);
    // What it waited for is closed, and its timer is gone.
    assert_eq!(
        states(&engine, &ctx, task.id).await,
        vec![WaitConditionState::Cancelled]
    );
    assert_eq!(tick(&engine, later(3_601)).await.timers_fired, 0);
    // Its place in the deferred set is free again.
    let mut config_probe =
        NewTask::new(EXPORT_TYPE, json!({"report_id": "b"})).idempotency_key("b");
    config_probe.run_after = Some(later(60));
    engine
        .tasks
        .create(&ctx, config_probe)
        .await
        .expect("created");
}

#[tokio::test]
async fn a_new_attempt_is_not_told_what_an_earlier_attempt_waited_for() {
    let engine = engine().await;
    let ctx = tenant_user();
    let mut task = NewTask::new(EXPORT_TYPE, json!({"report_id": "a"})).idempotency_key("a");
    task.retry_policy = Some(task_engine_sdk::RetryPolicy {
        max_retries: 3,
        backoff: task_engine_sdk::BackoffKind::Fixed,
        base_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
        jitter: false,
    });
    let task = engine
        .tasks
        .create(&ctx, task)
        .await
        .expect("created")
        .task()
        .clone();

    // The first attempt waits, goes on, and fails in a way that is tried
    // again.
    let first = run(&engine, &ctx, DEFAULT_QUEUE).await;
    let group = WaitGroup {
        mode: WaitMode::All,
        conditions: vec![named("approval", later(100))],
        timeout: None,
    };
    engine
        .work
        .park(&ctx, &first.lease, &group)
        .await
        .expect("parked");
    assert_eq!(tick(&engine, later(101)).await.timers_fired, 1);
    let went_on = run(&engine, &ctx, DEFAULT_QUEUE).await;
    assert_eq!(went_on.resolved_waits.len(), 1);
    let error = task_engine_sdk::TaskError {
        domain: "reports".to_owned(),
        code: "BROKEN_PIPE".to_owned(),
        message: "the connection broke".to_owned(),
        retryable: true,
        fault: task_engine_sdk::Fault::Task,
        details: None,
    };
    engine
        .work
        .fail(&ctx, &went_on.lease, error)
        .await
        .expect("answered");
    engine.background.tick(later(102)).await.expect("a round");

    // The second attempt starts anew...
    let second = run(&engine, &ctx, DEFAULT_QUEUE).await;
    assert_eq!(second.task.id, task.id);
    assert_eq!(second.task.attempt, went_on.task.attempt + 1);
    assert!(second.resolved_waits.is_empty());
    // ...and when its worker gives the task back, the worker that goes on
    // with it is not told of a wait this attempt never had.
    engine
        .work
        .release(
            &ctx,
            &second.lease,
            task_engine_sdk::ReleaseRequest::default(),
        )
        .await
        .expect("released");
    let goes_on = run(&engine, &ctx, DEFAULT_QUEUE).await;
    assert_eq!(goes_on.task.attempt, second.task.attempt);
    assert!(goes_on.resolved_waits.is_empty());
    assert!(states(&engine, &ctx, task.id).await.is_empty());
}
