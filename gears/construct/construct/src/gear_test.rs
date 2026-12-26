//! The gear's processing worker, started with the gear and stopped with it,
//! and the routes the gear registers.

use std::num::NonZeroUsize;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use authz_resolver_sdk::{AuthZResolverApi, PolicyEnforcer};
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::{Extension, Router};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::api::OpenApiRegistryImpl;
use toolkit::contracts::{RestApiCapability, RunnableCapability};
use toolkit::{ClientHub, ConfigProvider, GearCtx};
use toolkit_security::SecurityContext;
use tower::ServiceExt;
use uuid::Uuid;

use super::{ConstructGear, DeletionTasks, Running};
use crate::config::{CategoryCheckConfig, ConstructConfig};
use crate::domain::model_client::{ModelClient, ModelError, ModelRequest, ModelResponse};
use crate::domain::record_intake::RecordHandOff;
use crate::infra::deletion_job::{DeletionJob, Leadership};
use crate::infra::pipeline::assemble;
use crate::infra::processing_metrics::WorkerLoad;
use crate::infra::record_queue::record_queue;
use crate::test_support::{
    AllowResolver, DenyResolver, IntakeFixture, context_of, fake_graph_storage, inmem_db,
    received_chat_record, settings_service, unchecked_processing,
};

/// A model no test record reaches.
struct Unused;

#[async_trait]
impl ModelClient for Unused {
    async fn complete(
        &self,
        _ctx: &SecurityContext,
        _request: &ModelRequest,
    ) -> Result<ModelResponse, ModelError> {
        Err(ModelError::Unavailable("not used".to_owned()))
    }
}

/// A gear holding a processing worker, as `init` leaves it, and the hand-off
/// intake would use.
async fn gear_with_worker() -> (ConstructGear, Arc<dyn RecordHandOff>) {
    let db = inmem_db().await;
    let cfg = ConstructConfig {
        processing_identity: Some(Uuid::new_v4()),
        processing: unchecked_processing(),
        profile_category_check: Some(CategoryCheckConfig::OneCall),
        ..ConstructConfig::default()
    }
    .validated()
    .unwrap();
    let pipeline = assemble(
        &cfg,
        Some(Arc::new(Unused)),
        fake_graph_storage(),
        Arc::new(settings_service(&db, Arc::new(AllowResolver), true)),
        Arc::new(crate::test_support::MemoryReviews::default()),
        crate::test_support::deletion_tables(&db),
        PolicyEnforcer::new(Arc::new(AllowResolver)),
        Arc::new(crate::test_support::NoTenantResolver),
    )
    .unwrap();
    let gear = ConstructGear::default();
    *gear.worker.lock() = pipeline.worker;
    (gear, pipeline.hand_off)
}

#[tokio::test]
async fn start_runs_the_worker_and_stop_ends_it() {
    let (gear, hand_off) = gear_with_worker().await;

    gear.start(CancellationToken::new()).await.unwrap();
    assert!(gear.worker.lock().is_none(), "taken by start");
    let load = gear
        .running
        .lock()
        .as_ref()
        .expect("the worker runs")
        .load
        .clone();
    hand_off
        .hand_off(received_chat_record(Uuid::new_v4(), Uuid::new_v4()))
        .unwrap();
    let drained = async {
        while load.queued() + load.in_flight() > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), drained)
        .await
        .expect("the started worker takes the record and processes it");

    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        gear.stop(CancellationToken::new()),
    )
    .await
    .expect("stop returns once the worker ends")
    .unwrap();
    assert!(gear.running.lock().is_none());
}

#[tracing_test::traced_test]
#[tokio::test]
async fn stop_after_its_deadline_aborts_a_worker_that_does_not_end() {
    let gear = ConstructGear::default();
    // A worker that never notices it was told to stop.
    let handle = tokio::spawn(std::future::pending::<()>());
    let aborted = handle.abort_handle();
    *gear.running.lock() = Some(Running {
        token: CancellationToken::new(),
        handle,
        load: WorkerLoad::new(Weak::new()),
    });
    let deadline = CancellationToken::new();
    deadline.cancel();

    tokio::time::timeout(std::time::Duration::from_secs(5), gear.stop(deadline))
        .await
        .expect("stop returns at the deadline, not when the worker ends")
        .unwrap();

    assert!(
        aborted.is_finished(),
        "the worker is aborted before stop returns"
    );
    assert!(logs_contain("did not stop by the deadline"));
}

