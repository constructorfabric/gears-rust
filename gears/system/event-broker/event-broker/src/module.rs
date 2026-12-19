//! `EventBrokerModule`: the `ModKit` gear that wires Ingest/Delivery/
//! Dispatcher/Reaper per deployment mode (the Deployment Modes table of
//! `DESIGN.md` "4.1 Deployment Modes"; `docs/ADR/0007-service-decomposition.md`).
//!
//! [`DeploymentMode`] determines the REST routes and workers. Embedded
//! ingest and delivery cluster roles register with `DirectoryService`.
//! A host that owns directory presence supplies
//! [`ExternallyManagedDirectoryPresence`] before initialization.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use authz_resolver_sdk::{AuthZResolverApi, PolicyEnforcer};
use axum::Extension;
use event_broker_sdk::EventBrokerApi;
use event_broker_sdk::backend::{Provider, Role};
use sea_orm::DbBackend;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use toolkit::api::OpenApiRegistry;
use toolkit::client_hub::ClientHub;
use toolkit::directory::{
    DirectoryClient, DirectoryNotFound, RegisterInstanceInfo, ServiceEndpoint,
};
use toolkit::runtime::PresenceManager;
use toolkit::{
    DatabaseCapability, Gear, GearCtx, Healthcheck, HealthcheckResult, HealthcheckStatus,
    RestApiCapability,
};
use toolkit_db::contention::is_retryable_contention;
use toolkit_db::outbox::{Outbox, OutboxError, Partitions};
use uuid::Uuid;

use crate::api::rest::routes;
use crate::config::{DeploymentMode, EventBrokerConfig, RegistrationConfig, StreamingConfig};
use crate::domain::cluster::EventBrokerCluster;
use crate::domain::local_broker::LocalBroker;
use crate::domain::outbox::OutboxPartitions;
use crate::infra::cluster::{AdvertiseAddressResolver, ConfigAdvertiseAddress};
use crate::infra::dispatcher::DispatcherState;
use crate::infra::health::EventBrokerReadiness;
use crate::infra::storage::Storage;
use crate::infra::workers::IngestOutboxHandler;

/// The storage backend providers of the plugins linked into this build; a
/// further backend adds a line here and nowhere else.
///
/// Mirrors the cluster gear's own `provider_registry()`: each plugin implements
/// the SDK's provider trait, the gear names it once at wiring, and nothing else
/// in the gear knows which backend it got.
fn backend_providers() -> Vec<Box<dyn Provider>> {
    vec![
        Box::new(memory_event_broker_plugin::MemoryBackendProvider::default()),
        Box::new(mysql_event_broker_plugin::MysqlBackendProvider::default()),
        Box::new(postgres_event_broker_plugin::PostgresBackendProvider::default()),
        Box::new(kafka_event_broker_plugin::KafkaBackendProvider::default()),
        Box::new(sqlite_event_broker_plugin::SqliteBackendProvider::default()),
    ]
}

/// How long the start phase waits for the topics to be provisioned before it
/// goes on regardless: a backend still starting is waited for, one that is
/// down never fails the start.
const STARTUP_PROVISIONING_WAIT: Duration = Duration::from_secs(10);

/// The longest one `provision` call may take before the attempt is left for
/// the next pass, so a slow backend never holds up the specification refresh.
const PROVISION_CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// How often a registered ingest/delivery instance sends a heartbeat to
/// `DirectoryService` to stay routable (design.md D4). A placeholder
/// interval - `docs/DESIGN.md`'s "Open — broker team" note flags that
/// `DirectoryService`'s actual heartbeat-loss timing still needs to be
/// confirmed against the broker's failover budget.
const DIRECTORY_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

/// Expressed as predicates on [`DeploymentMode`] itself so the activation
/// set can never disagree with the mode it's derived from
/// (`docs/ADR/0007-service-decomposition.md` D6).
impl DeploymentMode {
    /// The Deployment Modes table of `DESIGN.md` "4.1 Deployment Modes", column by column.
    #[must_use]
    pub fn ingest_active(self) -> bool {
        matches!(self, Self::Standalone | Self::ClusterIngest)
    }

    #[must_use]
    pub fn delivery_active(self) -> bool {
        matches!(self, Self::Standalone | Self::ClusterDelivery)
    }

    #[must_use]
    pub fn dispatcher_active(self) -> bool {
        matches!(self, Self::ClusterDispatcher)
    }

    /// The `reaper` worker runs in every mode except `cluster_dispatcher`
    /// (a stateless HTTP gateway has nothing for it to reap).
    #[must_use]
    pub fn reaper_active(self) -> bool {
        !matches!(self, Self::ClusterDispatcher)
    }

    /// What this instance is to its storage backends; `None` in
    /// `cluster_dispatcher`, which uses none and builds none.
    #[must_use]
    pub fn backend_role(self) -> Option<Role> {
        match self {
            Self::Standalone => Some(Role::Standalone),
            Self::ClusterIngest => Some(Role::Ingest),
            Self::ClusterDelivery => Some(Role::Delivery),
            Self::ClusterDispatcher => None,
        }
    }
}

/// The registry `init()` builds: the checked deployment and the role it is
/// built for, or `None` where this instance builds no backend at all.
fn registry_to_build(
    deployment: Option<crate::config::checks::Deployment>,
    mode: DeploymentMode,
) -> Option<(crate::config::checks::Deployment, Role)> {
    deployment.zip(mode.backend_role())
}

/// Signals that the process host owns the broker's directory presence lifecycle.
///
/// The host registers this marker locally in the client hub before gear initialization.
#[derive(Debug)]
pub struct ExternallyManagedDirectoryPresence;

