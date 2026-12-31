use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use task_engine_sdk::gts::DEFAULT_QUEUE;
use task_engine_sdk::{
    ClaimRequest, NewTask, Reason, ReleaseRequest, SearchQuery, TaskEngineApi, TaskResult,
    TaskResultCode, TaskState,
};
use uuid::Uuid;

use super::LocalClient;
use crate::test_support::ctx_of;
use crate::test_support::engine::{EXPORT_TYPE, engine};

async fn client() -> Arc<dyn TaskEngineApi> {
    let engine = engine().await;
    Arc::new(LocalClient::new(
        Arc::new(engine.tasks),
        Arc::new(engine.claims),
        Arc::new(engine.work),
        Arc::new(engine.queues),
    ))
}

fn claim_one() -> ClaimRequest {
    ClaimRequest {
        queues: vec![DEFAULT_QUEUE.to_owned()],
        max_tasks: 1,
        wait: Duration::ZERO,
        worker_id: "worker-1".to_owned(),
        domain: None,
        session_id: None,
    }
}

#[tokio::test]
async fn a_task_goes_from_create_to_done_through_the_client() {
    let client = client().await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let created = client
        .create_task(
            &ctx,
            NewTask::new(EXPORT_TYPE, json!({"report_id": "r-1"})).idempotency_key("r-1"),
        )
        .await
        .expect("created");
    let task_id = created.task().id;
    assert_eq!(
        client
            .get_queue(&ctx, DEFAULT_QUEUE)
            .await
            .expect("a queue")
            .depth,
        1
    );

    let mut claimed = client
        .claim_tasks(&ctx, claim_one())
        .await
        .expect("claimed");
    let lease = claimed.claims.remove(0).lease;
    let running = client.start_task(&ctx, &lease).await.expect("started");
    assert_eq!(running.state, TaskState::Running);
    let done = TaskResult {
        code: TaskResultCode::Success,
        output: Some(json!({"pages": 3})),
        error: None,
        warnings: Vec::new(),
    };
    let finished = client
        .complete_task(&ctx, &lease, done)
        .await
        .expect("completed");
    assert_eq!(finished.state, TaskState::Completed);

    let found = client
        .search_tasks(&ctx, SearchQuery::default())
        .await
        .expect("a page");
    assert_eq!(found.items.len(), 1);
    assert_eq!(found.items[0].id, task_id);
    assert_eq!(
        client
            .count_tasks(&ctx, SearchQuery::default())
            .await
            .expect("a count")
            .count,
        1
    );
    // An error carries the reason a caller can act on.
    let error = client
        .get_task(&ctx, Uuid::now_v7())
        .await
        .expect_err("no such task");
    assert_eq!(error.status_code(), 404);
}

#[tokio::test]
async fn a_lease_comes_back_unless_the_error_ended_it() {
    let client = client().await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    client
        .create_task(
            &ctx,
            NewTask::new(EXPORT_TYPE, json!({"report_id": "r-1"})).idempotency_key("r-1"),
        )
        .await
        .expect("created");
    let mut claimed = client
        .claim_tasks(&ctx, claim_one())
        .await
        .expect("claimed");
    let lease = claimed.claims.remove(0).lease;

    // A request the engine refuses leaves the lease with the worker.
    let too_long = ReleaseRequest {
        reason: Some("x".repeat(5_000)),
        ..ReleaseRequest::default()
    };
    let refused = client
        .release_task(&ctx, lease, too_long)
        .await
        .expect_err("refused");
    assert_eq!(refused.error.status_code(), 400);
    let lease = refused.lease.expect("the lease is still good");

    // A lease that is over does not come back.
    client
        .release_task(&ctx, lease, ReleaseRequest::default())
        .await
        .expect("released");
    let mut claimed = client
        .claim_tasks(&ctx, claim_one())
        .await
        .expect("claimed");
    let lease = claimed.claims.remove(0).lease;
    let done = TaskResult {
        code: TaskResultCode::Success,
        output: None,
        error: None,
        warnings: Vec::new(),
    };
    client.start_task(&ctx, &lease).await.expect("started");
    client
        .complete_task(&ctx, &lease, done)
        .await
        .expect("completed");
    let late = client
        .release_task(&ctx, lease, ReleaseRequest::default())
        .await
        .expect_err("the lease is over");
    assert_eq!(Reason::of(&late.error), Some(Reason::LeaseLost));
    assert!(late.lease.is_none());
}