#[tracing_test::traced_test]
#[tokio::test]
async fn stop_says_how_many_records_it_loses() {
    let gear = ConstructGear::default();
    let (hand_off, _queue) = record_queue(NonZeroUsize::new(4).unwrap());
    let hand_off = Arc::new(hand_off);
    hand_off
        .hand_off(received_chat_record(Uuid::new_v4(), Uuid::new_v4()))
        .unwrap();
    let load = WorkerLoad::new(Arc::downgrade(&hand_off));
    let running = load.start();
    *gear.running.lock() = Some(Running {
        token: CancellationToken::new(),
        handle: tokio::spawn(async {}),
        load,
    });

    gear.stop(CancellationToken::new()).await.unwrap();
    drop(running);

    assert!(logs_contain("queued=1"));
    assert!(logs_contain("in_flight=1"));
    assert!(logs_contain("records are lost"));
}

#[tokio::test]
async fn without_processing_start_and_stop_do_nothing() {
    let gear = ConstructGear::default();

    gear.start(CancellationToken::new()).await.unwrap();
    assert!(gear.running.lock().is_none());
    gear.stop(CancellationToken::new()).await.unwrap();
}

#[tokio::test]
async fn a_worker_that_panicked_makes_stop_fail() {
    let gear = ConstructGear::default();
    let handle = tokio::spawn(async { panic!("the worker broke") });
    while !handle.is_finished() {
        tokio::task::yield_now().await;
    }
    *gear.running.lock() = Some(Running {
        token: CancellationToken::new(),
        handle,
        load: WorkerLoad::new(Weak::new()),
    });

    let stopped = gear.stop(CancellationToken::new()).await;

    // The host logs the error stop returns; stop does not log it again.
    let err = stopped.unwrap_err();
    assert!(
        format!("{err:#}").contains("ended with an error"),
        "{err:#}"
    );
}

#[tracing_test::traced_test]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_gives_up_on_an_aborted_worker_that_does_not_end_and_says_so() {
    // A worker on a blocking thread: once it runs, an abort cannot reach it,
    // and it ends well after the grace stop waits for.
    let blocked = std::time::Duration::from_secs(3);
    let gear = ConstructGear::default();
    let started_blocking = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let handle = tokio::task::spawn_blocking({
        let started_blocking = Arc::clone(&started_blocking);
        move || {
            started_blocking.store(true, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(blocked);
        }
    });
    // An abort before the worker first runs would end it cleanly; wait until
    // it is blocked.
    while !started_blocking.load(std::sync::atomic::Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }
    *gear.running.lock() = Some(Running {
        token: CancellationToken::new(),
        handle,
        load: WorkerLoad::new(Weak::new()),
    });
    let deadline = CancellationToken::new();
    deadline.cancel();
    let started = std::time::Instant::now();

    let stopped = gear.stop(deadline).await;

    let err = stopped.expect_err("a worker that did not end is no clean stop");
    assert!(
        format!("{err:#}").contains("did not end after it was aborted"),
        "{err:#}"
    );
    assert!(
        started.elapsed() < blocked,
        "stop returns after its grace, before the worker ends: {:?}",
        started.elapsed()
    );
    assert!(logs_contain("did not end after it was aborted"));
}

/// No gear config: `register_rest` reads none.
struct NoConfig;

impl ConfigProvider for NoConfig {
    fn get_gear_config(&self, _gear_name: &str) -> Option<&Value> {
        None
    }
}

