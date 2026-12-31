use std::time::Duration;

use serde_json::json;
use task_engine_sdk::gts::DEFAULT_QUEUE;
use task_engine_sdk::{
    BackoffKind, Claim, ClaimRequest, Fault, NewTask, PageRequest, Reason, RetryPolicy, Task,
    TaskEngineError, TaskError, TaskEventType, TaskResult, TaskResultCode, TaskState,
};
use time::OffsetDateTime;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::config::TaskEngineConfig;
use crate::domain::error::DomainError;
use crate::test_support::ctx_of;
use crate::test_support::engine::{EXPORT_TYPE, Engine, engine, engine_with, task_type_document};

fn tenant_user() -> SecurityContext {
    ctx_of(Uuid::new_v4(), Uuid::new_v4())
}

fn policy(max_retries: u32, base_secs: u64) -> RetryPolicy {
    RetryPolicy {
        max_retries,
        backoff: BackoffKind::Exponential,
        base_delay: Duration::from_secs(base_secs),
        max_delay: Duration::from_mins(10),
        jitter: false,
    }
}

fn failure(code: &str, retryable: bool) -> TaskError {
    TaskError {
        domain: "reports".to_owned(),
        code: code.to_owned(),
        message: "the renderer crashed".to_owned(),
        retryable,
        fault: Fault::parse("dependency"),
        details: None,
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

async fn claim(engine: &Engine, ctx: &SecurityContext) -> Vec<Claim> {
    let request = ClaimRequest {
        queues: vec![DEFAULT_QUEUE.to_owned()],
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
async fn run(engine: &Engine, ctx: &SecurityContext) -> Claim {
    let mut claims = claim(engine, ctx).await;
    assert_eq!(claims.len(), 1, "one task is ready");
    let claim = claims.remove(0);
    engine.work.start(ctx, &claim.lease).await.expect("started");
    claim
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

#[tokio::test]
async fn a_retryable_failure_runs_again_after_a_growing_backoff() {
    let engine = engine().await;
    let ctx = tenant_user();
    let mut task = NewTask::new(EXPORT_TYPE, json!({"report_id": "a"})).idempotency_key("a");
    task.retry_policy = Some(policy(2, 10));
    let task = create(&engine, &ctx, task).await;

    // First failure: back in ten seconds.
    let first = run(&engine, &ctx).await;
    let waiting = engine
        .work
        .fail(&ctx, &first.lease, failure("RENDER_FAILED", true))
        .await
        .expect("to be tried again");
    assert_eq!(waiting.state, TaskState::Scheduled);
    assert_eq!(waiting.retry_count, 1);
    assert!(waiting.assignment.is_none());
    assert!(waiting.result.is_none(), "the task has not ended");
    assert!(claim(&engine, &ctx).await.is_empty());
    assert_eq!(
        engine
            .background
            .tick(later(9))
            .await
            .expect("a round")
            .timers_fired,
        0
    );
    assert_eq!(
        engine
            .background
            .tick(later(11))
            .await
            .expect("a round")
            .timers_fired,
        1
    );

    // The lease of the failed run is over.
    let error = engine
        .work
        .fail(&ctx, &first.lease, failure("RENDER_FAILED", true))
        .await
        .expect_err("the lease is gone");
    assert_eq!(
        Reason::of(&TaskEngineError::from(error)),
        Some(Reason::LeaseLost)
    );

    // Second failure: a new attempt, and twice the wait.
    let second = run(&engine, &ctx).await;
    assert_eq!(second.task.id, task.id);
    assert_eq!(second.lease.attempt, 2);
    let waiting = engine
        .work
        .fail(&ctx, &second.lease, failure("RENDER_FAILED", true))
        .await
        .expect("to be tried again");
    assert_eq!(
        (waiting.state, waiting.retry_count),
        (TaskState::Scheduled, 2)
    );
    assert_eq!(
        engine
            .background
            .tick(later(19))
            .await
            .expect("a round")
            .timers_fired,
        0
    );
    assert_eq!(
        engine
            .background
            .tick(later(21))
            .await
            .expect("a round")
            .timers_fired,
        1
    );

    // Third failure: no retry is left.
    let third = run(&engine, &ctx).await;
    assert_eq!(third.lease.attempt, 3);
    let ended = engine
        .work
        .fail(&ctx, &third.lease, failure("RENDER_FAILED", true))
        .await
        .expect("ended");
    assert_eq!(ended.state, TaskState::Failed);
    assert_eq!(ended.retry_count, 2);
    let result = ended.result.expect("a result");
    assert_eq!(result.code, TaskResultCode::Error);
    assert_eq!(
        result.error.map(|error| error.code),
        Some("RENDER_FAILED".to_owned())
    );

    let history = event_types(&engine, &ctx, task.id).await;
    let retries = history
        .iter()
        .filter(|event| **event == TaskEventType::TaskRetrying)
        .count();
    assert_eq!(retries, 2);
    assert_eq!(history.last(), Some(&TaskEventType::TaskFailed));
}

#[tokio::test]
async fn a_retry_without_backoff_is_ready_at_once() {
    let engine = engine().await;
    let ctx = tenant_user();
    let mut task = NewTask::new(EXPORT_TYPE, json!({"report_id": "a"})).idempotency_key("a");
    task.retry_policy = Some(policy(1, 0));
    create(&engine, &ctx, task).await;

    let first = run(&engine, &ctx).await;
    let back = engine
        .work
        .fail(&ctx, &first.lease, failure("RENDER_FAILED", true))
        .await
        .expect("to be tried again");
    assert_eq!(back.state, TaskState::Queued);
    let second = run(&engine, &ctx).await;
    assert_eq!(second.lease.attempt, 2);
    assert!(second.lease.lease_epoch > first.lease.lease_epoch);
}

#[tokio::test]
async fn a_final_failure_is_not_tried_again() {
    let engine = engine().await;
    let ctx = tenant_user();
    // The type never retries one of its error codes.
    let picky = "gts.cf.core.tasks.task.v1~acme.app.jobs.picky.v1~";
    engine.registry.seed(
        picky,
        task_type_document(
            picky,
            &json!({"type": "object"}),
            &json!({"retry_policy": {
                "max_retries": 5,
                "strategy": "fixed",
                "base_interval_secs": 0,
                "max_interval_secs": 0,
                "non_retryable_codes": ["BAD_INPUT"]
            }}),
        ),
    );

    // The worker says the error is final.
    create(
        &engine,
        &ctx,
        NewTask::new(picky, json!({})).idempotency_key("a"),
    )
    .await;
    let lease = run(&engine, &ctx).await.lease;
    let ended = engine
        .work
        .fail(&ctx, &lease, failure("RENDER_FAILED", false))
        .await
        .expect("ended");
    assert_eq!((ended.state, ended.retry_count), (TaskState::Failed, 0));

    // The worker says it may be retried, the type says never.
    create(
        &engine,
        &ctx,
        NewTask::new(picky, json!({})).idempotency_key("b"),
    )
    .await;
    let lease = run(&engine, &ctx).await.lease;
    let ended = engine
        .work
        .fail(&ctx, &lease, failure("BAD_INPUT", true))
        .await
        .expect("ended");
    assert_eq!((ended.state, ended.retry_count), (TaskState::Failed, 0));

    // Any other retryable error of this type is tried again.
    create(
        &engine,
        &ctx,
        NewTask::new(picky, json!({})).idempotency_key("c"),
    )
    .await;
    let lease = run(&engine, &ctx).await.lease;
    let back = engine
        .work
        .fail(&ctx, &lease, failure("RENDER_FAILED", true))
        .await
        .expect("to be tried again");
    assert_eq!((back.state, back.retry_count), (TaskState::Queued, 1));
}

#[tokio::test]
async fn a_failed_task_is_run_again_by_hand() {
    let engine = engine().await;
    let ctx = tenant_user();
    let mut task = NewTask::new(EXPORT_TYPE, json!({"report_id": "a"})).idempotency_key("a");
    task.retry_policy = Some(policy(1, 0));
    let task = create(&engine, &ctx, task).await;

    // A task that has not failed cannot be retried.
    let error = engine.tasks.retry(&ctx, task.id).await.expect_err("queued");
    let error = TaskEngineError::from(error);
    assert_eq!(error.status_code(), 400);
    assert_eq!(Reason::of(&error), Some(Reason::InvalidState));

    // Both tries fail.
    let lease = run(&engine, &ctx).await.lease;
    engine
        .work
        .fail(&ctx, &lease, failure("RENDER_FAILED", true))
        .await
        .expect("to be tried again");
    let lease = run(&engine, &ctx).await.lease;
    let failed = engine
        .work
        .fail(&ctx, &lease, failure("RENDER_FAILED", true))
        .await
        .expect("ended");
    assert_eq!((failed.state, failed.retry_count), (TaskState::Failed, 1));

    // Somebody from another tenant does not see the task at all.
    let error = engine
        .tasks
        .retry(&tenant_user(), task.id)
        .await
        .expect_err("not theirs");
    assert_eq!(TaskEngineError::from(error).status_code(), 404);

    let again = engine.tasks.retry(&ctx, task.id).await.expect("retried");
    assert_eq!(again.id, task.id);
    assert_eq!(again.state, TaskState::Queued);
    assert_eq!(again.retry_count, 0, "the retry budget is fresh");
    assert!(again.result.is_none(), "the old result is cleared");
    assert_eq!(
        event_types(&engine, &ctx, task.id).await.last(),
        Some(&TaskEventType::TaskQueued)
    );
    // A second retry finds a task that is no longer failed.
    let error = engine.tasks.retry(&ctx, task.id).await.expect_err("queued");
    assert_eq!(TaskEngineError::from(error).status_code(), 400);
    // The same create request still finds this task.
    let mut same = NewTask::new(EXPORT_TYPE, json!({"report_id": "a"})).idempotency_key("a");
    same.retry_policy = Some(policy(1, 0));
    assert_eq!(create(&engine, &ctx, same).await.id, task.id);

    // The attempts go on counting, and this time the work succeeds.
    let third = run(&engine, &ctx).await;
    assert_eq!(third.task.id, task.id);
    assert_eq!(third.lease.attempt, 3);
    let result = TaskResult {
        code: TaskResultCode::Success,
        output: None,
        error: None,
        warnings: Vec::new(),
    };
    let done = engine
        .work
        .complete(&ctx, &third.lease, result)
        .await
        .expect("completed");
    assert_eq!(done.state, TaskState::Completed);
    assert!(done.result.is_some_and(|result| result.error.is_none()));
}

#[tokio::test]
async fn a_manual_retry_needs_room_in_the_queue() {
    let mut config = TaskEngineConfig::default();
    config.queue_depth.tenant_max_queue_depth = 1;
    let engine = engine_with(config).await;
    let ctx = tenant_user();
    let first = NewTask::new(EXPORT_TYPE, json!({"report_id": "a"})).idempotency_key("a");
    let first = create(&engine, &ctx, first).await;
    let lease = run(&engine, &ctx).await.lease;
    engine
        .work
        .fail(&ctx, &lease, failure("RENDER_FAILED", false))
        .await
        .expect("ended");
    // Another task takes the only place.
    let other = NewTask::new(EXPORT_TYPE, json!({"report_id": "b"})).idempotency_key("b");
    create(&engine, &ctx, other).await;

    let error = engine.tasks.retry(&ctx, first.id).await.expect_err("full");
    assert_eq!(TaskEngineError::from(error).status_code(), 429);
    // Nothing changed: the task is still failed and can be retried later.
    let still = engine.tasks.get(&ctx, first.id).await.expect("read");
    assert_eq!(still.state, TaskState::Failed);
    assert!(still.result.is_some());
    run(&engine, &ctx).await;
    let again = engine.tasks.retry(&ctx, first.id).await.expect("retried");
    assert_eq!(again.state, TaskState::Queued);
}

/// A queue of the tests that takes every type, or only the types named.
fn seed_queue(engine: &Engine, id: &str, accepted_types: Option<&[&str]>) {
    let mut document = json!({"id": id, "tenant_fairness": "fifo", "default_priority": 100});
    if let Some(accepted) = accepted_types {
        document["accepted_types"] = json!(accepted);
    }
    engine.registry.seed(id, document);
}

/// A task in `queue` that failed for good.
async fn failed_in(engine: &Engine, ctx: &SecurityContext, queue: &str) -> Task {
    let task = NewTask::new(EXPORT_TYPE, json!({"report_id": "a"}))
        .idempotency_key("a")
        .queue(queue);
    let task = create(engine, ctx, task).await;
    let request = ClaimRequest {
        queues: vec![queue.to_owned()],
        max_tasks: 1,
        wait: Duration::ZERO,
        worker_id: "worker-1".to_owned(),
        domain: None,
        session_id: None,
    };
    let mut claims = engine
        .claims
        .claim(ctx, request)
        .await
        .expect("claimed")
        .claims;
    let lease = claims.remove(0).lease;
    engine.work.start(ctx, &lease).await.expect("started");
    let failed = engine
        .work
        .fail(ctx, &lease, failure("RENDER_FAILED", false))
        .await
        .expect("ended");
    assert_eq!(failed.state, TaskState::Failed);
    task
}

#[tokio::test]
async fn a_manual_retry_is_checked_against_the_rules_of_the_queue_as_they_are_now() {
    const QUEUE: &str = "gts.cf.core.tasks.queue.v1~acme.app.queues.reports.v1";
    let engine = engine().await;
    let ctx = tenant_user();
    seed_queue(&engine, QUEUE, None);
    let task = failed_in(&engine, &ctx, QUEUE).await;

    // The queue was restricted after the task was created: it takes the
    // types of another application only.
    seed_queue(
        &engine,
        QUEUE,
        Some(&["gts.cf.core.tasks.task.v1~other.app."]),
    );
    let error = engine
        .tasks
        .retry(&ctx, task.id)
        .await
        .expect_err("the queue no longer takes the type");
    assert!(
        matches!(&error, DomainError::Invalid { field, .. } if field == "queue"),
        "{error:?}"
    );
    assert_eq!(TaskEngineError::from(error).status_code(), 400);
    // Nothing was changed: the task is still failed, with its result.
    let read = engine.tasks.get(&ctx, task.id).await.expect("read");
    assert_eq!(read.state, TaskState::Failed);
    assert!(read.result.is_some());
    assert_ne!(
        event_types(&engine, &ctx, task.id).await.last(),
        Some(&TaskEventType::TaskQueued)
    );

    // A queue that takes the type again takes the retry.
    seed_queue(
        &engine,
        QUEUE,
        Some(&["gts.cf.core.tasks.task.v1~acme.app.jobs."]),
    );
    let again = engine.tasks.retry(&ctx, task.id).await.expect("retried");
    assert_eq!(again.state, TaskState::Queued);
    assert_eq!(again.queue, QUEUE);
}

#[tokio::test]
async fn a_manual_retry_reads_the_type_and_the_queue_as_they_are_now() {
    const ONCE: &str = "gts.cf.core.tasks.task.v1~acme.app.jobs.once.v1~";
    const QUEUE: &str = "gts.cf.core.tasks.queue.v1~acme.app.queues.reports.v1";
    let engine = engine().await;
    let ctx = tenant_user();
    let input = json!({"type": "object"});
    engine
        .registry
        .seed(ONCE, task_type_document(ONCE, &input, &json!({})));
    seed_queue(&engine, QUEUE, None);
    let task = NewTask::new(ONCE, json!({}))
        .idempotency_key("a")
        .queue(QUEUE);
    let task = create(&engine, &ctx, task).await;
    let request = ClaimRequest {
        queues: vec![QUEUE.to_owned()],
        max_tasks: 1,
        wait: Duration::ZERO,
        worker_id: "worker-1".to_owned(),
        domain: None,
        session_id: None,
    };
    let lease = engine
        .claims
        .claim(&ctx, request)
        .await
        .expect("claimed")
        .claims
        .remove(0)
        .lease;
    engine.work.start(&ctx, &lease).await.expect("started");
    engine
        .work
        .fail(&ctx, &lease, failure("RENDER_FAILED", false))
        .await
        .expect("ended");
    let refused = |error: DomainError, named: &str| {
        assert!(
            matches!(&error, DomainError::Invalid { field, .. } if field == named),
            "{error:?}"
        );
        assert_eq!(TaskEngineError::from(error).status_code(), 400);
    };

    // The type was changed to one the engine does not take: a setting
    // outside the limits of its class.
    let outside = json!({"timeouts": {"execution_timeout_secs": 999_999}});
    engine
        .registry
        .seed(ONCE, task_type_document(ONCE, &input, &outside));
    let error = engine.tasks.retry(&ctx, task.id).await.expect_err("type");
    refused(error, "task_type");
    engine
        .registry
        .seed(ONCE, task_type_document(ONCE, &input, &json!({})));

    // The queue became a dead-letter queue: it holds tasks and runs none.
    engine
        .registry
        .seed(QUEUE, json!({"id": QUEUE, "kind": "dead_letter"}));
    let error = engine.tasks.retry(&ctx, task.id).await.expect_err("queue");
    refused(error, "queue");

    let read = engine.tasks.get(&ctx, task.id).await.expect("read");
    assert_eq!(read.state, TaskState::Failed, "no retry went through");
    seed_queue(&engine, QUEUE, None);
    let again = engine.tasks.retry(&ctx, task.id).await.expect("retried");
    assert_eq!(again.state, TaskState::Queued);
}

#[tokio::test]
async fn what_was_removed_takes_no_new_tasks_and_its_tasks_run_to_the_end() {
    use types_registry_sdk::testing_platform::Seed;

    const ONCE: &str = "gts.cf.core.tasks.task.v1~acme.app.jobs.once.v1~";
    const QUEUE: &str = "gts.cf.core.tasks.queue.v1~acme.app.queues.reports.v1";
    let engine = engine().await;
    let ctx = tenant_user();
    let type_document = || task_type_document(ONCE, &json!({"type": "object"}), &json!({}));
    let queue_document = || json!({"id": QUEUE, "tenant_fairness": "fifo"});
    engine.registry.seed(ONCE, type_document());
    engine.registry.seed(QUEUE, queue_document());
    let new_task = |key: &str| {
        NewTask::new(ONCE, json!({}))
            .idempotency_key(key)
            .queue(QUEUE)
    };
    create(&engine, &ctx, new_task("a")).await;
    create(&engine, &ctx, new_task("b")).await;
    let claim = || async {
        let request = ClaimRequest {
            queues: vec![QUEUE.to_owned()],
            max_tasks: 1,
            wait: Duration::ZERO,
            worker_id: "worker-1".to_owned(),
            domain: None,
            session_id: None,
        };
        let mut claims = engine
            .claims
            .claim(&ctx, request)
            .await
            .expect("claimed")
            .claims;
        claims.remove(0).lease
    };
    let refused = |error: DomainError, named: &str| {
        assert!(
            matches!(&error, DomainError::Invalid { field, .. } if field == named),
            "{error:?}"
        );
        assert_eq!(TaskEngineError::from(error).status_code(), 400);
    };

    // The type is removed. The registry keeps it and still answers a read
    // of it; the engine takes no new task of it.
    engine
        .registry
        .seed_entity(Seed::new(ONCE, type_document()).deleted());
    let error = engine
        .tasks
        .create(&ctx, new_task("c"))
        .await
        .expect_err("a removed type");
    refused(error, "task_type");
    // A task the type already has is handed out and runs to its end.
    let lease = claim().await;
    let first = lease.task_id;
    engine.work.start(&ctx, &lease).await.expect("started");
    engine
        .work
        .fail(&ctx, &lease, failure("RENDER_FAILED", false))
        .await
        .expect("ended");
    // It is not put into the queue again by hand.
    let error = engine.tasks.retry(&ctx, first).await.expect_err("type");
    refused(error, "task_type");
    engine.registry.seed(ONCE, type_document());

    // The queue is removed: the same.
    engine
        .registry
        .seed_entity(Seed::new(QUEUE, queue_document()).deleted());
    let error = engine
        .tasks
        .create(&ctx, new_task("d"))
        .await
        .expect_err("a removed queue");
    refused(error, "queue");
    let error = engine.tasks.retry(&ctx, first).await.expect_err("queue");
    refused(error, "queue");
    let lease = claim().await;
    assert_ne!(lease.task_id, first);
    engine.work.start(&ctx, &lease).await.expect("started");
    let result = TaskResult {
        code: TaskResultCode::Success,
        output: Some(json!({})),
        error: None,
        warnings: Vec::new(),
    };
    let done = engine
        .work
        .complete(&ctx, &lease, result)
        .await
        .expect("completed");
    assert_eq!(done.state, TaskState::Completed);
    let read = engine.tasks.get(&ctx, first).await.expect("read");
    assert_eq!(read.state, TaskState::Failed, "no retry went through");

    engine.registry.seed(QUEUE, queue_document());
    let again = engine.tasks.retry(&ctx, first).await.expect("retried");
    assert_eq!(again.state, TaskState::Queued);
}

#[tokio::test]
async fn a_manual_retry_asks_to_create_as_for_a_new_task_of_the_caller() {
    let engine = engine().await;
    let tenant = Uuid::new_v4();
    let creator = ctx_of(Uuid::new_v4(), tenant);
    let colleague = ctx_of(Uuid::new_v4(), tenant);
    let failed = failed_in(&engine, &creator, DEFAULT_QUEUE).await;

    let before = engine.pdp.seen().len();
    engine
        .tasks
        .retry(&colleague, failed.id)
        .await
        .expect("retried");
    let seen = engine.pdp.seen();
    let asked = |action: &str| {
        seen[before..]
            .iter()
            .find(|asked| asked.action == action)
            .unwrap_or_else(|| panic!("no question for {action}"))
    };
    // The right to retry is asked about the task as it is: its
    // identifier and its creator.
    let retry = asked("retry");
    assert_eq!(retry.resource_id, Some(failed.id));
    assert!(
        retry
            .properties
            .contains(&format!("created_by={}", creator.subject_id()))
    );
    // The right to create is asked as for a new task of the same type in
    // the same queue, which the caller would create (DESIGN §3.3 Manual
    // retry): no task is named, and the creator is the caller.
    let create = asked("create");
    assert_eq!(create.resource_id, None);
    assert_eq!(create.resource_type, EXPORT_TYPE);
    for property in [
        format!("created_by={}", colleague.subject_id()),
        format!("owner_tenant_id={tenant}"),
        format!("type_id={EXPORT_TYPE}"),
        format!("queue_id={DEFAULT_QUEUE}"),
    ] {
        assert!(create.properties.contains(&property), "{property}");
    }
}

#[tokio::test]
async fn a_manual_retry_needs_the_right_to_create_in_the_tenant_of_the_task() {
    // An operator of another tenant may read and retry the tasks of this
    // tenant, and may create only in its own. The right to create is
    // asked about no task, so the decision point answers with the tenants
    // in which the operator may create; no row is inserted under that
    // answer, and the engine must decide it.
    let engine = engine().await;
    let creator = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let operator = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let failed = failed_in(&engine, &creator, DEFAULT_QUEUE).await;
    engine.pdp.also_allow(&[creator.subject_tenant_id()]);
    engine.pdp.own_tenant_only_for("create");

    let refused = engine.tasks.retry(&operator, failed.id).await;
    assert!(matches!(refused, Err(DomainError::Denied)), "{refused:?}");
    let still = engine.tasks.get(&operator, failed.id).await.expect("read");
    assert_eq!(still.state, TaskState::Failed);

    // With the right to create there as well, the same call goes through.
    let engine = engine_with_failed(&creator).await;
    engine.0.pdp.also_allow(&[creator.subject_tenant_id()]);
    let retried = engine
        .0
        .tasks
        .retry(&operator, engine.1)
        .await
        .expect("retried");
    assert_eq!(retried.state, TaskState::Queued);
}

/// A new engine with one failed task of `creator`.
async fn engine_with_failed(creator: &SecurityContext) -> (Engine, Uuid) {
    let engine = engine().await;
    let failed = failed_in(&engine, creator, DEFAULT_QUEUE).await;
    (engine, failed.id)
}

#[tokio::test]
async fn the_owner_of_a_task_stays_with_it_when_it_ends_and_when_it_is_retried() {
    // A policy for owners is applied to the row a search reads: the live
    // row of a task, then its ended row, then its live row again.
    let engine = engine().await;
    let tenant = Uuid::new_v4();
    let creator = ctx_of(Uuid::new_v4(), tenant);
    let owner = ctx_of(Uuid::new_v4(), tenant);
    let mut task = NewTask::new(EXPORT_TYPE, json!({"report_id": "a"})).idempotency_key("a");
    task.owner_id = Some(owner.subject_id());
    let task = create(&engine, &creator, task).await;
    let found_by_the_owner = |state: TaskState| {
        let (engine, owner, creator) = (&engine, &owner, &creator);
        async move {
            engine.pdp.limit_to_caller("owner_id");
            let query = task_engine_sdk::SearchQuery::default;
            let found = engine.tasks.search(owner, query()).await.expect("a search");
            let ids: Vec<Uuid> = found.items.iter().map(|task| task.id).collect();
            assert_eq!(ids, vec![task.id], "{state:?}");
            assert_eq!(found.items[0].state, state);
            let none = engine
                .tasks
                .search(creator, query())
                .await
                .expect("a search");
            assert!(none.items.is_empty(), "{state:?}");
            engine.pdp.unlimited();
        }
    };
    found_by_the_owner(TaskState::Queued).await;

    let request = ClaimRequest {
        queues: vec![DEFAULT_QUEUE.to_owned()],
        max_tasks: 1,
        wait: Duration::ZERO,
        worker_id: "worker-1".to_owned(),
        domain: None,
        session_id: None,
    };
    let lease = engine
        .claims
        .claim(&creator, request)
        .await
        .expect("claimed")
        .claims
        .remove(0)
        .lease;
    engine.work.start(&creator, &lease).await.expect("started");
    engine
        .work
        .fail(&creator, &lease, failure("RENDER_FAILED", false))
        .await
        .expect("ended");
    found_by_the_owner(TaskState::Failed).await;

    engine
        .tasks
        .retry(&creator, task.id)
        .await
        .expect("retried");
    found_by_the_owner(TaskState::Queued).await;
}
