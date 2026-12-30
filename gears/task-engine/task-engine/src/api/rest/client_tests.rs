//! The REST client of the SDK against the real routes: both ends of the
//! wire in one test, so that they cannot drift apart.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use serde_json::json;
use task_engine_sdk::gts::{DEFAULT_QUEUE, ENTRY_NOTE};
use task_engine_sdk::rest_client::{ClientConfig, RetryConfig};
use task_engine_sdk::{
    CancelMode, CancelRequest, ClaimRequest, CreateTaskOutcome, DetailLevel, LeaseStatus,
    LookupRequest, NewEntry, NewTask, NotesUpdate, PageRequest, Progress, Reason, ReleaseRequest,
    SearchOrder, SearchQuery, TaskEngineApi, TaskEngineApiRestResolvingClient,
    TaskEngineRestClient, TaskError, TaskResult, TaskResultCode, TaskState, WaitGroup,
};
use time::OffsetDateTime;
use toolkit::api::canonical_error_layer::canonical_error_middleware;
use toolkit::api::openapi_registry::OpenApiRegistryImpl;
use toolkit_contract::runtime::resolving::{EndpointResolver, ResolveError};
use toolkit_contract::wiring::ClientTuning;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::register_routes;
use crate::test_support::ctx_of;
use crate::test_support::engine::{EXPORT_TYPE, engine};

/// The engine behind a real socket: its address and the caller it signs in.
async fn listening() -> (String, SecurityContext) {
    listening_with(crate::config::TaskEngineConfig::default()).await
}