#[toolkit::consumes(contract = [
    authz_resolver_sdk::AuthZResolverApi(from = "authz-resolver"),
    types_registry_sdk::PlatformTypesRegistryApi(from = "types-registry"),
])]
#[toolkit::gear(
    name = "event-broker",
    deps = [],
    capabilities = [db, rest, stateful],
    lifecycle(entry = "serve", stop_timeout = "30s"),
    gts_publication(crates = [event_broker_sdk]),
)]
#[derive(Default)]
pub struct EventBrokerModule {
    mode: OnceLock<DeploymentMode>,
    client_hub: OnceLock<Arc<ClientHub>>,
    registration: OnceLock<RegistrationConfig>,
    batch: OnceLock<crate::config::BatchConfig>,
    streaming: OnceLock<StreamingConfig>,
    loader: OnceLock<crate::config::LoaderConfig>,
    /// Resolved once in `init()` (`ctx.db_required()`, after migrations have
    /// already run) - shared by `SpecificationManager`'s cache, `Storage`, and
    /// the ingest outbox. Not by the storage backend: the event log lives in a
    /// database that backend opens for itself, so a topic's events can be
    /// somewhere this gear's metadata is not.
    db: OnceLock<Arc<toolkit_db::DBProvider<toolkit_db::DbError>>>,
    /// Built in `init()` (`register_rest()` is sync, so it cannot construct
    /// this itself) and read by `register_rest()`. The actual
    /// cache-table population (`infra::specification::bulk_load`, a free
    /// function - not a method on this trait, since it never touches the
    /// object itself, only the `PlatformTypesRegistryApi` client and `db`)
    /// happens later, from `serve()` - see the comment at the start of
    /// `start_workers` for why.
    spec_manager: OnceLock<Arc<dyn crate::domain::specification::SpecificationManager>>,
    /// The partition caches this instance serves from. Built in `init()` because
    /// two callers need the *same* one: `register_rest()` hands it to the
    /// delivery service so a session can attach readers, and `serve()` hands it
    /// to the loader so those readers get filled.
    topics: OnceLock<Arc<crate::infra::loader::topics::TopicManager>>,
    /// This instance's consumer groups and the subscriptions in them. Built in
    /// `init` for the same reason as `topics`: `register_rest` hands it to the
    /// delivery service and `serve` hands it to the sweeper, and two would be
    /// two disjoint sets of members.
    groups: OnceLock<Arc<crate::domain::consumer_group_coordinator::ConsumerGroupCoordinator>>,
    /// The whole operator config, kept because the specification refresh needs
    /// the per-topic settings map to re-resolve what `types-registry` holds.
    config: OnceLock<EventBrokerConfig>,
    /// The backend registry (feature 0005 §2.1): every `backends` entry built
    /// once in `init()`, resolving each topic to the entry it routes to. Read
    /// by `register_rest()` and `serve()`.
    backend_resolver: OnceLock<Arc<dyn crate::domain::backend::BackendResolver>>,
    /// Every backend built in `init()`, in build order: `serve()` starts them
    /// before its own workers and stops them, in reverse, after.
    backends: OnceLock<Vec<Arc<dyn event_broker_sdk::backend::Backend>>>,
    /// The `default` outbox group's partitions, checked in `init()`: the
    /// queue `serve()` registers and the ingest service `register_rest()`
    /// builds both need the one count.
    outbox_partitions: OnceLock<OutboxPartitions>,
    /// The real `Storage` (`ConsumerGroupRepo`/`CursorRepo`/`RoutingMarkers`/
    /// `IdempotencyGuard`/`ProducerRegistry`/`ActiveStreamMarker`) -
    /// `InMemoryDomainRepo`'s permanent replacement (eb-single-process-
    /// implementation D2 risk mitigation). Built in `init()`, read by
    /// `register_rest()`; its ingest outbox is wired in later, by `serve()`.
    storage: OnceLock<Arc<Storage>>,
}

#[async_trait]
impl Gear for EventBrokerModule {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let cfg: EventBrokerConfig = ctx.config()?;
        // Check deployment rules before wiring any services (feature 0005 §2.4).
        let deployment = crate::config::checks::check(&cfg, cfg.mode)?;
        self.config
            .set(cfg.clone())
            .map_err(|_| anyhow::anyhow!("{} module already initialized", Self::MODULE_NAME))?;
        self.mode
            .set(cfg.mode)
            .map_err(|_| anyhow::anyhow!("{} module already initialized", Self::MODULE_NAME))?;
        self.client_hub
            .set(ctx.client_hub())
            .map_err(|_| anyhow::anyhow!("{} module already initialized", Self::MODULE_NAME))?;
        if self.embedded_directory_role(cfg.mode).is_some() {
            // Reject an unroutable embedded endpoint before any workers start.
            let bound_addr: SocketAddr =
                cfg.registration.listen_addr.parse().with_context(|| {
                    format!(
                        "invalid registration.listen_addr '{}'",
                        cfg.registration.listen_addr
                    )
                })?;
            ConfigAdvertiseAddress {
                config: &cfg.registration,
            }
            .resolve(bound_addr)?;
        }
        self.registration
            .set(cfg.registration)
            .map_err(|_| anyhow::anyhow!("{} module already initialized", Self::MODULE_NAME))?;
        self.batch
            .set(cfg.batch)
            .map_err(|_| anyhow::anyhow!("{} module already initialized", Self::MODULE_NAME))?;
        self.streaming
            .set(cfg.streaming)
            .map_err(|_| anyhow::anyhow!("{} module already initialized", Self::MODULE_NAME))?;

        self.topics
            .set(crate::infra::wiring::build_topic_manager(&cfg.loader))
            .map_err(|_| anyhow::anyhow!("{} module already initialized", Self::MODULE_NAME))?;
        self.loader
            .set(cfg.loader)
            .map_err(|_| anyhow::anyhow!("{} module already initialized", Self::MODULE_NAME))?;
        self.groups
            .set(Arc::new(
                crate::domain::consumer_group_coordinator::ConsumerGroupCoordinator::new(
                    std::time::Duration::from_secs(u64::from(cfg.subscription.join_timeout_secs)),
                ),
            ))
            .map_err(|_| anyhow::anyhow!("{} module already initialized", Self::MODULE_NAME))?;

