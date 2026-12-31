//! A write that was committed answers with the task, whatever the types
//! registry does after it.

use std::time::Duration;

use serde_json::json;
use task_engine_sdk::gts::DEFAULT_QUEUE;
use task_engine_sdk::{
    BackoffKind, CancelMode, CancelRequest, Claim, ClaimRequest, Fault as TaskFault, NewTask,
    ReleaseRequest, RetryPolicy, Task, TaskError, TaskResult, TaskResultCode, TaskState,
    WaitCondition, WaitGroup, WaitMode, WaitSpec,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{AccessScope, SecurityContext};
use types_registry_sdk::testing_platform::{Call, Fault};
use uuid::Uuid;

use super::show_written;
use crate::domain::error::DomainError;
use crate::domain::repos::TaskStore;
use crate::test_support::ctx_of;
use crate::test_support::engine::{EXPORT_TYPE, Engine, engine};

/// A call that changes a task. All but the last two are made on a task
/// that a worker runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Write {
    Cancel,
    Pause,
    Rename,
    Release,
    Park,
    /// A failure that is tried again: the task goes back into its queue.
    FailAndRetry,
    Complete,
    /// On a task that is paused.
    Resume,
    /// On a task that failed for good: the manual retry.
    Retry,
}

impl Write {
    const ALL: [Self; 9] = [
        Self::Cancel,
        Self::Pause,
        Self::Rename,
        Self::Release,
        Self::Park,
        Self::FailAndRetry,
        Self::Complete,
        Self::Resume,
        Self::Retry,
    ];
}

fn failure(retryable: bool) -> TaskError {
    TaskError {
        domain: "reports".to_owned(),
        code: "RENDER_FAILED".to_owned(),
        message: "the renderer crashed".to_owned(),
        retryable,
        fault: TaskFault::parse("dependency"),
        details: None,
    }
}

/// Every call the engine made to the registry so far.
fn registry_calls(engine: &Engine) -> u32 {
    [
        Call::BatchGet,
        Call::BatchResolve,
        Call::List,
        Call::Register,
        Call::Delete,
        Call::GetOperation,
    ]
    .into_iter()
    .map(|call| engine.registry.calls(call))
    .sum()
}

/// An engine with one task in the state the write starts from: a task
/// that a worker has started, a paused one, or one that failed for good.
/// The claim is the one that started the task.
async fn ready_for(write: Write) -> (Engine, SecurityContext, Claim) {
    let (engine, ctx, claim) = running().await;
    let id = claim.lease.task_id;
    match write {
        Write::Resume => {
            engine
                .tasks
                .pause(&ctx, id, "maintenance".to_owned())
                .await
                .expect("asked to pause");
            let request = ReleaseRequest {
                delay: None,
                reason: None,
            };
            let paused = engine
                .work
                .release(&ctx, &claim.lease, request)
                .await
                .expect("given back");
            assert_eq!(paused.state, TaskState::Paused);
        }
        Write::Retry => {
            let failed = engine
                .work
                .fail(&ctx, &claim.lease, failure(false))
                .await
                .expect("ended");
            assert_eq!(failed.state, TaskState::Failed);
        }
        _ => {}
    }
    (engine, ctx, claim)
}

