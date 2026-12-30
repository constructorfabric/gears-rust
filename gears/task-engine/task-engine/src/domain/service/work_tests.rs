use std::time::Duration;

use serde_json::json;
use task_engine_sdk::gts::DEFAULT_QUEUE;
use task_engine_sdk::{
    Claim, ClaimRequest, Fault, NewTask, PageRequest, Reason, TaskEngineError, TaskEventType,
    TaskWarning,
};
use time::OffsetDateTime;

use super::*;
use crate::test_support::ctx_of;
use crate::test_support::engine::{EXPORT_TYPE, Engine, engine, engine_with};
use crate::test_support::queues::{LIMITED, seed};

fn tenant_user() -> SecurityContext {
    ctx_of(Uuid::new_v4(), Uuid::new_v4())
}

fn claim_from(queue: &str, max_tasks: u32) -> ClaimRequest {
    ClaimRequest {
        queues: vec![queue.to_owned()],
        max_tasks,
        wait: Duration::ZERO,
        worker_id: "worker-1".to_owned(),
        domain: None,
        session_id: None,
    }
}

async fn create(engine: &Engine, ctx: &SecurityContext, key: &str, queue: &str) -> Uuid {
    let task = NewTask::new(EXPORT_TYPE, json!({"report_id": key}))
        .idempotency_key(key)
        .queue(queue);
    engine
        .tasks
        .create(ctx, task)
        .await
        .expect("created")
        .task()
        .id
}

/// Creates one task and claims it.
async fn claimed(engine: &Engine, ctx: &SecurityContext) -> (Claim, Uuid) {
    create(engine, ctx, "a", DEFAULT_QUEUE).await;
    let mut answer = engine
        .claims
        .claim(ctx, claim_from(DEFAULT_QUEUE, 1))
        .await
        .expect("claimed");
    (
        answer.claims.remove(0),
        answer
            .session_id
            .expect("a claim with a task has a session"),
    )
}

/// A lease handle cannot be cloned; a test builds a second one by hand.
fn copy_of(lease: &Lease) -> Lease {
    Lease {
        task_id: lease.task_id,
        domain: lease.domain.clone(),
        session_id: lease.session_id,
        lease_token: lease.lease_token,
        lease_epoch: lease.lease_epoch,
        attempt: lease.attempt,
        deadline: lease.deadline,
        lost: lease.lost.clone(),
    }
}

fn success(output: serde_json::Value) -> TaskResult {
    TaskResult {
        code: TaskResultCode::Success,
        output: Some(output),
        error: None,
        warnings: Vec::new(),
    }
}

