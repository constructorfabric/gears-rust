use serde_json::json;
use task_engine_sdk::gts::{DEAD_LETTER_QUEUE, DEFAULT_QUEUE, SYSTEM_QUEUE};
use task_engine_sdk::{Predecessors, Reason, TaskEngineError, TaskEventType};
use time::Duration as TimeSpan;

use super::*;
use crate::test_support::ctx_of;
use crate::test_support::engine::{EXPORT_TYPE, engine, engine_with, task_type_document};
use crate::test_support::pdp::Mode;

fn request(key: &str) -> NewTask {
    NewTask::new(EXPORT_TYPE, json!({"report_id": "q3"})).idempotency_key(key)
}

fn caller() -> SecurityContext {
    ctx_of(Uuid::new_v4(), Uuid::new_v4())
}

fn field_of(error: &DomainError) -> &str {
    match error {
        DomainError::Invalid { field, .. } => field,
        other => panic!("expected a refused field, got {other:?}"),
    }
}

#[tokio::test]
async fn a_task_is_created_queued_and_read_back() {
    let engine = engine().await;
    let ctx = caller();
    let mut new = request("k1");
    new.name = Some("Quarterly export".to_owned());
    let outcome = engine.tasks.create(&ctx, new).await.expect("created");
    assert!(!outcome.is_replay());
    let task = outcome.into_task();
    assert_eq!(task.id.get_version_num(), 7);
    assert_eq!(task.task_type, EXPORT_TYPE);
    assert_eq!(task.queue, DEFAULT_QUEUE);
    assert_eq!(task.state, TaskState::Queued);
    assert_eq!(task.owner_tenant_id, ctx.subject_tenant_id());
    assert_eq!(task.created_by, ctx.subject_id());
    assert_eq!(task.name.as_deref(), Some("Quarterly export"));
    assert_eq!(task.input, Some(json!({"report_id": "q3"})));
    assert_eq!(
        (task.attempt, task.retry_count, task.run_after),
        (0, 0, None)
    );
    assert!(task.cancellable && !task.cancel_requested);
    assert!(task.assignment.is_none() && task.result.is_none() && task.terminal_at.is_none());

    let read = engine.tasks.get(&ctx, task.id).await.expect("read");
    assert_eq!(read, task);

    // The history starts with the create, caused by the creator.
    let history = engine
        .tasks
        .events(
            &ctx,
            task.id,
            PageRequest {
                cursor: None,
                limit: None,
            },
        )
        .await
        .expect("history");
    assert_eq!(history.items.len(), 1);
    assert_eq!(history.items[0].event_type, TaskEventType::TaskCreated);
    assert_eq!(history.items[0].actor, Some(ctx.subject_id()));
    assert_eq!(history.items[0].data["state"], "queued");
    assert_eq!(history.next_cursor, None);

    // The decision point was asked for `create` with the type and the queue.
    let seen = engine.pdp.seen();
    assert_eq!(seen[0].action, "create");
    assert_eq!(seen[0].resource_type, EXPORT_TYPE);
    assert_eq!(seen[0].resource_id, None, "the task has no identifier yet");
    assert!(
        seen[0]
            .properties
            .contains(&format!("type_id={EXPORT_TYPE}"))
    );
    assert!(
        seen[0]
            .properties
            .contains(&format!("queue_id={DEFAULT_QUEUE}"))
    );
}

#[tokio::test]
async fn a_future_start_time_makes_the_task_scheduled() {
    let engine = engine().await;
    let ctx = caller();
    let now = OffsetDateTime::now_utc();
    let mut later = request("later");
    later.run_after = Some(now + TimeSpan::hours(1));
    let task = engine
        .tasks
        .create_at(&ctx, later, now)
        .await
        .expect("created")
        .into_task();
    assert_eq!(task.state, TaskState::Scheduled);
    assert_eq!(
        task.run_after.map(OffsetDateTime::unix_timestamp),
        Some((now + TimeSpan::hours(1)).unix_timestamp())
    );

    let mut past = request("past");
    past.run_after = Some(now - TimeSpan::hours(1));
    let task = engine
        .tasks
        .create_at(&ctx, past, now)
        .await
        .expect("created")
        .into_task();
    assert_eq!((task.state, task.run_after), (TaskState::Queued, None));
}

