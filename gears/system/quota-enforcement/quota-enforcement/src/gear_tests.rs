#![allow(clippy::expect_used)]

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use authz_resolver_sdk::AuthZResolverApi;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use cluster_sdk::{
    ClusterError, ElectionConfig, LeaderElectionBackend, LeaderElectionFeatures, LeaderStatus,
    LeaderWatch, ProviderErrorKind,
};
use quota_enforcement_sdk::testing::{DrainReport, InMemoryStorage, RecordingSink, quota_draft};
use quota_enforcement_sdk::{
    NotificationDeliveryHandle, PageRequest, PolicyId, PolicyUpdate,
    QuotaEnforcementStoragePluginV1, QuotaFilter, QuotaManagerApi, SubjectRef,
};
use quota_enforcement_storage_plugin::StoragePluginGear;
use serde_json::json;
use tokio::sync::oneshot;
use tokio::task::AbortHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use toolkit::api::openapi_registry::OpenApiRegistryImpl;
use toolkit::client_hub::ClientScope;
use toolkit::config::ConfigProvider;
use toolkit::gts_publication::GtsPublicationCapability as _;
use toolkit::lifecycle::ReadySignal;
use toolkit::{ClientHub, Gear, GearCtx, HealthcheckResult, RestApiCapability};
use toolkit_canonical_errors::CanonicalError;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::QuotaEnforcementGear;
use crate::api::rest::routes::PATH_PREFIX;
use crate::config::PoliciesSection;
use crate::domain::notifications::DeliveryLifecycle;
use crate::domain::ports::coordination::{CoordinatorBinding, LeaderWork, SingletonCoordinator};
use crate::domain::ports::metrics::{BackgroundTask, TaskFailure};
use crate::domain::{Dependency, ReadinessState, SingletonScope};
use crate::infra::cluster_coordination::{
    ClusterCoordinationBinding, ElectionTiming, QuotaEnforcementProfile,
};
use crate::test_support::{
    ClusterFixture, FailingPdp, METRIC_TOKENS, OtherProfile, PermitTenantsPdp, RecordingMetrics,
    USER_SUBJECT_TYPE, catalog_over, ctx as security_ctx, hub_with_documents, platform_registry,
    plugin_instance_document, register_pdp, register_sink, register_storage, sink_instance,
    storage_instance, tenant, wire_cluster, wire_cluster_with,
};

struct StaticConfigProvider {
    root: serde_json::Value,
}

impl ConfigProvider for StaticConfigProvider {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        self.root.get(gear)
    }
}

fn make_ctx(hub: Arc<ClientHub>) -> GearCtx {
    make_ctx_wired(hub, serde_json::Value::Null)
}

/// [`make_ctx`] with a `clients.provides` section; `Null` leaves it out.
fn make_ctx_wired(hub: Arc<ClientHub>, wiring: serde_json::Value) -> GearCtx {
    let mut cfg = json!({
        "quota-enforcement": {
            "config": {
                "storage_vendor": "acme",
                "election": { "ttl_secs": 1, "max_missed_renewals": 1 },
                "sweeper_stop_timeout_secs": 1,
                "quotas": { "metadata_max_bytes": 1024, "list_max_limit": 50 },
                "gauges": { "refresh_secs": 1, "refresh_deadline_secs": 1, "stale_after_secs": 3 },
                "catalog": { "read_timeout_ms": 500 },
                "policies": {
                    "evaluation_timeout_upper_ms": PoliciesSection::MAX_EVALUATION_TIMEOUT_MS
                }
            }
        }
    });
    if !wiring.is_null() {
        cfg["quota-enforcement"]["clients"]["provides"] = wiring;
    }
    let config = StaticConfigProvider { root: cfg };
    let manifest = QuotaEnforcementGear::default()
        .descriptor()
        .build_gts_manifest(&config)
        .expect("the resolver plugin instance");
    GearCtx::new(
        QuotaEnforcementGear::MODULE_NAME,
        Uuid::from_u128(1),
        Arc::new(config),
        hub,
        CancellationToken::new(),
    )
    .with_gts_publication_manifest_for_test(Arc::new(manifest))
}

/// Lifts the seeded global policy's evaluation timeout. The budget is the lower
/// of this value and the operator ceiling [`make_ctx_wired`] sets, and each
/// defaults to 5 ms, which a descheduled test thread overruns.
async fn raise_global_policy_timeout(hub: &ClientHub) {
    let documents = sql_plugin_documents();
    let instance = documents[0]["id"].as_str().expect("instance id");
    hub.get_scoped::<dyn QuotaEnforcementStoragePluginV1>(&ClientScope::gts_id(instance))
        .expect("storage client")
        .update_policy(
            &crate::test_support::actor(),
            PolicyId::global(),
            PolicyUpdate {
                if_match_version: 1,
                engine_id: None,
                engine_config: None,
                timeout_ms: Some(PoliciesSection::MAX_EVALUATION_TIMEOUT_MS),
                comment: None,
                created_by: "test".to_owned(),
                schema_snapshot: None,
            },
            &[],
        )
        .await
        .expect("policy timeout");
}

/// Which cluster profile the test binds.
enum ClusterBinding {
    /// The `quota-enforcement` profile over the standalone backend.
    QuotaEnforcement,
    /// A profile the gear never resolves, so its own profile is unbound.
    Other,
    /// The `quota-enforcement` profile with this leader election.
    Electing(Arc<SoleCandidate>),
}

/// Registry with the storage plugin instance, a permitting PDP double, a wired
/// cluster, and optionally the storage double's scoped client.
fn environment(
    with_storage_client: bool,
    cluster: ClusterBinding,
) -> (Arc<ClientHub>, Arc<InMemoryStorage>, ClusterFixture) {
    environment_with_pdp(
        with_storage_client,
        cluster,
        Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()])),
    )
}

/// [`environment`] with the given PDP double registered as the client. The
/// platform registry holds the storage plugin instance and the metric and
/// subject type fixtures; no legacy registry client is registered.
fn environment_with_pdp(
    with_storage_client: bool,
    cluster: ClusterBinding,
    pdp: Arc<dyn AuthZResolverApi>,
) -> (Arc<ClientHub>, Arc<InMemoryStorage>, ClusterFixture) {
    let storage_fixture = storage_instance("cf.core._.qe_db_storage.v1", "acme", 100);
    let documents = vec![plugin_instance_document(&storage_fixture)];
    let hub = hub_with_documents(documents);
    register_pdp(&hub, pdp);
    let storage = Arc::new(InMemoryStorage::new());
    if with_storage_client {
        register_storage(&hub, &storage_fixture, storage.clone());
    }
    let fixture = match cluster {
        ClusterBinding::QuotaEnforcement => wire_cluster(&hub),
        ClusterBinding::Other => wire_cluster_with(&hub, OtherProfile, None),
        ClusterBinding::Electing(leader) => {
            wire_cluster_with(&hub, QuotaEnforcementProfile, Some(leader))
        }
    };
    (hub, storage, fixture)
}

#[tokio::test]
async fn init_fails_closed_without_an_authz_resolver_client() {
    let hub = Arc::new(ClientHub::new());
    let gear = QuotaEnforcementGear::default();
    let err = gear
        .init(&make_ctx(hub))
        .await
        .expect_err("no PDP, no gear");
    assert!(format!("{err:#}").contains("authz-resolver"), "{err:#}");
    assert!(gear.service().is_none());
}

#[tokio::test]
async fn init_fails_closed_without_a_types_registry_client() {
    let hub = Arc::new(ClientHub::new());
    register_pdp(
        &hub,
        Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()])),
    );
    let gear = QuotaEnforcementGear::default();
    let err = gear
        .init(&make_ctx(hub))
        .await
        .expect_err("no registry, no catalogue, no gear");
    assert!(format!("{err:#}").contains("types-registry"), "{err:#}");
    assert!(gear.service().is_none());
}