/// The router the gear registers, with its services built from `cfg` and
/// `model` as `init` builds them, `caller` authenticated, and `resolver`
/// answering the gear's permission checks.
async fn router_of(
    cfg: ConstructConfig,
    model: Option<Arc<dyn ModelClient>>,
    caller: Uuid,
    resolver: Arc<dyn AuthZResolverApi>,
) -> Router {
    let db = inmem_db().await;
    let settings = Arc::new(settings_service(&db, Arc::new(AllowResolver), true));
    let pipeline = assemble(
        &cfg.validated().unwrap(),
        model,
        fake_graph_storage(),
        Arc::clone(&settings) as _,
        Arc::new(crate::test_support::MemoryReviews::default()),
        crate::test_support::deletion_tables(&db),
        PolicyEnforcer::new(resolver),
        Arc::new(crate::test_support::NoTenantResolver),
    )
    .unwrap();
    let gear = ConstructGear::default();
    assert!(
        gear.intake
            .set(Arc::new(IntakeFixture::default().build(&db)))
            .is_ok()
    );
    assert!(gear.settings.set(settings).is_ok());
    assert!(
        gear.schema
            .set(Arc::new(crate::domain::schema_service::SchemaService::new(
                Arc::new(toolkit_db::legacy::DBProvider::new(db)),
                Arc::new(
                    crate::infra::storage::subject_schema_repo::SeaOrmSubjectSchemaRepository::new(
                    )
                ),
                Arc::clone(&pipeline.schema_effects),
                Arc::new(crate::test_support::RecordingSchemaEvents::default()),
                PolicyEnforcer::new(Arc::new(AllowResolver)),
            )))
            .is_ok()
    );
    assert!(gear.profile.set(pipeline.profile).is_ok());
    assert!(gear.subject_control.set(pipeline.subject_control).is_ok());
    assert!(gear.review_queue.set(pipeline.review_queue).is_ok());
    assert!(gear.admin_facts.set(pipeline.admin_facts).is_ok());
    assert!(gear.manage.set(pipeline.manage).is_ok());
    assert!(gear.erasure.set(pipeline.erasure).is_ok());
    assert!(gear.record_forget.set(pipeline.record_forget).is_ok());
    let ctx = GearCtx::new(
        ConstructGear::MODULE_NAME,
        Uuid::new_v4(),
        Arc::new(NoConfig),
        Arc::new(ClientHub::new()),
        CancellationToken::new(),
    );
    gear.register_rest(&ctx, Router::new(), &OpenApiRegistryImpl::new())
        .unwrap()
        .layer(Extension(context_of(caller, Uuid::new_v4())))
}

/// A manage-facts call for `subject_id`, in `tenant` when one is named: the
/// status and the JSON body, null when there is none.
async fn manage(router: Router, subject_id: Uuid, tenant: Option<Uuid>) -> (StatusCode, Value) {
    let query = tenant.map(|tenant| format!("?tenant={tenant}"));
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!(
            "/construct/v1/subjects/{subject_id}/facts/manage{}",
            query.unwrap_or_default()
        ))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({ "message": "I also know Rust.", "conversation": "" }).to_string(),
        ))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    // A route that is not registered answers with no body.
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// The subject calling for itself, and an application calling for it in the
/// subject's tenant: the caller, and the tenant it names.
fn callers(subject: Uuid) -> [(Uuid, Option<Uuid>); 2] {
    [(subject, None), (Uuid::new_v4(), Some(Uuid::new_v4()))]
}

