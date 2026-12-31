//! The gear: composition root of the Task Engine.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use authz_resolver_sdk::pep::PolicyEnforcer;
use sea_orm_migration::MigrationTrait;
use task_engine_sdk::TaskEngineApi;
use toolkit::api::OpenApiRegistry;
use toolkit::{DatabaseCapability, Gear, GearCtx, RestApiCapability};
use tracing::info;

use crate::api::rest::routes;
use crate::config::TaskEngineConfig;
use crate::domain::authz::Authorizer;
use crate::domain::catalog::Catalog;
use crate::domain::local_client::LocalClient;
use crate::domain::publication::Suppression;
use crate::domain::service::{
    BackgroundService, ClaimService, DbProvider, QueueService, TaskService, WorkService,
};
use crate::domain::signals::Signals;
use crate::infra::catalog::RegistryCatalog;
use crate::infra::leadership::{ClusterPresence, ClusterShardLocks, ShardLeadership};
use crate::infra::publisher::{Events, Publisher};
use crate::infra::readiness::{
    BindPace, ClusterCheck, Readiness, ReadinessCheck, Stage, bind_with_retry,
};
use crate::infra::storage::background_store::SqlBackgroundStore;
use crate::infra::storage::claim_store::SqlClaimStore;
use crate::infra::storage::queue_store::SqlQueueStore;
use crate::infra::storage::task_store::SqlTaskStore;
use crate::infra::storage::work_store::SqlWorkStore;

/// What the gear holds after `init`.
#[doc(hidden)]
#[allow(dead_code, reason = "the services of the next features read it")]
pub struct State {
    /// The validated configuration.
    pub(crate) config: Arc<TaskEngineConfig>,
    /// The wake-ups of parked claims on this node.
    pub(crate) signals: Arc<Signals>,
    /// The shared admission permits of this node.
    pub(crate) gate: Arc<crate::domain::gate::Gate>,
    /// Where the clients of the other gears are found.
    pub(crate) hub: Arc<toolkit::client_hub::ClientHub>,
    /// The database of the gear.
    pub(crate) db: Arc<DbProvider>,
    /// Task types, queues and entry types.
    pub(crate) catalog: Arc<dyn Catalog>,
    /// Decisions of the platform's policy decision point.
    pub(crate) authorizer: Authorizer,
    /// Creating and reading tasks.
    pub(crate) tasks: Arc<TaskService<SqlTaskStore>>,
    /// Giving queued tasks to workers.
    pub(crate) claims: Arc<ClaimService<SqlClaimStore>>,
    /// What workers do with the tasks they hold.
    pub(crate) work: Arc<WorkService<SqlWorkStore>>,
    /// Queues as operators see them.
    pub(crate) queues: Arc<QueueService<SqlQueueStore>>,
    /// Timers, lost workers and missed deadlines.
    pub(crate) background: Arc<BackgroundService<SqlBackgroundStore>>,
}

/// The Task Engine gear.
///
/// It provides [`TaskEngineApi`]. A gear in the same process gets the local
/// client. With `transport: rest` under
/// `gears.task-engine.clients.provides.task_engine_api` the process gets the
/// REST client instead, and a gear in another process that declares
/// `#[toolkit::consumes]` finds the engine through the directory.
#[toolkit::provides(
    contract = task_engine_sdk::TaskEngineApi,
    local = self.local_client,
    transports = [local, rest],
)]
///
/// The Types Registry and the policy decision point may run in other
/// processes: the engine gets their local clients when they are beside it,
/// and REST clients when they are not.
#[toolkit::consumes(contract = types_registry_sdk::TypesRegistryApi, from = "types-registry")]
#[toolkit::consumes(contract = authz_resolver_sdk::AuthZResolverApi, from = "authz-resolver")]
#[toolkit::gear(
    name = "task-engine",
    capabilities = [db, rest, stateful],
    lifecycle(entry = "serve", stop_timeout = "30s", await_ready),
    gts_publication(crates = [crate], entities = Self::gts_entities)
)]
#[derive(Default)]
pub struct TaskEngine {
    state: OnceLock<Arc<State>>,
    publishing: OnceLock<Publishing>,
    /// Where the start of this node stands, for the readiness probe.
    readiness: Arc<Readiness>,
}

/// What `serve` needs to bind the producer of task events. It is bound
/// there and not in `init`, because the Event Broker may be initialized
/// after this gear.
struct Publishing {
    publisher: Arc<Publisher>,
    hub: Arc<toolkit::client_hub::ClientHub>,
    db: toolkit_db::Db,
}