async fn listening_with(config: crate::config::TaskEngineConfig) -> (String, SecurityContext) {
    let engine = crate::test_support::engine::engine_with(config).await;
    // A subject of the operator tenant: it may hold queues too.
    let ctx = ctx_of(Uuid::new_v4(), crate::test_support::engine::OPERATOR_TENANT);
    let registry = OpenApiRegistryImpl::new();
    // The gateway signs the caller in; here a layer does it.
    let router = register_routes(Router::new(), &registry, engine.into_state())
        .layer(axum::middleware::from_fn(canonical_error_middleware))
        .layer(axum::Extension(ctx.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a port");
    let address = listener.local_addr().expect("an address");
    tokio::spawn(async move {
        axum::serve(listener, router).await.ok();
    });
    (format!("http://{address}"), ctx)
}

/// The engine behind a real socket, and a client that talks to it.
async fn served() -> (Arc<dyn TaskEngineApi>, SecurityContext) {
    served_with(crate::config::TaskEngineConfig::default()).await
}

async fn served_with(
    config: crate::config::TaskEngineConfig,
) -> (Arc<dyn TaskEngineApi>, SecurityContext) {
    let (address, ctx) = listening_with(config).await;
    let config = ClientConfig::new(address)
        .with_require_tls(false)
        .with_timeout(Duration::from_secs(5))
        .with_retry(RetryConfig {
            max_attempts: 2,
            base_delay: Duration::from_millis(10),
            max_delay: Duration::from_millis(50),
            multiplier: 2.0,
        });
    let client = TaskEngineRestClient::new(config).expect("a client");
    (Arc::new(client), ctx)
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

fn new_task(key: &str) -> NewTask {
    NewTask::new(EXPORT_TYPE, json!({"report_id": key})).idempotency_key(key)
}

#[tokio::test]
async fn a_task_goes_from_create_to_done_through_the_rest_client() {
    let (client, ctx) = served().await;

    let created = client
        .create_task(&ctx, new_task("r-1"))
        .await
        .expect("created");
    assert!(matches!(created, CreateTaskOutcome::Created(_)));
    let task_id = created.task().id;
    let replay = client
        .create_task(&ctx, new_task("r-1"))
        .await
        .expect("a replay");
    assert!(replay.is_replay());
    assert_eq!(replay.task().id, task_id);
    let named = client
        .rename_task(&ctx, task_id, Some("Export of r-1".to_owned()))
        .await
        .expect("renamed");
    assert_eq!(named.name.as_deref(), Some("Export of r-1"));
    assert!(
        client
            .get_notes(&ctx, task_id)
            .await
            .expect("notes")
            .is_none()
    );
    let notes = client
        .update_notes(
            &ctx,
            task_id,
            NotesUpdate {
                text: "check the totals".to_owned(),
                expected_version: 0,
            },
        )
        .await
        .expect("notes");
    assert_eq!(
        (notes.text.as_str(), notes.version),
        ("check the totals", 1)
    );

    let mut claimed = client
        .claim_tasks(&ctx, claim_one())
        .await
        .expect("claimed");
    let session_id = claimed
        .session_id
        .expect("a claim with a task has a session");
    // A third of the default lease of 30 seconds.
    let every = std::time::Duration::from_secs(10);
    assert_eq!(claimed.heartbeat_interval, Some(every));
    let domain = claimed.domain.clone();
    let claim = claimed.claims.remove(0);
    assert_eq!(claim.task.id, task_id);
    let lease = claim.lease;
    assert_eq!((lease.task_id, lease.session_id), (task_id, session_id));

    let running = client.start_task(&ctx, &lease).await.expect("started");
    assert_eq!(running.state, TaskState::Running);
    let beat = client
        .heartbeat(&ctx, &domain, session_id, &[&lease])
        .await
        .expect("a heartbeat");
    assert!(matches!(beat.leases[0].status, LeaseStatus::Active { .. }));
    assert_eq!(beat.heartbeat_interval, Some(every));
    // A session the engine does not know: the answer names it, also over
    // REST. A worker tells this from any other `404` by that name.
    let unknown = Uuid::new_v4();
    let gone = client
        .heartbeat(&ctx, &domain, unknown, &[])
        .await
        .expect_err("no such session");
    assert!(
        matches!(
            &gone,
            task_engine_sdk::TaskEngineError::NotFound { resource_name: Some(name), .. }
                if *name == unknown.to_string()
        ),
        "{gone:?}"
    );
    let progress = Progress {
        percent: 40,
        milestone: Some("half".to_owned()),
        completed: None,
        total: None,
        stage: None,
        eta: None,
        reported_at: None,
    };
    client
        .report_progress(&ctx, &lease, progress)
        .await
        .expect("progress");
    let entry = client
        .create_entry(
            &ctx,
            &lease,
            NewEntry {
                entry_type: ENTRY_NOTE.to_owned(),
                data: json!({"text": "started"}),
            },
        )
        .await
        .expect("an entry");
    let lookup = client
        .lookup_task(
            &ctx,
            LookupRequest {
                task_id,
                lease_epoch: lease.lease_epoch,
                worker_subject: ctx.subject_id(),
            },
        )
        .await
        .expect("a lookup");
    assert!(lookup.active);
    assert_eq!(lookup.created_by, ctx.subject_id());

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
    let result = finished.result.expect("a result");
    assert_eq!(result.code, TaskResultCode::Success);
    assert_eq!(result.output, Some(json!({"pages": 3})));

    // What the task left behind reads back the same way.
    let read = client.get_task(&ctx, task_id).await.expect("the task");
    assert_eq!(read.progress.expect("progress").percent, 40);
    let entries = client
        .list_entries(&ctx, task_id, PageRequest::default())
        .await
        .expect("entries");
    assert_eq!(entries.items.len(), 1);
    let same = client
        .get_entry(&ctx, task_id, entry.id)
        .await
        .expect("the entry");
    assert_eq!(same.data, json!({"text": "started"}));
    let events = client
        .list_events(&ctx, task_id, PageRequest::default())
        .await
        .expect("events");
    assert!(events.items.iter().all(|event| event.event_type.is_known()));
    assert!(events.items.len() >= 5);
    let query = SearchQuery {
        filter: Some("state eq 'completed'".to_owned()),
        ..SearchQuery::default()
    };
    let found = client
        .search_tasks(&ctx, query.clone())
        .await
        .expect("a page");
    assert_eq!(found.items.len(), 1);
    assert_eq!(
        client
            .count_tasks(&ctx, query)
            .await
            .expect("a count")
            .count,
        1
    );
    assert!(
        client
            .list_wait_conditions(&ctx, task_id)
            .await
            .expect("conditions")
            .is_empty()
    );
}

#[tokio::test]
async fn errors_and_leases_keep_their_meaning_over_http() {
    let (client, ctx) = served().await;
    client
        .create_task(&ctx, new_task("r-1"))
        .await
        .expect("created");
    let mut claimed = client
        .claim_tasks(&ctx, claim_one())
        .await
        .expect("claimed");
    let lease = claimed.claims.remove(0).lease;
    let task_id = lease.task_id;

    // A refused request leaves the lease with the worker.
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

    // A wait parks the task and ends the lease.
    client.start_task(&ctx, &lease).await.expect("started");
    let later = OffsetDateTime::now_utc() + time::Duration::hours(1);
    let parked = client
        .set_wait(&ctx, lease, WaitGroup::timer(later))
        .await
        .expect("parked");
    assert_eq!(parked.state, TaskState::Waiting);
    let waits = client
        .list_wait_conditions(&ctx, task_id)
        .await
        .expect("conditions");
    assert_eq!(waits.len(), 1);

    // A paused task resumes; a cancelled one ends.
    let paused = client
        .pause_task(&ctx, task_id, "look at it".to_owned())
        .await
        .expect("paused");
    assert_eq!(paused.pause.expect("a pause").reason, "look at it");
    client
        .resume_task(&ctx, task_id, String::new())
        .await
        .expect("resumed");
    let cancelled = client
        .cancel_task(
            &ctx,
            task_id,
            CancelRequest {
                mode: CancelMode::Requested,
                reason: Some("not needed".to_owned()),
            },
        )
        .await
        .expect("cancelled");
    assert_eq!(cancelled.state, TaskState::Cancelled);

    // The reason of an error survives the wire.
    client
        .create_task(&ctx, new_task("r-2"))
        .await
        .expect("created");
    let mut claimed = client
        .claim_tasks(&ctx, claim_one())
        .await
        .expect("claimed");
    let lease = claimed.claims.remove(0).lease;
    client.start_task(&ctx, &lease).await.expect("started");
    let failure = TaskError {
        domain: "acme".to_owned(),
        code: "DISK_FULL".to_owned(),
        message: "no space".to_owned(),
        retryable: false,
        fault: task_engine_sdk::Fault::Task,
        details: None,
    };
    let failed = client
        .fail_task(&ctx, &lease, failure)
        .await
        .expect("failed");
    assert_eq!(failed.state, TaskState::Failed);
    assert_eq!(
        failed
            .result
            .expect("a result")
            .error
            .expect("an error")
            .code,
        "DISK_FULL"
    );
    let late = client
        .release_task(&ctx, lease, ReleaseRequest::default())
        .await
        .expect_err("the lease is over");
    assert_eq!(Reason::of(&late.error), Some(Reason::LeaseLost));
    assert!(late.lease.is_none());
    let retried = client.retry_task(&ctx, failed.id).await.expect("retried");
    assert_eq!(retried.state, TaskState::Queued);

    let missing = client
        .get_task(&ctx, Uuid::now_v7())
        .await
        .expect_err("no task");
    assert_eq!(missing.status_code(), 404);
    let no_key = client
        .create_task(&ctx, NewTask::new(EXPORT_TYPE, json!({"report_id": "x"})))
        .await
        .expect_err("no key");
    assert_eq!(no_key.status_code(), 428);
}

#[tokio::test]
async fn queues_are_read_and_held_through_the_rest_client() {
    let (client, ctx) = served().await;
    client
        .create_task(&ctx, new_task("r-1"))
        .await
        .expect("created");
    let queues = client.list_queues(&ctx).await.expect("queues");
    assert!(queues.iter().any(|queue| queue.id == DEFAULT_QUEUE));
    let queue = client
        .get_queue(&ctx, DEFAULT_QUEUE)
        .await
        .expect("a queue");
    assert_eq!(queue.depth, 1);
    assert!(queue.kind.is_known() && queue.order.is_known());

    let held = client
        .hold_queue(&ctx, DEFAULT_QUEUE, "maintenance".to_owned())
        .await
        .expect("held");
    assert_eq!(held.hold.expect("a hold").reason, "maintenance");
    // A claim that waits comes back empty when its time is over.
    let mut waiting = claim_one();
    waiting.wait = Duration::from_secs(1);
    let claimed = client.claim_tasks(&ctx, waiting).await.expect("an answer");
    assert!(claimed.claims.is_empty());
    let released = client
        .release_queue(&ctx, DEFAULT_QUEUE, String::new())
        .await
        .expect("released");
    assert!(released.hold.is_none());
    let claimed = client
        .claim_tasks(&ctx, claim_one())
        .await
        .expect("claimed");
    assert_eq!(claimed.claims.len(), 1);
}

/// A directory that knows where the engine is, or knows nothing.
struct Directory {
    engine: Option<String>,
    asked: std::sync::Mutex<Vec<String>>,
}

impl Directory {
    fn of(engine: Option<String>) -> Arc<Self> {
        Arc::new(Self {
            engine,
            asked: std::sync::Mutex::new(Vec::new()),
        })
    }
}

#[async_trait::async_trait]
impl EndpointResolver for Directory {
    async fn resolve_endpoint(&self, gear: &str) -> Result<Option<String>, ResolveError> {
        self.asked.lock().expect("a lock").push(gear.to_owned());
        Ok(self.engine.clone())
    }
}

/// The client `#[toolkit::consumes]` gives a gear of another process.
fn consumed(directory: &Arc<Directory>) -> TaskEngineApiRestResolvingClient {
    let resolver: Arc<dyn EndpointResolver> = directory.clone();
    TaskEngineApiRestResolvingClient::new(resolver, "task-engine", ClientTuning::default())
}

#[tokio::test]
async fn a_gear_of_another_process_finds_the_engine_through_the_directory() {
    let (address, ctx) = listening().await;
    let directory = Directory::of(Some(address));
    let client = consumed(&directory);

    let created = client
        .create_task(&ctx, new_task("oop-1"))
        .await
        .expect("created");
    let task_id = created.task().id;
    let mut claimed = client
        .claim_tasks(&ctx, claim_one())
        .await
        .expect("claimed");
    let lease = claimed.claims.remove(0).lease;
    client.start_task(&ctx, &lease).await.expect("started");
    let done = client
        .complete_task(&ctx, &lease, TaskResult::success(Some(json!({"rows": 3}))))
        .await
        .expect("completed");

    assert_eq!(done.id, task_id);
    assert_eq!(done.state, TaskState::Completed);
    let asked = directory.asked.lock().expect("a lock");
    assert!(!asked.is_empty());
    assert!(asked.iter().all(|gear| gear == "task-engine"));
}

#[tokio::test]
async fn a_call_fails_as_unavailable_while_the_directory_knows_no_engine() {
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let client = consumed(&Directory::of(None));

    let refused = client
        .create_task(&ctx, new_task("oop-2"))
        .await
        .expect_err("no engine");

    assert_eq!(refused.status_code(), 503);
}

#[tokio::test]
async fn the_lease_comes_back_when_no_engine_is_known() {
    let (address, ctx) = listening().await;
    let known = consumed(&Directory::of(Some(address)));
    known
        .create_task(&ctx, new_task("oop-3"))
        .await
        .expect("created");
    let mut claimed = known.claim_tasks(&ctx, claim_one()).await.expect("claimed");
    let lease = claimed.claims.remove(0).lease;
    known.start_task(&ctx, &lease).await.expect("started");
    let lost = consumed(&Directory::of(None));

    let refused = lost
        .release_task(&ctx, lease, ReleaseRequest::default())
        .await
        .expect_err("no engine");

    assert_eq!(refused.error.status_code(), 503);
    let returned = refused
        .lease
        .expect("nothing was sent, so the lease is kept");
    known
        .complete_task(&ctx, &returned, TaskResult::success(None))
        .await
        .expect("the lease still works");
}

/// A path without the names of its parameters: the two sides may name
/// them differently.
fn shape(path: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for c in path.chars() {
        match c {
            '{' => {
                inside = true;
                out.push_str("{}");
            }
            '}' => inside = false,
            _ if inside => {}
            _ => out.push(c),
        }
    }
    out
}

/// A route as the `OpenAPI` document names it.
fn documented(document: &serde_json::Value) -> std::collections::BTreeSet<(String, String)> {
    let paths = document["paths"].as_object().expect("paths");
    paths
        .iter()
        .flat_map(|(path, verbs)| {
            let verbs = verbs.as_object().expect("verbs");
            verbs
                .keys()
                .map(|verb| (verb.to_uppercase(), shape(path)))
                .collect::<Vec<_>>()
        })
        .collect()
}

#[tokio::test]
async fn every_route_of_the_contract_is_served() {
    let engine = engine().await;
    let registry = OpenApiRegistryImpl::new();
    drop(register_routes(
        Router::new(),
        &registry,
        engine.into_state(),
    ));
    let document = registry
        .build_openapi(&toolkit::api::openapi_registry::OpenApiInfo::default())
        .expect("a document");
    let served = documented(&serde_json::to_value(&document).expect("json"));
    let binding = task_engine_sdk::task_engine_api_rest_http_binding();

    let missing: Vec<String> = binding
        .methods
        .iter()
        .filter_map(|method| {
            let verb = format!("{:?}", method.http_method).to_uppercase();
            let path = shape(&format!("{}{}", binding.base_path, method.path_template));
            (!served.contains(&(verb.clone(), path.clone())))
                .then(|| format!("{} {verb} {path}", method.method_name))
        })
        .collect();

    assert!(missing.is_empty(), "not served: {missing:?}");
}

#[tokio::test]
async fn an_empty_claim_names_no_session_and_says_when_to_come_back() {
    let (client, ctx) = served().await;

    let empty = client
        .claim_tasks(&ctx, claim_one())
        .await
        .expect("answered");

    assert!(empty.claims.is_empty());
    assert_eq!(empty.session_id, None);
    let wait = empty.retry_after.expect("told when to come back");
    assert!(
        (Duration::from_secs(4)..=Duration::from_secs(6)).contains(&wait),
        "{wait:?}"
    );

    // With a task, the answer names the session and gives no such advice.
    client
        .create_task(&ctx, new_task("a"))
        .await
        .expect("created");
    let claimed = client
        .claim_tasks(&ctx, claim_one())
        .await
        .expect("claimed");
    assert_eq!(claimed.claims.len(), 1);
    assert_eq!(claimed.session_id, Some(claimed.claims[0].lease.session_id));
    assert_eq!(claimed.retry_after, None);
}

#[tokio::test]
async fn a_claim_may_wait_longer_at_the_engine_than_the_timeout_of_the_client() {
    let (address, ctx) = listening().await;
    // Every call of this client has one second. A claim that waits at the
    // engine has that second and its wait.
    let config = ClientConfig::new(address)
        .with_require_tls(false)
        .with_timeout(Duration::from_secs(1))
        .with_retry(RetryConfig {
            max_attempts: 1,
            base_delay: Duration::from_millis(10),
            max_delay: Duration::from_millis(50),
            multiplier: 2.0,
        });
    let client = Arc::new(TaskEngineRestClient::new(config).expect("a client"));

    let asked = std::time::Instant::now();
    let empty = client
        .claim_tasks(
            &ctx,
            ClaimRequest {
                wait: Duration::from_secs(2),
                ..claim_one()
            },
        )
        .await
        .expect("an answer, not a timeout");
    assert!(empty.claims.is_empty());
    // It did wait at the engine for its two seconds.
    assert!(
        asked.elapsed() >= Duration::from_millis(1_900),
        "{:?}",
        asked.elapsed()
    );

    // And a claim that waits finds a task that comes meanwhile.
    let (waiting, creator) = (client.clone(), client.clone());
    let (waiting_ctx, creator_ctx) = (ctx.clone(), ctx.clone());
    let claim = tokio::spawn(async move {
        waiting
            .claim_tasks(
                &waiting_ctx,
                ClaimRequest {
                    wait: Duration::from_secs(5),
                    ..claim_one()
                },
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    creator
        .create_task(&creator_ctx, new_task("late"))
        .await
        .expect("created");
    let claimed = claim.await.expect("joined").expect("claimed");
    assert_eq!(claimed.claims.len(), 1);
}

#[tokio::test]
async fn an_empty_claim_answer_has_the_retry_after_header() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let engine = engine().await;
    let ctx = ctx_of(Uuid::new_v4(), Uuid::new_v4());
    let registry = OpenApiRegistryImpl::new();
    let router = register_routes(Router::new(), &registry, engine.into_state())
        .layer(axum::middleware::from_fn(canonical_error_middleware))
        .layer(axum::Extension(ctx));
    let body = json!({"queues": [DEFAULT_QUEUE], "worker_id": "worker-1"});
    let request = Request::builder()
        .method("POST")
        .uri("/task-engine/v1/tasks/claim")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("a request");

    let answer = router.oneshot(request).await.expect("an answer");

    assert_eq!(answer.status(), StatusCode::OK);
    let secs: u64 = answer
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
        .expect("a Retry-After header in seconds");
    assert!((4..=6).contains(&secs), "{secs}");
    let bytes = answer
        .into_body()
        .collect()
        .await
        .expect("a body")
        .to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON");
    assert_eq!(body["claims"], json!([]));
    assert!(body.get("session_id").is_none(), "{body}");
    let wait_ms = body["retry_after_ms"].as_u64().expect("the wait");
    // The header is the same time, in whole seconds, never shorter.
    assert_eq!(secs, wait_ms.div_ceil(1_000));
}

#[tokio::test]
async fn work_that_already_runs_is_registered_through_the_rest_client() {
    let mut config = crate::config::TaskEngineConfig::default();
    config.task_types = vec![crate::config::TaskTypeOverride {
        pattern: EXPORT_TYPE.to_owned(),
        registered: Some(true),
        ..crate::config::TaskTypeOverride::default()
    }];
    let (client, ctx) = served_with(config).await;
    let request = || task_engine_sdk::RegisterRequest {
        task: new_task("r-1"),
        worker_id: "runner-1".to_owned(),
        lease: Some(Duration::from_millis(119_500)),
    };

    let first = client
        .register_task(&ctx, request())
        .await
        .expect("registered");
    assert!(!first.replayed);
    assert_eq!(first.task.state, TaskState::Running);
    let lease = first.lease.expect("a lease");
    assert_eq!(lease.task_id, first.task.id);
    // A part of a second is rounded up, never down.
    let left = lease.deadline - OffsetDateTime::now_utc();
    assert!(left > time::Duration::seconds(110) && left <= time::Duration::seconds(120));

    let again = client
        .register_task(&ctx, request())
        .await
        .expect("a replay");
    assert!(again.replayed);
    assert_eq!(again.task.id, first.task.id);
    let same = again.lease.expect("still held");
    assert_eq!(
        (same.lease_token, same.session_id),
        (lease.lease_token, lease.session_id)
    );

    // The lease works as one a claim gave.
    client
        .heartbeat(&ctx, &lease.domain, lease.session_id, &[&lease])
        .await
        .expect("renewed");
    let done = client
        .complete_task(&ctx, &lease, TaskResult::success(None))
        .await
        .expect("completed");
    assert_eq!(done.state, TaskState::Completed);
    let ended = client
        .register_task(&ctx, request())
        .await
        .expect("a replay");
    assert!(ended.replayed && ended.lease.is_none());

    // A type that is not registered is refused with the field.
    let (plain, ctx) = served().await;
    let error = plain
        .register_task(&ctx, request())
        .await
        .expect_err("not a registered type");
    assert_eq!(error.status_code(), 400);
}

/// Reads a search to its end through the client, `size` tasks at a time.
async fn every_page(
    client: &Arc<dyn TaskEngineApi>,
    ctx: &SecurityContext,
    first: SearchQuery,
    size: u32,
) -> (Vec<Uuid>, usize) {
    let mut ids = Vec::new();
    let mut cursor = None;
    let mut pages = 0;
    loop {
        let query = SearchQuery {
            page: PageRequest {
                cursor: cursor.take(),
                limit: Some(size),
            },
            ..first.clone()
        };
        let page = client.search_tasks(ctx, query).await.expect("a page");
        pages += 1;
        assert_eq!(page.limit, size, "the size the engine read with");
        assert!(page.items.len() <= size as usize);
        ids.extend(page.items.iter().map(|task| task.id));
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => return (ids, pages),
        }
        assert!(pages < 50, "the pages do not end");
    }
}

#[tokio::test]
async fn a_search_is_read_page_by_page_through_the_rest_client() {
    let (client, ctx) = served().await;
    let mut created = Vec::new();
    for n in 0..5 {
        let outcome = client
            .create_task(&ctx, new_task(&format!("paged-{n}")))
            .await
            .expect("created");
        created.push(outcome.task().id);
    }
    // Three of them end, the third one last.
    for id in &created[..3] {
        let request = CancelRequest {
            mode: CancelMode::Requested,
            reason: None,
        };
        client
            .cancel_task(&ctx, *id, request)
            .await
            .expect("cancelled");
    }
    let newest_first: Vec<Uuid> = created.iter().rev().copied().collect();

    // Newest created first: every task once, in order, in three pages.
    let (ids, pages) = every_page(&client, &ctx, SearchQuery::default(), 2).await;
    assert_eq!((ids, pages), (newest_first.clone(), 3));

    // Newest ended first: the ended tasks only. The pages after the first
    // carry a cursor and no order, and stay in the order of the first.
    let by_end = SearchQuery {
        order: SearchOrder::FinishedDesc,
        ..SearchQuery::default()
    };
    let (ids, pages) = every_page(&client, &ctx, by_end, 1).await;
    assert_eq!((ids, pages), (vec![created[2], created[1], created[0]], 3));

    // Under a filter, the cursor reads on with the same filter.
    let queued = SearchQuery {
        filter: Some("state eq 'queued'".to_owned()),
        ..SearchQuery::default()
    };
    let (ids, pages) = every_page(&client, &ctx, queued.clone(), 1).await;
    assert_eq!((ids, pages), (newest_first[..2].to_vec(), 2));
    // A count takes the same query, whatever it says about pages.
    let counted = SearchQuery {
        order: SearchOrder::FinishedDesc,
        detail: DetailLevel::Full,
        page: PageRequest {
            cursor: Some("of-a-page".to_owned()),
            limit: Some(1),
        },
        ..queued.clone()
    };
    assert_eq!(
        client
            .count_tasks(&ctx, counted)
            .await
            .expect("a count")
            .count,
        2
    );

    // What a search refuses comes back as the error of the engine: a
    // cursor of a search with another filter, and a page of no task.
    let first = client
        .search_tasks(
            &ctx,
            SearchQuery {
                page: PageRequest {
                    cursor: None,
                    limit: Some(1),
                },
                ..queued
            },
        )
        .await
        .expect("a page");
    let other_filter = SearchQuery {
        filter: Some("state eq 'cancelled'".to_owned()),
        page: PageRequest {
            cursor: first.next_cursor,
            limit: Some(1),
        },
        ..SearchQuery::default()
    };
    let no_size = SearchQuery {
        page: PageRequest {
            cursor: None,
            limit: Some(0),
        },
        ..SearchQuery::default()
    };
    for query in [other_filter, no_size] {
        let error = client
            .search_tasks(&ctx, query.clone())
            .await
            .expect_err("refused");
        assert_eq!(error.status_code(), 400, "{query:?}");
    }
    // The two other lists refuse a page of nothing too.
    let nothing = || PageRequest {
        cursor: None,
        limit: Some(0),
    };
    let error = client
        .list_events(&ctx, created[0], nothing())
        .await
        .expect_err("refused");
    assert_eq!(error.status_code(), 400);
    let error = client
        .list_entries(&ctx, created[0], nothing())
        .await
        .expect_err("refused");
    assert_eq!(error.status_code(), 400);
}

#[tokio::test]
async fn the_history_and_the_entries_are_read_page_by_page_through_the_rest_client() {
    let (client, ctx) = served().await;
    let task_id = client
        .create_task(&ctx, new_task("listed"))
        .await
        .expect("created")
        .task()
        .id;
    let mut claims = client
        .claim_tasks(&ctx, claim_one())
        .await
        .expect("claimed")
        .claims;
    let lease = claims.remove(0).lease;
    client.start_task(&ctx, &lease).await.expect("started");
    let mut written = Vec::new();
    for n in 0..5 {
        let entry = NewEntry {
            entry_type: ENTRY_NOTE.to_owned(),
            data: json!({"text": format!("step {n}")}),
        };
        written.push(
            client
                .create_entry(&ctx, &lease, entry)
                .await
                .expect("an entry")
                .id,
        );
    }

    let page = |cursor: Option<String>| PageRequest {
        cursor,
        limit: Some(2),
    };
    // The entries, oldest first: five in three pages.
    let mut entries = Vec::new();
    let mut cursor = None;
    let mut pages = 0;
    loop {
        let read = client
            .list_entries(&ctx, task_id, page(cursor.take()))
            .await
            .expect("a page");
        pages += 1;
        assert_eq!(read.limit, 2);
        entries.extend(read.items.iter().map(|entry| entry.id));
        match read.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
        assert!(pages < 20, "the pages do not end");
    }
    assert_eq!((entries, pages), (written, 3));

    // The history the same way: what one page of everything holds.
    let all = client
        .list_events(&ctx, task_id, PageRequest::default())
        .await
        .expect("events");
    assert!(all.items.len() >= 3 && all.next_cursor.is_none());
    assert!(all.limit as usize >= all.items.len());
    let mut events = Vec::new();
    let mut cursor = None;
    loop {
        let read = client
            .list_events(&ctx, task_id, page(cursor.take()))
            .await
            .expect("a page");
        assert_eq!(read.limit, 2);
        assert!(!read.items.is_empty() && read.items.len() <= 2);
        events.extend(read.items.into_iter().map(|event| event.id));
        match read.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
        assert!(events.len() < 50, "the pages do not end");
    }
    assert_eq!(
        events,
        all.items.iter().map(|event| event.id).collect::<Vec<_>>()
    );
}
