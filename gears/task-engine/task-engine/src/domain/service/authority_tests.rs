use std::time::Duration;

use serde_json::json;
use task_engine_sdk::gts::DEFAULT_QUEUE;
use task_engine_sdk::{
    Claim, ClaimRequest, LookupRequest, NewTask, Reason, Task, TaskEngineError, TaskState,
};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::test_support::ctx_of;
use crate::test_support::engine::{Engine, engine, task_type_document};

const REPORT: &str = "gts.acme.app.reports.report.v1~";
const CHECKED: &str = "gts.cf.core.tasks.task.v1~acme.app.jobs.checked.v1~";
const SHORT_LIVED: &str = "gts.cf.core.tasks.task.v1~acme.app.jobs.short_lived.v1~";

/// An engine with two task types that check the creator: one whose proof
/// counts for the default day, and one whose proof counts for a second.
async fn checking_engine() -> Engine {
    let engine = engine().await;
    let authority = |age: Option<u32>| {
        let mut authority = json!({
            "mode": "creator_verified",
            "checks": [{"source": "/report_id", "resource_type": REPORT, "action": "export"}],
        });
        if let Some(age) = age {
            authority["max_verification_age_secs"] = json!(age);
        }
        json!({"authority": authority})
    };
    for (id, age) in [(CHECKED, None), (SHORT_LIVED, Some(1))] {
        engine.registry.seed(
            id,
            task_type_document(id, &json!({"type": "object"}), &authority(age)),
        );
    }
    engine
}

fn status(error: DomainError) -> (u16, Option<Reason>) {
    let error = TaskEngineError::from(error);
    (error.status_code(), Reason::of(&error))
}

async fn create(engine: &Engine, ctx: &SecurityContext, task_type: &str) -> Task {
    let report = Uuid::new_v4().to_string();
    let task = NewTask::new(task_type, json!({"report_id": report})).idempotency_key(report);
    engine
        .tasks
        .create(ctx, task)
        .await
        .expect("created")
        .task()
        .clone()
}

async fn claim(engine: &Engine, ctx: &SecurityContext) -> Claim {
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
        .claim(ctx, request)
        .await
        .expect("claimed")
        .claims;
    assert_eq!(claims.len(), 1, "one task is ready");
    claims.remove(0)
}

#[tokio::test]
async fn the_creator_is_checked_with_its_own_rights_at_creation() {
    let engine = checking_engine().await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let task = create(&engine, &ctx, CHECKED).await;

    // The decision point was asked about the resource the input names.
    let asked: Vec<_> = engine
        .pdp
        .seen()
        .into_iter()
        .filter(|seen| seen.resource_type == REPORT)
        .collect();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].action, "export");
    assert!(
        asked[0].resource_id.is_some(),
        "a UUID is asked by identifier"
    );
    assert_eq!(
        asked[0].properties,
        vec![format!("owner_tenant_id={}", ctx.subject_tenant_id())]
    );
    // A decision for the tenant of the task alone, and no query.
    assert_eq!(
        asked[0].tenant_context,
        Some((ctx.subject_tenant_id(), true, true))
    );
    assert!(!asked[0].require_constraints);

    // An input that names no resource is refused before anything is asked.
    let nameless = NewTask::new(CHECKED, json!({})).idempotency_key("nameless");
    let error = engine
        .tasks
        .create(&ctx, nameless)
        .await
        .expect_err("no resource");
    assert_eq!(status(error).0, 400);

    // A creator that may not do it gets no task.
    engine.pdp.refuse("export");
    let refused = NewTask::new(CHECKED, json!({"report_id": "r-2"})).idempotency_key("refused");
    let error = engine
        .tasks
        .create(&ctx, refused)
        .await
        .expect_err("not allowed");
    assert_eq!(status(error).0, 403);
    engine.pdp.allow_again();

    // A resource gear asks what the worker's call may rely on.
    let held = claim(&engine, &ctx).await;
    let request = LookupRequest {
        task_id: task.id,
        lease_epoch: held.lease.lease_epoch,
        worker_subject: ctx.subject_id(),
    };
    let claimed_only = engine
        .tasks
        .lookup(&ctx, request.clone())
        .await
        .expect("an answer");
    assert!(!claimed_only.active, "the task is not running yet");
    engine.work.start(&ctx, &held.lease).await.expect("started");
    let running = engine
        .tasks
        .lookup(&ctx, request.clone())
        .await
        .expect("an answer");
    assert!(running.active);
    assert_eq!(running.created_by, ctx.subject_id());
    assert_eq!(running.owner_tenant_id, ctx.subject_tenant_id());
    assert_eq!(running.verified_actions.len(), 1);
    assert_eq!(running.verified_actions[0].action, "export");
    assert!(running.verified_until.is_some());

    // Another worker, or an older lease, is not the holder.
    let stranger = LookupRequest {
        worker_subject: Uuid::new_v4(),
        ..request.clone()
    };
    assert!(
        !engine
            .tasks
            .lookup(&ctx, stranger)
            .await
            .expect("an answer")
            .active
    );
    let stale = LookupRequest {
        lease_epoch: request.lease_epoch - 1,
        ..request.clone()
    };
    assert!(
        !engine
            .tasks
            .lookup(&ctx, stale)
            .await
            .expect("an answer")
            .active
    );
    // Another tenant learns nothing.
    let foreign = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let error = engine
        .tasks
        .lookup(&foreign, request)
        .await
        .expect_err("not theirs");
    assert_eq!(status(error).0, 404);
}