#[tokio::test]
async fn the_same_request_returns_the_same_task() {
    let engine = engine().await;
    let ctx = caller();
    let first = engine
        .tasks
        .create(&ctx, request("k1"))
        .await
        .expect("created")
        .into_task();
    let again = engine
        .tasks
        .create(&ctx, request("k1"))
        .await
        .expect("replayed");
    assert!(again.is_replay());
    assert_eq!(again.task(), &first);

    // The same key with another request is refused, and names the key.
    let other = NewTask::new(EXPORT_TYPE, json!({"report_id": "q4"})).idempotency_key("k1");
    let error = engine.tasks.create(&ctx, other).await.expect_err("refused");
    assert_eq!(field_of(&error), "idempotency_key");
    let other_queue = request("k1").queue(DEFAULT_QUEUE);
    assert!(
        engine.tasks.create(&ctx, other_queue).await.is_err(),
        "the queue as sent is part of the request"
    );

    // Another subject of the same tenant has its own keys.
    let colleague = ctx_of(Uuid::new_v4(), ctx.subject_tenant_id());
    let theirs = engine
        .tasks
        .create(&colleague, request("k1"))
        .await
        .expect("created");
    assert!(!theirs.is_replay());
    assert_ne!(theirs.task().id, first.id);

    // A replay writes nothing: still one event, still one place in the queue.
    let history = engine
        .tasks
        .events(
            &ctx,
            first.id,
            PageRequest {
                cursor: None,
                limit: None,
            },
        )
        .await
        .expect("history");
    assert_eq!(history.items.len(), 1);
}

#[tokio::test]
async fn a_request_without_a_key_is_refused() {
    let engine = engine().await;
    let ctx = caller();
    let no_key = NewTask::new(EXPORT_TYPE, json!({"report_id": "q3"}));
    let error = engine
        .tasks
        .create(&ctx, no_key)
        .await
        .expect_err("refused");
    assert_eq!(error, DomainError::IdempotencyKeyRequired);
    assert_eq!(TaskEngineError::from(error).status_code(), 428);
    let error = engine
        .tasks
        .create(&ctx, request(""))
        .await
        .expect_err("refused");
    assert_eq!(error, DomainError::IdempotencyKeyRequired);
    let error = engine
        .tasks
        .create(&ctx, request(&"k".repeat(256)))
        .await
        .expect_err("refused");
    assert_eq!(field_of(&error), "idempotency_key");
    // Nothing reached the decision point or the store.
    assert!(engine.pdp.seen().is_empty());
}

#[tokio::test]
async fn bad_requests_name_the_field() {
    let engine = engine().await;
    let ctx = caller();
    let create = |new: NewTask| engine.tasks.create(&ctx, new);

    let error = create(NewTask::new(EXPORT_TYPE, json!({"report_id": 7})).idempotency_key("a"))
        .await
        .expect_err("refused");
    assert_eq!(field_of(&error), "input/report_id");
    let error = create(NewTask::new(EXPORT_TYPE, json!({})).idempotency_key("b"))
        .await
        .expect_err("refused");
    assert_eq!(field_of(&error), "input");
    let error = create(NewTask::new(EXPORT_TYPE, json!([1])).idempotency_key("c"))
        .await
        .expect_err("refused");
    assert_eq!(field_of(&error), "input");

    let unknown = NewTask::new(
        "gts.cf.core.tasks.task.v1~acme.app.jobs.nope.v1~",
        json!({}),
    )
    .idempotency_key("d");
    let error = create(unknown).await.expect_err("refused");
    assert_eq!(field_of(&error), "task_type");
    let error = create(request("e").queue("gts.cf.core.tasks.queue.v1~acme.app.nope.v1"))
        .await
        .expect_err("refused");
    assert_eq!(field_of(&error), "queue");
    // A dead-letter queue takes no new tasks.
    let error = create(request("f").queue(DEAD_LETTER_QUEUE))
        .await
        .expect_err("refused");
    assert!(matches!(error, DomainError::Invalid { .. }), "{error:?}");

    let mut named = request("g");
    named.name = Some(" ".to_owned());
    assert_eq!(field_of(&create(named).await.expect_err("refused")), "name");
    let mut priority = request("h");
    priority.priority = Some(-1);
    assert_eq!(
        field_of(&create(priority).await.expect_err("refused")),
        "priority"
    );
    let mut priority = request("i");
    priority.priority = Some(1_000_000);
    assert_eq!(
        field_of(&create(priority).await.expect_err("refused")),
        "priority"
    );
    let mut late = request("j");
    late.sla_deadline = Some(OffsetDateTime::now_utc() - TimeSpan::minutes(1));
    assert_eq!(
        field_of(&create(late).await.expect_err("refused")),
        "sla_deadline"
    );
}