#[tokio::test]
async fn init_then_serve_bootstraps_signals_ready_and_stops_on_cancel() {
    let (hub, storage, fixture) = environment(true, ClusterBinding::QuotaEnforcement);
    let gear = Arc::new(QuotaEnforcementGear::default());
    let ctx = make_ctx(hub);
    gear.init(&ctx).await.expect("init");
    let service = gear.service().expect("service published by init");
    assert!(
        !service.readiness().is_ready(),
        "init never bootstraps; the lifecycle entry does"
    );
    assert!(
        service.storage().is_err(),
        "dependencies are bound by serve"
    );

    let (tx, rx) = oneshot::channel();
    let cancel = CancellationToken::new();
    let handle = tokio::spawn(
        gear.clone()
            .serve(cancel.clone(), ReadySignal::from_sender(tx)),
    );

    rx.await.expect("the ready signal fires after bootstrap");
    assert!(service.readiness().is_ready());
    assert!(service.storage().is_ok());
    assert!(
        service.coordinator().is_ok(),
        "the cluster election was resolved in start"
    );
    assert!(service.catalog().is_ok(), "bootstrap bound the catalogue");
    assert!(service.operations(&security_ctx()).is_ok());
    assert!(
        service.quotas(&security_ctx()).is_ok(),
        "the quota lifecycle is served once storage is bound"
    );
    assert_eq!(storage.bootstrap_calls(), 1);

    // The elected replica publishes the storage-backed gauge sample within one
    // refresh interval; before the sample lands the gauges observe nothing.
    let cell = gear.lifecycle_gauges().expect("gauge cell after init");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while cell.load().is_none() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the leader never published a gauge sample"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let sample = cell.load().expect("sample");
    assert_eq!(sample.cap_zero, 0);

    // The third election: the lease sweeper leads too, and its first cycle
    // publishes the (empty) unreclaimed backlog.
    let backlog = gear.lease_backlog().expect("backlog cell after init");
    while backlog.load().is_none() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the lease sweeper never published a backlog sample"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        backlog
            .load()
            .expect("sample")
            .iter()
            .all(|(_, unreclaimed)| *unreclaimed == 0),
        "nothing has expired, so every metric reports zero"
    );
    assert_eq!(sample.cap_unbounded, 0);

    // One REST round trip through the gear's own route registration.
    let router = gear
        .register_rest(&ctx, Router::new(), &OpenApiRegistryImpl::new())
        .expect("routes registered after init")
        .layer(Extension(security_ctx()));
    let response = router
        .oneshot(
            Request::builder()
                .uri(format!("{PATH_PREFIX}/quotas"))
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::OK);

    // The in-process manager client registered by init answers from the hub.
    let client = ctx
        .client_hub()
        .get::<dyn QuotaManagerApi>()
        .expect("manager client published by init");
    let page = client
        .read_quotas(
            &security_ctx(),
            quota_enforcement_sdk::ReadQuotasRequest {
                filter: QuotaFilter::default(),
                page: PageRequest::first(10),
            },
        )
        .await
        .expect("read through the in-process client");
    assert!(page.items.is_empty());

    // Delivery started before the ready signal: a committed event is
    // dispatched (acknowledged, with no sink registered).
    commit_one_event(storage.as_ref()).await;
    assert_eq!(storage.drain_notifications().await.delivered, 1);

    let check = gear.healthcheck(&ctx).expect("health check after init");
    let result = check.check().await;
    assert_eq!(
        result.status,
        HealthcheckResult::healthy().status,
        "bootstrap is ready and the cluster requirements are met: {result:?}"
    );

    cancel.cancel();
    handle
        .await
        .expect("serve task joins")
        .expect("serve returns Ok on shutdown");
    assert!(cell.load().is_none(), "shutdown withdraws the gauge sample");
    commit_one_event(storage.as_ref()).await;
    assert_eq!(
        storage.drain_notifications().await,
        DrainReport::default(),
        "shutdown stopped delivery"
    );
    fixture.stop().await;
}

/// Commit one Quota and its `quota-changed` event through `storage`.
async fn commit_one_event(
    storage: &dyn QuotaEnforcementStoragePluginV1,
) -> quota_enforcement_sdk::NotificationEvent {
    let event = crate::domain::quotas::events::quota_changed(
        crate::test_support::actor(),
        tenant(),
        None,
        None,
        crate::domain::quotas::events::ChangeKind::Created,
        time::OffsetDateTime::now_utc(),
    );
    storage
        .create_quota(
            &crate::test_support::actor(),
            &toolkit_security::AccessScope::allow_all(),
            quota_draft(
                SubjectRef {
                    subject_type: gts::GtsTypeId::new(USER_SUBJECT_TYPE),
                    subject_id: format!("u-{}", Uuid::new_v4()),
                },
                Some(10),
            ),
            std::slice::from_ref(&event),
        )
        .await
        .expect("committed");
    event
}

/// The published SQL storage plugin's context: its config and an in-memory
/// `SQLite` database with its migrations applied.
fn sql_plugin_config() -> StaticConfigProvider {
    StaticConfigProvider {
        root: json!({ "quota-enforcement-storage-plugin": { "config": { "vendor": "acme" } } }),
    }
}

/// What the runtime publishes for the SQL plugin: its instance. Seed it into
/// the registry, as admission would, so the gear can select it.
fn sql_plugin_documents() -> Vec<serde_json::Value> {
    StoragePluginGear::default()
        .descriptor()
        .build_gts_manifest(&sql_plugin_config())
        .expect("SQL plugin manifest")
        .documents()
        .iter()
        .map(|(_, document)| document.clone())
        .collect()
}

async fn sql_plugin_ctx(hub: Arc<ClientHub>) -> GearCtx {
    use quota_enforcement_storage_plugin::infra::storage::Migrator;
    use sea_orm_migration::MigratorTrait as _;

    let manifest = StoragePluginGear::default()
        .descriptor()
        .build_gts_manifest(&sql_plugin_config())
        .expect("SQL plugin manifest");
    let ctx = GearCtx::new(
        StoragePluginGear::MODULE_NAME,
        Uuid::from_u128(2),
        Arc::new(sql_plugin_config()),
        hub,
        CancellationToken::new(),
    )
    .with_gts_publication_manifest_for_test(Arc::new(manifest));
    let opts = toolkit_db::ConnectOpts {
        max_conns: Some(1),
        min_conns: Some(1),
        ..toolkit_db::ConnectOpts::default()
    };
    let db = toolkit_db::connect_db("sqlite::memory:", opts)
        .await
        .expect("in-memory sqlite");
    toolkit_db::migration_runner::run_migrations_for_testing(&db, Migrator::migrations())
        .await
        .expect("migrations");
    ctx.with_db(toolkit_db::DBProvider::new(db))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_delivers_what_the_published_sql_plugin_commits_to_a_registered_sink() {
    let sink_fixture = sink_instance("cf.core._.qe_sink_audit.v1", "acme");
    let mut documents = vec![plugin_instance_document(&sink_fixture)];
    documents.extend(sql_plugin_documents());
    let hub = hub_with_documents(documents);
    register_pdp(
        &hub,
        Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()])),
    );
    let sink = Arc::new(RecordingSink::new("audit"));
    register_sink(&hub, &sink_fixture, sink.clone());
    let fixture = wire_cluster(&hub);

    // The SQL plugin publishes its instance and client into the same hub; the
    // gear's binding selects it by vendor like any other storage plugin.
    let plugin = StoragePluginGear::default();
    plugin
        .init(&sql_plugin_ctx(hub.clone()).await)
        .await
        .expect("plugin init");
    let gear = Arc::new(QuotaEnforcementGear::default());
    gear.init(&make_ctx(hub)).await.expect("init");
    let (tx, rx) = oneshot::channel();
    let cancel = CancellationToken::new();
    let handle = tokio::spawn(
        gear.clone()
            .serve(cancel.clone(), ReadySignal::from_sender(tx)),
    );
    rx.await.expect("ready");

    let storage = gear
        .service()
        .expect("service")
        .storage()
        .expect("storage bound");
    let event = commit_one_event(storage.as_ref()).await;
    // Well within the reconciler's idle minute: the commit's wake did it.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while sink.received().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the event never reached the sink"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let received = sink.received();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].event_id, event.event_id);
    assert_eq!(received[0].actor, event.actor);

    cancel.cancel();
    handle
        .await
        .expect("serve task joins")
        .expect("serve returns Ok on shutdown");
    fixture.stop().await;
}