impl TaskEngine {
    /// The engine as gears of this process call it. `#[toolkit::provides]`
    /// asks for it when the wiring is local.
    fn local_client(
        &self,
        _ctx: &GearCtx,
        _policies: Arc<toolkit_contract::policy::PolicyStack>,
    ) -> anyhow::Result<Arc<dyn TaskEngineApi>> {
        let state = self.state.get().ok_or_else(|| {
            anyhow::anyhow!("{}: the client is asked for before init", Self::MODULE_NAME)
        })?;
        Ok(Arc::new(LocalClient::new(
            Arc::clone(&state.tasks),
            Arc::clone(&state.claims),
            Arc::clone(&state.work),
            Arc::clone(&state.queues),
        )))
    }

    /// The validated configuration, once the gear is initialized.
    #[must_use]
    pub fn config(&self) -> Option<&TaskEngineConfig> {
        self.state.get().map(|state| state.config.as_ref())
    }

    /// The engine's own GTS documents, published by the runtime and admitted
    /// by the Types Registry before any gear's `init`.
    fn gts_entities(
        inputs: &toolkit::gts_publication::GtsPublicationInputs<'_>,
    ) -> anyhow::Result<Vec<(types_registry_sdk::GtsId, serde_json::Value)>> {
        let config: TaskEngineConfig = inputs.config_or_default()?;
        let mut entities = crate::infra::gts::publication_entities()?;
        if config.event_producer.enabled {
            entities.extend(crate::infra::gts::event_publication_entities()?);
        }
        Ok(entities)
    }

    /// Runs the background work until the gear is stopped.
    pub(crate) async fn serve(
        self: Arc<Self>,
        cancel: tokio_util::sync::CancellationToken,
        ready: toolkit::lifecycle::ReadySignal,
    ) -> anyhow::Result<()> {
        let state =
            self.state.get().cloned().ok_or_else(|| {
                anyhow::anyhow!("{}: serve invoked before init", Self::MODULE_NAME)
            })?;
        // The clock is kept right from the first moment and until the
        // stop, whatever becomes of the rest: the node answers calls
        // (heartbeats among them) also while the producer is not bound,
        // and when it never is.
        let (served, ()) = tokio::join!(
            self.work(&state, cancel.clone(), ready),
            state.background.keep_clock(&cancel)
        );
        served
    }

    /// Binds the producer of task events, then runs the background work
    /// until the gear is stopped.
    async fn work(
        &self,
        state: &State,
        cancel: tokio_util::sync::CancellationToken,
        ready: toolkit::lifecycle::ReadySignal,
    ) -> anyhow::Result<()> {
        // Task events are published from here on. Until the producer is
        // bound, a change of a task is refused, so no event is lost; the
        // gear is not `Running` and the node is not ready.
        let producer = self
            .bind_producer(state, &cancel)
            .await
            .inspect_err(Self::say_why_not_bound)?;
        if !cancel.is_cancelled() {
            self.started(state, ready);
        }
        // The background work runs until the gear is asked to stop. Claims
        // stop at the same moment, so the node hands out nothing it could
        // not keep alive; heartbeats and completions are served until the
        // server closes its listener.
        Self::run_until_stopped(state, cancel).await;
        self.readiness.set(Stage::Stopped);
        if let Some(producer) = producer {
            producer.stop().await;
        }
        tracing::info!("task-engine background work stopped");
        Ok(())
    }

    /// The runtime logs only the last link of an error that ends the
    /// lifecycle entry, and it cannot fail the start from there. So the
    /// whole error is logged here; the readiness probe keeps the node out
    /// of the traffic.
    fn say_why_not_bound(error: &anyhow::Error) {
        tracing::error!(
            error = %format!("{error:#}"),
            "task-engine cannot publish task events: tasks cannot be changed and \
             no background work runs on this node"
        );
    }

    /// The node works from here on: the gear is `Running` and the
    /// readiness probe says ready.
    fn started(&self, state: &State, ready: toolkit::lifecycle::ReadySignal) {
        self.readiness.set(Stage::Ready);
        ready.notify();
        tracing::info!(
            bg_shards = state.config.bg_shards,
            interval_ms = state.config.lease_scan_interval_ms,
            "task-engine background work started"
        );
    }