        // `DatabaseCapability::migrations()` has already run by this point
        // (`libs/toolkit/src/runtime/host_runtime.rs`'s `run_db_phase()`
        // precedes `init()`), so `event_broker_spec_cache` and friends
        // already exist.
        let db = Arc::new(ctx.db_required()?);
        // C10's half on the gear's own database, which only the opened
        // database can answer (feature 0005 §2.4).
        crate::config::checks::gear_database(cfg.mode, db.db().backend())?;
        self.db
            .set(Arc::clone(&db))
            .map_err(|_| anyhow::anyhow!("{} module already initialized", Self::MODULE_NAME))?;

        // The manager reads the cache table on each lookup. Initial population
        // runs in `serve()`, when the types registry proxy is available.
        let spec_manager: Arc<dyn crate::domain::specification::SpecificationManager> = Arc::new(
            crate::infra::specification::TypesRegistrySpecificationManager::new(Arc::clone(&db)),
        );
        self.spec_manager
            .set(Arc::clone(&spec_manager))
            .map_err(|_| anyhow::anyhow!("{} module already initialized", Self::MODULE_NAME))?;

        // Providers own event log storage and retention. The gear database
        // holds ingest and delivery metadata.
        if let Some((deployment, role)) = registry_to_build(deployment, cfg.mode) {
            self.outbox_partitions
                .set(deployment.outbox_partitions)
                .map_err(|_| anyhow::anyhow!("{} module already initialized", Self::MODULE_NAME))?;
            let registry =
                crate::infra::backend::Registry::build(deployment, &backend_providers(), role)
                    .await?;
            self.backends
                .set(registry.backends())
                .map_err(|_| anyhow::anyhow!("{} module already initialized", Self::MODULE_NAME))?;
            self.backend_resolver
                .set(Arc::new(registry))
                .map_err(|_| anyhow::anyhow!("{} module already initialized", Self::MODULE_NAME))?;
        } else {
            self.backends
                .set(Vec::new())
                .map_err(|_| anyhow::anyhow!("{} module already initialized", Self::MODULE_NAME))?;
        }

        // `serve()` attaches the routing marker cache once cluster backends
        // are available in the start phase.
        self.storage
            .set(Arc::new(Storage::new(
                db,
                Arc::clone(&spec_manager),
                ctx.instance_id(),
            )))
            .map_err(|_| anyhow::anyhow!("{} module already initialized", Self::MODULE_NAME))?;

        tracing::info!(
            module = Self::MODULE_NAME,
            mode = ?cfg.mode,
            "event-broker deployment-mode wiring resolved"
        );
        Ok(())
    }
}

/// Every table this gear owns (`SpecificationManager`'s cache, `Storage`'s
/// durable namespaces, the ingest outbox) is registered here as one
/// idempotent migration - gears must not receive
/// a raw DB connection (`libs/toolkit/src/contracts.rs`'s `DatabaseCapability`
/// rule). Runs automatically before `init()` on every `Run`
/// (`eb-single-process-implementation` design.md D7's "No versioned
/// migration chain" note) - not a separate `Migrate` step.
impl DatabaseCapability for EventBrokerModule {
    fn migrations(&self) -> Vec<Box<dyn sea_orm_migration::MigrationTrait>> {
        use sea_orm_migration::MigratorTrait;
        crate::infra::storage::migrations::Migrator::migrations()
    }
}