#[tokio::test]
async fn the_in_process_client_answers_not_ready_before_bootstrap_binds_storage() {
    let (hub, _storage, fixture) = environment(true, ClusterBinding::QuotaEnforcement);
    let gear = QuotaEnforcementGear::default();
    let ctx = make_ctx(hub);
    gear.init(&ctx).await.expect("init");
    let client = ctx
        .client_hub()
        .get::<dyn QuotaManagerApi>()
        .expect("manager client published by init");
    let err = client
        .read_quotas(
            &security_ctx(),
            quota_enforcement_sdk::ReadQuotasRequest {
                filter: QuotaFilter::default(),
                page: PageRequest::default(),
            },
        )
        .await
        .expect_err("storage is bound by serve, not init");
    assert!(
        matches!(err, CanonicalError::ServiceUnavailable { .. }),
        "{err:?}"
    );
    assert!(
        gear.lifecycle_gauges()
            .expect("gauge cell after init")
            .load()
            .is_none(),
        "no leader, no sample"
    );
    fixture.stop().await;
}

#[tokio::test(start_paused = true)]
async fn serve_waits_for_a_dependency_that_does_not_answer_and_then_becomes_ready() {
    let (hub, storage, fixture) = environment(true, ClusterBinding::QuotaEnforcement);
    let gear = Arc::new(QuotaEnforcementGear::default());
    let ctx = make_ctx(hub);
    gear.init(&ctx).await.expect("init");
    let service = gear.service().expect("service");
    storage.fail_with(quota_enforcement_sdk::StorageError::Unavailable(
        "down".to_owned(),
    ));

    let (tx, mut rx) = oneshot::channel();
    let cancel = CancellationToken::new();
    let handle = tokio::spawn(
        gear.clone()
            .serve(cancel.clone(), ReadySignal::from_sender(tx)),
    );

    while storage.bootstrap_calls() < 2 {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(rx.try_recv().is_err(), "not ready while storage is down");
    assert!(matches!(
        service.readiness().snapshot(),
        ReadinessState::Failed {
            dependency: Dependency::Storage,
            ..
        }
    ));

    storage.clear_failure();
    rx.await.expect("ready once storage answers");
    assert!(service.readiness().is_ready());

    cancel.cancel();
    handle
        .await
        .expect("serve task joins")
        .expect("serve returns Ok on shutdown");
    fixture.stop().await;
}

#[tokio::test]
async fn serve_fails_and_never_signals_ready_when_bootstrap_fails() {
    let (hub, storage, fixture) = environment(false, ClusterBinding::QuotaEnforcement);
    let gear = Arc::new(QuotaEnforcementGear::default());
    let ctx = make_ctx(hub);
    gear.init(&ctx).await.expect("init");

    let (tx, rx) = oneshot::channel();
    let cancel = CancellationToken::new();
    let err = gear
        .clone()
        .serve(cancel, ReadySignal::from_sender(tx))
        .await
        .expect_err("bootstrap fails without a storage client");
    assert!(format!("{err:#}").contains("bootstrap"), "{err:#}");
    assert!(rx.await.is_err(), "the ready signal is never sent");
    assert_eq!(storage.bootstrap_calls(), 0);

    let service = gear.service().expect("service");
    assert!(matches!(
        service.readiness().snapshot(),
        ReadinessState::Failed {
            dependency: Dependency::Storage,
            ..
        }
    ));
    let check = gear.healthcheck(&ctx).expect("health check");
    let result = check.check().await;
    assert_eq!(result.status, HealthcheckResult::unhealthy("x").status);
    assert_eq!(result.code.as_deref(), Some("qe_storage_unavailable"));
    fixture.stop().await;
}

#[tokio::test(start_paused = true)]
async fn serve_waits_on_the_pdp_dependency_while_the_registered_pdp_does_not_answer() {
    // Init accepts the registered client; the bootstrap probe finds the PDP
    // behind it unreachable, so the gear does not report ready and tries again.
    let (hub, storage, fixture) =
        environment_with_pdp(true, ClusterBinding::QuotaEnforcement, Arc::new(FailingPdp));
    let gear = Arc::new(QuotaEnforcementGear::default());
    let ctx = make_ctx(hub);
    gear.init(&ctx)
        .await
        .expect("init sees a registered client");

    let (tx, mut rx) = oneshot::channel();
    let cancel = CancellationToken::new();
    let handle = tokio::spawn(
        gear.clone()
            .serve(cancel.clone(), ReadySignal::from_sender(tx)),
    );
    while storage.bootstrap_calls() < 2 {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(rx.try_recv().is_err(), "the ready signal is not sent");

    let service = gear.service().expect("service");
    assert!(matches!(
        service.readiness().snapshot(),
        ReadinessState::Failed {
            dependency: Dependency::Pdp,
            ..
        }
    ));
    let check = gear.healthcheck(&ctx).expect("health check");
    let result = check.check().await;
    assert_eq!(result.code.as_deref(), Some("qe_pdp_unavailable"));

    cancel.cancel();
    let err = handle
        .await
        .expect("serve task joins")
        .expect_err("a shutdown during bootstrap is an error of the entry");
    assert!(format!("{err:#}").contains("shutdown"), "{err:#}");
    fixture.stop().await;
}

#[tokio::test]
async fn serve_fails_on_the_cluster_dependency_when_the_profile_is_unbound() {
    let (hub, storage, fixture) = environment(true, ClusterBinding::Other);
    let gear = Arc::new(QuotaEnforcementGear::default());
    let ctx = make_ctx(hub);
    gear.init(&ctx).await.expect("init");

    let (tx, rx) = oneshot::channel();
    let err = gear
        .clone()
        .serve(CancellationToken::new(), ReadySignal::from_sender(tx))
        .await
        .expect_err("the quota-enforcement profile is not bound");
    assert!(
        format!("{err:#}").contains("cluster unavailable"),
        "{err:#}"
    );
    assert!(rx.await.is_err(), "the ready signal is never sent");
    assert_eq!(
        storage.bootstrap_calls(),
        1,
        "storage bootstrap ran before the cluster resolve"
    );

    let service = gear.service().expect("service");
    match service.readiness().snapshot() {
        ReadinessState::Failed { dependency, reason } => {
            assert_eq!(dependency, Dependency::Cluster);
            assert!(reason.contains("quota-enforcement"), "{reason}");
        }
        other => panic!("expected a cluster failure, got {other:?}"),
    }
    let check = gear.healthcheck(&ctx).expect("health check");
    let result = check.check().await;
    assert_eq!(result.code.as_deref(), Some("qe_cluster_unavailable"));
    fixture.stop().await;
}

#[tokio::test]
async fn serve_stops_cleanly_when_cancelled_during_bootstrap() {
    let (hub, _, fixture) = environment(true, ClusterBinding::QuotaEnforcement);
    let gear = Arc::new(QuotaEnforcementGear::default());
    gear.init(&make_ctx(hub)).await.expect("init");
    let cancel = CancellationToken::new();
    cancel.cancel();
    let (tx, rx) = oneshot::channel();
    let err = gear
        .serve(cancel, ReadySignal::from_sender(tx))
        .await
        .expect_err("cancelled before bootstrap");
    assert!(format!("{err:#}").contains("shutdown"), "{err:#}");
    assert!(rx.await.is_err());
    fixture.stop().await;
}

/// Elections this replica always wins. A watch sends no event after `Leader`
/// until [`Self::close_all`].
#[derive(Default)]
struct SoleCandidate {
    refuse_first_join: bool,
    joined: Mutex<HashSet<String>>,
    closing: Mutex<CancellationToken>,
}

impl SoleCandidate {
    /// Refuses the first join of every election.
    fn refusing_first_joins() -> Arc<Self> {
        Arc::new(Self {
            refuse_first_join: true,
            ..Self::default()
        })
    }

    /// End every open watch, as a backend that lost its connection does.
    fn close_all(&self) {
        std::mem::take(&mut *self.closing.lock().expect("closing")).cancel();
    }

    fn connection_lost() -> ClusterError {
        ClusterError::Provider {
            kind: ProviderErrorKind::ConnectionLost,
            message: "injected".to_owned(),
        }
    }
}

#[async_trait]
impl LeaderElectionBackend for SoleCandidate {
    fn features(&self) -> LeaderElectionFeatures {
        LeaderElectionFeatures::new(true)
    }

    async fn elect(&self, name: &str) -> Result<LeaderWatch, ClusterError> {
        let first_join = self.joined.lock().expect("joined").insert(name.to_owned());
        if first_join && self.refuse_first_join {
            return Err(Self::connection_lost());
        }
        let closing = self.closing.lock().expect("closing").clone();
        let (mut sender, mut resigns, watch) = LeaderWatch::channel(8, LeaderStatus::Follower);
        sender.try_send_status(LeaderStatus::Leader);
        tokio::spawn(async move {
            tokio::select! {
                () = closing.cancelled() => sender.try_close(Self::connection_lost()),
                resign = resigns.recv() => {
                    if let Some(responder) = resign {
                        responder.respond(Ok(()));
                    }
                }
            }
        });
        Ok(watch)
    }

    async fn elect_with_config(
        &self,
        name: &str,
        _config: ElectionConfig,
    ) -> Result<LeaderWatch, ClusterError> {
        self.elect(name).await
    }
}

/// Wait in paused time, far past the longest restart pause.
async fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    let waited = tokio::time::timeout(Duration::from_secs(300), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(waited.is_ok(), "timed out: {what}");
}

/// How many of the three leader-only tasks publish: each one holds a sample
/// only while its body runs.
fn leading_tasks(gear: &QuotaEnforcementGear) -> usize {
    let wiring = gear.gauges.get().expect("gauge wiring");
    [
        wiring.cell.load().is_some(),
        wiring.charge_backlog.load().is_some(),
        wiring.lease_backlog.load().is_some(),
    ]
    .into_iter()
    .filter(|publishes| *publishes)
    .count()
}

#[tokio::test(start_paused = true)]
async fn the_leader_tasks_run_once_a_refused_first_election_is_reachable() {
    let election = SoleCandidate::refusing_first_joins();
    let (hub, _storage, fixture) = environment(true, ClusterBinding::Electing(election));
    let gear = Arc::new(QuotaEnforcementGear::default());
    gear.init(&make_ctx(hub)).await.expect("init");
    let (tx, rx) = oneshot::channel();
    let cancel = CancellationToken::new();
    let handle = tokio::spawn(
        gear.clone()
            .serve(cancel.clone(), ReadySignal::from_sender(tx)),
    );
    rx.await.expect("ready");

    eventually("all three tasks lead", || leading_tasks(&gear) == 3).await;

    cancel.cancel();
    handle.await.expect("join").expect("serve");
    fixture.stop().await;
}

#[tokio::test(start_paused = true)]
async fn the_leader_tasks_are_elected_again_after_their_watch_closes() {
    let election = Arc::new(SoleCandidate::default());
    let (hub, _storage, fixture) = environment(true, ClusterBinding::Electing(election.clone()));
    let gear = Arc::new(QuotaEnforcementGear::default());
    gear.init(&make_ctx(hub)).await.expect("init");
    let (tx, rx) = oneshot::channel();
    let cancel = CancellationToken::new();
    let handle = tokio::spawn(
        gear.clone()
            .serve(cancel.clone(), ReadySignal::from_sender(tx)),
    );
    rx.await.expect("ready");
    eventually("all three tasks lead", || leading_tasks(&gear) == 3).await;

    election.close_all();
    eventually("every body stops with its watch", || {
        leading_tasks(&gear) == 0
    })
    .await;
    eventually("all three tasks lead again", || leading_tasks(&gear) == 3).await;

    cancel.cancel();
    handle.await.expect("join").expect("serve");
    fixture.stop().await;
}

/// How long the test coordinator waits for a body before it aborts it.
const COORDINATOR_STOP_TIMEOUT: Duration = Duration::from_secs(1);

/// The coordinator over `election`, resolved as bootstrap does.
async fn coordinator_over(
    election: Arc<SoleCandidate>,
) -> (Arc<dyn SingletonCoordinator>, ClusterFixture) {
    let hub = Arc::new(ClientHub::new());
    let fixture = wire_cluster_with(&hub, QuotaEnforcementProfile, Some(election));
    let timing = ElectionTiming::new(Duration::from_secs(1), 1, COORDINATOR_STOP_TIMEOUT)
        .expect("election timing");
    let coordinator = ClusterCoordinationBinding::new(hub, timing)
        .resolve()
        .await
        .expect("the election resolves");
    (coordinator, fixture)
}

#[tokio::test(start_paused = true)]
async fn a_body_that_panics_under_stable_leadership_runs_again() {
    let (coordinator, fixture) = coordinator_over(Arc::new(SoleCandidate::default())).await;
    let runs = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&runs);
    let work: LeaderWork = Arc::new(move |stop: CancellationToken| {
        let run = counted.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            assert_ne!(run, 0, "injected panic in the first run");
            stop.cancelled().await;
        })
    });
    let metrics = Arc::new(RecordingMetrics::default());
    let shutdown = CancellationToken::new();
    let task = super::spawn_leader_task(
        coordinator,
        SingletonScope::LeaseSweeper,
        work,
        metrics.clone(),
        shutdown.clone(),
    );

    eventually("the body runs a second time", || {
        runs.load(Ordering::SeqCst) == 2
    })
    .await;
    assert_eq!(
        metrics.background_failures(),
        [(
            BackgroundTask::Leader(SingletonScope::LeaseSweeper),
            TaskFailure::Panicked
        )],
        "the failure is reported before shutdown"
    );

    shutdown.cancel();
    task.await.expect("join");
    fixture.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_scheduled_catalogue_read_that_panics_does_not_end_the_schedule() {
    let metrics = Arc::new(RecordingMetrics::default());
    let catalog = catalog_over(&platform_registry(), metrics.clone());
    let metric = quota_enforcement_sdk::MetricId::parse(METRIC_TOKENS).expect("metric");
    catalog.load([metric.as_gts()]).await.expect("held");
    metrics.panic_on_next_scheduled_read();
    let shutdown = CancellationToken::new();
    let task = super::spawn_catalog_task(
        catalog,
        Duration::from_secs(60),
        metrics.clone(),
        shutdown.clone(),
    );

    eventually("a scheduled read succeeds after the panic", || {
        metrics.catalog_scheduled_reads() > 0
    })
    .await;
    assert_eq!(
        metrics.background_failures(),
        [(BackgroundTask::CatalogRead, TaskFailure::Panicked)]
    );

    shutdown.cancel();
    task.await.expect("join");
}