    /// The background work, the stop of claims and the relay of ready
    /// signals, until `cancel`.
    async fn run_until_stopped(state: &State, cancel: tokio_util::sync::CancellationToken) {
        let relay = Self::relay_ready_signals(state, &cancel);
        let claims = Arc::clone(&state.claims);
        let stop = cancel.clone();
        let stop_claims = tokio::spawn(async move {
            stop.cancelled().await;
            claims.stop_taking_claims();
        });
        // Progress reports that wait in memory are written on their
        // interval, and once more when the gear stops.
        let work = Arc::clone(&state.work);
        let flush_cancel = cancel.clone();
        let progress_flush =
            tokio::spawn(async move { work.run_progress_flush(flush_cancel).await });
        state.background.run(cancel).await;
        stop_claims.await.ok();
        progress_flush.await.ok();
        relay.await.ok();
    }

    /// Ready signals go to the other nodes through the cluster gear. A host
    /// without it runs: parked claims then find the work of the other nodes
    /// on their timer.
    fn relay_ready_signals(
        state: &State,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(crate::infra::ready_relay::serve_or_say_why(
            Arc::clone(&state.hub),
            Arc::clone(&state.signals),
            state.config.cross_node_signals.clone(),
            cancel.clone(),
        ))
    }

    /// Binds the producer of task events, when publishing is enabled.
    ///
    /// The broker learns the topic and the event types of the engine from
    /// the Types Registry a moment after they are published, so a refusal
    /// that may pass is tried again until the gear is stopped
    /// ([`bind_with_retry`]). Until the producer is bound, a change of a
    /// task is answered `503`.
    ///
    /// A broker in this process is looked for here and not in `init` or
    /// `post_init`: it puts its client into the hub when its routes are
    /// registered, which is after both. A broker in another process is
    /// named by the configuration (`event_producer.broker`).
    async fn bind_producer(
        &self,
        state: &State,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<Option<event_broker_sdk::OutboxProducerHandle>> {
        let Some(publishing) = self.publishing.get() else {
            return Ok(None);
        };
        let broker = match &state.config.event_producer.broker {
            Some(remote) => crate::infra::remote_broker::connect(remote),
            None => publishing
                .hub
                .get::<dyn event_broker_sdk::EventBrokerApi>()
                .map_err(|e| {
                    anyhow::anyhow!(
                        "task-engine: event_producer.enabled needs the Event Broker in this \
                         process, or `event_producer.broker`: {e}"
                    )
                }),
        }
        .inspect_err(|_| self.readiness.set(Stage::NoBroker))?;
        let bind = || {
            publishing.publisher.bind(
                Arc::clone(&broker),
                publishing.db.clone(),
                &state.config.event_producer,
            )
        };
        let bound = bind_with_retry(bind, &self.readiness, cancel, BindPace::default()).await?;
        if bound.is_some() {
            info!("task-engine publishes task events to the Event Broker");
        }
        Ok(bound)
    }

    /// The gear's state, once it is initialized.
    #[allow(dead_code, reason = "the services of the next features read it")]
    pub(crate) fn state(&self) -> Option<&Arc<State>> {
        self.state.get()
    }
}

#[async_trait]
impl Gear for TaskEngine {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let config: TaskEngineConfig = ctx.config_expanded_or_default()?;
        config.validate()?;
        if config.queue_holds.operator_tenant_ids.is_empty() {
            // Not a fault: the default. An operator that gets `403` on a
            // hold finds the cause here.
            tracing::info!(
                "no operator tenant is configured (queue_holds.operator_tenant_ids): \
                 nobody may hold or release a queue"
            );
        }
        let config = Arc::new(config);
        let database = ctx.db_required()?.db();
        let db = Arc::new(DbProvider::new(database.clone()));
        // One clock for every service of the node: the clock of the
        // node, corrected by the clock of the database.
        let clock = Arc::new(crate::domain::clock::Clock::node());
        // The background shards spread over the instances that share a
        // cluster; without one each instance works on every shard.
        let leadership = Arc::new(
            ShardLeadership::new(ClusterShardLocks::new(ctx.client_hub()))
                .with_presence(Arc::new(ClusterPresence::new(ctx.client_hub()))),
        );
        // The engine publishes types, so the framework gives it the client of
        // the registry before `init`, wherever the registry runs.
        let registry = ctx
            .client_hub()
            .get::<dyn types_registry_sdk::TypesRegistryApi>()
            .map_err(|e| anyhow::anyhow!("task-engine needs the types registry: {e}"))?;
        // The client of the decision point is there only after `init`, when
        // it runs in another process.
        let hub = ctx.client_hub();
        let authorizer =
            Authorizer::over(PolicyEnforcer::from_hub(Arc::clone(&hub))).wired_when(move || {
                hub.get::<dyn authz_resolver_sdk::AuthZResolverApi>()
                    .is_ok()
            });
        let catalog: Arc<dyn Catalog> =
            Arc::new(RegistryCatalog::new(registry, config.trust_limits.clone()));
        info!(
            bg_shards = config.bg_shards,
            ring_slots = config.retention.ring.ring_slots,
            bucket_days = config.retention.ring.bucket_days,
            "task-engine configuration loaded"
        );
        let events = if config.event_producer.enabled {
            let suppression = Suppression::of(&config.event_producer.suppressed_event_types)
                .map_err(|problem| {
                    anyhow::anyhow!("event_producer.suppressed_event_types: {problem}")
                })?;
            if !suppression.is_empty() {
                info!(types = ?suppression.type_ids(), "task-engine does not publish these event types");
            }
            let publisher = Arc::new(Publisher::suppressing(suppression));
            self.publishing
                .set(Publishing {
                    publisher: Arc::clone(&publisher),
                    hub: ctx.client_hub(),
                    db: database,
                })
                .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
            Events::to(publisher)
        } else {
            Events::none()
        }
        .with_clock(Arc::clone(&clock));
        let signals = Arc::new(Signals::new());
        let store = Arc::new(SqlTaskStore::with_events(&config, events.clone()));
        let progress = Arc::new(crate::domain::progress::ProgressCache::default());
        let tasks = Arc::new(
            TaskService::new(
                Arc::clone(&db),
                store,
                Arc::clone(&catalog),
                authorizer.clone(),
                Arc::clone(&config),
                Arc::clone(&signals),
                Arc::clone(&progress),
            )
            .with_clock(Arc::clone(&clock)),
        );
        let gate = Arc::new(crate::domain::gate::Gate::new(&config.admission));
        let claims = Arc::new(
            ClaimService::new(
                Arc::clone(&db),
                Arc::new(SqlClaimStore::with_events(&config, events.clone())),
                Arc::clone(&catalog),
                authorizer.clone(),
                Arc::clone(&config),
                Arc::clone(&signals),
            )
            .with_gate(Arc::clone(&gate))
            .with_clock(Arc::clone(&clock)),
        );
        let work = Arc::new(
            WorkService::new(
                Arc::clone(&db),
                Arc::new(SqlWorkStore::with_events(&config, events.clone())),
                Arc::clone(&catalog),
                authorizer.clone(),
                Arc::clone(&config),
                Arc::clone(&signals),
                Arc::clone(&progress),
            )
            .with_clock(Arc::clone(&clock)),
        );
        let queues = Arc::new(
            QueueService::new(
                Arc::clone(&db),
                Arc::new(SqlQueueStore::with_events(&config, events.clone())),
                Arc::clone(&catalog),
                authorizer.clone(),
                Arc::clone(&config),
                Arc::clone(&signals),
            )
            .with_clock(Arc::clone(&clock)),
        );
        let background = Arc::new(
            BackgroundService::new(
                Arc::clone(&db),
                Arc::new(SqlBackgroundStore::with_events(&config, events)),
                leadership,
                Arc::clone(&config),
                Arc::clone(&signals),
            )
            .with_clock(clock),
        );
        // Before the node serves a request: a lease it writes must end
        // for the other nodes when it ends for this one.
        background.sync_clock_at_start().await;
        self.state
            .set(Arc::new(State {
                config,
                signals,
                gate,
                hub: ctx.client_hub(),
                db,
                catalog,
                authorizer,
                tasks,
                claims,
                work,
                queues,
                background,
            }))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
        // Gears call the engine through the SDK trait: in this process or,
        // by the wiring of the deployment, over REST.
        self.wire_task_engine_api(ctx).await?;
        Ok(())
    }
}

impl RestApiCapability for TaskEngine {
    /// Not ready until the background work runs: with event publishing
    /// on, that is when the producer of task events is bound.
    fn healthcheck(&self, ctx: &GearCtx) -> Option<Arc<dyn toolkit::Healthcheck>> {
        let check = ReadinessCheck::new(Arc::clone(&self.readiness));
        let cluster = ClusterCheck::new(ctx.client_hub());
        Some(Arc::new(check.with_cluster(Arc::new(cluster))))
    }

    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: axum::Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<axum::Router> {
        let state = self
            .state
            .get()
            .ok_or_else(|| anyhow::anyhow!("{} gear is not initialized", Self::MODULE_NAME))?;
        Ok(routes::register_routes(router, openapi, Arc::clone(state)))
    }
}

impl DatabaseCapability for TaskEngine {
    fn migrations(&self) -> Vec<Box<dyn MigrationTrait>> {
        crate::infra::storage::migrations::all()
    }
}