impl RestApiCapability for EventBrokerModule {
    /// Dispatcher forwarding routes register when `dispatcher_active()`
    /// (`eb-dispatcher-routing`). Ingest/delivery routes register when
    /// `ingest_active()`/`delivery_active()` - both share one `HandlerState`,
    /// built the same way `test_support::harness::EventBrokerHarness` does
    /// (`infra::wiring::build_handler_state`, over the same real `Storage`
    /// both construct their services against).
    ///
    /// Attaches the `HandlerState` (and, where the dispatcher runs, the
    /// `DispatcherState` with its shared upstream client) via `Extension` after
    /// registration, matching the
    /// "attach service once after all routes are registered" convention
    /// (`docs/toolkit_unified_system/04_rest_operation_builder.md`).
    fn register_rest(
        &self,
        ctx: &GearCtx,
        router: axum::Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<axum::Router> {
        let mode = *self
            .mode
            .get()
            .ok_or_else(|| anyhow::anyhow!("init must run before register_rest()"))?;

        let mut router = router;
        if mode.ingest_active() {
            router = routes::register_ingest_routes(router, openapi);
        }
        if mode.delivery_active() {
            router = routes::register_delivery_routes(router, openapi);
        }
        if mode.ingest_active() || mode.delivery_active() {
            // The whole struct, not one field: every knob in it is read
            // downstream now - batch bounds and progress cadence by the session,
            // the heartbeat by its schedule.
            let streaming = self
                .streaming
                .get()
                .ok_or_else(|| anyhow::anyhow!("init must run before register_rest()"))?
                .clone();
            let batch = self
                .batch
                .get()
                .ok_or_else(|| anyhow::anyhow!("init must run before register_rest()"))?
                .clone();
            // Real clients, not the test harness's permissive-by-default
            // doubles - `infra::wiring::build_handler_state` is this gear's
            // only production `HandlerState` construction path today
            // (`eb-authz-enforcement`'s design.md Context), so this is the
            // call that actually turns enforcement on in production.
            let authz: Arc<dyn AuthZResolverApi> =
                ctx.client_hub().get::<dyn AuthZResolverApi>()?;
            let spec_manager = self
                .spec_manager
                .get()
                .ok_or_else(|| anyhow::anyhow!("init must run before register_rest()"))?
                .clone();
            let backend_resolver = self
                .backend_resolver
                .get()
                .ok_or_else(|| anyhow::anyhow!("init must run before register_rest()"))?
                .clone();
            let storage = self
                .storage
                .get()
                .ok_or_else(|| anyhow::anyhow!("init must run before register_rest()"))?
                .clone();
            // The same `TopicManager` the loader fills, not a second one -
            // see the field comment on `topics`.
            let topics = self
                .topics
                .get()
                .ok_or_else(|| anyhow::anyhow!("init must run before register_rest()"))?
                .clone();
            let groups = self
                .groups
                .get()
                .ok_or_else(|| anyhow::anyhow!("init must run before register_rest()"))?
                .clone();
            // The production heartbeat is the configured whole-second knob; the
            // `Duration` arg exists only so a test harness can run it faster.
            let heartbeat =
                std::time::Duration::from_secs(u64::from(streaming.heartbeat_interval_secs));
            // The configured ceiling a `Prefer: wait=N` publish is clamped to.
            let sync_wait_max = std::time::Duration::from_secs(u64::from(
                self.config
                    .get()
                    .ok_or_else(|| anyhow::anyhow!("init must run before register_rest()"))?
                    .publish
                    .max_wait_secs,
            ));
            let state = crate::infra::wiring::build_handler_state(
                storage,
                PolicyEnforcer::new(authz),
                spec_manager,
                backend_resolver,
                topics,
                groups,
                // Process-local: a group is owned by one delivery instance, so
                // stream exclusion needs no storage and no coordination.
                Arc::new(crate::domain::streaming::lease::InProcessStreamLeases::new()),
                Arc::new(crate::domain::streaming::scope_memo::ScopeMemo::new()),
                Arc::new(crate::domain::streaming::scope::TenantSetInterner::new()),
                batch,
                self.outbox_partitions
                    .get()
                    .copied()
                    .ok_or_else(|| anyhow::anyhow!("init must run before register_rest()"))?,
                sync_wait_max,
                streaming,
                heartbeat,
            );
            // Publish this process's in-process client (design.md: the gear's
            // own `EventBrokerApi` implementation) into the ClientHub, so an
            // embedded consumer resolves `dyn EventBrokerApi` and reaches the
            // real ingest/delivery services with no socket in the path - the
            // local variant beside the SDK's REST client, the same way oagw
            // publishes `ServiceGatewayClientV1Facade`. The two services are
            // shared with the REST layer (`state`), not a second copy.
            let broker: Arc<dyn EventBrokerApi> = Arc::new(LocalBroker::new(
                state.ingest.clone(),
                state.delivery.clone(),
            ));
            ctx.client_hub().register::<dyn EventBrokerApi>(broker);
            router = router.layer(Extension(state));
        }

        if !mode.dispatcher_active() {
            return Ok(router);
        }
        let router = routes::register_dispatcher_routes(router, openapi);
        let directory: Arc<dyn DirectoryClient> = ctx.client_hub().get::<dyn DirectoryClient>()?;
        let state = Arc::new(DispatcherState::new(directory)?);
        Ok(router.layer(Extension(state)))
    }

    /// Keeps `/readyz` at `503` until the role's storage is wired and the
    /// cluster requirements are satisfied.
    ///
    /// REST collects this check before `serve()` installs the role's
    /// handles. Holding `Storage` lets each probe see the current wiring.
    fn healthcheck(&self, ctx: &GearCtx) -> Option<Arc<dyn Healthcheck>> {
        let (Some(storage), Some(mode)) = (self.storage.get(), self.mode.get()) else {
            tracing::error!(
                module = Self::MODULE_NAME,
                "healthcheck collected before init - reporting Starting until it runs"
            );
            return Some(Arc::new(NotInitialised));
        };
        Some(Arc::new(EventBrokerModuleReadiness {
            storage: EventBrokerReadiness::new(Arc::clone(storage), *mode),
            cluster: cluster_sdk::cluster_readiness(ctx.client_hub()),
        }))
    }
}

struct EventBrokerModuleReadiness {
    storage: EventBrokerReadiness,
    cluster: Arc<dyn Healthcheck>,
}

#[async_trait]
impl Healthcheck for EventBrokerModuleReadiness {
    fn name(&self) -> &'static str {
        self.storage.name()
    }

    async fn check(&self) -> HealthcheckResult {
        let storage = self.storage.check().await;
        if storage.status == HealthcheckStatus::Unhealthy {
            return storage;
        }
        self.cluster.check().await
    }
}

/// The verdict for a gear whose `init()` has not run: `init` precedes the REST
/// phase, so this is unreachable, and it reports `Starting` rather than
/// assuming health if it ever is reached.
struct NotInitialised;

#[async_trait::async_trait]
impl Healthcheck for NotInitialised {
    fn name(&self) -> &'static str {
        "event-broker-readiness"
    }

    async fn check(&self) -> toolkit::HealthcheckResult {
        toolkit::HealthcheckResult::unhealthy("event-broker init has not run").with_code("starting")
    }
}

/// The ingest outbox start must not fail while another writer holds the lock,
/// because the process stays up to serve; a retryable contention error is
/// retried, and this bounds that at 5 attempts with 4 waits between them.
const OUTBOX_START_ATTEMPTS: u32 = 5;

/// The wait between two attempts of the ingest outbox build and start.
const OUTBOX_START_RETRY_DELAY: Duration = Duration::from_millis(100);

impl EventBrokerModule {
    /// Background lifecycle entry point (`lifecycle(entry = "serve")`).
    ///
    /// One [`Supervisor`] owns the role's workers. It cancels and drains them
    /// together after a worker exits or startup fails. The child token keeps
    /// worker shutdown independent of the host lifecycle token.
    ///
    /// Embedded ingest and delivery cluster roles register before supervision
    /// starts, renew their registrations until cancellation, and deregister on shutdown.
    /// A registration failure drains the workers already started. In other
    /// cases a cancel gate keeps the set non-empty, including a dispatcher
    /// with no other workers.
    pub(crate) async fn serve(&self, cancel: CancellationToken) -> anyhow::Result<()> {
        let mode = *self
            .mode
            .get()
            .ok_or_else(|| anyhow::anyhow!("init must run before serve()"))?;

        let backends = self
            .backends
            .get()
            .ok_or_else(|| anyhow::anyhow!("init must run before serve()"))?;
        start_backends(backends).await?;

        // Child token: workers observe it, and the supervisor cancels it on the
        // first worker exit without touching the lifecycle's own token.
        let mut supervisor = Supervisor::new(cancel.child_token());
        if let Err(e) = self.start_workers(&mut supervisor, mode).await {
            supervisor.shutdown().await;
            stop_backends(backends).await;
            return Err(e);
        }
        let outcome = supervisor.supervise().await;
        // After the workers: they read and write through the backends.
        stop_backends(backends).await;
        outcome
    }

