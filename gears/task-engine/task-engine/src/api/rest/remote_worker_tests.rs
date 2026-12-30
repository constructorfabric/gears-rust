//! What a caller in another process depends on: a claim that waits longer
//! than any other call may take, a token that changes while the worker runs,
//! and an engine that stops answering.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::IntoResponse;
use serde_json::json;
use task_engine_sdk::gts::DEFAULT_QUEUE;
use task_engine_sdk::rest_client::{ClientConfig, RetryConfig};
use task_engine_sdk::worker::{Outcome, Run, TaskHandler, Worker, WorkerConfig, WorkerIdentity};
use task_engine_sdk::{
    ClaimRequest, NewEntry, NewTask, Progress, TaskEngineApi, TaskEngineApiRestClient,
    TaskEngineError, TaskError, TaskResult, TaskState,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use toolkit::api::canonical_error_layer::canonical_error_middleware;
use toolkit::api::openapi_registry::OpenApiRegistryImpl;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::register_routes;
use crate::config::{TaskEngineConfig, TaskTypeOverride, TrustLimitsConfig};
use crate::test_support::ctx_of;
use crate::test_support::engine::{EXPORT_TYPE, OPERATOR_TENANT, engine, engine_with};

/// What stands between the callers and the engine of a test.
struct Door {
    /// The one token that is let in.
    token: Mutex<String>,
    refused: AtomicU32,
    /// Heartbeats are taken and never answered.
    heartbeats_hang: AtomicBool,
    /// Heartbeats that hang, and those that were let through.
    hung: AtomicU32,
    beats: AtomicU32,
}

impl Door {
    fn takes(&self, token: &str) {
        token.clone_into(&mut self.token.lock().unwrap_or_else(PoisonError::into_inner));
    }

    async fn pass(self: Arc<Self>, request: Request, next: Next) -> axum::response::Response {
        let shown = request
            .headers()
            .get(http::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .map(str::to_owned);
        let right = {
            let token = self.token.lock().unwrap_or_else(PoisonError::into_inner);
            shown.as_deref() == Some(token.as_str())
        };
        if !right {
            self.refused.fetch_add(1, Ordering::SeqCst);
            return http::StatusCode::UNAUTHORIZED.into_response();
        }
        if request.uri().path().ends_with("/heartbeat") {
            if self.heartbeats_hang.load(Ordering::SeqCst) {
                self.hung.fetch_add(1, Ordering::SeqCst);
                std::future::pending::<()>().await;
            }
            self.beats.fetch_add(1, Ordering::SeqCst);
        }
        next.run(request).await
    }
}

/// The lease of a session in these tests, in seconds: short enough to wait
/// for its end.
const LEASE_SECS: u32 = 3;

/// An engine behind a socket and a door, and a client of it whose calls may
/// take `timeout`.
async fn behind_a_door(timeout: Duration) -> (Arc<dyn TaskEngineApi>, Arc<Door>, SecurityContext) {
    let door = Arc::new(Door {
        token: Mutex::new("first".to_owned()),
        refused: AtomicU32::new(0),
        heartbeats_hang: AtomicBool::new(false),
        hung: AtomicU32::new(0),
        beats: AtomicU32::new(0),
    });
    let ctx = ctx_of(Uuid::new_v4(), OPERATOR_TENANT);
    let guard = Arc::clone(&door);
    let mut export = TaskTypeOverride {
        pattern: EXPORT_TYPE.to_owned(),
        ..TaskTypeOverride::default()
    };
    export.timeouts.heartbeat_timeout_secs = Some(LEASE_SECS);
    let config = TaskEngineConfig {
        trust_limits: TrustLimitsConfig {
            min_lease_secs: 1,
            ..TrustLimitsConfig::default()
        },
        task_types: vec![export],
        ..TaskEngineConfig::default()
    };
    let router = register_routes(
        Router::new(),
        &OpenApiRegistryImpl::new(),
        engine_with(config).await.into_state(),
    )
    .layer(axum::middleware::from_fn(canonical_error_middleware))
    .layer(axum::Extension(ctx.clone()))
    .layer(axum::middleware::from_fn(
        move |request: Request, next: Next| Arc::clone(&guard).pass(request, next),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a port");
    let address = listener.local_addr().expect("an address");
    tokio::spawn(async move {
        axum::serve(listener, router).await.ok();
    });
    let config = ClientConfig::new(format!("http://{address}"))
        .with_require_tls(false)
        .with_timeout(timeout)
        .with_retry(RetryConfig {
            max_attempts: 1,
            base_delay: Duration::from_millis(10),
            max_delay: Duration::from_millis(50),
            multiplier: 2.0,
        });
    let client = TaskEngineApiRestClient::new(config).expect("a client");
    (Arc::new(client), door, ctx)
}

/// `ctx` with a token.
fn with_token(ctx: &SecurityContext, token: &str) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(ctx.subject_id())
        .subject_tenant_id(ctx.subject_tenant_id())
        .bearer_token(token.to_owned())
        .build()
        .expect("a context")
}

async fn create(client: &Arc<dyn TaskEngineApi>, ctx: &SecurityContext, report: &str) -> Uuid {
    let task = NewTask::new(EXPORT_TYPE, json!({"report_id": report})).idempotency_key(report);
    let created = client.create_task(ctx, task).await.expect("created");
    created.task().id
}

async fn ended(client: &Arc<dyn TaskEngineApi>, ctx: &SecurityContext, id: Uuid) -> TaskState {
    for _ in 0..200 {
        let task = client.get_task(ctx, id).await.expect("the task");
        if task.state.is_terminal() {
            return task.state;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the task did not end in time");
}

fn worker_config() -> WorkerConfig {
    WorkerConfig {
        concurrency: 2,
        claim_wait: Duration::from_millis(100),
        heartbeat_interval: Duration::from_millis(100),
        drain_timeout: Duration::from_millis(300),
        ..WorkerConfig::new(vec![DEFAULT_QUEUE.to_owned()], "remote-1")
    }
}

#[tokio::test]
async fn a_claim_may_wait_longer_than_another_call_may_take() {
    let (client, _door, ctx) = behind_a_door(Duration::from_millis(500)).await;
    let ctx = with_token(&ctx, "first");
    let request = ClaimRequest {
        queues: vec![DEFAULT_QUEUE.to_owned()],
        max_tasks: 1,
        wait: Duration::from_secs(20),
        worker_id: "remote-1".to_owned(),
        domain: None,
        session_id: None,
    };
    let started = Instant::now();
    let (claimed, id) = tokio::join!(client.claim_tasks(&ctx, request), async {
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        create(&client, &ctx, "late").await
    });
    let claimed = claimed.expect("the claim is not cut off");
    assert_eq!(claimed.claims.len(), 1);
    assert_eq!(claimed.claims[0].task.id, id);
    assert!(started.elapsed() >= Duration::from_millis(1_500));
}

#[tokio::test]
async fn the_edge_forwards_every_route_of_the_engine() {
    let openapi = OpenApiRegistryImpl::new();
    let _router = register_routes(Router::new(), &openapi, engine().await.into_state());
    let hidden: Vec<String> = openapi
        .operation_specs
        .iter()
        .filter(|entry| !entry.value().exposed)
        .map(|entry| entry.key().clone())
        .collect();
    assert!(!openapi.operation_specs.is_empty());
    assert_eq!(hidden, Vec::<String>::new());
}

/// The identity of a worker whose tokens end: `now` is the token it has, and
/// a refused token is replaced with `next`.
struct Signs {
    ctx: SecurityContext,
    now: Mutex<String>,
    next: Mutex<Option<String>>,
}

#[async_trait]
impl WorkerIdentity for Signs {
    async fn context(&self) -> Result<SecurityContext, TaskEngineError> {
        let now = self
            .now
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Ok(with_token(&self.ctx, &now))
    }

    async fn renewed(&self, _rejected: &SecurityContext) -> Option<SecurityContext> {
        let next = self
            .next
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()?;
        next.clone_into(&mut self.now.lock().unwrap_or_else(PoisonError::into_inner));
        Some(with_token(&self.ctx, &next))
    }
}

/// Reports, attaches a note, and tells whether its lease was lost.
struct Reports {
    /// The handler goes on until it is let go or its lease is lost.
    hold: CancellationToken,
    running: CancellationToken,
    lost: CancellationToken,
}

#[async_trait]
impl TaskHandler for Reports {
    async fn run(&self, run: &Run) -> Result<Outcome, TaskError> {
        self.running.cancel();
        // The runtime drops the handler when the lease is lost, so somebody
        // else has to see it.
        let (lost, seen) = (run.lost().clone(), self.lost.clone());
        tokio::spawn(async move {
            lost.cancelled().await;
            seen.cancel();
        });
        self.hold.cancelled().await;
        let progress = Progress {
            percent: 50,
            ..Progress::default()
        };
        run.progress(progress).await.expect("reported");
        let note = NewEntry {
            entry_type: task_engine_sdk::gts::ENTRY_NOTE.to_owned(),
            data: json!({"text": "half way"}),
        };
        run.entry(note).await.expect("attached");
        run.ctx().await.expect("a context");
        Ok(Outcome::Done(TaskResult::success(None)))
    }
}

struct Started {
    stop: CancellationToken,
    worker: tokio::task::JoinHandle<Result<(), TaskEngineError>>,
    handler: Arc<Reports>,
}

fn start(client: &Arc<dyn TaskEngineApi>, identity: Arc<dyn WorkerIdentity>) -> Started {
    let handler = Arc::new(Reports {
        hold: CancellationToken::new(),
        running: CancellationToken::new(),
        lost: CancellationToken::new(),
    });
    let stop = CancellationToken::new();
    let worker = Worker::signed_in(
        Arc::clone(client),
        identity,
        worker_config(),
        handler.clone(),
    );
    let worker = tokio::spawn(worker.run(stop.clone()));
    Started {
        stop,
        worker,
        handler,
    }
}

#[tokio::test]
async fn a_worker_goes_on_when_its_token_is_replaced() {
    let (client, door, ctx) = behind_a_door(Duration::from_secs(5)).await;
    let identity = Arc::new(Signs {
        ctx: ctx.clone(),
        now: Mutex::new("first".to_owned()),
        next: Mutex::new(Some("second".to_owned())),
    });
    let id = create(&client, &with_token(&ctx, "first"), "held").await;
    let started = start(&client, identity.clone());
    started.handler.running.cancelled().await;

    // The token the worker has ends while the task runs. The calls of the
    // handler and of the runtime get through with the next one.
    door.takes("second");
    started.handler.hold.cancel();
    let ctx = with_token(&ctx, "second");
    assert_eq!(ended(&client, &ctx, id).await, TaskState::Completed);
    let refused = door.refused.load(Ordering::SeqCst);
    assert!(refused >= 1, "the first token was refused");
    assert!(!started.handler.lost.is_cancelled());

    // From now on the worker shows the token it got last.
    let id = create(&client, &ctx, "after").await;
    assert_eq!(ended(&client, &ctx, id).await, TaskState::Completed);
    assert_eq!(door.refused.load(Ordering::SeqCst), refused);
    started.stop.cancel();
    let ended = started.worker.await.expect("the worker stops");
    ended.expect("no claim was refused for good");
}

#[tokio::test]
async fn a_worker_leaves_its_task_when_the_engine_stops_answering() {
    // A heartbeat could hang for the whole timeout of the client, and the
    // engine would give the task away meanwhile.
    let (client, door, ctx) = behind_a_door(Duration::from_secs(60)).await;
    let ctx = with_token(&ctx, "first");
    create(&client, &ctx, "held").await;
    let started = start(&client, Arc::new(ctx));
    started.handler.running.cancelled().await;

    door.heartbeats_hang.store(true, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(6), started.handler.lost.cancelled())
        .await
        .expect("the lease is taken for lost");
    started.stop.cancel();
    let ended = started.worker.await.expect("the worker stops");
    ended.expect("no claim was refused for good");
}

#[tokio::test]
async fn a_heartbeat_that_hangs_does_not_hold_up_the_next_one() {
    // The client would wait a minute for the answer. The lease is three
    // seconds, so only a second heartbeat can keep it.
    let (client, door, ctx) = behind_a_door(Duration::from_secs(60)).await;
    let ctx = with_token(&ctx, "first");
    let id = create(&client, &ctx, "held").await;
    let started = start(&client, Arc::new(ctx.clone()));
    started.handler.running.cancelled().await;

    door.heartbeats_hang.store(true, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(2), async {
        while door.hung.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("a heartbeat hangs");
    door.heartbeats_hang.store(false, Ordering::SeqCst);
    let before = door.beats.load(Ordering::SeqCst);

    // Longer than the lease: without a new heartbeat it would be over.
    tokio::time::sleep(Duration::from_secs(u64::from(LEASE_SECS) + 1)).await;
    assert!(door.beats.load(Ordering::SeqCst) > before);
    assert!(!started.handler.lost.is_cancelled());
    started.handler.hold.cancel();
    assert_eq!(ended(&client, &ctx, id).await, TaskState::Completed);
    started.stop.cancel();
    let ended = started.worker.await.expect("the worker stops");
    ended.expect("no claim was refused for good");
}