/// Raises its flag when dropped, which is what an abort does to a body.
struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_aborts_a_restarted_body_that_ignores_its_token_within_the_budget() {
    let (coordinator, fixture) = coordinator_over(SoleCandidate::refusing_first_joins()).await;
    let runs = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicBool::new(false));
    let (counted, flag) = (Arc::clone(&runs), Arc::clone(&dropped));
    let work: LeaderWork = Arc::new(move |_stop: CancellationToken| {
        let run = counted.fetch_add(1, Ordering::SeqCst);
        let flag = Arc::clone(&flag);
        Box::pin(async move {
            if run > 0 {
                let _guard = DropFlag(flag);
                std::future::pending::<()>().await;
            }
        })
    });
    let shutdown = CancellationToken::new();
    let task = super::spawn_leader_task(
        coordinator,
        SingletonScope::RetentionSweeper,
        work,
        Arc::new(RecordingMetrics::default()),
        shutdown.clone(),
    );
    eventually("the body runs again and hangs", || {
        runs.load(Ordering::SeqCst) == 2
    })
    .await;

    // Shorter than the coordinator's own timeout, so only the join can abort.
    let budget = COORDINATOR_STOP_TIMEOUT / 2;
    let begun = Instant::now();
    shutdown.cancel();
    super::join_task("retention sweeper", task, budget).await;
    assert!(begun.elapsed() <= budget, "took {:?}", begun.elapsed());
    eventually("the aborted body is dropped", || {
        dropped.load(Ordering::SeqCst)
    })
    .await;
    assert!(
        begun.elapsed() < COORDINATOR_STOP_TIMEOUT,
        "the join aborted the body, not the coordinator"
    );
    fixture.stop().await;
}