fn broken() -> TaskError {
    TaskError {
        domain: "reports".to_owned(),
        code: "RENDER_FAILED".to_owned(),
        message: "the renderer crashed".to_owned(),
        retryable: false,
        fault: Fault::parse("system"),
        details: Some(json!({"page": 3})),
    }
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

fn reason_of(error: DomainError) -> (u16, Option<Reason>) {
    let wire = TaskEngineError::from(error);
    (wire.status_code(), Reason::of(&wire))
}

#[tokio::test]
async fn a_task_runs_from_claim_to_completed() {
    let engine = engine().await;
    let ctx = tenant_user();
    let (claim, session_id) = claimed(&engine, &ctx).await;
    let task_id = claim.task.id;

    let started = engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("started");
    assert_eq!(started.state, TaskState::Running);
    // Starting again with the same lease changes nothing.
    let again = engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("started");
    assert_eq!(
        (again.state, again.updated_at),
        (TaskState::Running, started.updated_at)
    );

    let domain = claim.lease.domain.clone();
    let beat = engine
        .work
        .heartbeat(&ctx, &domain, session_id, &[&claim.lease])
        .await
        .expect("alive");
    assert!(beat.session_deadline > OffsetDateTime::now_utc());
    assert_eq!(beat.leases.len(), 1);
    assert_eq!(
        beat.leases[0].status,
        LeaseStatus::Active {
            pause_requested: false,
            cancel_requested: false
        }
    );

    let mut result = success(json!({"pages": 12}));
    result.code = TaskResultCode::Warning;
    result.warnings = vec![TaskWarning {
        code: "SLOW".to_owned(),
        message: "the export was slow".to_owned(),
    }];
    let done = engine
        .work
        .complete(&ctx, &claim.lease, result.clone())
        .await
        .expect("completed");
    assert_eq!(done.state, TaskState::Completed);
    assert_eq!(done.result.as_ref(), Some(&result));
    assert!(done.terminal_at.is_some());

    // Readers see the same finished task, and its whole history.
    let read = engine.tasks.get(&ctx, task_id).await.expect("read");
    assert_eq!(read.state, TaskState::Completed);
    assert_eq!(read.result, Some(result.clone()));
    assert_eq!(read.input, Some(json!({"report_id": "a"})));
    assert_eq!(
        event_types(&engine, &ctx, task_id).await,
        vec![
            TaskEventType::TaskCreated,
            TaskEventType::TaskClaimed,
            TaskEventType::TaskStarted,
            TaskEventType::TaskCompleted
        ]
    );

    // The same completion again is safe and writes nothing.
    let replay = engine
        .work
        .complete(&ctx, &claim.lease, result)
        .await
        .expect("replayed");
    assert_eq!(
        (replay.state, replay.updated_at),
        (TaskState::Completed, done.updated_at)
    );
    assert_eq!(event_types(&engine, &ctx, task_id).await.len(), 4);
    // Another result for the finished task is refused.
    let error = engine
        .work
        .fail(&ctx, &claim.lease, broken())
        .await
        .expect_err("finished");
    assert_eq!(reason_of(error), (409, Some(Reason::LeaseLost)));
    // The lease is over: the heartbeat reports it lost.
    let beat = engine
        .work
        .heartbeat(&ctx, &domain, session_id, &[&claim.lease])
        .await
        .expect("alive");
    assert_eq!(beat.leases[0].status, LeaseStatus::Lost);
}

#[tokio::test]
async fn a_failure_ends_the_task_with_its_error() {
    let engine = engine().await;
    let ctx = tenant_user();
    let (claim, _) = claimed(&engine, &ctx).await;
    engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("started");

    let failed = engine
        .work
        .fail(&ctx, &claim.lease, broken())
        .await
        .expect("failed");
    assert_eq!(failed.state, TaskState::Failed);
    let result = failed.result.expect("a result");
    assert_eq!(result.code, TaskResultCode::Error);
    assert_eq!(result.error, Some(broken()));
    assert_eq!(
        event_types(&engine, &ctx, claim.task.id).await.last(),
        Some(&TaskEventType::TaskFailed)
    );
    // A task may also end from `claimed`, without a start.
    let (claim, _) = {
        create(&engine, &ctx, "b", DEFAULT_QUEUE).await;
        let mut answer = engine
            .claims
            .claim(&ctx, claim_from(DEFAULT_QUEUE, 1))
            .await
            .expect("claimed");
        (
            answer.claims.remove(0),
            answer
                .session_id
                .expect("a claim with a task has a session"),
        )
    };
    let done = engine
        .work
        .complete(&ctx, &claim.lease, success(json!({})))
        .await
        .expect("completed");
    assert_eq!(done.state, TaskState::Completed);
}

#[tokio::test]
async fn a_stale_lease_changes_nothing() {
    let engine = engine().await;
    let ctx = tenant_user();
    let (claim, session_id) = claimed(&engine, &ctx).await;

    let mut stale = copy_of(&claim.lease);
    stale.lease_token = Uuid::new_v4();
    let error = engine.work.start(&ctx, &stale).await.expect_err("stale");
    assert_eq!(reason_of(error), (409, Some(Reason::LeaseLost)));
    let error = engine
        .work
        .complete(&ctx, &stale, success(json!({})))
        .await
        .expect_err("stale");
    assert_eq!(reason_of(error), (409, Some(Reason::LeaseLost)));
    let error = engine
        .work
        .release(
            &ctx,
            &stale,
            ReleaseRequest {
                delay: None,
                reason: None,
            },
        )
        .await
        .expect_err("stale");
    assert_eq!(reason_of(error), (409, Some(Reason::LeaseLost)));

    // The right token in the hands of another subject is as stale.
    let colleague = ctx_of(Uuid::new_v4(), ctx.subject_tenant_id());
    let error = engine
        .work
        .start(&colleague, &claim.lease)
        .await
        .expect_err("not the holder");
    assert_eq!(reason_of(error), (409, Some(Reason::LeaseLost)));
    let error = engine
        .work
        .heartbeat(&colleague, &claim.lease.domain, session_id, &[&claim.lease])
        .await
        .expect_err("not the owner of the session");
    assert_eq!(reason_of(error).0, 404);

    // Nothing changed: the holder still starts the task.
    let read = engine.tasks.get(&ctx, claim.task.id).await.expect("read");
    assert_eq!(read.state, TaskState::Claimed);
    engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("started");
    // A heartbeat for a lease that is not the caller's reports it lost.
    let beat = engine
        .work
        .heartbeat(
            &ctx,
            &claim.lease.domain,
            session_id,
            &[&stale, &claim.lease],
        )
        .await
        .expect("alive");
    assert_eq!(beat.leases[0].status, LeaseStatus::Lost);
    assert!(matches!(beat.leases[1].status, LeaseStatus::Active { .. }));
    let error = engine
        .work
        .heartbeat(&ctx, &claim.lease.domain, Uuid::new_v4(), &[])
        .await
        .expect_err("no such session");
    assert_eq!(reason_of(error).0, 404);
}

#[tokio::test]
async fn a_released_task_is_claimed_again_in_the_same_attempt() {
    let engine = engine().await;
    let ctx = tenant_user();
    let (claim, _) = claimed(&engine, &ctx).await;
    engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("started");

    let request = ReleaseRequest {
        delay: None,
        reason: Some("shutting down".to_owned()),
    };
    let released = engine
        .work
        .release(&ctx, &claim.lease, request)
        .await
        .expect("released");
    assert_eq!(released.state, TaskState::Queued);
    assert!(released.assignment.is_none());
    // The old lease is over.
    let error = engine
        .work
        .complete(&ctx, &claim.lease, success(json!({})))
        .await
        .expect_err("released");
    assert_eq!(reason_of(error), (409, Some(Reason::LeaseLost)));

    let mut answer = engine
        .claims
        .claim(&ctx, claim_from(DEFAULT_QUEUE, 1))
        .await
        .expect("claimed");
    let second = answer.claims.remove(0);
    assert_eq!(second.task.id, claim.task.id);
    // No attempt was used; the fence for systems outside the engine grew.
    assert_eq!(second.lease.attempt, 1);
    assert_eq!(second.lease.lease_epoch, claim.lease.lease_epoch + 1);
    assert_ne!(second.lease.lease_token, claim.lease.lease_token);
    assert_eq!(
        event_types(&engine, &ctx, claim.task.id).await,
        vec![
            TaskEventType::TaskCreated,
            TaskEventType::TaskClaimed,
            TaskEventType::TaskStarted,
            TaskEventType::TaskQueued,
            TaskEventType::TaskClaimed
        ]
    );

    // With a delay the task waits as `scheduled` and is not offered.
    let request = ReleaseRequest {
        delay: Some(Duration::from_secs(600)),
        reason: None,
    };
    let delayed = engine
        .work
        .release(&ctx, &second.lease, request)
        .await
        .expect("released");
    assert_eq!(delayed.state, TaskState::Scheduled);
    assert!(
        delayed
            .run_after
            .is_some_and(|at| at > OffsetDateTime::now_utc())
    );
    let answer = engine
        .claims
        .claim(&ctx, claim_from(DEFAULT_QUEUE, 1))
        .await
        .expect("claimed");
    assert!(answer.claims.is_empty());
}

#[tokio::test]
async fn ending_or_releasing_a_task_frees_its_slots_and_its_place() {
    let mut config = TaskEngineConfig::default();
    config.queue_depth.tenant_max_queue_depth = 4;
    let engine = engine_with(config).await;
    seed(&engine.registry);
    let ctx = tenant_user();
    // LIMITED runs two tasks of one tenant at once.
    for n in 0..4 {
        create(&engine, &ctx, &format!("t{n}"), LIMITED).await;
    }
    let take = |max| engine.claims.claim(&ctx, claim_from(LIMITED, max));
    let mut first = take(4).await.expect("claimed").claims;
    assert_eq!(first.len(), 2);
    assert!(take(4).await.is_err(), "both slots are in use");

    let done = first.remove(0);
    engine
        .work
        .complete(&ctx, &done.lease, success(json!({})))
        .await
        .expect("completed");
    let mut next = take(4).await.expect("claimed").claims;
    assert_eq!(next.len(), 1, "one slot came back");

    let back = next.remove(0);
    let request = ReleaseRequest {
        delay: None,
        reason: None,
    };
    engine
        .work
        .release(&ctx, &back.lease, request)
        .await
        .expect("released");
    assert_eq!(
        take(4).await.expect("claimed").claims.len(),
        1,
        "the slot came back again"
    );

    // Two tasks are queued or running, one is finished: two places of the
    // four are free again for new tasks.
    create(&engine, &ctx, "t4", LIMITED).await;
    create(&engine, &ctx, "t5", LIMITED).await;
}

#[tokio::test]
async fn a_worker_that_lost_its_access_loses_the_task() {
    let engine = engine().await;
    let owner = tenant_user();
    let task_id = create(&engine, &owner, "a", DEFAULT_QUEUE).await;
    // A platform worker of another tenant that may serve the owner's tenant.
    let worker = tenant_user();
    engine.pdp.also_allow(&[owner.subject_tenant_id()]);
    let mut answer = engine
        .claims
        .claim(&worker, claim_from(DEFAULT_QUEUE, 1))
        .await
        .expect("claimed");
    let claim = answer.claims.remove(0);
    engine
        .work
        .start(&worker, &claim.lease)
        .await
        .expect("started");

    // The grant is narrowed: the policy still allows the call, but its
    // constraints no longer cover the task.
    engine.pdp.only_own_tenant();
    let error = engine
        .work
        .complete(&worker, &claim.lease, success(json!({})))
        .await
        .expect_err("revoked");
    assert_eq!(reason_of(error), (403, Some(Reason::ClaimRevoked)));
    // The task did not stay with the worker: it is queued again.
    let read = engine.tasks.get(&owner, task_id).await.expect("read");
    assert_eq!(read.state, TaskState::Queued);
    assert!(read.assignment.is_none());
    // Asking again finds no lease.
    let error = engine
        .work
        .start(&worker, &claim.lease)
        .await
        .expect_err("over");
    assert_eq!(reason_of(error), (409, Some(Reason::LeaseLost)));

    // An explicit refusal does the same.
    let mut answer = engine
        .claims
        .claim(&owner, claim_from(DEFAULT_QUEUE, 1))
        .await
        .expect("claimed");
    let claim = answer.claims.remove(0);
    engine.pdp.refuse("claim");
    let error = engine
        .work
        .start(&owner, &claim.lease)
        .await
        .expect_err("refused");
    assert_eq!(reason_of(error), (403, Some(Reason::ClaimRevoked)));
    engine.pdp.allow_again();
    let read = engine.tasks.get(&owner, task_id).await.expect("read");
    assert_eq!(read.state, TaskState::Queued);
    let history = event_types(&engine, &owner, task_id).await;
    assert_eq!(history.last(), Some(&TaskEventType::TaskQueued));
}

#[tokio::test]
async fn results_a_worker_may_not_report_are_refused() {
    let engine = engine().await;
    let ctx = tenant_user();
    let (claim, _) = claimed(&engine, &ctx).await;
    let field = |error: DomainError| match error {
        DomainError::Invalid { field, .. } => field,
        other => panic!("expected a refused field, got {other:?}"),
    };
    let complete = |result: TaskResult| engine.work.complete(&ctx, &claim.lease, result);

    let mut engine_only = success(json!({}));
    engine_only.code = TaskResultCode::TimedOut;
    assert_eq!(
        field(complete(engine_only).await.expect_err("refused")),
        "result.code"
    );
    let mut no_error = success(json!({}));
    no_error.code = TaskResultCode::Error;
    assert_eq!(
        field(complete(no_error).await.expect_err("refused")),
        "result.error"
    );
    let mut stray_error = success(json!({}));
    stray_error.error = Some(broken());
    assert_eq!(
        field(complete(stray_error).await.expect_err("refused")),
        "result.error"
    );
    let mut unnamed = broken();
    unnamed.code = String::new();
    let error = engine
        .work
        .fail(&ctx, &claim.lease, unnamed)
        .await
        .expect_err("refused");
    assert_eq!(field(error), "error.code");
    let mut not_asked = success(json!({}));
    not_asked.code = TaskResultCode::Cancelled;
    not_asked.output = None;
    assert_eq!(
        field(complete(not_asked).await.expect_err("refused")),
        "result.code"
    );
    let mut other_domain = copy_of(&claim.lease);
    other_domain.domain = DomainId("eu".to_owned());
    let error = engine
        .work
        .start(&ctx, &other_domain)
        .await
        .expect_err("refused");
    assert_eq!(reason_of(error), (400, Some(Reason::TaskDomainMismatch)));

    // None of this touched the task or the lease.
    let read = engine.tasks.get(&ctx, claim.task.id).await.expect("read");
    assert_eq!(read.state, TaskState::Claimed);
    engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("started");
}

#[tokio::test]
async fn an_output_is_checked_against_the_type_and_the_size_limit() {
    let config = TaskEngineConfig {
        max_payload_size_bytes: 2_048,
        ..TaskEngineConfig::default()
    };
    let engine = engine_with(config).await;
    let typed = "gts.cf.core.tasks.task.v1~acme.app.reports.render.v1~";
    engine.registry.seed(
        typed,
        json!({
            "$id": format!("gts://{typed}"),
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "allOf": [
                {"$ref": "gts://gts.cf.core.tasks.task.v1~"},
                {"type": "object", "properties": {
                    "input": {"type": "object"},
                    "output": {
                        "type": "object",
                        "properties": {"pages": {"type": "integer"}},
                        "required": ["pages"]
                    }
                }}
            ],
            "x-gts-traits": {}
        }),
    );
    let ctx = tenant_user();
    let task = NewTask::new(typed, json!({})).idempotency_key("a");
    let task_id = engine
        .tasks
        .create(&ctx, task)
        .await
        .expect("created")
        .task()
        .id;
    let mut answer = engine
        .claims
        .claim(&ctx, claim_from(DEFAULT_QUEUE, 1))
        .await
        .expect("claimed");
    let claim = answer.claims.remove(0);
    engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("started");

    let error = engine
        .work
        .complete(&ctx, &claim.lease, success(json!({"pages": "many"})))
        .await
        .expect_err("wrong type");
    assert!(
        matches!(&error, DomainError::Invalid { field, .. } if field.starts_with("result.output")),
        "{error:?}"
    );
    let big = json!({"pages": 1, "notes": "x".repeat(4_000)});
    let error = engine
        .work
        .complete(&ctx, &claim.lease, success(big))
        .await
        .expect_err("too large");
    assert_eq!(TaskEngineError::from(error).status_code(), 413);

    // An output that is too large is not read against its schema: its
    // size is checked first, and nothing is looked up or asked for it.
    let asked = |engine: &Engine| {
        use types_registry_sdk::testing_platform::Call;
        engine.registry.calls(Call::BatchGet)
            + engine.registry.calls(Call::BatchResolve)
            + engine.registry.calls(Call::List)
    };
    let (looked_up, decided) = (asked(&engine), engine.pdp.seen().len());
    let big_and_wrong = json!({"pages": "many", "notes": "x".repeat(4_000)});
    let error = engine
        .work
        .complete(&ctx, &claim.lease, success(big_and_wrong))
        .await
        .expect_err("too large");
    assert!(
        matches!(
            error,
            DomainError::PayloadTooLarge {
                field: "output",
                limit: 2_048,
                ..
            }
        ),
        "{error:?}"
    );
    assert_eq!(asked(&engine), looked_up, "the registry was not asked");
    assert_eq!(engine.pdp.seen().len(), decided, "no decision was asked");
    // An output that fails with an error result is measured too.
    let failed_big = TaskResult {
        code: TaskResultCode::Error,
        output: Some(json!({"notes": "x".repeat(4_000)})),
        error: Some(broken()),
        warnings: Vec::new(),
    };
    let error = engine
        .work
        .complete(&ctx, &claim.lease, failed_big)
        .await
        .expect_err("too large");
    assert!(
        matches!(
            error,
            DomainError::PayloadTooLarge {
                field: "output",
                ..
            }
        ),
        "{error:?}"
    );

    // The task still runs and the lease is still good.
    let read = engine.tasks.get(&ctx, task_id).await.expect("read");
    assert_eq!(read.state, TaskState::Running);
    let done = engine
        .work
        .complete(&ctx, &claim.lease, success(json!({"pages": 3})))
        .await
        .expect("completed");
    assert_eq!(done.state, TaskState::Completed);
}

fn percent(percent: u8) -> Progress {
    Progress {
        percent,
        ..Progress::default()
    }
}

/// The progress of a task as the database has it: read on a second node,
/// which has no report of the task in its own memory.
async fn stored_percent(other: &Engine, ctx: &SecurityContext, task_id: Uuid) -> Option<u8> {
    let task = other.tasks.get(ctx, task_id).await.expect("the task");
    task.progress.map(|progress| progress.percent)
}

#[tokio::test]
async fn a_progress_report_that_waits_is_written_without_another_call_of_the_worker() {
    let engine = engine().await;
    let other = engine.other_node();
    let ctx = tenant_user();
    let (claim, _) = claimed(&engine, &ctx).await;
    let id = claim.lease.task_id;
    engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("started");

    // The first report of a lease is written at once; the next one comes
    // inside the flush interval and waits in memory.
    engine
        .work
        .progress(&ctx, &claim.lease, percent(10))
        .await
        .expect("a report");
    engine
        .work
        .progress(&ctx, &claim.lease, percent(20))
        .await
        .expect("a report");
    assert_eq!(stored_percent(&other, &ctx, id).await, Some(10));

    // Inside the interval the flush leaves it alone.
    let pass = engine.work.flush_due_progress().await;
    assert_eq!((pass.written, pass.dropped, pass.held), (0, 0, 1));
    // The last pass of a node writes what waits, with no call of the worker.
    let pass = engine.work.flush_all_progress().await;
    assert_eq!(pass.written, 1);
    assert_eq!(stored_percent(&other, &ctx, id).await, Some(20));
    // Nothing is left to write.
    assert_eq!(engine.work.flush_all_progress().await.written, 0);
}

#[tokio::test]
async fn the_report_of_a_task_that_ended_on_another_node_leaves_the_memory() {
    let engine = engine().await;
    let other = engine.other_node();
    let ctx = tenant_user();
    let (claim, _) = claimed(&engine, &ctx).await;
    engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("started");
    for report in [10, 20] {
        engine
            .work
            .progress(&ctx, &claim.lease, percent(report))
            .await
            .expect("a report");
    }
    assert_eq!(engine.work.flush_due_progress().await.held, 1);

    // The worker completes the task through the other node: this node
    // gets no call that would tell it.
    other
        .work
        .complete(&ctx, &copy_of(&claim.lease), success(json!({})))
        .await
        .expect("completed");

    // The write of the report finds no lease, and the report is dropped.
    let pass = engine.work.flush_all_progress().await;
    assert_eq!((pass.written, pass.dropped, pass.held), (0, 1, 0));
}

#[tokio::test]
async fn a_later_report_written_by_another_node_is_shown_and_not_the_one_held_here() {
    let engine = engine().await;
    let other = engine.other_node();
    let ctx = tenant_user();
    let (claim, _) = claimed(&engine, &ctx).await;
    let id = claim.lease.task_id;
    engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("started");

    // This node wrote 10 and holds 20 in memory, inside the flush interval.
    for report in [10, 20] {
        engine
            .work
            .progress(&ctx, &claim.lease, percent(report))
            .await
            .expect("a report");
    }
    let shown = |task: Task| task.progress.map(|progress| progress.percent);
    assert_eq!(
        shown(engine.tasks.get(&ctx, id).await.expect("read")),
        Some(20),
        "the report held here is later than the stored one"
    );
    assert_eq!(stored_percent(&other, &ctx, id).await, Some(10));

    // The worker sends its next report through the other node, which
    // writes it at once. The pause keeps the two times apart in the
    // precision they are stored with.
    tokio::time::sleep(Duration::from_millis(20)).await;
    other
        .work
        .progress(&ctx, &copy_of(&claim.lease), percent(30))
        .await
        .expect("a report");

    // Both nodes show the later report, not each its own.
    assert_eq!(
        shown(engine.tasks.get(&ctx, id).await.expect("read")),
        Some(30),
        "the stored report is later than the one held here"
    );
    assert_eq!(stored_percent(&other, &ctx, id).await, Some(30));
}

/// Two nodes and a running task whose worker reported 10 and 20 through
/// the first node (10 is written, 20 waits in its memory) and then 30
/// through the second one, which wrote it.
async fn reports_through_two_nodes() -> (Engine, Engine, SecurityContext, Claim) {
    let engine = engine().await;
    let other = engine.other_node();
    let ctx = tenant_user();
    let (claim, _) = claimed(&engine, &ctx).await;
    engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("started");
    for report in [10, 20] {
        engine
            .work
            .progress(&ctx, &claim.lease, percent(report))
            .await
            .expect("a report");
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    other
        .work
        .progress(&ctx, &copy_of(&claim.lease), percent(30))
        .await
        .expect("a report");
    (engine, other, ctx, claim)
}

#[tokio::test]
async fn a_node_does_not_write_the_report_it_held_over_a_later_one() {
    let (engine, other, ctx, claim) = Box::pin(reports_through_two_nodes()).await;
    let id = claim.lease.task_id;
    // A third node holds no report of the task: it shows what is stored.
    let third = engine.other_node();
    assert_eq!(stored_percent(&third, &ctx, id).await, Some(30));

    // The first node writes what waits in its memory. Its report of 20 is
    // older than the stored one and is not written over it.
    let pass = engine.work.flush_all_progress().await;
    assert_eq!(pass.written, 0);
    assert!(pass.dropped >= 1, "{pass:?}");
    assert_eq!(stored_percent(&third, &ctx, id).await, Some(30));
    // Nothing is left to write, and the lease of the worker holds: its
    // next report through the first node is taken and stored.
    assert_eq!(engine.work.flush_all_progress().await.written, 0);
    engine
        .work
        .progress(&ctx, &claim.lease, percent(40))
        .await
        .expect("the lease holds");
    engine.work.flush_all_progress().await;
    for node in [&engine, &other, &third] {
        assert_eq!(stored_percent(node, &ctx, id).await, Some(40));
    }
}

#[tokio::test]
async fn a_task_does_not_end_with_a_report_older_than_the_one_it_has() {
    let (engine, other, ctx, claim) = Box::pin(reports_through_two_nodes()).await;
    let id = claim.lease.task_id;

    // The worker completes the task through the first node, which still
    // holds the report of 20. The end writes what waits, but not over the
    // later report; and a report that is not written is no reason to
    // refuse the result.
    let done = engine
        .work
        .complete(&ctx, &claim.lease, success(json!({})))
        .await
        .expect("completed");
    assert_eq!(done.state, TaskState::Completed);
    for node in [&engine, &other, &engine.other_node()] {
        assert_eq!(stored_percent(node, &ctx, id).await, Some(30));
    }
}

#[tokio::test]
async fn a_report_that_is_not_later_than_the_stored_one_does_not_end_the_lease() {
    let engine = engine().await;
    let ctx = tenant_user();
    let (claim, _) = claimed(&engine, &ctx).await;
    let id = claim.lease.task_id;
    engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("started");
    // A node whose clock is ahead wrote a report of this lease.
    let fence = Fence {
        task_id: id,
        lease_token: claim.lease.lease_token,
        subject: ctx.subject_id(),
    };
    let ahead = OffsetDateTime::now_utc() + time::Duration::hours(1);
    let report = Progress {
        reported_at: Some(ahead),
        ..percent(70)
    };
    let saved = {
        let conn = engine.db.conn().expect("a connection");
        engine
            .store
            .save_progress(
                &conn,
                &toolkit_security::AccessScope::allow_all(),
                &fence,
                &crate::domain::progress::to_json(&report),
                ahead,
            )
            .await
            .expect("an answer")
    };
    assert_eq!(saved, ProgressSaved::Written);

    // The first report through this node is written at once. It is not
    // later than the stored one, so it is not written, and that is no
    // error of the worker: its lease holds.
    engine
        .work
        .progress(&ctx, &claim.lease, percent(40))
        .await
        .expect("the lease holds");
    assert_eq!(
        stored_percent(&engine.other_node(), &ctx, id).await,
        Some(70)
    );
    let done = engine
        .work
        .complete(&ctx, &claim.lease, success(json!({})))
        .await
        .expect("completed");
    assert_eq!(done.state, TaskState::Completed);
    assert_eq!(stored_percent(&engine, &ctx, id).await, Some(70));
}

#[tokio::test]
async fn a_task_that_ended_on_another_node_shows_its_stored_progress_on_every_node() {
    let engine = engine().await;
    let other = engine.other_node();
    let ctx = tenant_user();
    let (claim, _) = claimed(&engine, &ctx).await;
    let id = claim.lease.task_id;
    engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("started");
    for report in [10, 20] {
        engine
            .work
            .progress(&ctx, &claim.lease, percent(report))
            .await
            .expect("a report");
    }

    // The worker completes the task through the other node. This node
    // still holds the report of 20, later than the stored one and under
    // the lease token the finished task keeps.
    other
        .work
        .complete(&ctx, &copy_of(&claim.lease), success(json!({})))
        .await
        .expect("completed");

    let here = engine.tasks.get(&ctx, id).await.expect("read");
    let there = other.tasks.get(&ctx, id).await.expect("read");
    assert_eq!(here.state, TaskState::Completed);
    assert_eq!(
        here.progress, there.progress,
        "a finished task shows what was stored with its end"
    );
    assert_eq!(
        here.progress.map(|progress| progress.percent),
        Some(10),
        "not the report this node never wrote"
    );
}

/// An engine whose tasks may carry 1 KiB of payload.
async fn small_payloads() -> Engine {
    engine_with(TaskEngineConfig {
        max_payload_size_bytes: 1_024,
        max_request_body_bytes: 8_192,
        compression_threshold_bytes: 256,
        ..TaskEngineConfig::default()
    })
    .await
}

fn refused_as_too_large(error: DomainError, field: &str) {
    match &error {
        DomainError::PayloadTooLarge {
            field: named,
            limit,
            size,
        } => {
            assert_eq!(*named, field);
            assert_eq!(*limit, 1_024);
            assert!(size > limit);
        }
        other => panic!("expected a payload refusal, got {other:?}"),
    }
    assert_eq!(TaskEngineError::from(error).status_code(), 413);
}

#[tokio::test]
async fn the_details_of_an_error_count_against_the_payload_limit() {
    let engine = small_payloads().await;
    let ctx = tenant_user();
    let (claim, _) = claimed(&engine, &ctx).await;
    engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("started");

    let mut large = broken();
    large.details = Some(json!({"trace": "x".repeat(2_000)}));
    let error = engine
        .work
        .fail(&ctx, &claim.lease, large.clone())
        .await
        .expect_err("refused");
    refused_as_too_large(error, "error");
    // The same error inside a result is refused the same way.
    let result = TaskResult {
        code: TaskResultCode::Error,
        output: None,
        error: Some(large),
        warnings: Vec::new(),
    };
    let error = engine
        .work
        .complete(&ctx, &claim.lease, result)
        .await
        .expect_err("refused");
    refused_as_too_large(error, "error");

    // The refusal cost the worker nothing: an error that fits ends the
    // task, and the task can be read back with it.
    let ended = engine
        .work
        .fail(&ctx, &claim.lease, broken())
        .await
        .expect("failed");
    let read = engine.tasks.get(&ctx, ended.id).await.expect("read");
    let stored = read.result.expect("a result").error.expect("an error");
    assert_eq!(stored.details, Some(json!({"page": 3})));
}

#[tokio::test]
async fn the_warnings_of_a_result_count_against_the_payload_limit() {
    let engine = small_payloads().await;
    let ctx = tenant_user();
    let (claim, _) = claimed(&engine, &ctx).await;
    engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("started");

    // Each warning is inside its own limits; together they are too much.
    let warning = |index: usize| TaskWarning {
        code: format!("W{index}"),
        message: "m".repeat(100),
    };
    let mut result = success(json!({"rows": 1}));
    result.code = TaskResultCode::Warning;
    result.warnings = (0..40).map(warning).collect();
    let error = engine
        .work
        .complete(&ctx, &claim.lease, result)
        .await
        .expect_err("refused");
    refused_as_too_large(error, "result.warnings");

    let mut result = success(json!({"rows": 1}));
    result.code = TaskResultCode::Warning;
    result.warnings = (0..2).map(warning).collect();
    let done = engine
        .work
        .complete(&ctx, &claim.lease, result)
        .await
        .expect("completed");
    let read = engine.tasks.get(&ctx, done.id).await.expect("read");
    assert_eq!(read.result.expect("a result").warnings.len(), 2);
}

#[tokio::test]
async fn a_task_with_an_input_at_the_limit_can_still_end_with_an_error() {
    let engine = small_payloads().await;
    let ctx = tenant_user();
    // `{"report_id":"…"}` is 16 bytes around the text: the input is the
    // whole payload limit of the task.
    let input = json!({"report_id": "r".repeat(1_024 - 16)});
    assert_eq!(serde_json::to_vec(&input).expect("JSON").len(), 1_024);
    let task = NewTask::new(EXPORT_TYPE, input).idempotency_key("large");
    engine.tasks.create(&ctx, task).await.expect("created");
    let mut answer = engine
        .claims
        .claim(&ctx, claim_from(DEFAULT_QUEUE, 1))
        .await
        .expect("claimed");
    let lease = answer.claims.remove(0).lease;
    engine.work.start(&ctx, &lease).await.expect("started");

    // The error is not counted on top of the input: a task whose input
    // fills the limit must not be a task nobody can fail.
    let ended = engine
        .work
        .fail(&ctx, &lease, broken())
        .await
        .expect("a task with a large input can be failed");
    assert_eq!(ended.state, task_engine_sdk::TaskState::Failed);
    let read = engine.tasks.get(&ctx, ended.id).await.expect("read");
    assert!(read.result.expect("a result").error.is_some());
}

/// A lease nobody holds.
fn made_up(like: &Lease) -> Lease {
    Lease {
        task_id: Uuid::new_v4(),
        lease_token: Uuid::new_v4(),
        ..copy_of(like)
    }
}

#[tokio::test]
async fn a_heartbeat_lists_no_more_leases_than_the_engine_takes() {
    let config = TaskEngineConfig {
        heartbeat_batch_max: 2,
        ..TaskEngineConfig::default()
    };
    let engine = engine_with(config).await;
    let ctx = tenant_user();
    let (claim, session) = claimed(&engine, &ctx).await;
    let lease = &claim.lease;
    let (other, third) = (made_up(lease), made_up(lease));

    let error = engine
        .work
        .heartbeat(&ctx, &lease.domain, session, &[lease, &other, &third])
        .await
        .expect_err("too many");
    assert_eq!(TaskEngineError::from(error).status_code(), 400);

    // At the limit the heartbeat is taken.
    let beat = engine
        .work
        .heartbeat(&ctx, &lease.domain, session, &[lease, &other])
        .await
        .expect("a heartbeat");
    assert_eq!(beat.leases.len(), 2);
}

#[tokio::test]
async fn a_long_heartbeat_tells_each_lease_from_the_others() {
    let config = TaskEngineConfig {
        heartbeat_batch_max: 2_000,
        ..TaskEngineConfig::default()
    };
    let engine = engine_with(config).await;
    let ctx = tenant_user();
    for key in ["a", "b", "c"] {
        create(&engine, &ctx, key, DEFAULT_QUEUE).await;
    }
    let answer = engine
        .claims
        .claim(&ctx, claim_from(DEFAULT_QUEUE, 3))
        .await
        .expect("claimed");
    let session = answer.session_id.expect("a session");
    let held: Vec<&Lease> = answer.claims.iter().map(|claim| &claim.lease).collect();
    assert_eq!(held.len(), 3);

    // More leases than one read names, the real ones far apart, and one
    // of them with a token that is not the one of its task.
    let first = held[0];
    let stale = Lease {
        lease_token: Uuid::new_v4(),
        ..copy_of(held[2])
    };
    let unknown: Vec<Lease> = (0..1_200).map(|_| made_up(first)).collect();
    let mut sent: Vec<&Lease> = unknown.iter().collect();
    sent.insert(0, first);
    sent.insert(700, held[1]);
    sent.push(&stale);

    let beat = engine
        .work
        .heartbeat(&ctx, &first.domain, session, &sent)
        .await
        .expect("a heartbeat");
    // One answer for each lease, in the order they were sent.
    assert_eq!(beat.leases.len(), sent.len());
    for (answer, lease) in beat.leases.iter().zip(&sent) {
        assert_eq!(answer.task_id, lease.task_id);
    }
    let active: Vec<Uuid> = beat
        .leases
        .iter()
        .filter(|lease| matches!(lease.status, LeaseStatus::Active { .. }))
        .map(|lease| lease.task_id)
        .collect();
    assert_eq!(active, vec![held[0].task_id, held[1].task_id]);
}

#[tokio::test]
async fn a_task_that_ends_wakes_a_claim_only_when_it_gives_a_slot_back() {
    let engine = engine().await;
    seed(&engine.registry);
    let ctx = tenant_user();
    // The default queue has no concurrency limit: its tasks hold no slot.
    let (claim, _) = claimed(&engine, &ctx).await;
    let before = engine.ready_signals(DEFAULT_QUEUE).await;
    engine
        .work
        .complete(&ctx, &claim.lease, success(json!({})))
        .await
        .expect("completed");
    assert_eq!(
        engine.ready_signals(DEFAULT_QUEUE).await,
        before,
        "nothing became ready"
    );

    // A task of a queue with a limit gives its slot back when it ends.
    create(&engine, &ctx, "l", LIMITED).await;
    let mut held = engine
        .claims
        .claim(&ctx, claim_from(LIMITED, 1))
        .await
        .expect("claimed")
        .claims;
    let before = engine.ready_signals(LIMITED).await;
    engine
        .work
        .complete(&ctx, &held.remove(0).lease, success(json!({})))
        .await
        .expect("completed");
    assert_eq!(
        engine.ready_signals(LIMITED).await,
        before + 1,
        "a slot is free"
    );
}

#[tokio::test]
async fn a_task_given_back_wakes_a_claim_only_when_there_is_something_to_take() {
    let engine = engine().await;
    seed(&engine.registry);
    let ctx = tenant_user();
    let later = || ReleaseRequest {
        delay: Some(Duration::from_secs(60)),
        reason: None,
    };

    // Given back at once: the task is queued again.
    let (claim, _) = claimed(&engine, &ctx).await;
    let before = engine.ready_signals(DEFAULT_QUEUE).await;
    let request = ReleaseRequest {
        delay: None,
        reason: None,
    };
    engine
        .work
        .release(&ctx, &claim.lease, request)
        .await
        .expect("released");
    assert_eq!(engine.ready_signals(DEFAULT_QUEUE).await, before + 1);

    // Given back for later, in a queue without limits: the task is not
    // queued and no slot was held.
    let mut again = engine
        .claims
        .claim(&ctx, claim_from(DEFAULT_QUEUE, 1))
        .await
        .expect("claimed")
        .claims;
    let before = engine.ready_signals(DEFAULT_QUEUE).await;
    let back = engine
        .work
        .release(&ctx, &again.remove(0).lease, later())
        .await
        .expect("released");
    assert_eq!(back.state, TaskState::Scheduled);
    assert_eq!(engine.ready_signals(DEFAULT_QUEUE).await, before);

    // Given back for later, in a queue with a limit: its slot is free.
    create(&engine, &ctx, "l", LIMITED).await;
    let mut held = engine
        .claims
        .claim(&ctx, claim_from(LIMITED, 1))
        .await
        .expect("claimed")
        .claims;
    let before = engine.ready_signals(LIMITED).await;
    engine
        .work
        .release(&ctx, &held.remove(0).lease, later())
        .await
        .expect("released");
    assert_eq!(engine.ready_signals(LIMITED).await, before + 1);
}

/// Writes over the stored timeouts of a task.
async fn damage_timeouts(engine: &Engine, task_id: Uuid, stored: serde_json::Value) {
    use sea_orm::sea_query::Expr;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use toolkit_db::secure::SecureUpdateExt;

    use crate::infra::storage::entity::task;

    let conn = engine.db.conn().expect("a connection");
    let written = task::Entity::update_many()
        .col_expr(task::Column::TimeoutsJson, Expr::value(Some(stored)))
        .filter(task::Column::Id.eq(task_id))
        .secure()
        .scope_with(&toolkit_security::AccessScope::allow_all())
        .exec(&conn)
        .await
        .expect("an update");
    assert_eq!(written.rows_affected, 1);
}

#[tokio::test]
async fn a_task_whose_settings_cannot_be_read_can_still_be_read_run_and_ended() {
    let engine = engine().await;
    let ctx = tenant_user();
    let task_id = create(&engine, &ctx, "a", DEFAULT_QUEUE).await;
    damage_timeouts(&engine, task_id, json!({"lease": "long"})).await;

    // The damage is logged and counted where the task is read; the task
    // itself is not lost for its owner.
    let read = engine.tasks.get(&ctx, task_id).await.expect("read");
    assert_eq!(read.state, TaskState::Queued);
    let mut claimed = engine
        .claims
        .claim(&ctx, claim_from(DEFAULT_QUEUE, 1))
        .await
        .expect("claimed");
    let claim = claimed.claims.remove(0);
    assert_eq!(claim.task.id, task_id);
    engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("started");
    // By the defaults of the engine a failure is not tried again.
    let failed = engine
        .work
        .fail(&ctx, &claim.lease, broken())
        .await
        .expect("failed");
    assert_eq!(failed.state, TaskState::Failed);
}

#[tokio::test]
async fn a_policy_answer_the_engine_cannot_use_leaves_the_task_with_its_worker() {
    use crate::test_support::pdp::Mode;

    let engine = engine().await;
    let ctx = tenant_user();
    let (claim, _) = claimed(&engine, &ctx).await;
    let task_id = claim.task.id;

    // The decision point limits the worker by a property the engine never
    // offered, then answers "yes" without the constraints the engine asked
    // for. Neither says that the worker lost its access.
    engine.pdp.limit("department", "sales");
    let error = engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect_err("no answer the engine can use");
    assert_eq!(reason_of(error), (500, None));
    engine.pdp.unlimited();
    engine.pdp.set_mode(Mode::Plain);
    let error = engine
        .work
        .complete(&ctx, &claim.lease, success(json!({})))
        .await
        .expect_err("no answer the engine can use");
    assert_eq!(reason_of(error), (500, None));

    // The task is still the worker's: not given back, not ended.
    engine.pdp.set_mode(Mode::OwnTenant);
    let read = engine.tasks.get(&ctx, task_id).await.expect("read");
    assert_eq!(read.state, TaskState::Claimed);
    assert!(read.assignment.is_some());
    let history = event_types(&engine, &ctx, task_id).await;
    assert_eq!(history.last(), Some(&TaskEventType::TaskClaimed));
    // And the same lease goes on when the decision point answers again.
    engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("started");
}

#[tokio::test]
async fn a_policy_that_no_longer_covers_the_task_takes_it_from_its_worker() {
    let engine = engine().await;
    let ctx = tenant_user();
    let (claim, _) = claimed(&engine, &ctx).await;
    let task_id = claim.task.id;

    // Policies that cover the task: its queue, its type, and "the worker
    // that holds it".
    engine.pdp.limit("queue_id", DEFAULT_QUEUE);
    engine.pdp.limit("type_id", EXPORT_TYPE);
    engine.pdp.limit_to_caller("assignee_subject");
    engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("covered");

    // The grant of the worker is narrowed to another queue. The decision
    // point still says "yes", for tasks this task is not one of.
    engine.pdp.unlimited();
    engine.pdp.limit(
        "queue_id",
        "gts.cf.core.tasks.queue.v1~acme.app.jobs.other.v1",
    );
    let error = engine
        .work
        .complete(&ctx, &claim.lease, success(json!({})))
        .await
        .expect_err("revoked");
    assert_eq!(reason_of(error), (403, Some(Reason::ClaimRevoked)));
    engine.pdp.unlimited();
    let read = engine.tasks.get(&ctx, task_id).await.expect("read");
    assert_eq!(read.state, TaskState::Queued);
    assert!(read.assignment.is_none());
}

#[tokio::test]
async fn a_policy_by_creator_or_owner_is_decided_for_a_worker_call() {
    let engine = engine().await;
    let ctx = tenant_user();
    let (claim, _) = claimed(&engine, &ctx).await;
    let task_id = claim.task.id;

    // "The tasks the caller created": the worker of this test created its
    // task. The live row of a task keeps its creator, so the engine tells
    // the decision point who that is, and decides the limit on the task.
    engine.pdp.limit_to_caller("created_by");
    let before = engine.pdp.seen().len();
    engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("the creator goes on");
    let seen = engine.pdp.seen();
    assert!(
        seen[before]
            .properties
            .contains(&format!("created_by={}", ctx.subject_id())),
        "{:?}",
        seen[before].properties
    );
    for offered in ["created_by", "owner_id"] {
        assert!(seen[before].supported.iter().any(|name| name == offered));
    }

    // "The tasks this subject owns": the task has another owner, or none.
    // That is a policy that no longer covers the task, and it goes back
    // to its queue.
    engine.pdp.unlimited();
    engine.pdp.limit("owner_id", Uuid::new_v4().to_string());
    let error = engine
        .work
        .complete(&ctx, &claim.lease, success(json!({})))
        .await
        .expect_err("not covered");
    assert_eq!(reason_of(error), (403, Some(Reason::ClaimRevoked)));
    engine.pdp.unlimited();
    let read = engine.tasks.get(&ctx, task_id).await.expect("read");
    assert_eq!(read.state, TaskState::Queued);
    assert!(read.assignment.is_none());
}

#[tokio::test]
async fn a_policy_by_owner_lets_the_worker_of_an_owned_task_go_on() {
    // The live row keeps the owner of a task too: a worker call tells the
    // decision point who that is.
    let engine = engine().await;
    let ctx = tenant_user();
    let owner = Uuid::new_v4();
    let mut task = NewTask::new(EXPORT_TYPE, json!({"report_id": "a"})).idempotency_key("a");
    task.owner_id = Some(owner);
    engine.tasks.create(&ctx, task).await.expect("created");
    let claim = engine
        .claims
        .claim(&ctx, claim_from(DEFAULT_QUEUE, 1))
        .await
        .expect("claimed")
        .claims
        .remove(0);

    engine.pdp.limit("owner_id", owner.to_string());
    let before = engine.pdp.seen().len();
    engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("the policy covers the task");
    let seen = engine.pdp.seen();
    assert!(
        seen[before]
            .properties
            .contains(&format!("owner_id={owner}")),
        "{:?}",
        seen[before].properties
    );
}

#[tokio::test]
async fn a_worker_call_tells_a_stranger_nothing_about_a_task() {
    let engine = engine().await;
    let ctx = tenant_user();
    let (claim, _) = claimed(&engine, &ctx).await;

    // A subject of another tenant that knows the identifier of the task,
    // and one that made an identifier up. The decision point refuses the
    // first (one task of a tenant the subject is not of) and allows the
    // second (no task is found to ask about); both get the same answer.
    let stranger = tenant_user();
    let existing = engine
        .work
        .start(&stranger, &claim.lease)
        .await
        .expect_err("not the holder");
    // The holder was not touched by that call.
    engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("started");

    let made_up = task_engine_sdk::Lease {
        task_id: Uuid::now_v7(),
        ..claim.lease
    };
    let absent = engine
        .work
        .start(&stranger, &made_up)
        .await
        .expect_err("no such task");
    let existing = reason_of(existing);
    assert_eq!(existing, reason_of(absent));
    assert_eq!(existing.1, Some(Reason::LeaseLost));
}

#[tokio::test]
async fn what_the_decision_point_is_told_is_read_without_the_payload_of_the_task() {
    use sea_orm::sea_query::Expr;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use toolkit_db::secure::SecureUpdateExt;

    use crate::domain::repos::TaskStore;
    use crate::infra::storage::entity::task;
    use crate::infra::storage::payload::{CODEC_ZSTD, MAGIC};

    let engine = engine().await;
    let ctx = tenant_user();
    let (claim, _) = claimed(&engine, &ctx).await;
    let held = claim.task.id;
    let queued = create(&engine, &ctx, "b", DEFAULT_QUEUE).await;
    let conn = engine.db.conn().expect("a connection");
    let all = toolkit_security::AccessScope::allow_all();

    // A task that is held, one that is queued, and one that has ended:
    // the read gives what the full read gives, from six columns.
    let placed = |id| {
        let (store, conn, all) = (&engine.store, &conn, &all);
        async move {
            let narrow = store.placement(conn, all, id).await.expect("a read");
            let full = store.find(conn, all, id).await.expect("a read");
            assert_eq!(narrow, full.map(|record| record.placement()));
            narrow.expect("the task is there")
        }
    };
    let live = placed(held).await;
    assert_eq!(live.id, held);
    assert_eq!(live.tenant_id, ctx.subject_tenant_id());
    assert_eq!(live.created_by, ctx.subject_id());
    assert_eq!(live.assignee_subject, Some(ctx.subject_id()));
    assert_eq!(placed(queued).await.assignee_subject, None);
    engine
        .work
        .complete(&ctx, &claim.lease, success(json!({})))
        .await
        .expect("completed");
    let ended = placed(held).await;
    assert_eq!(
        (ended.type_id, ended.queue_id),
        (live.type_id, live.queue_id)
    );
    assert_eq!(ended.tenant_id, live.tenant_id);

    // It is a read under a scope like every other, and it names no task
    // that is not there.
    let foreign = toolkit_security::AccessScope::for_tenant(Uuid::new_v4());
    for (scope, id) in [
        (&foreign, queued),
        (&all, Uuid::now_v7()),
        (&all, Uuid::new_v4()),
    ] {
        let none = engine.store.placement(&conn, scope, id).await;
        assert_eq!(none.expect("a read"), None);
    }

    // The input of the queued task is damaged in the database. The full
    // read of it fails; the read for the decision point does not touch
    // the input, so the question about the task can still be asked.
    let mut bytes = MAGIC.to_vec();
    bytes.push(CODEC_ZSTD);
    bytes.extend_from_slice(b"not zstd");
    let written = task::Entity::update_many()
        .col_expr(task::Column::Input, Expr::value(bytes))
        .filter(task::Column::Id.eq(queued))
        .secure()
        .scope_with(&all)
        .exec(&conn)
        .await
        .expect("an update");
    assert_eq!(written.rows_affected, 1);
    assert!(engine.store.find(&conn, &all, queued).await.is_err());
    let still = engine
        .store
        .placement(&conn, &all, queued)
        .await
        .expect("no payload is read")
        .expect("the task is there");
    assert_eq!(still.tenant_id, ctx.subject_tenant_id());
    let asked_before = engine.pdp.seen().len();
    let read = engine.tasks.get(&ctx, queued).await;
    assert!(
        read.is_err(),
        "the read under the caller's scope fails on the payload"
    );
    assert!(
        engine.pdp.seen().len() > asked_before,
        "and the decision point was asked first"
    );
}

#[tokio::test]
async fn a_release_delay_shorter_than_a_second_is_still_a_delay() {
    let engine = engine().await;
    let ctx = tenant_user();
    let (held, _) = claimed(&engine, &ctx).await;
    let request = ReleaseRequest {
        delay: Some(Duration::from_millis(200)),
        reason: None,
    };
    let released = engine
        .work
        .release(&ctx, &held.lease, request)
        .await
        .expect("released");
    assert_eq!(released.state, TaskState::Scheduled);
    let wait = released.run_after.expect("a time") - OffsetDateTime::now_utc();
    assert!(wait <= time::Duration::seconds(1), "{wait}");
}
