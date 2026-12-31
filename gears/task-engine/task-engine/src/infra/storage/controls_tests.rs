use std::sync::Arc;
use std::time::Duration;

use sea_orm::{ColumnTrait, Condition, EntityTrait};
use serde_json::json;
use task_engine_sdk::gts::DEFAULT_QUEUE;
use task_engine_sdk::{
    CancelMode, ClaimRequest, NewTask, PageRequest, TaskEventType, TaskResultCode, TaskState,
};
use time::OffsetDateTime;
use toolkit_db::secure::SecureEntityExt;
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use super::*;
use crate::domain::error::DomainError;
use crate::test_support::ctx_of;
use crate::test_support::engine::{EXPORT_TYPE, Engine, engine};

async fn queued_task(engine: &Engine, ctx: &SecurityContext) -> Uuid {
    let task = NewTask::new(EXPORT_TYPE, json!({"report_id": "a"})).idempotency_key("a");
    engine
        .tasks
        .create(ctx, task)
        .await
        .expect("created")
        .task()
        .id
}

/// The live row of a task, as a cancel reads it before it decides.
async fn live_row(engine: &Engine, task_id: Uuid) -> task_state::Model {
    let conn = engine.db.conn().expect("a connection");
    task_state::Entity::find()
        .secure()
        .scope_with(&AccessScope::allow_all())
        .filter(Condition::all().add(task_state::Column::TaskId.eq(task_id)))
        .one(&conn)
        .await
        .expect("a read")
        .expect("a live task")
}

async fn claim(engine: &Engine, ctx: &SecurityContext) {
    let request = ClaimRequest {
        queues: vec![DEFAULT_QUEUE.to_owned()],
        max_tasks: 1,
        wait: Duration::ZERO,
        worker_id: "worker-1".to_owned(),
        domain: None,
        session_id: None,
    };
    let claimed = engine.claims.claim(ctx, request).await.expect("claimed");
    assert_eq!(claimed.claims.len(), 1);
}

/// Runs the write part of a cancel on a row that was read earlier, in a
/// transaction of its own, as the service does.
async fn cancel_as_read(
    engine: &Engine,
    ctx: &SecurityContext,
    read: task_state::Model,
    mode: CancelMode,
) -> Result<TaskRecord, DomainError> {
    let store = Arc::clone(&engine.store);
    let cancel = Cancel {
        mode,
        reason: None,
        actor: Actor::Subject(ctx.subject_id()),
        grace_secs: 30,
        now: OffsetDateTime::now_utc(),
    };
    engine
        .db
        .transaction(move |tx| {
            Box::pin(async move {
                let all = AccessScope::allow_all();
                store
                    .cancel_as_read(tx, &all, &all, &read, &cancel)
                    .await
                    .map(|departed| departed.record)
                    .map_err(DomainError::from)
            })
        })
        .await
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

#[tokio::test]
async fn a_cancel_that_saw_no_worker_does_not_end_a_task_claimed_since() {
    let engine = engine().await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let task_id = queued_task(&engine, &ctx).await;

    // The cancel reads the task while nobody holds it...
    let read = live_row(&engine, task_id).await;
    assert_eq!(state_of(&read), TaskState::Queued);
    // ...and a worker claims it before the cancel writes.
    claim(&engine, &ctx).await;

    let outcome = cancel_as_read(&engine, &ctx, read, CancelMode::Requested).await;
    assert!(
        matches!(outcome, Err(DomainError::LeaseLost)),
        "the cancel lost its race and is decided again"
    );
    // Nothing of it was kept: the worker still holds the task.
    let task = engine.tasks.get(&ctx, task_id).await.expect("read");
    assert_eq!(task.state, TaskState::Claimed);
    assert!(!task.cancel_requested);
    assert!(
        !event_types(&engine, &ctx, task_id)
            .await
            .contains(&TaskEventType::TaskCancelRequested)
    );
}

#[tokio::test]
async fn a_forced_cancel_ends_a_task_claimed_since() {
    let engine = engine().await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let task_id = queued_task(&engine, &ctx).await;
    let read = live_row(&engine, task_id).await;
    claim(&engine, &ctx).await;

    // The emergency stop does not ask the worker, whoever holds the task.
    let ended = cancel_as_read(&engine, &ctx, read, CancelMode::Forced)
        .await
        .expect("ended");
    assert_eq!(ended.state, TaskState::Cancelled);
    let task = engine.tasks.get(&ctx, task_id).await.expect("read");
    assert_eq!(
        task.result.map(|result| result.code),
        Some(TaskResultCode::ForciblyCancelled)
    );
}