/// A pipeline handle that records when its stop began.
struct StopInstant(Arc<Mutex<Option<Instant>>>);

#[async_trait]
impl NotificationDeliveryHandle for StopInstant {
    async fn stop(self: Box<Self>) {
        *self.0.lock().expect("stop instant") = Some(Instant::now());
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_stops_delivery_at_once_and_aborts_leader_tasks_after_one_budget() {
    let budget = Duration::from_secs(10);
    let stuck = || tokio::spawn(std::future::pending::<()>());
    let tasks = [
        ("gauge", stuck()),
        ("retention", stuck()),
        ("lease", stuck()),
        ("catalogue read", stuck()),
    ];
    let aborts: Vec<_> = tasks.iter().map(|(_, task)| task.abort_handle()).collect();
    let delivery = DeliveryLifecycle::default();
    let stopped_at = Arc::new(Mutex::new(None));
    assert!(
        delivery
            .hold(Box::new(StopInstant(Arc::clone(&stopped_at))))
            .is_none()
    );

    let start = Instant::now();
    super::stop_background(tasks, &delivery, budget).await;

    assert_eq!(
        *stopped_at.lock().expect("stop instant"),
        Some(start),
        "delivery stops without waiting for the leader tasks"
    );
    assert!(start.elapsed() <= budget, "took {:?}", start.elapsed());
    tokio::task::yield_now().await;
    assert!(
        aborts.iter().all(AbortHandle::is_finished),
        "a leader task that overruns its budget is aborted, not detached"
    );
}

#[tokio::test]
async fn a_second_init_fails_and_the_health_check_exists_only_after_init() {
    let (hub, _, fixture) = environment(true, ClusterBinding::QuotaEnforcement);
    let gear = QuotaEnforcementGear::default();
    let ctx = make_ctx(hub);
    assert!(gear.healthcheck(&ctx).is_none(), "no service, no check");
    gear.init(&ctx).await.expect("first init");
    assert!(gear.healthcheck(&ctx).is_some());
    let err = gear.init(&ctx).await.expect_err("second init");
    assert!(err.to_string().contains("already initialized"), "{err}");
    fixture.stop().await;
}

/// Permits the test tenant, until it is narrowed to another tenant only.
struct NarrowingPdp {
    narrowed: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl AuthZResolverApi for NarrowingPdp {
    async fn evaluate(
        &self,
        _ctx: toolkit_security::PlatformSecurityContext,
        _request: authz_resolver_sdk::models::EvaluationRequest,
    ) -> Result<authz_resolver_sdk::models::EvaluationResponse, CanonicalError> {
        use authz_resolver_sdk::constraints::{Constraint, InPredicate, Predicate};
        let visible = if self.narrowed.load(std::sync::atomic::Ordering::SeqCst) {
            Uuid::from_u128(0x0bad)
        } else {
            tenant().as_uuid()
        };
        Ok(authz_resolver_sdk::models::EvaluationResponse {
            decision: true,
            context: authz_resolver_sdk::models::EvaluationResponseContext {
                constraints: vec![Constraint {
                    predicates: vec![Predicate::In(InPredicate::new(
                        toolkit_security::pep_properties::OWNER_TENANT_ID,
                        vec![visible],
                    ))],
                }],
                ..authz_resolver_sdk::models::EvaluationResponseContext::default()
            },
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: toolkit_security::PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bulk_envelope_over_the_sql_plugin_replays_only_while_its_targets_stay_visible() {
    let hub = hub_with_documents(sql_plugin_documents());
    let pdp = Arc::new(NarrowingPdp {
        narrowed: std::sync::atomic::AtomicBool::new(false),
    });
    register_pdp(&hub, pdp.clone());
    let fixture = wire_cluster(&hub);
    let plugin = StoragePluginGear::default();
    plugin
        .init(&sql_plugin_ctx(hub.clone()).await)
        .await
        .expect("plugin init");
    let gear = Arc::new(QuotaEnforcementGear::default());
    gear.init(&make_ctx(hub.clone())).await.expect("init");
    let (tx, rx) = oneshot::channel();
    let cancel = CancellationToken::new();
    let handle = tokio::spawn(
        gear.clone()
            .serve(cancel.clone(), ReadySignal::from_sender(tx)),
    );
    rx.await.expect("ready");

    let client = hub.get::<dyn QuotaManagerApi>().expect("manager client");
    let spec = |subject: &str| quota_enforcement_sdk::QuotaSpec {
        tenant_id: tenant(),
        subject: SubjectRef {
            subject_type: gts::GtsTypeId::new(USER_SUBJECT_TYPE),
            subject_id: subject.to_owned(),
        },
        metric: quota_enforcement_sdk::MetricId::parse(crate::test_support::METRIC_TOKENS)
            .expect("metric"),
        quota_type: quota_enforcement_sdk::QuotaType::Consumption,
        period: Some(quota_enforcement_sdk::PeriodType::Month),
        enforcement_mode: quota_enforcement_sdk::EnforcementMode::Hard,
        cap: Some(100),
        notification_thresholds: Vec::new(),
        validity_window: None,
        fail_open_hint: false,
        metadata: serde_json::Map::new(),
        source: quota_enforcement_sdk::QuotaSource::Operator,
    };
    let created = client
        .bulk_create_quotas(
            &security_ctx(),
            quota_enforcement_sdk::BulkCreateQuotasRequest {
                tenant_id: tenant(),
                idempotency_key: "pack".to_owned(),
                items: vec![
                    quota_enforcement_sdk::BulkCreateItem {
                        idempotency_key: None,
                        spec: spec("u1"),
                    },
                    quota_enforcement_sdk::BulkCreateItem {
                        idempotency_key: None,
                        spec: spec("u2"),
                    },
                ],
            },
        )
        .await
        .expect("bulk create over the SQL plugin");
    let update = quota_enforcement_sdk::BulkUpdateQuotasRequest {
        tenant_id: tenant(),
        idempotency_key: "raise".to_owned(),
        items: created
            .items
            .iter()
            .map(|item| quota_enforcement_sdk::BulkUpdateItem {
                idempotency_key: None,
                quota_id: item.quota_id,
                patch: quota_enforcement_sdk::QuotaUpdate {
                    cap: Some(quota_enforcement_sdk::CapPatch::Bounded(200)),
                    ..quota_enforcement_sdk::QuotaUpdate::default()
                },
            })
            .collect(),
    };
    let updated = client
        .bulk_update_quotas(&security_ctx(), update.clone())
        .await
        .expect("bulk update");
    assert_eq!(
        client
            .bulk_update_quotas(&security_ctx(), update.clone())
            .await
            .expect("replay"),
        updated
    );

    // The caller's scope no longer covers the tenant: not found, pointed at
    // the first target, never the stored outcome.
    pdp.narrowed
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let err = client
        .bulk_update_quotas(&security_ctx(), update)
        .await
        .expect_err("hidden targets");
    assert!(matches!(err, CanonicalError::NotFound { .. }), "{err:?}");
    assert!(err.detail().starts_with("items[0]"), "{}", err.detail());

    cancel.cancel();
    handle
        .await
        .expect("serve task joins")
        .expect("serve returns Ok on shutdown");
    fixture.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_debit_over_the_sql_plugin_traces_admission_and_evaluation_under_the_operation() {
    let hub = hub_with_documents(sql_plugin_documents());
    register_pdp(
        &hub,
        Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()])),
    );
    let fixture = wire_cluster(&hub);
    StoragePluginGear::default()
        .init(&sql_plugin_ctx(hub.clone()).await)
        .await
        .expect("plugin init");
    let gear = Arc::new(QuotaEnforcementGear::default());
    gear.init(&make_ctx(hub.clone())).await.expect("init");
    let (tx, rx) = oneshot::channel();
    let cancel = CancellationToken::new();
    let handle = tokio::spawn(
        gear.clone()
            .serve(cancel.clone(), ReadySignal::from_sender(tx)),
    );
    rx.await.expect("ready");
    raise_global_policy_timeout(&hub).await;

    let manager = hub.get::<dyn QuotaManagerApi>().expect("manager client");
    manager
        .create_quota(
            &security_ctx(),
            quota_enforcement_sdk::QuotaSpec {
                tenant_id: tenant(),
                subject: SubjectRef {
                    subject_type: gts::GtsTypeId::new(USER_SUBJECT_TYPE),
                    subject_id: "u-1".to_owned(),
                },
                metric: quota_enforcement_sdk::MetricId::parse(crate::test_support::METRIC_TOKENS)
                    .expect("metric"),
                quota_type: quota_enforcement_sdk::QuotaType::Consumption,
                period: Some(quota_enforcement_sdk::PeriodType::Month),
                enforcement_mode: quota_enforcement_sdk::EnforcementMode::Hard,
                cap: Some(100),
                notification_thresholds: Vec::new(),
                validity_window: None,
                fail_open_hint: false,
                metadata: serde_json::Map::new(),
                source: quota_enforcement_sdk::QuotaSource::Operator,
            },
        )
        .await
        .expect("quota over the SQL plugin");

    let consumer = hub
        .get::<dyn quota_enforcement_sdk::QuotaEnforcementApi>()
        .expect("consumer client");
    let attribution = quota_enforcement_sdk::EvaluationAttribution {
        tenant_id: tenant(),
        subjects: vec![quota_enforcement_sdk::SubjectClaim {
            subject_type: USER_SUBJECT_TYPE.to_owned(),
            id: "u-1".to_owned(),
        }],
        metric: quota_enforcement_sdk::MetricRef {
            metric_type: crate::test_support::METRIC_TOKENS.to_owned(),
            id: None,
            metadata: json!({ "region": "eu-west-1" }).as_object().cloned(),
        },
    };
    // The policy update leaves the artifact cache cold; a cold debit applies its plan twice.
    consumer
        .evaluate_preview(
            &security_ctx(),
            quota_enforcement_sdk::PreviewRequest {
                attribution: attribution.clone(),
                amount: 1,
            },
        )
        .await
        .expect("preview");

    let capture = crate::test_support::SpanCapture::default();
    let decision = capture
        .within(consumer.debit(
            &security_ctx(),
            quota_enforcement_sdk::DebitRequest {
                attribution,
                amount: 1,
                idempotency_key: "traced".to_owned(),
            },
        ))
        .await
        .expect("debit");
    assert_eq!(
        decision.result,
        quota_enforcement_sdk::DecisionResult::Allowed
    );

    // PDP and evaluation are siblings under the operation; storage runs inside evaluation.
    let operation = Some("quota_enforcement.operations.debit".to_owned());
    assert_eq!(
        capture.parent_of("quota_enforcement.admission"),
        operation,
        "{:?}",
        capture.spans()
    );
    assert_eq!(
        capture.parent_of("quota_enforcement.engine.evaluate"),
        operation,
        "{:?}",
        capture.spans()
    );
    assert_eq!(
        capture.parent_of("quota_enforcement.storage.apply_debit_plan"),
        Some("quota_enforcement.engine.evaluate".to_owned()),
        "{:?}",
        capture.spans()
    );

    cancel.cancel();
    handle
        .await
        .expect("serve task joins")
        .expect("serve returns Ok on shutdown");
    fixture.stop().await;
}

/// The spans of every fresh and replayed bulk step over the SQL plugin for `count` items.
async fn bulk_step_spans(
    client: &Arc<dyn QuotaManagerApi>,
    capture: &crate::test_support::SpanCapture,
    count: usize,
) -> Vec<(&'static str, Vec<String>)> {
    let spec = |subject: String| quota_enforcement_sdk::QuotaSpec {
        tenant_id: tenant(),
        subject: SubjectRef {
            subject_type: gts::GtsTypeId::new(USER_SUBJECT_TYPE),
            subject_id: subject,
        },
        metric: quota_enforcement_sdk::MetricId::parse(crate::test_support::METRIC_TOKENS)
            .expect("metric"),
        quota_type: quota_enforcement_sdk::QuotaType::Consumption,
        period: Some(quota_enforcement_sdk::PeriodType::Month),
        enforcement_mode: quota_enforcement_sdk::EnforcementMode::Hard,
        cap: Some(100),
        notification_thresholds: Vec::new(),
        validity_window: None,
        fail_open_hint: false,
        metadata: serde_json::Map::new(),
        source: quota_enforcement_sdk::QuotaSource::Operator,
    };
    let create = quota_enforcement_sdk::BulkCreateQuotasRequest {
        tenant_id: tenant(),
        idempotency_key: format!("create-{count}"),
        items: (0..count)
            .map(|i| quota_enforcement_sdk::BulkCreateItem {
                idempotency_key: None,
                spec: spec(format!("n{count}-u{i}")),
            })
            .collect(),
    };
    let mut steps = Vec::new();
    let mut step = |name: &'static str| {
        let mut names = capture.names();
        names.sort();
        steps.push((name, names));
        capture.clear();
    };
    capture.clear();
    let created = client
        .bulk_create_quotas(&security_ctx(), create.clone())
        .await
        .expect("bulk create");
    step("create");
    client
        .bulk_create_quotas(&security_ctx(), create)
        .await
        .expect("bulk create replay");
    step("create replay");
    let update = quota_enforcement_sdk::BulkUpdateQuotasRequest {
        tenant_id: tenant(),
        idempotency_key: format!("update-{count}"),
        items: created
            .items
            .iter()
            .map(|item| quota_enforcement_sdk::BulkUpdateItem {
                idempotency_key: None,
                quota_id: item.quota_id,
                patch: quota_enforcement_sdk::QuotaUpdate {
                    cap: Some(quota_enforcement_sdk::CapPatch::Bounded(200)),
                    ..quota_enforcement_sdk::QuotaUpdate::default()
                },
            })
            .collect(),
    };
    client
        .bulk_update_quotas(&security_ctx(), update.clone())
        .await
        .expect("bulk update");
    step("update");
    client
        .bulk_update_quotas(&security_ctx(), update)
        .await
        .expect("bulk update replay");
    step("update replay");
    let deactivate = quota_enforcement_sdk::BulkDeactivateQuotasRequest {
        tenant_id: tenant(),
        idempotency_key: format!("deactivate-{count}"),
        items: created
            .items
            .iter()
            .map(|item| quota_enforcement_sdk::BulkDeactivateItem {
                idempotency_key: None,
                quota_id: item.quota_id,
            })
            .collect(),
    };
    client
        .bulk_deactivate_quotas(&security_ctx(), deactivate.clone())
        .await
        .expect("bulk deactivate");
    step("deactivate");
    client
        .bulk_deactivate_quotas(&security_ctx(), deactivate)
        .await
        .expect("bulk deactivate replay");
    step("deactivate replay");
    steps
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bulk_envelopes_over_the_sql_plugin_open_the_same_spans_for_one_item_and_for_ten() {
    let hub = hub_with_documents(sql_plugin_documents());
    register_pdp(
        &hub,
        Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()])),
    );
    let fixture = wire_cluster(&hub);
    StoragePluginGear::default()
        .init(&sql_plugin_ctx(hub.clone()).await)
        .await
        .expect("plugin init");
    let gear = Arc::new(QuotaEnforcementGear::default());
    gear.init(&make_ctx(hub.clone())).await.expect("init");
    let (tx, rx) = oneshot::channel();
    let cancel = CancellationToken::new();
    let handle = tokio::spawn(
        gear.clone()
            .serve(cancel.clone(), ReadySignal::from_sender(tx)),
    );
    rx.await.expect("ready");
    let client = hub.get::<dyn QuotaManagerApi>().expect("manager client");

    let capture = crate::test_support::SpanCapture::default();
    let one = capture.within(bulk_step_spans(&client, &capture, 1)).await;
    let ten = capture.within(bulk_step_spans(&client, &capture, 10)).await;
    assert_eq!(one, ten);
    // The write transaction of each fresh envelope is still traced.
    for (step, storage) in [
        ("create", "quota_enforcement.storage.bulk_create_quotas"),
        ("update", "quota_enforcement.storage.bulk_update_quotas"),
        (
            "deactivate",
            "quota_enforcement.storage.bulk_deactivate_quotas",
        ),
    ] {
        let (_, names) = one.iter().find(|(name, _)| *name == step).expect("step");
        assert!(
            names.iter().any(|name| name == storage),
            "{step}: {names:?}"
        );
    }

    cancel.cancel();
    handle
        .await
        .expect("serve task joins")
        .expect("serve returns Ok on shutdown");
    fixture.stop().await;
}

/// Median per-call time of `run` over `ROUNDS` interleaved rounds, without and with
/// a JSON formatter recording span closes to `io::sink`.
async fn plain_and_formatted<F, Fut>(label: &str, run: F) -> (u128, u128)
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    const CALLS: usize = 1_000;
    const ROUNDS: usize = 5;
    const MEDIAN: usize = 2;
    for i in 0..200 {
        run(format!("{label}-warm-{i}")).await;
    }
    let mut plain = Vec::with_capacity(ROUNDS);
    let mut formatted = Vec::with_capacity(ROUNDS);
    for round in 0..ROUNDS {
        for traced in [false, true] {
            let _guard = traced.then(|| {
                tracing::subscriber::set_default(
                    tracing_subscriber::fmt()
                        .json()
                        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
                        .with_writer(std::io::sink)
                        .finish(),
                )
            });
            let started = std::time::Instant::now();
            for i in 0..CALLS {
                run(format!("{label}-r{round}-{traced}-{i}")).await;
            }
            let per_call = started.elapsed() / u32::try_from(CALLS).expect("small");
            if traced {
                formatted.push(per_call);
            } else {
                plain.push(per_call);
            }
        }
    }
    plain.sort();
    formatted.sort();
    println!(
        "{label} over the SQL plugin, median of {ROUNDS} rounds of {CALLS}: recording off {} µs, json-formatted spans {} µs",
        plain[MEDIAN].as_micros(),
        formatted[MEDIAN].as_micros()
    );
    (plain[MEDIAN].as_micros(), formatted[MEDIAN].as_micros())
}

/// Local tracing overhead of a debit and of a lease acquire plus commit through the
/// whole gear, the SQL plugin and in-memory `SQLite`; not a production database
/// figure. Run on demand:
/// `cargo nextest run --release -p cf-gears-quota-enforcement --run-ignored only --no-capture -E 'test(span_overhead_over_the_sql_plugin)'`
#[ignore = "timing harness, run on demand"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn span_overhead_over_the_sql_plugin() {
    let hub = hub_with_documents(sql_plugin_documents());
    register_pdp(
        &hub,
        Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()])),
    );
    let fixture = wire_cluster(&hub);
    StoragePluginGear::default()
        .init(&sql_plugin_ctx(hub.clone()).await)
        .await
        .expect("plugin init");
    let gear = Arc::new(QuotaEnforcementGear::default());
    gear.init(&make_ctx(hub.clone())).await.expect("init");
    let (tx, rx) = oneshot::channel();
    let cancel = CancellationToken::new();
    let handle = tokio::spawn(
        gear.clone()
            .serve(cancel.clone(), ReadySignal::from_sender(tx)),
    );
    rx.await.expect("ready");
    raise_global_policy_timeout(&hub).await;
    hub.get::<dyn QuotaManagerApi>()
        .expect("manager client")
        .create_quota(
            &security_ctx(),
            quota_enforcement_sdk::QuotaSpec {
                tenant_id: tenant(),
                subject: SubjectRef {
                    subject_type: gts::GtsTypeId::new(USER_SUBJECT_TYPE),
                    subject_id: "u-1".to_owned(),
                },
                metric: quota_enforcement_sdk::MetricId::parse(crate::test_support::METRIC_TOKENS)
                    .expect("metric"),
                quota_type: quota_enforcement_sdk::QuotaType::Consumption,
                period: Some(quota_enforcement_sdk::PeriodType::Month),
                enforcement_mode: quota_enforcement_sdk::EnforcementMode::Hard,
                cap: None,
                notification_thresholds: Vec::new(),
                validity_window: None,
                fail_open_hint: false,
                metadata: serde_json::Map::new(),
                source: quota_enforcement_sdk::QuotaSource::Operator,
            },
        )
        .await
        .expect("quota");
    let client = hub
        .get::<dyn quota_enforcement_sdk::QuotaEnforcementApi>()
        .expect("consumer client");
    let attribution = || quota_enforcement_sdk::EvaluationAttribution {
        tenant_id: tenant(),
        subjects: vec![quota_enforcement_sdk::SubjectClaim {
            subject_type: USER_SUBJECT_TYPE.to_owned(),
            id: "u-1".to_owned(),
        }],
        metric: quota_enforcement_sdk::MetricRef {
            metric_type: crate::test_support::METRIC_TOKENS.to_owned(),
            id: None,
            metadata: json!({ "region": "eu-west-1" }).as_object().cloned(),
        },
    };

    plain_and_formatted("debit", |key| {
        let client = Arc::clone(&client);
        async move {
            let decision = client
                .debit(
                    &security_ctx(),
                    quota_enforcement_sdk::DebitRequest {
                        attribution: attribution(),
                        amount: 1,
                        idempotency_key: key,
                    },
                )
                .await
                .expect("debit");
            assert_eq!(
                decision.result,
                quota_enforcement_sdk::DecisionResult::Allowed
            );
        }
    })
    .await;
    plain_and_formatted("lease acquire + commit", |key| {
        let client = Arc::clone(&client);
        async move {
            let acquired = client
                .acquire_lease(
                    &security_ctx(),
                    quota_enforcement_sdk::AcquireLeaseRequest {
                        attribution: attribution(),
                        amount: 1,
                        ttl_secs: Some(60),
                        idempotency_key: format!("{key}-acquire"),
                    },
                )
                .await
                .expect("acquire");
            let quota_enforcement_sdk::AcquireLeaseOutcome::Acquired { token, .. } = acquired
            else {
                panic!("lease denied: {acquired:?}");
            };
            let decision = client
                .commit_lease(
                    &security_ctx(),
                    quota_enforcement_sdk::CommitLeaseRequest {
                        tenant_id: tenant(),
                        token,
                        actual_amount: None,
                        metric_type: None,
                        idempotency_key: format!("{key}-commit"),
                    },
                )
                .await
                .expect("commit");
            assert_eq!(
                decision.result,
                quota_enforcement_sdk::DecisionResult::Allowed
            );
        }
    })
    .await;

    cancel.cancel();
    handle
        .await
        .expect("serve task joins")
        .expect("serve returns Ok on shutdown");
    fixture.stop().await;
}