#[tokio::test]
async fn an_old_proof_stops_the_work_until_the_creator_retries() {
    let engine = checking_engine().await;
    let tenant = Uuid::new_v4();
    let creator = ctx_of(Uuid::new_v4(), tenant);
    let operator = ctx_of(Uuid::new_v4(), tenant);
    let task = create(&engine, &creator, SHORT_LIVED).await;
    let before = engine
        .tasks
        .lookup(
            &creator,
            LookupRequest {
                task_id: task.id,
                lease_epoch: 0,
                worker_subject: creator.subject_id(),
            },
        )
        .await
        .expect("an answer")
        .verified_until
        .expect("a proof");

    // The task waits in the queue longer than its proof counts.
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    let held = claim(&engine, &creator).await;
    let error = engine
        .work
        .start(&creator, &held.lease)
        .await
        .expect_err("the proof is too old");
    assert_eq!(status(error), (400, Some(Reason::AuthorityExpired)));
    let failed = engine.tasks.get(&creator, task.id).await.expect("read");
    assert_eq!(failed.state, TaskState::Failed);
    let cause = failed
        .result
        .and_then(|result| result.error)
        .expect("an error");
    assert_eq!(cause.code, "AUTHORITY_EXPIRED");

    // Somebody else brings no credential of the creator.
    let error = engine
        .tasks
        .retry(&operator, task.id)
        .await
        .expect_err("nothing to renew");
    assert_eq!(status(error), (400, Some(Reason::AuthorityExpired)));
    // The creator that lost the right cannot renew either.
    engine.pdp.refuse("export");
    let error = engine
        .tasks
        .retry(&creator, task.id)
        .await
        .expect_err("not allowed any more");
    assert_eq!(status(error).0, 403);
    engine.pdp.allow_again();
    assert_eq!(
        engine
            .tasks
            .get(&creator, task.id)
            .await
            .expect("read")
            .state,
        TaskState::Failed
    );

    // The creator proves it again, and the task runs again.
    let retried = engine
        .tasks
        .retry(&creator, task.id)
        .await
        .expect("retried");
    assert_eq!(retried.state, TaskState::Queued);
    let after = engine
        .tasks
        .lookup(
            &creator,
            LookupRequest {
                task_id: task.id,
                lease_epoch: 0,
                worker_subject: creator.subject_id(),
            },
        )
        .await
        .expect("an answer")
        .verified_until
        .expect("a proof");
    assert!(after > before);
}