    /// Registers exactly the workers `mode` calls for, in the established order,
    /// each into `sup` on its child token.
    async fn start_workers(
        &self,
        sup: &mut Supervisor,
        mode: DeploymentMode,
    ) -> anyhow::Result<()> {
        // Must happen before anything else, and only where the ingest role runs.
        // The platform API may be a remote proxy, which the proxy-wiring phase
        // registers only after every gear's `init()`, so the load runs here
        // rather than in `init()`.
        //
        // Exactly one role writes this state and the others re-read it: a
        // delivery instance reads what ingest resolved out of the shared
        // database, which is why it needs none of the `topics` configuration
        // that shaped it, and a dispatcher holds none of it at all.
        if mode.ingest_active() {
            self.start_specification_refresh(sup).await?;
            // A stop during the startup load or provisioning wait: start
            // nothing more, so `serve()` drains an empty set and returns at
            // once.
            if sup.cancel().is_cancelled() {
                return Ok(());
            }
        }

        // Resolves the cluster cache and wires it into `Storage`. Deferred to
        // `serve()`, and does not block on the cluster being up - see
        // `wire_cluster_cache` and `Storage::set_cache`.
        self.wire_cluster_cache().await?;

        if mode.ingest_active() {
            self.start_outbox_pipeline(sup).await?;
        }

        // Only where delivery runs: an ingest-only instance serves no streams,
        // so a loader there would fetch for readers that cannot exist.
        if mode.delivery_active() {
            self.start_loader(sup)?;
            self.start_subscription_sweeper(sup)?;
        }

        // Embedded presence starts last so peers see the endpoint once its
        // workers are up.
        self.start_directory_presence(sup, mode).await
    }

