//! Task events through a real broker: the Event Broker gear itself, in this
//! process, loaded with the topic and the event types the engine publishes.
//! Every event is checked against its schema when it enters the outbox, and
//! read back from the broker's store.

use std::sync::Arc;
use std::time::Duration;

use event_broker::test_support::EventBrokerHarness;
use event_broker::test_support::type_registry::registry_holding;
use event_broker_sdk::backend::{Partition, TopicPartition, Wait};
use event_broker_sdk::{EventBrokerApi, GtsInstanceId, OutboxProducerHandle, Sequence};
use serde_json::{Value, json};
use task_engine_sdk::gts::{DEFAULT_QUEUE, QUEUE_TYPE, TASK_EVENTS_TOPIC, event_type_id};
use task_engine_sdk::wait::WaitGroup;
use task_engine_sdk::{
    CancelMode, CancelRequest, Claim, ClaimRequest, Fault, NewTask, PageRequest, TaskEngineApi,
    TaskError, TaskEventType, TaskResult, TaskResultCode,
};
use time::OffsetDateTime;
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::{ConnectOpts, connect_db};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::{Events, Publisher};
use crate::config::{RemoteBrokerConfig, Secret, TaskEngineConfig};
use crate::domain::local_client::LocalClient;
use crate::domain::publication::Suppression;
use crate::domain::service::BackgroundService;
use crate::infra::gts::event_publication_entities;
use crate::infra::storage::background_store::SqlBackgroundStore;
use crate::infra::storage::migrations;
use crate::test_support::ctx_of;
use crate::test_support::engine::{EXPORT_TYPE, engine_on};

/// Partitions of the topic in the test broker.
const PARTITIONS: u32 = 8;

/// An engine that publishes to a broker. The fields are kept alive for the
/// length of a test.
struct Publishing {
    client: Arc<dyn TaskEngineApi>,
    background: BackgroundService<SqlBackgroundStore>,
    broker: EventBrokerHarness,
    producer: OutboxProducerHandle,
    _dir: tempfile::TempDir,
}

/// A database file with several connections: the outbox reads on its own
/// connection while a transaction of the engine is open.
async fn database(dir: &tempfile::TempDir) -> toolkit_db::Db {
    let dsn = format!(
        "sqlite://{}?mode=rwc&transaction_mode=immediate",
        dir.path().join("te.sqlite3").display()
    );
    let opts = ConnectOpts {
        max_conns: Some(4),
        min_conns: Some(1),
        ..Default::default()
    };
    let db = connect_db(&dsn, opts).await.expect("a database");
    run_migrations_for_testing(&db, migrations::all())
        .await
        .expect("the migrations apply");
    db
}

async fn publishing() -> Publishing {
    publishing_with(TaskEngineConfig::default()).await
}

/// As [`publishing`], with the configuration of the test.
async fn publishing_with(config: TaskEngineConfig) -> Publishing {
    publishing_to(config, |broker| broker.broker()).await
}

/// As [`publishing_with`], over the client of the broker that `reach` gives.
async fn publishing_to(
    config: TaskEngineConfig,
    reach: impl FnOnce(&EventBrokerHarness) -> Arc<dyn EventBrokerApi>,
) -> Publishing {
    // The broker holds the documents the engine publishes when publishing
    // is enabled, as the Types Registry would.
    let documents = event_publication_entities().expect("the documents are valid");
    let (topics, event_types): (Vec<_>, Vec<_>) = documents
        .into_iter()
        .map(|(_, document)| document)
        .partition(|document| document.get("$id").is_none());
    let broker = EventBrokerHarness::builder()
        .with_types_registry_client(
            registry_holding(&topics, &event_types),
            &[(TASK_EVENTS_TOPIC, PARTITIONS)],
        )
        .build()
        .await;
    let dir = tempfile::tempdir().expect("a directory");
    let db = database(&dir).await;
    let suppression = Suppression::of(&config.event_producer.suppressed_event_types)
        .expect("the patterns name published types");
    let publisher = Arc::new(Publisher::suppressing(suppression));
    let producer = publisher
        .bind(reach(&broker), db.clone(), &config.event_producer)
        .await
        .expect("the producer is bound");
    let engine = engine_on(config, db, Events::to(publisher));
    let client: Arc<dyn TaskEngineApi> = Arc::new(LocalClient::new(
        Arc::new(engine.tasks),
        Arc::new(engine.claims),
        Arc::new(engine.work),
        Arc::new(engine.queues),
    ));
    Publishing {
        client,
        background: engine.background,
        broker,
        producer,
        _dir: dir,
    }
}