/// Every method of the three contracts, as its internal REST path.
const INTERNAL_ROUTES: [&str; 22] = [
    "/quotas/create",
    "/quotas/update",
    "/quotas/deactivate",
    "/quotas/read",
    "/quotas/credit",
    "/quotas/bulk-create",
    "/quotas/bulk-update",
    "/quotas/bulk-deactivate",
    "/operations/debit",
    "/operations/rollback",
    "/operations/preview",
    "/operations/batch-debit",
    "/leases/acquire",
    "/leases/commit",
    "/leases/release",
    "/snapshot",
    "/policies/create",
    "/policies/update",
    "/policies/rollback",
    "/policies/delete",
    "/policies/read",
    "/policies/versions",
];

async fn post_json(
    app: &Router,
    path: &str,
    body: &serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

#[tokio::test]
async fn init_publishes_all_three_contracts_and_rest_mounts_every_internal_route() {
    let (hub, _storage, fixture) = environment(true, ClusterBinding::QuotaEnforcement);
    let gear = QuotaEnforcementGear::default();
    let ctx = make_ctx(hub.clone());
    gear.init(&ctx).await.expect("init");
    assert!(hub.get::<dyn QuotaManagerApi>().is_ok());
    assert!(
        hub.get::<dyn quota_enforcement_sdk::QuotaEnforcementApi>()
            .is_ok()
    );
    assert!(
        hub.get::<dyn quota_enforcement_sdk::QuotaOperatorApi>()
            .is_ok()
    );

    let app = gear
        .register_rest(&ctx, Router::new(), &OpenApiRegistryImpl::new())
        .expect("routes")
        .layer(Extension(security_ctx()));
    for path in INTERNAL_ROUTES {
        let (status, _) = post_json(
            &app,
            &format!("/quota-enforcement/v1/internal{path}"),
            &json!({}),
        )
        .await;
        assert_ne!(status, StatusCode::NOT_FOUND, "{path} is not mounted");
    }
    fixture.stop().await;
}

#[tokio::test]
async fn rest_client_wiring_cannot_redirect_the_server_handlers() {
    let (hub, _storage, fixture) = environment(true, ClusterBinding::QuotaEnforcement);
    // Nothing listens on the discard port: a forwarded call can only fail.
    let nowhere = json!({ "transport": "rest", "endpoint": "http://127.0.0.1:9" });
    let gear = Arc::new(QuotaEnforcementGear::default());
    let ctx = make_ctx_wired(
        hub.clone(),
        json!({
            "quota_manager_api": nowhere,
            "quota_enforcement_api": nowhere,
            "quota_operator_api": nowhere,
        }),
    );
    gear.init(&ctx).await.expect("init");
    let (tx, rx) = oneshot::channel();
    let cancel = CancellationToken::new();
    let handle = tokio::spawn(
        gear.clone()
            .serve(cancel.clone(), ReadySignal::from_sender(tx)),
    );
    rx.await.expect("ready");

    let read = quota_enforcement_sdk::ReadQuotasRequest {
        filter: QuotaFilter::default(),
        page: PageRequest::first(10),
    };
    hub.get::<dyn QuotaManagerApi>()
        .expect("wired client")
        .read_quotas(&security_ctx(), read.clone())
        .await
        .expect_err("the hub holds the REST client, which reaches nothing");

    let app = gear
        .register_rest(&ctx, Router::new(), &OpenApiRegistryImpl::new())
        .expect("routes")
        .layer(Extension(security_ctx()));
    let (status, internal) = post_json(
        &app,
        "/quota-enforcement/v1/internal/quotas/read",
        &serde_json::to_value(&read).expect("request"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the internal route answers locally: {internal}"
    );

    let request = Request::builder()
        .uri(format!("{PATH_PREFIX}/quotas?limit=10"))
        .body(Body::empty())
        .expect("request");
    let response = app.clone().oneshot(request).await.expect("response");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("body");
    let public: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
    assert_eq!(
        internal["items"], public["items"],
        "both surfaces read one store"
    );

    cancel.cancel();
    handle.await.expect("join").expect("serve");
    fixture.stop().await;
}

#[tokio::test]
async fn a_local_builder_without_the_registered_service_is_an_error_not_a_panic() {
    let ctx = make_ctx(Arc::new(ClientHub::new()));
    let policies = toolkit::wiring::default_policy_stack();
    assert!(QuotaEnforcementGear::build_manager(&ctx, policies.clone()).is_err());
    assert!(QuotaEnforcementGear::build_enforcement(&ctx, policies.clone()).is_err());
    assert!(QuotaEnforcementGear::build_operator(&ctx, policies).is_err());
}

#[tokio::test]
async fn init_binds_the_resolver_plugin_to_its_published_instance() {
    use quota_resolver_sdk::{QuotaResolverPluginClient, QuotaResolverPluginSpecV1};
    use toolkit::client_hub::ClientScope;
    use toolkit::gts::PluginV1;

    let (hub, _storage, fixture) = environment(true, ClusterBinding::QuotaEnforcement);
    let ctx = make_ctx(hub.clone());
    let manifest = ctx.gts_publication_manifest().expect("published");
    let (id, document) = PluginV1::<QuotaResolverPluginSpecV1>::build_registration(
        super::RESOLVER_PLUGIN_SEGMENT,
        "constructorfabric",
        100,
    )
    .expect("instance");
    let instances: Vec<_> = manifest
        .documents()
        .iter()
        .filter(|(gts_id, _)| {
            gts_id
                .as_ref()
                .starts_with(<QuotaResolverPluginSpecV1 as gts::GtsSchema>::TYPE_ID)
        })
        .cloned()
        .collect();
    assert_eq!(
        instances,
        [(
            types_registry_sdk::GtsId::try_new(id.as_ref()).expect("id"),
            document
        )],
        "one instance, the default vendor and priority"
    );
    let scope = ClientScope::gts_id(id.as_ref());
    assert!(
        hub.try_get_scoped::<dyn QuotaResolverPluginClient>(&scope)
            .is_none()
    );

    QuotaEnforcementGear::default()
        .init(&ctx)
        .await
        .expect("init");

    assert!(
        hub.try_get_scoped::<dyn QuotaResolverPluginClient>(&scope)
            .is_some()
    );
    fixture.stop().await;
}

#[test]
fn the_resolver_plugin_instance_takes_vendor_and_priority_from_the_config() {
    let config = StaticConfigProvider {
        root: json!({ "quota-enforcement": { "config": {
            "resolver_plugin": { "vendor": "acme", "priority": 7 }
        } } }),
    };

    let manifest = QuotaEnforcementGear::default()
        .descriptor()
        .build_gts_manifest(&config)
        .expect("manifest");

    let (_, document) = manifest
        .documents()
        .iter()
        .find(|(gts_id, _)| {
            gts_id.as_ref().starts_with(
                <quota_resolver_sdk::QuotaResolverPluginSpecV1 as gts::GtsSchema>::TYPE_ID,
            )
        })
        .expect("the resolver plugin instance");
    assert_eq!(document["vendor"], json!("acme"));
    assert_eq!(document["priority"], json!(7));
}

/// The manifest carries the SDK's plugin specs, so a registry in another
/// process (without the QE SDK linked) can admit the plugins' instances.
#[test]
fn the_manifest_publishes_the_sdk_plugin_specs() {
    use quota_enforcement_sdk::{QuotaEnforcementStoragePluginSpecV1, QuotaNotificationSinkSpecV1};

    let manifest = QuotaEnforcementGear::default()
        .descriptor()
        .build_gts_manifest(&StaticConfigProvider { root: json!({}) })
        .expect("manifest");
    let ids: Vec<&str> = manifest
        .documents()
        .iter()
        .map(|(gts_id, _)| gts_id.as_ref())
        .collect();
    for spec in [
        <QuotaEnforcementStoragePluginSpecV1 as gts::GtsSchema>::TYPE_ID,
        <QuotaNotificationSinkSpecV1 as gts::GtsSchema>::TYPE_ID,
    ] {
        assert!(ids.contains(&spec), "{spec} is published: {ids:?}");
    }
}

#[path = "gear_pdp_tests.rs"]
mod gear_pdp_tests;