#[tokio::test]
async fn features_of_later_phases_are_refused_not_ignored() {
    let engine = engine().await;
    let ctx = caller();
    let mut with_parent = request("a");
    with_parent.max_active_children = Some(2);
    let error = engine
        .tasks
        .create(&ctx, with_parent)
        .await
        .expect_err("refused");
    assert_eq!(field_of(&error), "max_active_children");
    assert_eq!(
        Reason::of(&TaskEngineError::from(error)),
        Some(Reason::FeatureNotAvailable)
    );

    let mut with_predecessors = request("b");
    with_predecessors.predecessors = Some(Predecessors {
        mode: task_engine_sdk::DependencyMode::All,
        tasks: Vec::new(),
    });
    let error = engine
        .tasks
        .create(&ctx, with_predecessors)
        .await
        .expect_err("refused");
    assert_eq!(field_of(&error), "predecessors");

    // A type that declares a protection of a later phase cannot be used yet.
    let dedup_type = "gts.cf.core.tasks.task.v1~acme.app.jobs.dedup.v1~";
    let traits = json!({"dedup": {"key_fields": ["/report_id"]}});
    engine.registry.seed(
        dedup_type,
        task_type_document(dedup_type, &json!({"type": "object"}), &traits),
    );
    let new = NewTask::new(dedup_type, json!({"report_id": "x"})).idempotency_key("c");
    let error = engine.tasks.create(&ctx, new).await.expect_err("refused");
    assert_eq!(field_of(&error), "task_type");
    assert_eq!(
        Reason::of(&TaskEngineError::from(error)),
        Some(Reason::FeatureNotAvailable)
    );
}

#[tokio::test]
async fn a_payload_above_the_limit_is_refused() {
    let engine = engine().await;
    let ctx = caller();
    let large =
        NewTask::new(EXPORT_TYPE, json!({"report_id": "x".repeat(70_000)})).idempotency_key("big");
    let error = engine.tasks.create(&ctx, large).await.expect_err("refused");
    assert!(
        matches!(error, DomainError::PayloadTooLarge { limit: 65_536, .. }),
        "{error:?}"
    );
    assert_eq!(TaskEngineError::from(error).status_code(), 413);
    // A payload above the compression threshold is stored and read back.
    let medium = NewTask::new(EXPORT_TYPE, json!({"report_id": "y".repeat(20_000)}))
        .idempotency_key("medium");
    let task = engine
        .tasks
        .create(&ctx, medium)
        .await
        .expect("created")
        .into_task();
    let read = engine.tasks.get(&ctx, task.id).await.expect("read");
    assert_eq!(read.input, task.input);
}

#[tokio::test]
async fn authorization_is_enforced_and_fails_closed() {
    let engine = engine().await;
    let ctx = caller();
    let task = engine
        .tasks
        .create(&ctx, request("mine"))
        .await
        .expect("created")
        .into_task();

    // Critical urgency needs the `expedite` action as well.
    engine.pdp.refuse("expedite");
    let mut urgent = request("urgent");
    urgent.urgency = Urgency::Critical;
    assert_eq!(
        engine.tasks.create(&ctx, urgent).await,
        Err(DomainError::Denied)
    );

    engine.pdp.set_mode(Mode::Deny);
    assert_eq!(
        engine.tasks.create(&ctx, request("denied")).await,
        Err(DomainError::Denied)
    );
    // A read the caller may not do looks like a missing task.
    assert_eq!(
        engine.tasks.get(&ctx, task.id).await,
        Err(DomainError::TaskNotFound(task.id))
    );

    engine.pdp.set_mode(Mode::Fail);
    let error = engine
        .tasks
        .create(&ctx, request("outage"))
        .await
        .expect_err("refused");
    assert!(matches!(error, DomainError::Unavailable(_)));
    assert!(matches!(
        engine.tasks.get(&ctx, task.id).await,
        Err(DomainError::Unavailable(_))
    ));

    // Nothing was stored by the refused creates: their keys are still free.
    engine.pdp.set_mode(Mode::OwnTenant);
    for key in ["denied", "outage"] {
        assert!(
            !engine
                .tasks
                .create(&ctx, request(key))
                .await
                .expect("created")
                .is_replay()
        );
    }
}