/// An engine with one task that a worker has started.
async fn running() -> (Engine, SecurityContext, Claim) {
    let engine = engine().await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let mut task = NewTask::new(EXPORT_TYPE, json!({"report_id": "q3"})).idempotency_key("q3");
    task.retry_policy = Some(RetryPolicy {
        max_retries: 2,
        backoff: BackoffKind::Exponential,
        base_delay: Duration::ZERO,
        max_delay: Duration::from_mins(10),
        jitter: false,
    });
    engine.tasks.create(&ctx, task).await.expect("created");
    let request = ClaimRequest {
        queues: vec![DEFAULT_QUEUE.to_owned()],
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
    let claim = claims.remove(0);
    engine
        .work
        .start(&ctx, &claim.lease)
        .await
        .expect("started");
    (engine, ctx, claim)
}

async fn run(
    write: Write,
    engine: &Engine,
    ctx: &SecurityContext,
    claim: &Claim,
) -> Result<Task, DomainError> {
    let id = claim.lease.task_id;
    match write {
        Write::Cancel => {
            let cancel = CancelRequest {
                mode: CancelMode::Forced,
                reason: None,
            };
            engine.tasks.cancel(ctx, id, cancel).await
        }
        Write::Pause => engine.tasks.pause(ctx, id, "maintenance".to_owned()).await,
        Write::Rename => {
            engine
                .tasks
                .rename(ctx, id, Some("a new name".to_owned()))
                .await
        }
        Write::Release => {
            let request = ReleaseRequest {
                delay: None,
                reason: None,
            };
            engine.work.release(ctx, &claim.lease, request).await
        }
        Write::Park => {
            let group = WaitGroup {
                mode: WaitMode::Any,
                conditions: vec![WaitCondition {
                    key: Some("later".to_owned()),
                    spec: WaitSpec::Timer {
                        resume_at: time::OffsetDateTime::now_utc() + time::Duration::hours(1),
                    },
                }],
                timeout: None,
            };
            engine.work.park(ctx, &claim.lease, &group).await
        }
        Write::FailAndRetry => engine.work.fail(ctx, &claim.lease, failure(true)).await,
        Write::Resume => engine.tasks.resume(ctx, id, "done".to_owned()).await,
        Write::Retry => engine.tasks.retry(ctx, id).await,
        Write::Complete => {
            let result = TaskResult {
                code: TaskResultCode::Success,
                output: Some(json!({})),
                error: None,
                warnings: Vec::new(),
            };
            engine.work.complete(ctx, &claim.lease, result).await
        }
    }
}

/// What the database holds of the task: read without the registry.
async fn stored(engine: &Engine, task_id: Uuid) -> (TaskState, Option<String>, bool, bool, i64) {
    let conn = engine.db.conn().expect("a connection");
    let record = engine
        .store
        .find(&conn, &AccessScope::allow_all(), task_id)
        .await
        .expect("read")
        .expect("the task");
    (
        record.state,
        record.name,
        record.cancel_requested,
        record.pause.is_some(),
        record.revision,
    )
}

#[tokio::test]
async fn a_write_that_was_done_answers_with_the_task_whenever_the_registry_fails() {
    for write in Write::ALL {
        // How many times the call asks the registry when nothing fails.
        let (engine, ctx, claim) = Box::pin(ready_for(write)).await;
        let before = registry_calls(&engine);
        run(write, &engine, &ctx, &claim)
            .await
            .expect("done with the registry up");
        let asked = registry_calls(&engine) - before;
        assert!(asked >= 2, "{write:?} asks the registry {asked} times");

        // The registry fails from its first, second, ... call of the write
        // on. The write is then either refused and nothing is changed, or
        // done and answered with the task: never done and answered with
        // an error.
        let (mut refused, mut answered) = (0, 0);
        for from in 1..=asked {
            let (engine, ctx, claim) = Box::pin(ready_for(write)).await;
            let id = claim.lease.task_id;
            let untouched = stored(&engine, id).await;
            let down = CanonicalError::service_unavailable()
                .with_detail("the registry is down")
                .create();
            engine.registry.inject(Fault::any().from(from).fail(down));
            match run(write, &engine, &ctx, &claim).await {
                Err(error) => {
                    assert!(
                        matches!(error, DomainError::Unavailable(_)),
                        "{write:?} from call {from}: {error:?}"
                    );
                    assert_eq!(
                        stored(&engine, id).await,
                        untouched,
                        "{write:?} from call {from}: an error says that nothing was changed"
                    );
                    refused += 1;
                }
                Ok(task) => {
                    assert_ne!(
                        stored(&engine, id).await,
                        untouched,
                        "{write:?} from call {from}: the write was done"
                    );
                    assert_eq!(task.id, id);
                    // A name the registry could not give is the reference.
                    for name in [&task.task_type, &task.queue] {
                        assert!(
                            name == EXPORT_TYPE
                                || name == DEFAULT_QUEUE
                                || Uuid::parse_str(name).is_ok(),
                            "{write:?} from call {from}: {name}"
                        );
                    }
                    answered += 1;
                }
            }
        }
        assert!(
            refused > 0,
            "{write:?} is refused while the registry is down"
        );
        assert!(
            answered > 0,
            "{write:?}: the registry failed after the write at least once"
        );
    }
}

#[tokio::test]
async fn a_written_task_is_shown_by_its_references_when_the_registry_gives_no_names() {
    let (engine, ctx, claim) = running().await;
    let id = claim.lease.task_id;
    let record = {
        let conn = engine.db.conn().expect("a connection");
        engine
            .store
            .find(&conn, &AccessScope::allow_all(), id)
            .await
            .expect("read")
            .expect("the task")
    };
    let (type_id, queue_id) = (record.type_id, record.queue_id);

    // With the registry up the names are the names.
    let named = show_written(engine.catalog.as_ref(), &ctx, record.clone()).await;
    assert_eq!(
        (named.task_type.as_str(), named.queue.as_str()),
        (EXPORT_TYPE, DEFAULT_QUEUE)
    );

    let down = CanonicalError::service_unavailable()
        .with_detail("the registry is down")
        .create();
    engine.registry.inject(Fault::any().fail(down));
    let shown = show_written(engine.catalog.as_ref(), &ctx, record).await;
    assert_eq!(shown.id, id);
    assert_eq!(shown.state, TaskState::Running);
    assert_eq!(shown.task_type, type_id.to_string());
    assert_eq!(shown.queue, queue_id.to_string());
    // A call that only reads still says that the registry is down.
    let error = engine.tasks.get(&ctx, id).await.expect_err("no names");
    assert!(matches!(error, DomainError::Unavailable(_)), "{error:?}");
}