#[tokio::test]
async fn the_gear_routes_manage_facts_to_the_processing_chain() {
    let subject = Uuid::new_v4();
    for (caller, tenant) in callers(subject) {
        let cfg = ConstructConfig {
            processing_identity: Some(Uuid::new_v4()),
            processing: unchecked_processing(),
            profile_category_check: Some(CategoryCheckConfig::OneCall),
            ..ConstructConfig::default()
        };

        let (status, body) = manage(
            router_of(cfg, Some(Arc::new(Unused)), caller, Arc::new(AllowResolver)).await,
            subject,
            tenant,
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{tenant:?}: {body}");
        assert_eq!(
            (&body["outcome"], &body["reason"]),
            (&json!("nothing_changed"), &json!("model_failed")),
            "{tenant:?}: the call reached the planner's model"
        );
    }
}

#[tokio::test]
async fn without_processing_the_gear_answers_manage_facts_not_configured() {
    let subject = Uuid::new_v4();
    for (caller, tenant) in callers(subject) {
        let (status, body) = manage(
            router_of(
                ConstructConfig::default(),
                None,
                caller,
                Arc::new(AllowResolver),
            )
            .await,
            subject,
            tenant,
        )
        .await;

        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{tenant:?}: {body}");
        assert_eq!(body["status"], 501, "{tenant:?}: {body}");
        assert!(
            body["type"]
                .as_str()
                .is_some_and(|kind| kind.contains("unimplemented")),
            "{tenant:?}: {body}"
        );
    }
}

#[tokio::test]
async fn without_processing_a_caller_who_may_not_act_for_the_subject_gets_not_found() {
    let subject = Uuid::new_v4();
    for (caller, tenant) in callers(subject) {
        let (status, body) = manage(
            router_of(
                ConstructConfig::default(),
                None,
                caller,
                Arc::new(DenyResolver),
            )
            .await,
            subject,
            tenant,
        )
        .await;

        assert_eq!(status, StatusCode::NOT_FOUND, "{tenant:?}: {body}");
        assert_eq!(body["status"], 404, "{tenant:?}: {body}");
        assert!(
            body["type"]
                .as_str()
                .is_some_and(|kind| kind.contains("not_found")),
            "{tenant:?}: {body}"
        );
    }
}

/// How the fake leadership behaves once it leads.
#[derive(Clone, Copy)]
enum Leads {
    /// Until it is told to stop.
    UntilStopped,
    /// Forever, whatever it is told.
    Forever,
    /// It panics.
    Panics,
}

/// A [`Leadership`] that says when it was entered and when it was told to
/// stop, and otherwise behaves as told.
struct FakeLeadership {
    leads: Leads,
    entered: tokio::sync::Notify,
    stopped: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl Leadership for FakeLeadership {
    async fn lead(&self, _job: Arc<DeletionJob>, cancel: CancellationToken) {
        self.entered.notify_one();
        match self.leads {
            Leads::UntilStopped => {
                cancel.cancelled().await;
                self.stopped
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Leads::Forever => std::future::pending().await,
            Leads::Panics => panic!("the leadership failed"),
        }
    }
}

/// A gear holding only the deletion tasks, with a leadership that `leads`.
struct DeletingGear {
    gear: ConstructGear,
    leadership: Arc<FakeLeadership>,
}

fn gear_deleting(leads: Leads) -> DeletingGear {
    let store = Arc::new(crate::test_support::MemoryDeletionStore::default());
    let deletion = crate::test_support::deletion_over(Arc::clone(&store));
    let leadership = Arc::new(FakeLeadership {
        leads,
        entered: tokio::sync::Notify::new(),
        stopped: std::sync::atomic::AtomicBool::new(false),
    });
    let gear = ConstructGear::default();
    let exit = crate::test_support::tenant_exit_without_resolver(Arc::clone(&store));
    *gear.deletion.lock() = Some(DeletionTasks {
        job: Arc::new(DeletionJob {
            deletion,
            store,
            periods: Arc::new(
                crate::infra::retention_periods::ConfigRetentionPeriods::new(
                    crate::config::RetentionConfig::default(),
                ),
            ),
            interval: std::time::Duration::from_secs(60),
            retention_interval: std::time::Duration::from_secs(60),
            exit,
        }),
        leadership: Arc::clone(&leadership) as _,
    });
    DeletingGear { gear, leadership }
}

#[tokio::test]
async fn start_runs_the_leaders_job_and_stop_ends_it() {
    let DeletingGear { gear, leadership } = gear_deleting(Leads::UntilStopped);

    gear.start(CancellationToken::new()).await.unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        leadership.entered.notified(),
    )
    .await
    .expect("the leadership is entered");
    assert!(gear.deletion.lock().is_none(), "taken by start");

    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        gear.stop(CancellationToken::new()),
    )
    .await
    .expect("stop returns")
    .unwrap();
    assert!(
        leadership.stopped.load(std::sync::atomic::Ordering::SeqCst),
        "the leadership saw the cancel and ended on its own"
    );
}

#[tokio::test]
async fn a_deletion_task_that_ignores_stop_is_aborted_at_the_deadline() {
    let DeletingGear { gear, leadership } = gear_deleting(Leads::Forever);
    gear.start(CancellationToken::new()).await.unwrap();
    leadership.entered.notified().await;
    let deadline = CancellationToken::new();
    deadline.cancel();

    tokio::time::timeout(std::time::Duration::from_secs(5), gear.stop(deadline))
        .await
        .expect("stop returns")
        .unwrap();
}

#[tracing_test::traced_test]
#[tokio::test]
async fn a_deletion_task_that_panicked_makes_stop_fail() {
    let DeletingGear { gear, leadership } = gear_deleting(Leads::Panics);
    gear.start(CancellationToken::new()).await.unwrap();
    leadership.entered.notified().await;
    tokio::task::yield_now().await;

    let err = gear.stop(CancellationToken::new()).await.unwrap_err();

    assert!(err.to_string().contains("deletion job"), "{err:#}");
    assert!(
        logs_contain("a deletion task ended with an error"),
        "logged where it happened, so a failing processing stop does not hide it"
    );
}