#[tokio::test]
async fn another_tenant_cannot_see_the_task() {
    let engine = engine().await;
    let ctx = caller();
    let task = engine
        .tasks
        .create(&ctx, request("mine"))
        .await
        .expect("created")
        .into_task();
    let stranger = caller();
    assert_eq!(
        engine.tasks.get(&stranger, task.id).await,
        Err(DomainError::TaskNotFound(task.id))
    );
    let page = PageRequest {
        cursor: None,
        limit: None,
    };
    assert_eq!(
        engine.tasks.events(&stranger, task.id, page).await,
        Err(DomainError::TaskNotFound(task.id))
    );
    // An identifier the engine never made names no task either.
    let random = Uuid::new_v4();
    assert_eq!(
        engine.tasks.get(&ctx, random).await,
        Err(DomainError::TaskNotFound(random))
    );
    // The stranger's same key is its own identity.
    assert!(
        !engine
            .tasks
            .create(&stranger, request("mine"))
            .await
            .expect("created")
            .is_replay()
    );
}

#[tokio::test]
async fn the_tenant_depth_limit_is_exact_and_releases_nothing_on_refusal() {
    let mut config = TaskEngineConfig::default();
    config.queue_depth.tenant_max_queue_depth = 3;
    config.queue_depth.tenant_max_deferred_tasks = 1;
    config.queue_depth.retry_after_secs = 7;
    let engine = engine_with(config).await;
    let ctx = caller();
    for n in 0..3 {
        engine
            .tasks
            .create(&ctx, request(&format!("k{n}")))
            .await
            .expect("created");
    }
    let error = engine
        .tasks
        .create(&ctx, request("k3"))
        .await
        .expect_err("full");
    assert_eq!(
        error,
        DomainError::DepthLimit {
            dimension: DepthDimension::QueueTenant,
            retry_after_secs: 7
        }
    );
    let wire = TaskEngineError::from(error);
    assert_eq!(
        (wire.status_code(), Reason::of(&wire)),
        (429, Some(Reason::QueueDepthLimit))
    );
    // The refused create left nothing behind: its key is free, and a replay
    // of an admitted create still answers.
    assert!(
        engine
            .tasks
            .create(&ctx, request("k0"))
            .await
            .expect("replay")
            .is_replay()
    );
    assert!(engine.tasks.create(&ctx, request("k3")).await.is_err());

    // Another queue of the same tenant has its own counter; so has another tenant.
    engine
        .tasks
        .create(&ctx, request("sys").queue(SYSTEM_QUEUE))
        .await
        .expect("other queue");
    engine
        .tasks
        .create(&caller(), request("k0"))
        .await
        .expect("other tenant");

    // Deferred tasks are counted apart from queued ones.
    let later = |key: &str| {
        let mut new = request(key);
        new.run_after = Some(OffsetDateTime::now_utc() + TimeSpan::hours(1));
        new
    };
    engine
        .tasks
        .create(&ctx, later("d0"))
        .await
        .expect("deferred");
    let error = engine
        .tasks
        .create(&ctx, later("d1"))
        .await
        .expect_err("full");
    assert!(matches!(
        error,
        DomainError::DepthLimit {
            dimension: DepthDimension::TenantDeferred,
            ..
        }
    ));
}

#[tokio::test]
async fn the_queue_wide_ceiling_is_sampled() {
    let mut config = TaskEngineConfig::default();
    config.queue_depth.queue_max_queue_depth = 2;
    config.queue_depth.sample_secs = 0;
    let engine = engine_with(config).await;
    // Two tenants fill the queue; the third create is refused for everyone.
    engine
        .tasks
        .create(&caller(), request("a"))
        .await
        .expect("created");
    engine
        .tasks
        .create(&caller(), request("b"))
        .await
        .expect("created");
    let error = engine
        .tasks
        .create(&caller(), request("c"))
        .await
        .expect_err("full");
    assert!(matches!(
        error,
        DomainError::DepthLimit {
            dimension: DepthDimension::Queue,
            ..
        }
    ));
    // A scheduled task is not queued, so the ceiling does not apply to it.
    let mut later = request("d");
    later.run_after = Some(OffsetDateTime::now_utc() + TimeSpan::hours(1));
    engine
        .tasks
        .create(&caller(), later)
        .await
        .expect("deferred");
}