    fn embedded_directory_role(&self, mode: DeploymentMode) -> Option<&'static str> {
        let role = match mode {
            DeploymentMode::ClusterIngest => "event-broker-ingest",
            DeploymentMode::ClusterDelivery => "event-broker-delivery",
            DeploymentMode::Standalone | DeploymentMode::ClusterDispatcher => return None,
        };
        if self.client_hub.get().is_some_and(|hub| {
            hub.try_get_local::<ExternallyManagedDirectoryPresence>()
                .is_some()
        }) {
            return None;
        }
        Some(role)
    }

    /// Keeps one supervised worker alive until cancellation.
    ///
    /// The cancel gate keeps the dispatcher running even when its worker set
    /// is otherwise empty. Host-managed roles use the same gate.
    async fn start_directory_presence(
        &self,
        sup: &mut Supervisor,
        mode: DeploymentMode,
    ) -> anyhow::Result<()> {
        let Some(gear_name) = self.embedded_directory_role(mode) else {
            let token = sup.cancel().clone();
            sup.spawn("cancel-gate", async move {
                token.cancelled().await;
                Ok(())
            });
            return Ok(());
        };

        let (directory, presence, info) = self.register_self(gear_name).await?;
        let token = sup.cancel().clone();
        sup.spawn("directory-presence", async move {
            match presence {
                // The presence manager owns renewal; here we just wait for
                // shutdown, stop its renewal of this record, then deregister.
                Some(pm) => {
                    token.cancelled().await;
                    pm.untrack(&info.gear, &info.instance_id);
                }
                // No manager (standalone OoP): run the local heartbeat loop.
                None => presence_loop(&directory, &info, &token).await,
            }
            if let Err(e) = directory
                .deregister_instance(&info.gear, &info.instance_id)
                .await
            {
                tracing::warn!(
                    module = EventBrokerModule::MODULE_NAME,
                    gear = %info.gear,
                    error = %e,
                    "deregister on shutdown failed"
                );
            }
            Ok(())
        });
        Ok(())
    }

    /// Resolves `EventBrokerCluster` and wires its `cache` into `Storage`
    /// (`Storage::set_cache`'s own doc comment has the full ordering
    /// rationale). Must be called from `serve()` - `cluster`'s backends
    /// aren't registered into the `ClientHub` until the platform's start
    /// phase.
    async fn wire_cluster_cache(&self) -> anyhow::Result<()> {
        let hub = self
            .client_hub
            .get()
            .ok_or_else(|| anyhow::anyhow!("init must run before wire_cluster_cache()"))?;
        let storage = self
            .storage
            .get()
            .ok_or_else(|| anyhow::anyhow!("init must run before wire_cluster_cache()"))?;
        let cache = EventBrokerCluster::resolve(hub)
            .await
            .context("resolving the event-broker cluster profile failed")?
            .cache;
        storage.set_cache(cache);
        Ok(())
    }

    /// Registers the specification refresh worker.
    ///
    /// Loads the specification cache once, awaited, waits up to
    /// [`STARTUP_PROVISIONING_WAIT`] for the loaded topics to be provisioned,
    /// then registers a loop that refreshes it on the configured cadence until
    /// the child token fires. The load is awaited to its end unless a stop
    /// comes first, because nothing may serve a request against an empty
    /// cache, and REST traffic starts arriving as soon as the platform's start
    /// phase completes; provisioning is not, so a backend that is down delays
    /// the start by the bound only.
    async fn start_specification_refresh(&self, sup: &mut Supervisor) -> anyhow::Result<()> {
        let db = self
            .db
            .get()
            .ok_or_else(|| anyhow::anyhow!("init must run before serve()"))?;
        let config = self
            .config
            .get()
            .ok_or_else(|| anyhow::anyhow!("init must run before serve()"))?;
        let types_registry = self
            .client_hub
            .get()
            .ok_or_else(|| anyhow::anyhow!("init must run before serve()"))?
            .get::<dyn types_registry_sdk::PlatformTypesRegistryApi>()?;

        let spec_manager = self
            .spec_manager
            .get()
            .ok_or_else(|| anyhow::anyhow!("init must run before serve()"))?
            .clone();
        let backend_resolver = self
            .backend_resolver
            .get()
            .ok_or_else(|| anyhow::anyhow!("init must run before serve()"))?
            .clone();
        let worker = crate::infra::workers::SpecificationRefreshWorker::new(
            types_registry,
            Arc::clone(db),
            config.clone(),
            Duration::from_secs(u64::from(
                config.workers.specification_refresh_interval_secs,
            )),
        )
        .provisioning(
            spec_manager,
            backend_resolver,
            crate::domain::specification::ProvisioningLimits {
                call_timeout: PROVISION_CALL_TIMEOUT,
                attempt_timeout: config.provisioning.attempt_timeout,
            },
        );
        // Stopped during the load or the provisioning wait: nothing more is
        // started, and `start_workers` sees the token fired and starts nothing
        // either.
        tokio::select! {
            biased;
            () = sup.cancel().cancelled() => return Ok(()),
            () = worker.load_once() => {}
        }
        match worker
            .settle_provisioning(STARTUP_PROVISIONING_WAIT, sup.cancel())
            .await
        {
            crate::infra::workers::ProvisioningWait::Stopped => return Ok(()),
            crate::infra::workers::ProvisioningWait::Settled { unprovisioned: 0 } => {}
            crate::infra::workers::ProvisioningWait::Settled { unprovisioned } => {
                tracing::warn!(
                    module = Self::MODULE_NAME,
                    unprovisioned,
                    "starting with topics not provisioned yet; their publishes answer 503 until they are"
                );
            }
            crate::infra::workers::ProvisioningWait::Cut => {
                tracing::warn!(
                    module = Self::MODULE_NAME,
                    "starting with the provisioning pass unfinished at the startup bound; topics not provisioned answer 503 until they are"
                );
            }
        }
        let token = sup.cancel().clone();
        sup.spawn("specification-refresh", async move {
            worker.run(token).await;
            Ok(())
        });
        Ok(())
    }

    /// Registers the sweeper that reaps subscriptions past their state's
    /// lifetime, running until the child token fires.
    fn start_subscription_sweeper(&self, sup: &mut Supervisor) -> anyhow::Result<()> {
        let groups = self
            .groups
            .get()
            .ok_or_else(|| anyhow::anyhow!("init must run before serve()"))?
            .clone();
        let markers: Arc<dyn crate::domain::repo::RoutingMarkers> = self
            .storage
            .get()
            .ok_or_else(|| anyhow::anyhow!("init must run before serve()"))?
            .clone();
        let token = sup.cancel().clone();
        sup.spawn("subscription-sweeper", async move {
            crate::domain::consumer_group_coordinator::sweeper::run(groups, markers, token).await;
            Ok(())
        });
        Ok(())
    }

    /// Registers the loader that fills partition caches ahead of readers and
    /// reclaims behind them, running until the child token fires.
    fn start_loader(&self, sup: &mut Supervisor) -> anyhow::Result<()> {
        let topics = self
            .topics
            .get()
            .ok_or_else(|| anyhow::anyhow!("init must run before serve()"))?;
        let loader_cfg = self
            .loader
            .get()
            .ok_or_else(|| anyhow::anyhow!("init must run before serve()"))?;
        let spec_manager = self
            .spec_manager
            .get()
            .ok_or_else(|| anyhow::anyhow!("init must run before serve()"))?
            .clone();
        let backend_resolver = self
            .backend_resolver
            .get()
            .ok_or_else(|| anyhow::anyhow!("init must run before serve()"))?
            .clone();

        let token = sup.cancel().clone();
        let loader = crate::infra::wiring::loader_future(
            loader_cfg,
            Arc::clone(topics),
            spec_manager,
            backend_resolver,
            token,
        );
        sup.spawn("loader", async move {
            loader.await;
            Ok(())
        });
        Ok(())
    }

    /// Builds and starts the ingest outbox pipeline (design.md D5) for the
    /// `default` outbox group (feature 0005 §2.5):
    /// `Outbox::builder(db).table_prefix(OUTBOX_TABLE_PREFIX)
    /// .processor_tuning(..).queue(INGEST_QUEUE_NAME, ..).leased(handler)
    /// .start()`, then wires the resulting `Arc<Outbox>` into `Storage` via
    /// [`Storage::set_outbox`] so `IdempotencyGuard::check_and_enqueue` has
    /// somewhere to insert - done before the handle is handed to the worker,
    /// since the enqueue path needs it immediately.
    ///
    /// Unlike the loop workers, the pipeline runs its own internal task set and
    /// is stopped by consuming its `OutboxHandle`. So the worker registered here
    /// is a bridge: it awaits the child token, then `handle.stop().await` drains
    /// the pipeline. (The pipeline's own internal task failures are not
    /// observable through `OutboxHandle`, so this worker reacts only to cancel.)
    async fn start_outbox_pipeline(&self, sup: &mut Supervisor) -> anyhow::Result<()> {
        let db = self
            .db
            .get()
            .ok_or_else(|| anyhow::anyhow!("init must run before start_outbox_pipeline()"))?;
        let storage = self
            .storage
            .get()
            .ok_or_else(|| anyhow::anyhow!("init must run before start_outbox_pipeline()"))?;
        let spec_manager = self
            .spec_manager
            .get()
            .ok_or_else(|| anyhow::anyhow!("init must run before start_outbox_pipeline()"))?
            .clone();
        let backend_resolver = self
            .backend_resolver
            .get()
            .ok_or_else(|| anyhow::anyhow!("init must run before start_outbox_pipeline()"))?
            .clone();

        let partitions = self
            .outbox_partitions
            .get()
            .copied()
            .ok_or_else(|| anyhow::anyhow!("init must run before start_outbox_pipeline()"))?;

        let outbox_id = storage
            .outbox_identity(crate::domain::outbox::INGEST_QUEUE_NAME)
            .await
            .map_err(|e| anyhow::anyhow!("ingest outbox identity: {e}"))?;
        tracing::info!(
            module = Self::MODULE_NAME,
            group = crate::domain::outbox::INGEST_QUEUE_NAME,
            outbox = %outbox_id,
            partitions = partitions.get(),
            "ingest outbox identity"
        );
        let partition_count = partitions.get();
        let handle = Self::retry_on_contention(
            db.db().backend(),
            OUTBOX_START_ATTEMPTS,
            OUTBOX_START_RETRY_DELAY,
            || {
                let db = db.db();
                let spec_manager = Arc::clone(&spec_manager);
                let backend_resolver = Arc::clone(&backend_resolver);
                async move {
                    Outbox::builder(db)
                        .table_prefix(crate::domain::outbox::OUTBOX_TABLE_PREFIX)?
                        .processor_tuning(crate::infra::workers::ingest_outbox::processor_tuning())
                        .queue(
                            crate::domain::outbox::INGEST_QUEUE_NAME,
                            Partitions::of(partition_count),
                        )
                        .leased(IngestOutboxHandler::new(
                            spec_manager,
                            backend_resolver,
                            outbox_id,
                            crate::infra::metrics::IngestMetrics::global(
                                crate::domain::outbox::INGEST_QUEUE_NAME,
                            ),
                        ))
                        .start()
                        .await
                }
            },
        )
        .await
        .map_err(|e| anyhow::anyhow!("ingest outbox start: {e}"))?;
        storage.set_outbox(Arc::clone(handle.outbox()));

        let token = sup.cancel().clone();
        sup.spawn("ingest-outbox", async move {
            token.cancelled().await;
            tracing::info!(
                module = EventBrokerModule::MODULE_NAME,
                "stopping ingest outbox pipeline"
            );
            handle.stop().await;
            Ok(())
        });

        tracing::info!(module = Self::MODULE_NAME, "ingest outbox pipeline started");
        Ok(())
    }

    /// Runs `op` until it returns `Ok`, an error that is not database
    /// contention, or the attempt bound is reached: at most `attempts` calls
    /// with `delay` between them.
    ///
    /// `start()` returns only when the queue registration fails, the sole
    /// fallible step before it spawns a worker, so a retry rebuilds the
    /// pipeline and leaves nothing of the failed attempt running. This rests on
    /// one queue per outbox: with a second queue on one outbox, a retried start
    /// would first spawn the processors of the queue that registered.
    async fn retry_on_contention<T, F, Fut>(
        backend: DbBackend,
        attempts: u32,
        delay: Duration,
        mut op: F,
    ) -> Result<T, OutboxError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, OutboxError>>,
    {
        let mut attempt = 1;
        loop {
            match op().await {
                Ok(value) => return Ok(value),
                Err(error)
                    if attempt < attempts
                        && matches!(&error, OutboxError::Database(db_err) if is_retryable_contention(backend, db_err)) =>
                {
                    tracing::warn!(
                        module = Self::MODULE_NAME,
                        attempt,
                        "ingest outbox start hit database contention; retrying"
                    );
                    sleep(delay).await;
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Resolves the advertise address (design.md D5) and registers this
    /// instance with `DirectoryService` under `gear_name`
    /// (`"event-broker-ingest"`/`"event-broker-delivery"` - prefixed so this
    /// intra-gear role registration can't collide with another gear's real
    /// name in `DirectoryService`'s flat namespace). Returns the resolved
    /// `DirectoryClient` and the `RegisterInstanceInfo` used, so the caller
    /// can heartbeat/deregister with the same identity.
    async fn register_self(
        &self,
        gear_name: &str,
    ) -> anyhow::Result<(
        Arc<dyn DirectoryClient>,
        Option<Arc<PresenceManager>>,
        RegisterInstanceInfo,
    )> {
        let hub = self
            .client_hub
            .get()
            .ok_or_else(|| anyhow::anyhow!("init must run before register_self()"))?;
        let registration = self
            .registration
            .get()
            .ok_or_else(|| anyhow::anyhow!("init must run before register_self()"))?;

        let bound_addr: SocketAddr = registration.listen_addr.parse().with_context(|| {
            format!(
                "invalid registration.listen_addr '{}'",
                registration.listen_addr
            )
        })?;
        let address = ConfigAdvertiseAddress {
            config: registration,
        }
        .resolve(bound_addr)?;

        let directory: Arc<dyn DirectoryClient> = hub.get::<dyn DirectoryClient>()?;
        let info = RegisterInstanceInfo::new(gear_name.to_owned(), Uuid::new_v4().to_string())
            .with_rest_endpoint(ServiceEndpoint::new(address));
        // Register through the per-process presence manager when one is
        // published (in-process host), so it owns this role record's lease
        // renewal. Without one (e.g. standalone OoP), register
        // directly and keep the local heartbeat loop below.
        let presence = hub.get::<PresenceManager>().ok();
        match &presence {
            Some(pm) => pm.register(info.clone()).await?,
            None => directory.register_instance(info.clone()).await?,
        }
        tracing::info!(
            module = Self::MODULE_NAME,
            gear = gear_name,
            instance_id = %info.instance_id,
            "registered with DirectoryService"
        );
        Ok((directory, presence, info))
    }
}

/// Sends a heartbeat every [`DIRECTORY_HEARTBEAT_INTERVAL`] until `cancel`
/// fires, re-registering if the directory reports the record missing.
///
/// Under the lease model an unknown instance answers `NOT_FOUND`, so a
/// `DirectoryService` restart (or an eviction) must be met with a
/// re-registration — otherwise this standalone role would stay missing until
/// the process restarts (#5872). This mirrors the self-heal that
/// `toolkit::runtime`'s `PresenceManager` performs for co-hosted registrars; the
/// standalone role gets the same recovery without needing a full manager.
///
/// A free function, not a method, because the directory-presence worker owns
/// `directory`/`info` and runs on the `'static` `JoinSet` - it borrows nothing
/// from the module.
async fn presence_loop(
    directory: &Arc<dyn DirectoryClient>,
    info: &RegisterInstanceInfo,
    cancel: &CancellationToken,
) {
    let mut heartbeat = tokio::time::interval(DIRECTORY_HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    heartbeat.tick().await; // consume the immediate first tick

    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            _ = heartbeat.tick() => heartbeat_or_reregister(directory, info).await,
        }
    }
}

/// One presence beat: renew the lease, re-registering if the directory has
/// forgotten the record. An unknown instance answers `NOT_FOUND` under the
/// lease model, so a `DirectoryService` restart (or eviction) is recovered in
/// the next beat rather than leaving the role missing until the process
/// restarts (#5872).
async fn heartbeat_or_reregister(
    directory: &Arc<dyn DirectoryClient>,
    info: &RegisterInstanceInfo,
) {
    let Err(e) = directory
        .send_heartbeat(&info.gear, &info.instance_id)
        .await
    else {
        return;
    };
    // Only a forgotten record (`NOT_FOUND`) is recoverable here; any other
    // failure is transient and retried on the next beat.
    if e.downcast_ref::<DirectoryNotFound>().is_some() {
        reregister_after_not_found(directory, info).await;
    } else {
        tracing::warn!(
            module = EventBrokerModule::MODULE_NAME,
            gear = %info.gear,
            error = %e,
            "heartbeat failed"
        );
    }
}

/// Re-register a record the directory answered `NOT_FOUND` for, so the role
/// becomes routable again after a directory restart or eviction.
async fn reregister_after_not_found(
    directory: &Arc<dyn DirectoryClient>,
    info: &RegisterInstanceInfo,
) {
    match directory.register_instance(info.clone()).await {
        Ok(()) => tracing::info!(
            module = EventBrokerModule::MODULE_NAME,
            gear = %info.gear,
            "re-registered after the directory reported the record missing"
        ),
        Err(e) => tracing::warn!(
            module = EventBrokerModule::MODULE_NAME,
            gear = %info.gear,
            error = %e,
            "re-registration after NOT_FOUND failed; will retry next beat"
        ),
    }
}

/// How long the backends get to stop in good order, inside the gear's 30 s
/// `stop_timeout`; past it they are told to stop at once.
const BACKEND_STOP_GRACE: Duration = Duration::from_secs(20);

/// Starts `backends` in order. One that fails stops those already started,
/// in reverse, and fails `serve()`.
async fn start_backends(
    backends: &[Arc<dyn event_broker_sdk::backend::Backend>],
) -> anyhow::Result<()> {
    for (started, backend) in backends.iter().enumerate() {
        if let Err(e) = backend.start().await {
            stop_backends(&backends[..started]).await;
            return Err(anyhow::anyhow!("could not start the storage backend: {e}"));
        }
    }
    Ok(())
}

/// Stops `backends` in reverse order and waits for them: in good order for
/// [`BACKEND_STOP_GRACE`], then at once.
async fn stop_backends(backends: &[Arc<dyn event_broker_sdk::backend::Backend>]) {
    let deadline = CancellationToken::new();
    let stopping = async {
        for backend in backends.iter().rev() {
            backend.stop(deadline.clone()).await;
        }
    };
    tokio::pin!(stopping);
    tokio::select! {
        () = &mut stopping => {}
        () = tokio::time::sleep(BACKEND_STOP_GRACE) => {
            deadline.cancel();
            stopping.await;
        }
    }
}

/// Owns every background worker for one `serve()` call and brings them down
/// together. A worker is any future that runs until the shared cancel token
/// fires and then returns; the supervisor cancels that token the instant the
/// first worker returns - cleanly, with an error, or by panic - so no worker
/// outlives the set. A `start_*` failing midway therefore tears down whatever
/// already started (see [`Supervisor::shutdown`]) instead of leaking it.
struct Supervisor {
    cancel: CancellationToken,
    tasks: tokio::task::JoinSet<anyhow::Result<()>>,
}

impl Supervisor {
    fn new(cancel: CancellationToken) -> Self {
        Self {
            cancel,
            tasks: tokio::task::JoinSet::new(),
        }
    }

    /// The token every worker observes. Handed to each `start_*` so a worker
    /// built there joins the same lifetime.
    fn cancel(&self) -> &CancellationToken {
        &self.cancel
    }

    /// Registers one worker. `name` rides in an error the worker returns, so a
    /// fatal exit names the worker; a panic is reported generically (the
    /// runtime keeps the payload, not the name).
    fn spawn<F>(&mut self, name: &'static str, worker: F)
    where
        F: std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        self.tasks.spawn(async move {
            worker
                .await
                .with_context(|| format!("worker '{name}' exited with an error"))
        });
    }

    /// Blocks until the first worker returns for any reason, cancels the rest,
    /// drains them, and yields the first non-success outcome (an error return or
    /// a panic). A clean shutdown - the external token firing - makes every
    /// worker return `Ok(())`, so this returns `Ok(())`.
    async fn supervise(mut self) -> anyhow::Result<()> {
        let mut outcome = Ok(());
        while let Some(joined) = self.tasks.join_next().await {
            let result = match joined {
                Ok(worker_result) => worker_result,
                Err(join) if join.is_panic() => {
                    Err(anyhow::anyhow!("a background worker panicked"))
                }
                // Aborted while draining teardown - expected, not a failure.
                Err(_) => Ok(()),
            };
            if result.is_err() && outcome.is_ok() {
                outcome = result;
            }
            // The first return of any kind means shutdown: bring the rest down.
            self.cancel.cancel();
        }
        outcome
    }

    /// Startup-failure path: cancel and drain whatever already started, so a
    /// `start_*` failing partway through never leaks the earlier workers.
    async fn shutdown(mut self) {
        self.cancel.cancel();
        while self.tasks.join_next().await.is_some() {}
    }
}

#[cfg(test)]
#[path = "module_tests.rs"]
mod module_tests;