/// One event as the broker stored it.
#[derive(Debug, Clone, PartialEq)]
struct Stored {
    id: Uuid,
    event_type: String,
    subject: String,
    subject_type: String,
    tenant: Uuid,
    data: Value,
}

async fn stored(broker: &EventBrokerHarness) -> Vec<Stored> {
    let mut all = Vec::new();
    for partition in 0..PARTITIONS {
        let at = TopicPartition::new(
            GtsInstanceId::try_new(TASK_EVENTS_TOPIC).expect("a topic"),
            Partition::new(partition),
        );
        let events = broker
            .backend()
            .read(&at, Sequence::NONE, 1024, Wait::No)
            .await
            .expect("the partition is read");
        all.extend(events.into_iter().map(|event| Stored {
            id: event.id,
            event_type: event.event_type.to_string(),
            subject: event.subject,
            subject_type: event.subject_type.to_string(),
            tenant: event.subject_tenant,
            data: event.data.unwrap_or_default(),
        }));
    }
    all
}

/// The events the broker holds about `subject`, in the order it stored
/// them, once there are `enough` of them.
async fn about(broker: &EventBrokerHarness, subject: &str, enough: usize) -> Vec<Stored> {
    for _ in 0..200 {
        let events: Vec<Stored> = stored(broker)
            .await
            .into_iter()
            .filter(|event| event.subject == subject)
            .collect();
        if events.len() >= enough {
            return events;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the broker did not receive {enough} events about {subject}");
}

/// The history of a task: the identifier and published type of each event
/// that has a published form.
async fn history(
    client: &Arc<dyn TaskEngineApi>,
    ctx: &SecurityContext,
    task_id: Uuid,
) -> Vec<(Uuid, String)> {
    let page = PageRequest {
        cursor: None,
        limit: Some(200),
    };
    let events = client
        .list_events(ctx, task_id, page)
        .await
        .expect("the history");
    events
        .items
        .iter()
        .filter_map(|event| Some((event.id, event_type_id(event.event_type)?)))
        .collect()
}

fn type_of(event: TaskEventType) -> String {
    event_type_id(event).expect("a published type")
}

async fn create(client: &Arc<dyn TaskEngineApi>, ctx: &SecurityContext, key: &str) -> Uuid {
    let task = NewTask::new(EXPORT_TYPE, json!({"report_id": key})).idempotency_key(key);
    client
        .create_task(ctx, task)
        .await
        .expect("created")
        .task()
        .id
}

/// Claims the one task that is ready and starts it.
async fn run(client: &Arc<dyn TaskEngineApi>, ctx: &SecurityContext) -> Claim {
    let request = ClaimRequest {
        queues: vec![DEFAULT_QUEUE.to_owned()],
        max_tasks: 1,
        wait: Duration::ZERO,
        worker_id: "worker-1".to_owned(),
        domain: None,
        session_id: None,
    };
    let mut claims = client
        .claim_tasks(ctx, request)
        .await
        .expect("claimed")
        .claims;
    assert_eq!(claims.len(), 1, "one task is ready");
    let claim = claims.remove(0);
    client.start_task(ctx, &claim.lease).await.expect("started");
    claim
}

fn later(secs: i64) -> OffsetDateTime {
    OffsetDateTime::now_utc() + time::Duration::seconds(secs)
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
async fn the_life_of_a_task_reaches_the_broker_in_order() {
    let engine = publishing().await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let client = &engine.client;
    let task_id = create(client, &ctx, "a").await;

    // The task runs, waits for a time, runs again and completes.
    let first = run(client, &ctx).await;
    client
        .set_wait(&ctx, first.lease, WaitGroup::timer(later(300)))
        .await
        .expect("parked");
    engine.background.fire_due_timers_only(later(301)).await;
    let second = run(client, &ctx).await;
    client
        .complete_task(&ctx, &second.lease, done())
        .await
        .expect("completed");

    let written = history(client, &ctx, task_id).await;
    let types: Vec<String> = written.iter().map(|(_, type_id)| type_id.clone()).collect();
    assert_eq!(
        types,
        [
            TaskEventType::TaskCreated,
            TaskEventType::TaskClaimed,
            TaskEventType::TaskStarted,
            TaskEventType::TaskWaiting,
            TaskEventType::WaitConditionSet,
            TaskEventType::WaitConditionSatisfied,
            TaskEventType::TaskResumed,
            TaskEventType::TaskClaimed,
            TaskEventType::TaskStarted,
            TaskEventType::TaskCompleted,
        ]
        .map(type_of)
    );

    // Every event of the history is in the broker, with the same
    // identifier and in the same order: none was refused by its schema.
    let events = about(&engine.broker, &task_id.to_string(), written.len()).await;
    let received: Vec<(Uuid, String)> = events
        .iter()
        .map(|event| (event.id, event.event_type.clone()))
        .collect();
    assert_eq!(received, written);
    for event in &events {
        assert_eq!(event.tenant, ctx.subject_tenant_id());
        assert_eq!(event.subject_type, task_engine_sdk::gts::TASK_TYPE);
        assert_eq!(event.data["task_id"], json!(task_id));
        assert_eq!(event.data["queue"], json!(DEFAULT_QUEUE));
    }
    let created = &events[0].data;
    assert_eq!(created["task_type"], json!(EXPORT_TYPE));
    assert_eq!(created["initial_state"], json!("queued"));
    assert_eq!(created["created_by"], json!(ctx.subject_id().to_string()));
    let claimed = &events[1].data;
    assert_eq!(claimed["assignee"], json!("worker-1"));
    assert_eq!(
        claimed["assignee_subject"],
        json!(ctx.subject_id().to_string())
    );
    // The events of a wait name the same condition.
    let condition = &events[3].data["wait_condition_id"];
    assert!(condition.is_string());
    assert_eq!(&events[4].data["wait_condition_id"], condition);
    assert_eq!(&events[5].data["wait_condition_id"], condition);
    assert_eq!(events[4].data["parked"], json!(true));
    assert_eq!(events[9].data["result_code"], json!("success"));
    engine.producer.stop().await;
}

#[tokio::test]
async fn retries_failures_and_controls_are_published() {
    let engine = publishing().await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let client = &engine.client;

    // A task that fails for good.
    let failed = create(client, &ctx, "fails").await;
    let claim = run(client, &ctx).await;
    let error = TaskError {
        domain: "acme".to_owned(),
        code: "NO_REPORT".to_owned(),
        message: "there is no such report".to_owned(),
        retryable: false,
        fault: Fault::Task,
        details: None,
    };
    client
        .fail_task(&ctx, &claim.lease, error)
        .await
        .expect("failed");

    // A task that is paused, resumed and cancelled before it runs.
    let cancelled = create(client, &ctx, "cancelled").await;
    client
        .pause_task(&ctx, cancelled, "a look first".to_owned())
        .await
        .expect("paused");
    client
        .resume_task(&ctx, cancelled, String::new())
        .await
        .expect("resumed");
    let request = CancelRequest {
        mode: CancelMode::Requested,
        reason: Some("not needed".to_owned()),
    };
    client
        .cancel_task(&ctx, cancelled, request)
        .await
        .expect("cancelled");

    for task_id in [failed, cancelled] {
        let written = history(client, &ctx, task_id).await;
        let events = about(&engine.broker, &task_id.to_string(), written.len()).await;
        let received: Vec<(Uuid, String)> = events
            .iter()
            .map(|event| (event.id, event.event_type.clone()))
            .collect();
        assert_eq!(received, written, "every event of the task is published");
    }
    let events = about(&engine.broker, &failed.to_string(), 4).await;
    let last = events.last().expect("an event");
    assert_eq!(last.event_type, type_of(TaskEventType::TaskFailed));
    assert_eq!(last.data["result_code"], json!("error"));
    assert_eq!(
        last.data["error"],
        json!({"domain": "acme", "code": "NO_REPORT", "retryable": false, "fault": "task"})
    );
    let types: Vec<String> = about(&engine.broker, &cancelled.to_string(), 5)
        .await
        .into_iter()
        .map(|event| event.event_type)
        .collect();
    assert!(types.contains(&type_of(TaskEventType::TaskPaused)));
    assert!(types.contains(&type_of(TaskEventType::TaskUnpaused)));
    assert!(types.contains(&type_of(TaskEventType::TaskCancelRequested)));
    assert_eq!(types.last(), Some(&type_of(TaskEventType::TaskCancelled)));
    engine.producer.stop().await;
}

#[tokio::test]
async fn a_queue_hold_is_published_about_the_queue() {
    let engine = publishing().await;
    let ctx = ctx_of(Uuid::new_v4(), crate::test_support::engine::OPERATOR_TENANT);
    let client = &engine.client;
    client
        .hold_queue(&ctx, DEFAULT_QUEUE, "maintenance".to_owned())
        .await
        .expect("held");
    client
        .release_queue(&ctx, DEFAULT_QUEUE, String::new())
        .await
        .expect("released");

    let events = about(&engine.broker, DEFAULT_QUEUE, 2).await;
    let types: Vec<&str> = events
        .iter()
        .map(|event| event.event_type.as_str())
        .collect();
    assert_eq!(
        types,
        [
            type_of(TaskEventType::QueueHeld),
            type_of(TaskEventType::QueueReleased)
        ]
    );
    assert_eq!(events[0].subject_type, QUEUE_TYPE);
    assert_eq!(events[0].data["reason"], json!("maintenance"));
    assert_eq!(events[0].data["actor"], json!(ctx.subject_id().to_string()));
    assert!(events[1].data["held_since"].is_string());
    engine.producer.stop().await;
}

#[tokio::test]
async fn a_task_is_not_changed_while_the_producer_is_not_bound() {
    // Publishing is enabled, and `serve` has not bound the producer yet.
    let db = crate::test_support::inmem_db().await;
    let events = Events::to(Arc::new(Publisher::new()));
    let engine = engine_on(TaskEngineConfig::default(), db, events);
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let task = NewTask::new(EXPORT_TYPE, json!({"report_id": "a"})).idempotency_key("a");
    engine
        .tasks
        .create(&ctx, task.clone())
        .await
        .expect_err("the event cannot be written");
    // Nothing of the task was kept: the same create is a new task later.
    let page = task_engine_sdk::SearchQuery::default();
    let found = engine.tasks.search(&ctx, page).await.expect("searched");
    assert!(found.items.is_empty());
}

#[test]
fn the_migrations_include_the_outbox_and_the_producer_registration() {
    use sea_orm_migration::MigratorTrait;
    let own = crate::infra::storage::migrations::Migrator::migrations().len();
    assert_eq!(migrations::all().len(), own + 2);
}

#[tokio::test]
async fn a_release_a_retry_and_a_wait_timeout_are_published() {
    use task_engine_sdk::wait::WaitTimeout;
    use task_engine_sdk::{ReleaseRequest, WaitTimeoutAction};

    let engine = publishing().await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let client = &engine.client;
    let mut task = NewTask::new(EXPORT_TYPE, json!({"report_id": "a"})).idempotency_key("a");
    task.retry_policy = Some(retry_once());
    let task_id = client
        .create_task(&ctx, task)
        .await
        .expect("created")
        .task()
        .id;

    // Given back by its worker.
    let claim = run(client, &ctx).await;
    let request = ReleaseRequest {
        delay: None,
        reason: Some("the worker stops".to_owned()),
    };
    client
        .release_task(&ctx, claim.lease, request)
        .await
        .expect("released");
    // Fails once and is tried again.
    let claim = run(client, &ctx).await;
    let error = TaskError {
        domain: "acme".to_owned(),
        code: "BUSY".to_owned(),
        message: "try later".to_owned(),
        retryable: true,
        fault: Fault::Worker,
        details: None,
    };
    client
        .fail_task(&ctx, &claim.lease, error)
        .await
        .expect("retried");
    engine.background.fire_due_timers_only(later(3600)).await;
    // Waits for a time that never comes: the group times out and the task
    // fails.
    let claim = run(client, &ctx).await;
    let mut group = WaitGroup::timer(later(900));
    group.timeout = Some(WaitTimeout {
        at: later(600),
        action: WaitTimeoutAction::Fail,
    });
    client
        .set_wait(&ctx, claim.lease, group)
        .await
        .expect("parked");
    engine.background.fire_due_timers_only(later(601)).await;

    let written = history(client, &ctx, task_id).await;
    // The timeout of a wait ends the task with `waitTimedOut` and
    // `taskFailed`. `taskTimedOut` is for the deadlines of the task itself
    // and is not written here, so the history and the broker agree.
    let timed_out = type_of(TaskEventType::TaskTimedOut);
    assert!(written.iter().all(|(_, type_id)| *type_id != timed_out));
    let expected = written.clone();
    let events = about(&engine.broker, &task_id.to_string(), expected.len()).await;
    let received: Vec<(Uuid, String)> = events
        .iter()
        .map(|event| (event.id, event.event_type.clone()))
        .collect();
    assert_eq!(received, expected);

    let of = |event_type: TaskEventType| {
        let type_id = type_of(event_type);
        events
            .iter()
            .find(|event| event.event_type == type_id)
            .unwrap_or_else(|| panic!("no {type_id} was published"))
            .data
            .clone()
    };
    let released = events
        .iter()
        .find(|event| event.data["reason"] == json!("released"))
        .expect("the release is published");
    assert_eq!(released.event_type, type_of(TaskEventType::TaskQueued));
    let retrying = of(TaskEventType::TaskRetrying);
    assert!(retrying["run_after"].is_string());
    assert_eq!(retrying["error"], json!({"domain": "acme", "code": "BUSY"}));
    assert_eq!(of(TaskEventType::WaitTimedOut)["on_timeout"], json!("fail"));
    assert_eq!(
        of(TaskEventType::TaskFailed)["result_code"],
        json!("timed_out")
    );
    engine.producer.stop().await;
}

fn retry_once() -> task_engine_sdk::RetryPolicy {
    task_engine_sdk::RetryPolicy {
        max_retries: 1,
        backoff: task_engine_sdk::BackoffKind::Fixed,
        base_delay: Duration::ZERO,
        max_delay: Duration::ZERO,
        jitter: false,
    }
}

#[tokio::test]
async fn a_suppressed_event_type_stays_in_the_history_and_out_of_the_broker() {
    let mut config = TaskEngineConfig::default();
    config.event_producer.suppressed_event_types = vec![
        type_of(TaskEventType::TaskClaimed),
        "gts.cf.core.events.event.v1~cf.core.tasks.task_start*".to_owned(),
    ];
    let engine = publishing_with(config).await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let client = &engine.client;
    let task_id = create(client, &ctx, "quiet").await;
    let claim = run(client, &ctx).await;
    client
        .complete_task(&ctx, &claim.lease, done())
        .await
        .expect("completed");

    // The history keeps every event.
    let written = history(client, &ctx, task_id).await;
    let types: Vec<String> = written.iter().map(|(_, type_id)| type_id.clone()).collect();
    assert_eq!(
        types,
        [
            TaskEventType::TaskCreated,
            TaskEventType::TaskClaimed,
            TaskEventType::TaskStarted,
            TaskEventType::TaskCompleted,
        ]
        .map(type_of)
    );

    // The broker gets the two that are not suppressed, on the one topic,
    // with the identifiers of the history.
    let events = about(&engine.broker, &task_id.to_string(), 2).await;
    let received: Vec<(Uuid, String)> = events
        .iter()
        .map(|event| (event.id, event.event_type.clone()))
        .collect();
    assert_eq!(received, [written[0].clone(), written[3].clone()]);
    // Nothing more arrives later: the outbox holds no suppressed event.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let all = stored(&engine.broker).await;
    assert_eq!(all.len(), 2, "{all:?}");
    engine.producer.stop().await;
}

#[tokio::test]
async fn every_event_type_goes_to_the_one_topic() {
    let engine = publishing().await;
    let ctx = ctx_of(Uuid::new_v4(), crate::test_support::engine::OPERATOR_TENANT);
    let client = &engine.client;
    let task_id = create(client, &ctx, "one-topic").await;
    let claim = run(client, &ctx).await;
    client
        .complete_task(&ctx, &claim.lease, done())
        .await
        .expect("completed");
    client
        .hold_queue(&ctx, DEFAULT_QUEUE, "maintenance".to_owned())
        .await
        .expect("held");

    // `stored` reads the partitions of the task events topic and nothing
    // else: task events and queue events of five types are all there.
    about(&engine.broker, &task_id.to_string(), 4).await;
    about(&engine.broker, DEFAULT_QUEUE, 1).await;
    let types: std::collections::BTreeSet<String> = stored(&engine.broker)
        .await
        .into_iter()
        .map(|event| event.event_type)
        .collect();
    let expected: std::collections::BTreeSet<String> = [
        TaskEventType::TaskCreated,
        TaskEventType::TaskClaimed,
        TaskEventType::TaskStarted,
        TaskEventType::TaskCompleted,
        TaskEventType::QueueHeld,
    ]
    .map(type_of)
    .into_iter()
    .collect();
    assert_eq!(types, expected);
    engine.producer.stop().await;
}

/// The broker of the harness behind a socket. It lets in only the token
/// that `/token` gives to the client of the engine.
fn in_another_process(broker: &EventBrokerHarness) -> Arc<dyn EventBrokerApi> {
    use axum::response::IntoResponse as _;

    let authorized = |request: &axum::extract::Request, expected: &str| {
        let shown = request.headers().get(http::header::AUTHORIZATION);
        shown.is_some_and(|value| value == expected)
    };
    let guarded = broker.router().clone().layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| async move {
            if authorized(&request, "Bearer engine-token") {
                next.run(request).await
            } else {
                http::StatusCode::UNAUTHORIZED.into_response()
            }
        },
    ));
    let tokens = axum::routing::post(move |request: axum::extract::Request| async move {
        // `task-engine:s3cret`
        if authorized(&request, "Basic dGFzay1lbmdpbmU6czNjcmV0") {
            axum::Json(json!({
                "access_token": "engine-token", "token_type": "Bearer", "expires_in": 3600,
            }))
            .into_response()
        } else {
            http::StatusCode::UNAUTHORIZED.into_response()
        }
    });
    let router = axum::Router::new().route("/token", tokens).merge(guarded);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
    listener.set_nonblocking(true).expect("not blocking");
    let address = listener.local_addr().expect("an address");
    let listener = tokio::net::TcpListener::from_std(listener).expect("a listener");
    tokio::spawn(async move {
        axum::serve(listener, router).await.ok();
    });
    let config = RemoteBrokerConfig {
        url: format!("http://{address}"),
        token_url: format!("http://{address}/token"),
        client_id: "task-engine".to_owned(),
        client_secret: Secret::new("s3cret"),
        scopes: Vec::new(),
    };
    crate::infra::remote_broker::connect(&config).expect("a client")
}

#[tokio::test]
async fn events_reach_a_broker_in_another_process() {
    let engine = publishing_to(TaskEngineConfig::default(), in_another_process).await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let task_id = create(&engine.client, &ctx, "a").await;
    let claim = run(&engine.client, &ctx).await;
    engine
        .client
        .complete_task(&ctx, &claim.lease, done())
        .await
        .expect("completed");

    let written = history(&engine.client, &ctx, task_id).await;
    let events = about(&engine.broker, &task_id.to_string(), written.len()).await;
    let received: Vec<(Uuid, String)> = events
        .iter()
        .map(|event| (event.id, event.event_type.clone()))
        .collect();
    assert_eq!(received, written);
    engine.producer.stop().await;
}