#[tokio::test]
async fn concurrent_creates_with_one_key_make_one_task() {
    let engine = std::sync::Arc::new(engine().await);
    let ctx = caller();
    let mut handles = Vec::new();
    for _ in 0..8 {
        let engine = std::sync::Arc::clone(&engine);
        let ctx = ctx.clone();
        handles.push(tokio::spawn(async move {
            engine.tasks.create(&ctx, request("same")).await
        }));
    }
    let mut ids = std::collections::HashSet::new();
    let mut created = 0;
    for handle in handles {
        let outcome = handle.await.expect("joined").expect("answered");
        created += usize::from(!outcome.is_replay());
        ids.insert(outcome.task().id);
    }
    assert_eq!((created, ids.len()), (1, 1));
}

#[tokio::test]
async fn a_database_that_cannot_be_reached_is_not_a_failure_of_the_engine() {
    use std::time::Duration;

    use task_engine_sdk::ClaimRequest;

    let engine = engine().await;
    let ctx = caller();
    let task = engine
        .tasks
        .create(&ctx, request("before"))
        .await
        .expect("created")
        .into_task();

    // The pool is gone: no call gets a connection.
    engine.raw_db.close().await.expect("closed");

    let unavailable = |error: DomainError| {
        assert_eq!(error, DomainError::DatabaseUnavailable);
        let sent = TaskEngineError::from(error);
        assert_eq!(sent.status_code(), 503, "{sent:?}");
    };
    // A read, a write in a transaction, and a claim.
    unavailable(engine.tasks.get(&ctx, task.id).await.expect_err("a read"));
    unavailable(
        engine
            .tasks
            .create(&ctx, request("after"))
            .await
            .expect_err("a create"),
    );
    unavailable(
        engine
            .tasks
            .rename(&ctx, task.id, Some("a name".to_owned()))
            .await
            .expect_err("a write"),
    );
    let claim = ClaimRequest {
        queues: vec![DEFAULT_QUEUE.to_owned()],
        max_tasks: 1,
        wait: Duration::ZERO,
        worker_id: "worker-1".to_owned(),
        domain: None,
        session_id: None,
    };
    unavailable(engine.claims.claim(&ctx, claim).await.expect_err("a claim"));
}

#[tokio::test]
async fn an_input_that_is_too_large_is_refused_before_anything_reads_it() {
    use types_registry_sdk::testing_platform::Call;

    let engine = engine().await;
    let ctx = caller();
    let asked = |engine: &crate::test_support::engine::Engine| {
        engine.registry.calls(Call::BatchGet)
            + engine.registry.calls(Call::BatchResolve)
            + engine.registry.calls(Call::List)
    };
    let before = asked(&engine);

    // The input is too large and breaks every other rule that is checked
    // after it: the type does not exist, and the queue does not either.
    let mut large = NewTask::new(
        "gts.cf.core.tasks.task.v1~acme.app.jobs.nothing.v1~",
        json!({"report_id": "x".repeat(70_000)}),
    )
    .idempotency_key("big");
    large.queue = Some("gts.cf.core.tasks.queue.v1~acme.app.queues.nowhere.v1".to_owned());
    let error = engine.tasks.create(&ctx, large).await.expect_err("refused");
    assert!(
        matches!(
            error,
            DomainError::PayloadTooLarge {
                field: "input",
                limit: 65_536,
                ..
            }
        ),
        "{error:?}"
    );
    // Nothing was looked up for it and nobody was asked about it.
    assert_eq!(asked(&engine), before, "the registry was not asked");
    assert!(engine.pdp.seen().is_empty(), "no decision was asked for");

    // The same request with an input inside the limit gets as far as the
    // type, which is the first thing that is wrong with it then.
    let small = NewTask::new(
        "gts.cf.core.tasks.task.v1~acme.app.jobs.nothing.v1~",
        json!({"report_id": "x"}),
    )
    .idempotency_key("small");
    let error = engine.tasks.create(&ctx, small).await.expect_err("refused");
    assert_eq!(field_of(&error), "task_type");
    assert!(asked(&engine) > before);
}
