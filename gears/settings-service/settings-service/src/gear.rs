//! The gear scaffold and its initialization.
//!
//! The gear's GTS declarations (the setting-type base, the resource types, the
//! value-type catalogue and the permission catalogue) are published by the
//! runtime through `gts_publication(...)` and admitted before any `init`.
//! `init` validates the deployment configuration fail-closed, acquires the
//! database, builds every service, and registers `SettingsReaderClient`,
//! `SettingsContributionClient` and `SettingsActivationClient` into `ClientHub`
//! for the gears that consume them. No `@cpt-dod` marker for
//! `dod-gear-foundation-gear-scaffold` yet: that definition of done also asks
//! for the effective value, change set and event schemas, which are not
//! published yet, and for the category seed at init. Category, declaration and
//! value are published as authorization-label stubs, which register the
//! identifier and constrain nothing; that is deliberate. The marker lands with
//! the tick.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use sea_orm_migration::MigrationTrait;
use tokio_util::sync::CancellationToken;
use toolkit::api::OpenApiRegistry;
use toolkit::lifecycle::ReadySignal;
use toolkit::{DatabaseCapability, Gear, GearCtx, RestApiCapability};
use toolkit_db::{DbError, legacy::DBProvider};
use tracing::{error, info, warn};
use types_registry_sdk::{PlatformTypesRegistryApi, TypesRegistryClient};

use crate::api::authz::PermissionEnforcer;
use crate::domain::declaration::DeclarationStatus;
use crate::domain::metric_labels::{DeclarationSource, ScopeClass, ScopeKind};
use crate::domain::platform_scope::PlatformScope;
use crate::domain::validation::TypeValidator;
use crate::infra::contribution_client::PublishedSettingsPass;
use crate::infra::process_published_settings::{
    Divergence, ProcessPublishedSettings, PublishedTypeWatch,
};
use crate::infra::published_settings::RegistryPublishedSettings;
use settings_service_sdk::SettingsActivationClient;
use settings_service_sdk::api::{SettingsContributionClient, SettingsReaderClient};
use settings_service_sdk::models::ReconcileResult;

use crate::config::SettingsServiceConfig;
use crate::log_text::LogSafe;

/// The Settings Service gear.
///
/// Holds what initialization resolves, so later phases can hang services off it
/// without changing the startup contract.
///
/// `deps` names only the gears whose clients this service resolves during its
/// **own** init — the types registry and the credential store —
/// because a `deps` entry is an ordering claim that a gear
/// reading settings during *its* init could turn into an unsortable cycle
/// (DESIGN.md §4.9). Everything else is consumed: the authorization resolver is
/// declared below and wired by the runtime's proxy-wiring phase after init, so
/// the enforcer fetches it from the hub on first use; the tenant resolver is
/// fetched the same way (see [`crate::infra::platform_scope`]) — its SDK has no
/// REST projection yet, so it cannot carry a `consumes` declaration until it
/// does, and in the Embedded profile R1 is limited to the two paths coincide.
/// The resolver over the concrete repositories, as the gear and its REST
/// surface share it.
pub type ConcreteResolver = crate::domain::resolution::ValueResolver<
    crate::infra::storage::declaration_repo::DeclarationRepo,
    crate::infra::storage::value_repo::ValueRepo,
    crate::infra::storage::access_repo::AccessRepo,
>;

/// The Activation Outcome Recorder over the concrete repository and audit
/// sink: the server half of the SDK's `report_outcome`.
pub type ConcreteRecorder = crate::domain::activation::ActivationRecorder<
    crate::infra::storage::activation_repo::ActivationRepo,
    crate::infra::storage::audit_store::AuditStore,
>;

/// The subscription service over the concrete repositories: the server half of
/// subscribing to a setting and unsubscribing from it.
pub type ConcreteSubscriptions = crate::infra::subscriptions::SubscriptionService<
    crate::infra::storage::declaration_repo::DeclarationRepo,
    crate::infra::storage::value_repo::ValueRepo,
    crate::infra::storage::access_repo::AccessRepo,
    crate::infra::storage::activation_repo::ActivationRepo,
>;

#[toolkit::consumes(contract = authz_resolver_sdk::AuthZResolverApi, from = "authz-resolver")]
#[toolkit::consumes(contract = authn_resolver_sdk::AuthNResolverApi, from = "authn-resolver")]
#[toolkit::consumes(contract = tenant_resolver_sdk::PlatformTenantResolverApi, from = "tenant-resolver")]
#[toolkit::gear(
    name = "settings-service",
    deps = [types_registry, credstore],
    capabilities = [db, rest, stateful],
    lifecycle(entry = "serve", stop_timeout = "30s", await_ready),
    gts_publication(crates = [crate, settings_service_sdk])
)]
pub struct SettingsService {
    config: OnceLock<Arc<SettingsServiceConfig>>,
    db: OnceLock<Arc<DBProvider<DbError>>>,
    enforcer: OnceLock<Arc<PermissionEnforcer>>,
    names: OnceLock<Arc<crate::infra::actor_names::ActorNameResolver>>,
    security: OnceLock<Arc<dyn crate::domain::ports::SecurityMetrics>>,
    types: OnceLock<Arc<dyn TypesRegistryClient>>,
    validator: OnceLock<Arc<dyn TypeValidator>>,
    categories: OnceLock<
        Arc<
            crate::domain::category::CategoryService<
                crate::infra::storage::category_repo::CategoryRepo,
                crate::infra::storage::audit_store::AuditStore,
            >,
        >,
    >,
    resolver: OnceLock<Arc<ConcreteResolver>>,
    writes: OnceLock<Arc<crate::infra::value_writes::WriteCoordinator>>,
    access: OnceLock<Arc<crate::api::rest::access_handlers::ConcreteAccessService>>,
    hierarchy: OnceLock<Arc<dyn crate::domain::resolution::TenantHierarchy>>,
    declarations: OnceLock<
        Arc<
            crate::domain::declaration::DeclarationService<
                crate::infra::storage::declaration_repo::DeclarationRepo,
            >,
        >,
    >,
    declaration_admin:
        OnceLock<Arc<crate::api::rest::declaration_handlers::ConcreteDeclarationAdmin>>,
    published: OnceLock<Arc<dyn PublishedSettingsPass>>,
    published_watch: OnceLock<Arc<PublishedTypeWatch>>,
    event_broker: OnceLock<Arc<crate::infra::event_broker::EventBrokerClient>>,
    cache: OnceLock<Arc<crate::domain::resolution::EffectiveCache>>,
    subscriptions: OnceLock<Arc<ConcreteSubscriptions>>,
    notifier: OnceLock<Arc<crate::domain::activation::ActivationNotifier>>,
    recorder: OnceLock<Arc<ConcreteRecorder>>,
    notify_metrics: OnceLock<Arc<dyn crate::domain::activation::NotifyMetrics>>,
    activations: OnceLock<Arc<crate::infra::activation_client::ActivationClient>>,
    domain_events: OnceLock<DomainEvents>,
}

impl Default for SettingsService {
    fn default() -> Self {
        Self {
            config: OnceLock::new(),
            db: OnceLock::new(),
            enforcer: OnceLock::new(),
            names: OnceLock::new(),
            security: OnceLock::new(),
            types: OnceLock::new(),
            validator: OnceLock::new(),
            categories: OnceLock::new(),
            resolver: OnceLock::new(),
            writes: OnceLock::new(),
            access: OnceLock::new(),
            hierarchy: OnceLock::new(),
            declarations: OnceLock::new(),
            declaration_admin: OnceLock::new(),
            published: OnceLock::new(),
            published_watch: OnceLock::new(),
            event_broker: OnceLock::new(),
            cache: OnceLock::new(),
            subscriptions: OnceLock::new(),
            notifier: OnceLock::new(),
            recorder: OnceLock::new(),
            notify_metrics: OnceLock::new(),
            activations: OnceLock::new(),
            domain_events: OnceLock::new(),
        }
    }
}

/// How often the managed lifecycle releases the staged secrets nobody claimed.
const SWEEP_TICK: Duration = Duration::from_mins(1);

/// An interval that delays rather than bursts after a missed tick.
fn ticking(period: Duration) -> tokio::time::Interval {
    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

/// How often the managed lifecycle prunes audit records past their retention
/// horizon. A horizon is at least twelve months away, so once a day loses
/// nothing and keeps the pass cheap.
const RETENTION_TICK: Duration = Duration::from_hours(24);

/// How the retention pass takes a backlog: batches of `size`, at most
/// `per_tick` of them a tick, each its own short statement and commit.
#[derive(Debug, Clone, Copy)]
struct PruneBatches {
    size: u64,
    per_tick: u32,
}

/// Ten thousand a batch and a hundred batches a tick: a million records, about
/// seven days' worth at the declared bound of fifty million a year, so a
/// backlog after a long outage clears in days while no statement runs long.
const PRUNE_BATCHES: PruneBatches = PruneBatches {
    size: 10_000,
    per_tick: 100,
};

/// How often the managed lifecycle compares the setting types the registry
/// holds with the ones the gears of this process declare. The declarations
/// themselves are made once, at init, from the gears' own documents; the
/// comparison changes nothing and only reports what differs.
const PUBLISHED_SETTINGS_TICK: Duration = Duration::from_mins(5);

/// The inventory gauges' samples: declarations by `(source, status)` and values
/// by `(scope_class, scope_kind)`, each with its count.
type InventoryCounts = (
    Vec<(DeclarationSource, DeclarationStatus, u64)>,
    Vec<(ScopeClass, ScopeKind, u64)>,
);

/// How often the managed lifecycle refreshes the gauges: the needs-review
/// counts and the two grouped inventory counts (declarations by source and
/// status; values by scope class, one query per scope kind), each bounded by
/// the catalogue size, cheap enough for a minute's resolution on a dashboard.
/// The tick also re-records `settings_service_ready` as a heartbeat.
const REVIEW_TICK: Duration = Duration::from_mins(1);

/// Publishes `settings_service_ready` 0 when the lifecycle future is left by any
/// path: a clean stop, a panic, or the future being dropped.
struct ServiceDownGuard(Arc<dyn crate::domain::ports::LifecycleMetrics>);

impl Drop for ServiceDownGuard {
    fn drop(&mut self) {
        // @cpt-begin:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-13
        self.0.service_up(false);
        // @cpt-end:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-13
    }
}

/// How long the stop waits for the background tasks together — the cache
/// invalidation consumer, the activation delivery loop, the domain event
/// delivery and the activation client's group cleanup, awaited under this one
/// deadline, not one each: the consumer's own cleanup deadline (10 s) and the
/// domain event delivery's last publish and drain (12 s at the longest publish
/// timeout) with room to spare, inside the lifecycle's 30 s `stop_timeout`.
const CONSUMER_STOP_BOUND: Duration = Duration::from_secs(15);

/// The Change Publisher of the gear and, until `serve` starts it, the delivery
/// task of its queue: one queue for every component that raises a domain event.
struct DomainEvents {
    publisher: Arc<crate::infra::domain_events::BrokerChangePublisher>,
    delivery: std::sync::Mutex<Option<crate::infra::domain_events::DomainEventDelivery>>,
}

/// A running background task of the gear — the cache invalidation consumer, the
/// activation delivery loop, the domain event delivery, the activation client's
/// stop: dropping it without
/// joining it (the lifecycle future dropped, an early return) aborts the task,
/// so it never outlives the gear.
struct ConsumerTask {
    name: &'static str,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl ConsumerTask {
    const fn new(name: &'static str, handle: tokio::task::JoinHandle<()>) -> Self {
        Self {
            name,
            handle: Some(handle),
        }
    }
}

impl Drop for ConsumerTask {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

impl SettingsService {
    /// The managed lifecycle: the pending-secret sweep and the needs-review
    /// gauge once a minute, and the audit retention pass once a day, until
    /// cancelled. The only long-running
    /// work this gear owns; everything else is request-driven.
    #[allow(
        clippy::redundant_pub_crate,
        reason = "module-private serve entry-point invoked by the toolkit runtime"
    )]
    pub(crate) async fn serve(
        self: Arc<Self>,
        cancel: CancellationToken,
        ready: ReadySignal,
    ) -> anyhow::Result<()> {
        let writes = self.writes()?;
        let db = self.db()?;
        let retention = Duration::from_hours(u64::from(self.config()?.audit_retention_days) * 24);
        let metrics: Arc<dyn crate::domain::ports::LifecycleMetrics> =
            Arc::new(crate::infra::lifecycle_metrics::OtelLifecycleMetrics::new());
        let watch = self.published_watch()?;
        // Spawned before readiness so an uninitialized gear refuses to start.
        let consuming = self.spawn_consumer(&cancel)?;
        let delivering = self.spawn_delivery(&cancel)?;
        let announcing = self.spawn_domain_events(&cancel)?;
        let subscribing = self.spawn_activation_stop(&cancel)?;
        tokio::join!(
            Self::run_lifecycle(&writes, &db, retention, metrics, ready, &cancel),
            Self::published_types_watched_until_cancelled(watch.as_ref(), &cancel),
        );
        Self::await_tasks(
            vec![consuming, delivering, announcing, subscribing],
            CONSUMER_STOP_BOUND,
        )
        .await;
        Ok(())
    }

    /// The comparison of the registry's setting types with this process's,
    /// repeated until cancelled.
    ///
    /// The first one runs here, as soon as the gear serves — the first tick of
    /// the interval fires at once — and not at init: it decides nothing about
    /// what is declared, and a registry slow to answer would spend the time
    /// the runtime gives this gear to initialize. A comparison in flight is
    /// given up at cancellation for the same reason it is not awaited at
    /// init: nothing waits on what it would have logged.
    async fn published_types_watched_until_cancelled(
        watch: &PublishedTypeWatch,
        cancel: &CancellationToken,
    ) {
        let mut tick = ticking(PUBLISHED_SETTINGS_TICK);
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                _ = tick.tick() => {}
            }
            tokio::select! {
                () = cancel.cancelled() => return,
                () = Self::report_divergences(watch) => {}
            }
        }
    }

    /// Log every setting type the registry holds otherwise than this process
    /// declares it. Never fatal: the registry being away costs one comparison,
    /// and what it holds decides nothing here.
    async fn report_divergences(watch: &PublishedTypeWatch) {
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-8
        let divergences = match watch.divergences().await {
            Ok(divergences) => divergences,
            Err(error) => {
                warn!(
                    error = %LogSafe(&error),
                    "the registry's setting types could not be compared with this process's"
                );
                return;
            }
        };
        for (type_id, divergence) in divergences {
            let what = match divergence {
                Divergence::NotOfThisProcess => {
                    "no gear of this process publishes this setting type; it declares nothing"
                }
                Divergence::Revised => {
                    "the registry holds another revision of this setting type than its gear \
                     authored; the declaration follows the gear's"
                }
                Divergence::Deleted => {
                    "the registry holds this setting type as deleted; the setting stays declared"
                }
            };
            warn!(type_id = %LogSafe(&type_id), "{what}");
        }
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-8
    }

    /// Log what one pass over the published setting types did: its counts
    /// when it changed anything, and every type it refused.
    fn report_published(result: &ReconcileResult) {
        if result.registered + result.updated + result.retired + result.reactivated > 0 {
            info!(
                registered = result.registered,
                updated = result.updated,
                retired = result.retired,
                reactivated = result.reactivated,
                "published setting types reconciled"
            );
        }
        for refused in &result.errors {
            error!(
                key = %LogSafe(&refused.key),
                code = %refused.code,
                reason = %LogSafe(&refused.message),
                "a published setting type makes no declaration"
            );
        }
    }

    /// The lifecycle from the ready signal to the cancellation, over the ports
    /// it reports to.
    async fn run_lifecycle(
        writes: &crate::infra::value_writes::WriteCoordinator,
        db: &DBProvider<DbError>,
        retention: Duration,
        metrics: Arc<dyn crate::domain::ports::LifecycleMetrics>,
        ready: ReadySignal,
        cancel: &CancellationToken,
    ) {
        // @cpt-begin:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-13
        // Up before the signal: the gauge is 1 when the lifecycle starts. The
        // guard publishes 0 on every way out, a panic or an abort of this
        // future included; a clean stop publishes it once, from the guard.
        metrics.service_up(true);
        let _down = ServiceDownGuard(Arc::clone(&metrics));
        // @cpt-end:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-13
        ready.notify();
        info!(
            tick_secs = SWEEP_TICK.as_secs(),
            "pending-secret sweep and audit retention started"
        );
        Self::tick_until_cancelled(writes, db, retention, metrics.as_ref(), cancel).await;
        info!("pending-secret sweep and audit retention stopped");
    }

    /// One refresh of the two inventory gauges, logged and never fatal: the
    /// declarations by source and status, and the values by scope class and
    /// kind, one grouped count each. Every combination is published, zero
    /// included, so an emptied bucket reads zero rather than its last count; a
    /// failed refresh publishes nothing and the gauges keep their last values
    /// until the next tick.
    async fn inventory_once(
        db: &DBProvider<DbError>,
        root: uuid::Uuid,
        metrics: &dyn crate::domain::ports::LifecycleMetrics,
    ) {
        // @cpt-begin:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-14
        match Self::count_inventory(db, root).await {
            Ok((declarations, values)) => {
                for (source, status, count) in declarations {
                    metrics.declarations(source, status, count);
                }
                for (scope_class, scope_kind, count) in values {
                    metrics.values(scope_class, scope_kind, count);
                }
            }
            Err(err) => tracing::warn!(
                err = %LogSafe(&err),
                "inventory gauge refresh failed; retried next tick"
            ),
        }
        // @cpt-end:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-14
    }

    /// Both inventory counts, zero-filled over their finite label sets, or the
    /// failure of either.
    async fn count_inventory(
        db: &DBProvider<DbError>,
        root: uuid::Uuid,
    ) -> Result<InventoryCounts, crate::domain::error::DomainError> {
        use crate::domain::declaration::DeclarationRepository as _;
        use crate::domain::value::ValueRepository as _;
        let conn = db.conn().map_err(|err| {
            crate::domain::error::DomainError::dependency_unavailable(
                "database",
                "open a connection",
                err,
            )
        })?;
        let scope = toolkit_security::AccessScope::allow_all();
        // @cpt-begin:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-14
        let declared = crate::infra::storage::declaration_repo::DeclarationRepo
            .count_by_source_status(&conn, &scope)
            .await?;
        let stored = crate::infra::storage::value_repo::ValueRepo
            .count_by_scope_kind(&conn, &scope, root)
            .await?;
        let mut declarations =
            Vec::with_capacity(DeclarationSource::ALL.len() * DeclarationStatus::ALL.len());
        for source in DeclarationSource::ALL {
            for status in DeclarationStatus::ALL {
                let count = declared
                    .get(&(source.as_str().to_owned(), status.as_str().to_owned()))
                    .copied()
                    .unwrap_or(0);
                declarations.push((*source, *status, count));
            }
        }
        let mut values = Vec::new();
        for class in ScopeClass::ALL {
            for kind in ScopeKind::ALL {
                let count = stored
                    .get(&(class.as_str().to_owned(), kind.as_str()))
                    .copied()
                    .unwrap_or(0);
                values.push((*class, *kind, count));
            }
        }
        // @cpt-end:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-14
        Ok((declarations, values))
    }

    /// Start the replica's cache invalidation consumer beside the retention loop,
    /// under the same token. The broker is looked up inside the task, so a missing
    /// broker never delays or fails the start.
    fn spawn_consumer(&self, cancel: &CancellationToken) -> anyhow::Result<ConsumerTask> {
        // @cpt-begin:cpt-cf-settings-service-flow-replica-coherence-lifecycle:p1:inst-rc-lifecycle-2
        let consumer = crate::infra::cache_invalidation::CacheInvalidationConsumer::new(
            self.event_broker()?,
            self.cache()?,
        )
        .with_metrics(self.notify_metrics()?);
        let cancel = cancel.clone();
        Ok(ConsumerTask::new(
            "cache invalidation consumer",
            tokio::spawn(async move {
                consumer.run(cancel).await;
            }),
        ))
        // @cpt-end:cpt-cf-settings-service-flow-replica-coherence-lifecycle:p1:inst-rc-lifecycle-2
    }

    /// Start the replica's activation delivery loop beside the cache consumer,
    /// under the same token. It owns its tick and looks the broker up on it, so
    /// a missing broker never delays or fails the start.
    fn spawn_delivery(&self, cancel: &CancellationToken) -> anyhow::Result<ConsumerTask> {
        // @cpt-begin:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-6
        let delivery = crate::infra::activation_delivery::ActivationDelivery::new(self.notifier()?);
        let cancel = cancel.clone();
        Ok(ConsumerTask::new(
            "activation delivery loop",
            tokio::spawn(async move {
                delivery.run(cancel).await;
            }),
        ))
        // @cpt-end:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-6
    }

    /// The Change Publisher every domain event goes through: the Event Broker,
    /// best-effort, over the gear's broker client. One for the gear, made at
    /// its first use: every component queues on the same queue, so the events
    /// leave in the order they were raised.
    fn change_publisher(&self) -> anyhow::Result<Arc<dyn crate::domain::ports::ChangePublisher>> {
        let client = self.event_broker()?;
        let events = self.domain_events.get_or_init(|| {
            let (publisher, delivery) =
                crate::infra::domain_events::BrokerChangePublisher::new(client);
            DomainEvents {
                publisher: Arc::new(publisher),
                delivery: std::sync::Mutex::new(Some(delivery)),
            }
        });
        Ok(Arc::clone(&events.publisher) as Arc<dyn crate::domain::ports::ChangePublisher>)
    }

    /// Start the domain event delivery beside the other background tasks, under
    /// the same token: the one task that publishes what the Change Publisher
    /// queued. It looks the broker up at each event, so a missing broker never
    /// delays or fails the start. The queue has one delivery, so a second
    /// start is refused.
    fn spawn_domain_events(&self, cancel: &CancellationToken) -> anyhow::Result<ConsumerTask> {
        self.change_publisher()?;
        let delivery = self
            .domain_events
            .get()
            .and_then(|events| {
                events
                    .delivery
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
            })
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "{} domain event delivery already started",
                    Self::MODULE_NAME
                )
            })?;
        let cancel = cancel.clone();
        Ok(ConsumerTask::new(
            "domain event delivery",
            tokio::spawn(async move {
                delivery.run(cancel).await;
            }),
        ))
    }

    /// Hold the activation client's stop beside the other background tasks: when
    /// the token fires it leaves and deletes the process's consumer groups,
    /// best-effort, within the client's cleanup deadline, so the stop awaits it
    /// with the consumer and the delivery loop under one deadline.
    fn spawn_activation_stop(&self, cancel: &CancellationToken) -> anyhow::Result<ConsumerTask> {
        let client = self.activations()?;
        let cancel = cancel.clone();
        Ok(ConsumerTask::new(
            "activation client",
            tokio::spawn(async move {
                cancel.cancelled().await;
                client.stop().await;
            }),
        ))
    }

    /// The stop waits for the background tasks to leave — the consumer to
    /// leave and delete its group, the delivery loop to finish or abandon its
    /// pass — under **one** deadline, the tasks joined together. Any still
    /// running when `bound` has passed is aborted, so a broker call that never
    /// answers cannot hold the lifecycle past its stop, whichever task is
    /// stalled or whether both are.
    async fn await_tasks(mut tasks: Vec<ConsumerTask>, bound: Duration) {
        let joined = futures_util::future::join_all(tasks.iter_mut().map(Self::join_task));
        if tokio::time::timeout(bound, joined).await.is_err() {
            for task in &mut tasks {
                if let Some(handle) = task.handle.take() {
                    handle.abort();
                    tracing::warn!(
                        bound_secs = bound.as_secs(),
                        task = task.name,
                        "background task outlived the shutdown bound; aborted"
                    );
                }
            }
        }
    }

    /// Join one task; a task joined leaves nothing for its guard to abort.
    async fn join_task(task: &mut ConsumerTask) {
        let Some(handle) = task.handle.as_mut() else {
            return;
        };
        let joined = handle.await;
        task.handle = None;
        if let Err(error) = joined {
            tracing::warn!(%error, task = task.name, "background task ended abnormally");
        }
    }

    /// The periodic passes, until the lifecycle is cancelled.
    async fn tick_until_cancelled(
        writes: &crate::infra::value_writes::WriteCoordinator,
        db: &DBProvider<DbError>,
        retention: Duration,
        metrics: &dyn crate::domain::ports::LifecycleMetrics,
        cancel: &CancellationToken,
    ) {
        let mut interval = ticking(SWEEP_TICK);
        let mut retention_interval = ticking(RETENTION_TICK);
        let mut review_interval = ticking(REVIEW_TICK);
        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                _ = interval.tick() => Self::sweep_once(writes, cancel).await,
                _ = retention_interval.tick() => Self::retention_tick(db, retention, cancel, metrics).await,
                _ = review_interval.tick() => Self::review_tick(writes, db, metrics).await,
            }
        }
    }

    /// The review tick: the needs-review gauge and the inventory gauges, each
    /// refreshed on its own and none fatal to the other.
    async fn review_tick(
        writes: &crate::infra::value_writes::WriteCoordinator,
        db: &DBProvider<DbError>,
        metrics: &dyn crate::domain::ports::LifecycleMetrics,
    ) {
        // @cpt-begin:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-13
        // A heartbeat: a reader of delta temporality keeps exporting the series.
        metrics.service_up(true);
        // @cpt-end:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-13
        Self::review_once(db, metrics).await;
        match writes.writer().resolver().root_tenant().await {
            Ok(root) => Self::inventory_once(db, root, metrics).await,
            Err(err) => tracing::warn!(
                err = %LogSafe(&err),
                "inventory gauge refresh skipped: the root tenant is unknown; retried next tick"
            ),
        }
    }

    /// One refresh of the needs-review gauge, logged and never fatal. Every
    /// source is published, zero included, so a fixed backlog reads zero
    /// rather than its last count; a failed pass leaves the gauge as it was
    /// until the next tick.
    async fn review_once(
        db: &DBProvider<DbError>,
        metrics: &dyn crate::domain::ports::LifecycleMetrics,
    ) {
        match Self::count_needs_review(db).await {
            Ok(counts) => {
                for (source, count) in counts {
                    metrics.needs_review(source, count);
                }
            }
            Err(err) => tracing::warn!(
                err = %LogSafe(&err),
                "needs-review gauge refresh failed; retried next tick"
            ),
        }
    }

    /// The flagged overrides per declaration source, across every tenant.
    async fn count_needs_review(
        db: &DBProvider<DbError>,
    ) -> Result<Vec<(DeclarationSource, u64)>, crate::domain::error::DomainError> {
        use crate::domain::value::ValueRepository as _;
        let conn = db.conn().map_err(|err| {
            crate::domain::error::DomainError::dependency_unavailable(
                "database",
                "open a connection",
                err,
            )
        })?;
        let scope = toolkit_security::AccessScope::allow_all();
        let mut counts = Vec::with_capacity(DeclarationSource::ALL.len());
        for source in DeclarationSource::ALL {
            let count = crate::infra::storage::value_repo::ValueRepo
                .count_flagged(&conn, &scope, source.as_str())
                .await?;
            counts.push((*source, count));
        }
        Ok(counts)
    }

    /// The daily tick: one retention pass against the clock now.
    async fn retention_tick(
        db: &DBProvider<DbError>,
        retention: Duration,
        cancel: &CancellationToken,
        metrics: &dyn crate::domain::ports::LifecycleMetrics,
    ) {
        Self::prune_once(
            db,
            retention,
            time::OffsetDateTime::now_utc(),
            PRUNE_BATCHES,
            cancel,
            metrics,
        )
        .await;
    }

    /// One audit retention pass, logged and never fatal: records past their
    /// horizon leave — an explicit `retain_until`, or `occurred_at` plus the
    /// configured default — batch by batch, until a batch comes back short,
    /// the tick's cap is reached or the lifecycle is stopped. What the pass
    /// did not reach, or a failed batch left, waits for the next tick; what
    /// earlier batches deleted stays deleted. Returns how many records went.
    async fn prune_once(
        db: &DBProvider<DbError>,
        default_retention: Duration,
        now: time::OffsetDateTime,
        batches: PruneBatches,
        cancel: &CancellationToken,
        metrics: &dyn crate::domain::ports::LifecycleMetrics,
    ) -> u64 {
        let (pruned, failure) = Self::prune(db, default_retention, now, batches, cancel).await;
        // Reported whatever happened: a failed pass and one with nothing to
        // prune both return zero, and only this tells them apart.
        metrics.retention_pass(
            if failure.is_some() {
                crate::domain::metric_labels::RetentionResult::Failed
            } else {
                crate::domain::metric_labels::RetentionResult::Ok
            },
            pruned,
        );
        if pruned > 0 {
            info!(pruned, "audit records past their retention horizon pruned");
        }
        if let Some(err) = failure {
            tracing::warn!(
                pruned,
                err = %LogSafe(&err),
                "audit retention pass failed; the rest is retried next tick"
            );
        }
        pruned
    }

    /// One pass of the sweep, logged and never fatal: what it could not
    /// release waits for the next tick.
    async fn sweep_once(
        writes: &crate::infra::value_writes::WriteCoordinator,
        cancel: &CancellationToken,
    ) {
        // @cpt-begin:cpt-cf-settings-service-flow-secret-values-stage:p1:inst-sv-stage-9
        match writes
            .sweep_expired(crate::infra::value_writes::SWEEP_LIMIT, cancel)
            .await
        {
            Ok(0) => {}
            Ok(released) => info!(released, "expired staged secrets released"),
            Err(err) => tracing::warn!(
                err = %LogSafe(&err),
                "pending-secret sweep failed; retried next tick"
            ),
        }
        // @cpt-end:cpt-cf-settings-service-flow-secret-values-stage:p1:inst-sv-stage-9
    }

    /// The retention pass itself: how many records it pruned, and the failure
    /// that stopped it early, for the caller to log.
    async fn prune(
        db: &DBProvider<DbError>,
        default_retention: Duration,
        now: time::OffsetDateTime,
        batches: PruneBatches,
        cancel: &CancellationToken,
    ) -> (u64, Option<crate::domain::error::DomainError>) {
        let Ok(retention) = time::Duration::try_from(default_retention) else {
            return (
                0,
                Some(crate::domain::error::DomainError::Internal {
                    diagnostic: "the audit retention does not fit a timestamp span".to_owned(),
                }),
            );
        };
        let conn = match db.conn() {
            Ok(conn) => conn,
            Err(err) => {
                return (
                    0,
                    Some(crate::domain::error::DomainError::dependency_unavailable(
                        "database",
                        "open a connection",
                        err,
                    )),
                );
            }
        };
        let scope = toolkit_security::AccessScope::allow_all();
        // The configured retention first, where the trigger reads it: the
        // database then refuses deleting anything younger by any path, and a
        // write that fails fails the pass, which the pass metric reports.
        let days =
            u32::try_from(default_retention.as_secs().div_euclid(86_400)).unwrap_or(u32::MAX);
        if let Err(err) =
            crate::infra::storage::audit_store::AuditStore::record_retention(&conn, &scope, days)
                .await
        {
            return (0, Some(err));
        }
        let mut pruned = 0;
        for _ in 0..batches.per_tick {
            if cancel.is_cancelled() {
                break;
            }
            match crate::infra::storage::audit_store::AuditStore::prune_expired(
                &conn,
                &scope,
                now,
                retention,
                batches.size,
            )
            .await
            {
                Ok(batch) => {
                    pruned += batch;
                    if batch < batches.size {
                        break;
                    }
                }
                Err(err) => return (pruned, Some(err)),
            }
        }
        (pruned, None)
    }

    /// The bootstrap configuration, once initialization has run.
    ///
    /// # Errors
    /// Returns an error when called before [`Gear::init`].
    pub fn config(&self) -> anyhow::Result<Arc<SettingsServiceConfig>> {
        self.config
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("{} gear not initialized", Self::MODULE_NAME))
    }

    /// The database handle, once initialization has run.
    ///
    /// # Errors
    /// Returns an error when called before [`Gear::init`].
    pub fn db(&self) -> anyhow::Result<Arc<DBProvider<DbError>>> {
        self.db
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("{} gear not initialized", Self::MODULE_NAME))
    }

    /// The authorization enforcement point, once initialization has run.
    ///
    /// Every handler obtains its `AccessScope` through this rather than
    /// consulting the decision point directly, so the fail-closed projection in
    /// [`crate::api::authz`] cannot be bypassed by a handler that forgets it.
    /// The enforcer itself resolves the decision point lazily from the hub: the
    /// resolver is a consumed client, wired after init (DESIGN.md §4.9), and a
    /// decision it cannot obtain is a denial, not an allow.
    ///
    /// # Errors
    /// Returns an error when called before [`Gear::init`].
    pub fn enforcer(&self) -> anyhow::Result<Arc<PermissionEnforcer>> {
        self.enforcer
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("{} gear not initialized", Self::MODULE_NAME))
    }

    /// The actor name resolver, once initialization has run.
    ///
    /// # Errors
    /// Returns an error when called before [`Gear::init`].
    pub fn names(&self) -> anyhow::Result<Arc<crate::infra::actor_names::ActorNameResolver>> {
        self.names
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("{} gear not initialized", Self::MODULE_NAME))
    }

    /// The security metrics port, once initialization has run.
    ///
    /// # Errors
    /// Returns an error when called before [`Gear::init`].
    pub fn security(&self) -> anyhow::Result<Arc<dyn crate::domain::ports::SecurityMetrics>> {
        self.security
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("{} gear not initialized", Self::MODULE_NAME))
    }

    /// The GTS types registry, once initialization has run.
    ///
    /// A declaration's value type lives in the registry, not here: the read
    /// surface resolves its trait set for rendering, and declaration creation
    /// checks the type is a real catalogue entry. `has_secret_trait` is
    /// denormalised onto the row for masking precisely so that hot path does
    /// *not* come back through this client.
    ///
    /// # Errors
    /// Returns an error when called before [`Gear::init`].
    pub fn types(&self) -> anyhow::Result<Arc<dyn TypesRegistryClient>> {
        self.types
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("{} gear not initialized", Self::MODULE_NAME))
    }
    /// Build the Event Broker client. The broker is neither depended on nor
    /// resolved here: the client looks it up at first use and init never waits
    /// on it.
    fn bind_event_broker(
        &self,
        ctx: &GearCtx,
        platform_scope: &Arc<dyn PlatformScope>,
    ) -> anyhow::Result<()> {
        let publish_timeout = Duration::from_secs(self.config()?.publish_timeout_seconds);
        self.event_broker
            .set(Arc::new(
                crate::infra::event_broker::EventBrokerClient::new(
                    ctx.client_hub(),
                    Arc::clone(platform_scope),
                    publish_timeout,
                    ctx.instance_id(),
                ),
            ))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))
    }

    /// The Event Broker client, once initialization has run. Nothing is
    /// resolved at init: the broker is looked up when first needed.
    ///
    /// # Errors
    /// When the gear has not been initialized.
    pub fn event_broker(
        &self,
    ) -> anyhow::Result<Arc<crate::infra::event_broker::EventBrokerClient>> {
        self.event_broker
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("{} gear not initialized", Self::MODULE_NAME))
    }

    /// The replica's effective-value cache, once initialization has run.
    fn cache(&self) -> anyhow::Result<Arc<crate::domain::resolution::EffectiveCache>> {
        self.cache
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("{} gear not initialized", Self::MODULE_NAME))
    }

    /// The Type Validator, once initialization has run.
    ///
    /// Generic over any GTS type id; for a setting the id passed is the
    /// declaration's `value_type_id`. Every rule it enforces is hard, and a type
    /// it cannot resolve is a rejection rather than a vacuous pass.
    ///
    /// # Errors
    /// Returns an error when called before [`Gear::init`].
    pub fn validator(&self) -> anyhow::Result<Arc<dyn TypeValidator>> {
        self.validator
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("{} gear not initialized", Self::MODULE_NAME))
    }

    /// The pass over the settings declared by their own published types,
    /// once initialization has run.
    ///
    /// # Errors
    /// Returns an error when called before [`Gear::init`].
    pub fn published(&self) -> anyhow::Result<Arc<dyn PublishedSettingsPass>> {
        self.published
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("{} gear not initialized", Self::MODULE_NAME))
    }

    /// The comparison of the registry's setting types with this process's,
    /// once initialization has run.
    ///
    /// # Errors
    /// Returns an error when called before [`Gear::init`].
    pub fn published_watch(&self) -> anyhow::Result<Arc<PublishedTypeWatch>> {
        self.published_watch
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("{} gear not initialized", Self::MODULE_NAME))
    }

    /// The Value Resolver, once initialized.
    ///
    /// # Errors
    /// If called before `init` completed.
    pub fn resolver(&self) -> anyhow::Result<Arc<ConcreteResolver>> {
        self.resolver
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("{} resolver not initialized", Self::MODULE_NAME))
    }

    /// The write coordinator, once initialized.
    ///
    /// # Errors
    /// If called before `init` completed.
    pub fn writes(&self) -> anyhow::Result<Arc<crate::infra::value_writes::WriteCoordinator>> {
        self.writes
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("{} writes not initialized", Self::MODULE_NAME))
    }

    /// The tenant access service, once initialized.
    ///
    /// # Errors
    /// If called before `init` completed.
    pub fn access(
        &self,
    ) -> anyhow::Result<Arc<crate::api::rest::access_handlers::ConcreteAccessService>> {
        self.access
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("{} access not initialized", Self::MODULE_NAME))
    }

    /// The subscription service — registering and unsubscribing a subscription under
    /// the key's mutation lock — once initialized.
    ///
    /// # Errors
    /// If called before `init` completed.
    pub fn subscriptions(&self) -> anyhow::Result<Arc<ConcreteSubscriptions>> {
        self.subscriptions
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("{} subscriptions not initialized", Self::MODULE_NAME))
    }

    /// The Activation Outcome Recorder — the server half of the SDK's
    /// `report_outcome` — once initialized.
    ///
    /// # Errors
    /// If called before `init` completed.
    pub fn recorder(&self) -> anyhow::Result<Arc<ConcreteRecorder>> {
        self.recorder
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("{} recorder not initialized", Self::MODULE_NAME))
    }

    /// The in-process activation client — the consumer SDK's `subscribe`,
    /// `unsubscribe()` and `report_outcome` — once initialized.
    ///
    /// # Errors
    /// If called before `init` completed.
    pub fn activations(
        &self,
    ) -> anyhow::Result<Arc<crate::infra::activation_client::ActivationClient>> {
        self.activations
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("{} activations not initialized", Self::MODULE_NAME))
    }

    /// The notification half of the Activation Publisher, once initialized.
    fn notifier(&self) -> anyhow::Result<Arc<crate::domain::activation::ActivationNotifier>> {
        self.notifier
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("{} notifier not initialized", Self::MODULE_NAME))
    }

    /// The notification instruments, once initialized.
    fn notify_metrics(&self) -> anyhow::Result<Arc<dyn crate::domain::activation::NotifyMetrics>> {
        self.notify_metrics
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("{} metrics not initialized", Self::MODULE_NAME))
    }

    /// Consumer activation, delivery half: the notifier — the end-of-request
    /// notifications and the delivery loop's pass over the awaiting states —
    /// and the Recorder that settles them against the consumer's report.
    ///
    /// Neither resolves the broker here nor waits for it, and the broker is
    /// never in the gear's `deps`: the delivery loop looks it up on its own
    /// tick.
    fn bind_notifications(
        &self,
        config: &SettingsServiceConfig,
        audit: &crate::infra::storage::audit_store::AuditStore,
        hierarchy: &Arc<dyn crate::domain::resolution::TenantHierarchy>,
    ) -> anyhow::Result<Arc<crate::domain::activation::ActivationNotifier>> {
        // @cpt-begin:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-5
        let metrics: Arc<dyn crate::domain::activation::NotifyMetrics> =
            Arc::new(crate::infra::activation_metrics::OtelNotifyMetrics::new());
        let notifier = Arc::new(
            crate::domain::activation::ActivationNotifier::new(
                Arc::new(
                    crate::infra::storage::notification_store::DbNotificationStore::new(
                        self.db()?,
                        audit.clone(),
                    ),
                ),
                self.event_broker()?,
                Arc::new(crate::infra::mutation_lock::DeliveryScanLock::new(
                    self.db()?,
                )),
                Arc::clone(&metrics),
                Duration::from_secs(config.redeliver_interval_seconds),
            )
            .with_report_timeout(Duration::from_secs(
                config.activation_report_timeout_seconds,
            )),
        );
        // @cpt-end:cpt-cf-settings-service-flow-consumer-activation-lifecycle:p1:inst-ca-lifecycle-5
        let recorder = Arc::new(
            crate::domain::activation::ActivationRecorder::new(
                self.db()?,
                crate::infra::storage::activation_repo::ActivationRepo,
                audit.clone(),
                Arc::clone(&metrics),
            )
            .with_hierarchy(Arc::clone(hierarchy)),
        );
        self.notify_metrics
            .set(metrics)
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
        self.notifier
            .set(Arc::clone(&notifier))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
        self.recorder
            .set(recorder)
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
        Ok(notifier)
    }

    /// The consumer SDK, in process: the `SettingsActivationClient` beside the
    /// reader in the `ClientHub`. Over the subscription service and the Recorder,
    /// the reader its fresh re-reads go through, and the hub the Event Broker is
    /// looked up in when a handle first needs it — never here, and never waited
    /// for.
    fn bind_activation_client(
        &self,
        ctx: &GearCtx,
        reader: Arc<dyn SettingsReaderClient>,
    ) -> anyhow::Result<()> {
        let client = Arc::new(crate::infra::activation_client::ActivationClient::new(
            crate::infra::activation_client::ConsumerDeps {
                backend: Arc::new(crate::infra::activation_client::ServiceBackend::new(
                    self.subscriptions()?,
                    self.recorder()?,
                )),
                reader,
                metrics: self.notify_metrics()?,
                hub: ctx.client_hub(),
                timing: crate::infra::activation_client::ClientTiming::standard(),
                // Every subscribing gear of the process shares this identity.
                identity: settings_service_sdk::InstanceIdentity::process().clone(),
            },
        ));
        self.activations
            .set(Arc::clone(&client))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
        ctx.client_hub()
            .register::<dyn SettingsActivationClient>(client);
        Ok(())
    }

    /// Tenant access restrictions: set, clear, read and list, each mutation in
    /// its own transaction with its record, evicting the restricted subtree, and
    /// under the setting key's mutation lock.
    fn bind_access(
        &self,
        hierarchy: &Arc<dyn crate::domain::resolution::TenantHierarchy>,
        platform_scope: &Arc<dyn PlatformScope>,
        cache: &Arc<crate::domain::resolution::EffectiveCache>,
        locks: &Arc<dyn crate::domain::activation::KeyLocks>,
        audit: &crate::infra::storage::audit_store::AuditStore,
    ) -> anyhow::Result<()> {
        self.access
            .set(Arc::new(
                crate::domain::access::AccessService::new(
                    crate::infra::storage::declaration_repo::DeclarationRepo,
                    crate::infra::storage::access_repo::AccessRepo,
                    audit.clone(),
                    Arc::clone(hierarchy),
                    Arc::clone(platform_scope),
                    Arc::clone(cache),
                )
                .with_locks(Arc::clone(locks)),
            ))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))
    }

    /// The key's mutation lock: one named advisory lock per setting key, taken by
    /// every value change, restriction change, registration and unsubscribe of the
    /// key, within `mutation_lock_wait_seconds`. The budget, the delivery
    /// loop's interval and the report timeout are checked first: a value out
    /// of its bounds fails init rather than serving on a guess.
    ///
    /// On the single-process `SQLite` profile the lock markers a crash may have
    /// left are removed here, before anything takes a lock; in every other
    /// profile none is, since a marker there is a live holder's.
    async fn bind_locks(
        &self,
        config: &SettingsServiceConfig,
    ) -> anyhow::Result<Arc<dyn crate::domain::activation::KeyLocks>> {
        if let Err(reason) = config.check_mutation_lock_wait() {
            anyhow::bail!("{}: {reason}", Self::MODULE_NAME);
        }
        if let Err(reason) = config.check_redeliver_interval() {
            anyhow::bail!("{}: {reason}", Self::MODULE_NAME);
        }
        if let Err(reason) = config.check_report_timeout() {
            anyhow::bail!("{}: {reason}", Self::MODULE_NAME);
        }
        self.clear_startup_lock_markers().await?;
        Ok(Arc::new(crate::infra::mutation_lock::MutationLock::new(
            self.db()?,
            Duration::from_secs(config.mutation_lock_wait_seconds),
            Arc::new(crate::infra::activation_metrics::OtelLockMetrics::new()),
        )))
    }

    /// Consumer activation, state half: the subscription service, and what the
    /// write path needs to record a change's activation states — the manager
    /// that qualifies a key's subscriptions under the lock, the publisher that
    /// writes the states in the change's transaction, the lock itself and the
    /// plaintext fetch a secret's expectation is hashed from, under the
    /// service's own identity and behind the same per-setting gate as the
    /// machine path.
    fn bind_activation(
        &self,
        resolver: &Arc<ConcreteResolver>,
        secrets: &Arc<dyn crate::domain::ports::SecretManager>,
        locks: &Arc<dyn crate::domain::activation::KeyLocks>,
        audit: &crate::infra::storage::audit_store::AuditStore,
    ) -> anyhow::Result<crate::infra::value_writes::ActivationWiring> {
        let manager = Arc::new(crate::domain::activation::SubscriptionManager::new(
            Arc::clone(resolver),
            crate::infra::storage::activation_repo::ActivationRepo,
            Arc::new(crate::infra::subscriptions::PepReadGate::new(
                self.enforcer()?,
                self.security()?,
            )),
            self.notify_metrics()?,
        ));
        let publisher = Arc::new(crate::domain::activation::ActivationPublisher::new(
            Arc::clone(resolver),
            crate::infra::storage::activation_repo::ActivationRepo,
        ));
        let plaintext: Arc<dyn crate::domain::activation::PlaintextFetcher> =
            Arc::new(crate::infra::service_plaintext::ServicePlaintext::new(
                Arc::clone(secrets),
                Arc::new(crate::infra::secret_manager::PepSecretGate::new(
                    self.enforcer()?,
                    self.security()?,
                )),
                self.db()?,
                audit.clone(),
            ));
        self.subscriptions
            .set(Arc::new(
                crate::infra::subscriptions::SubscriptionService::new(
                    self.db()?,
                    Arc::clone(&manager),
                    Arc::clone(locks),
                ),
            ))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
        Ok(crate::infra::value_writes::ActivationWiring {
            manager,
            publisher,
            locks: Arc::clone(locks),
            plaintext,
        })
    }

    /// The tenant hierarchy port, once initialized.
    ///
    /// # Errors
    /// If called before `init` completed.
    pub fn hierarchy(&self) -> anyhow::Result<Arc<dyn crate::domain::resolution::TenantHierarchy>> {
        self.hierarchy
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("{} hierarchy not initialized", Self::MODULE_NAME))
    }

    /// Administrative authoring: create, revive, edit metadata, retire, purge.
    /// It shares the step-up verifier, the audit store and the write metrics
    /// with the value write path, so one gate, one trail and one counter set
    /// cover both, and ends each request through the same publish hook.
    fn bind_declaration_admin(
        &self,
        step_up: Arc<dyn crate::domain::stepup::StepUpVerifier>,
        secrets: Arc<dyn crate::domain::ports::SecretManager>,
        write_metrics: Arc<dyn crate::domain::ports::WriteMetrics>,
        cache: Arc<crate::domain::resolution::EffectiveCache>,
        audit: crate::infra::storage::audit_store::AuditStore,
        coherence: Arc<crate::domain::coherence::CoherencePublisher>,
    ) -> anyhow::Result<()> {
        self.declaration_admin
            .set(Arc::new(
                crate::domain::declaration::DeclarationAdmin::new(
                    crate::infra::storage::declaration_repo::DeclarationRepo,
                    crate::infra::storage::category_repo::CategoryRepo,
                    crate::infra::storage::value_repo::ValueRepo,
                    self.validator()?,
                    Arc::new(
                        crate::infra::setting_type_registrar::TypesRegistryRegistrar::new(
                            self.types()?,
                        ),
                    ),
                    step_up,
                    audit,
                    cache,
                    crate::infra::storage::pending_secret_repo::PendingSecretRepo,
                    secrets,
                    write_metrics,
                    crate::infra::storage::activation_repo::ActivationRepo,
                )
                .with_coherence(coherence)
                .with_publisher(self.change_publisher()?),
            ))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))
    }
}

impl SettingsService {
    /// The registry's platform contract, as the list of the setting types the
    /// registry holds. It decides nothing: the list is compared with what the
    /// gears of this process declare ([`Self::process_types`]).
    fn published_types(ctx: &GearCtx) -> anyhow::Result<Arc<RegistryPublishedSettings>> {
        let registry = ctx
            .client_hub()
            .get::<dyn PlatformTypesRegistryApi>()
            .map_err(|e| {
                anyhow::anyhow!("failed to resolve the types registry platform API: {e}")
            })?;
        Ok(Arc::new(RegistryPublishedSettings::new(registry)))
    }

    /// The setting types the gears of this process publish, read from the
    /// gears' own manifests: the source of the settings declared by their
    /// types, and of the schema a value of such a setting is checked against.
    /// A type that does not resolve declares nothing and is logged.
    fn process_types(ctx: &GearCtx) -> Arc<ProcessPublishedSettings> {
        let process = ProcessPublishedSettings::from_process(ctx.config_provider());
        for (type_id, reason) in process.unresolved() {
            error!(
                type_id = %LogSafe(type_id),
                reason = %LogSafe(reason),
                "a setting type of this process does not resolve; it declares nothing"
            );
        }
        Arc::new(process)
    }

    /// Declare, at init, the settings the gears of this process published as
    /// types, so a gear that reads one from its own init finds it declared. A
    /// type that makes no declaration is logged and costs its own setting;
    /// only a pass that could not run fails the start.
    async fn declare_published(published: &dyn PublishedSettingsPass) -> anyhow::Result<()> {
        // @cpt-begin:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-7
        let reconciled = published.run().await.map_err(|e| {
            // An internal failure says in its text only that there was one,
            // and what failed in its diagnostic. A start that fails here is
            // read from this one line, so the line carries both.
            let cause = e
                .diagnostic()
                .map(|diagnostic| format!(" ({})", LogSafe(diagnostic)))
                .unwrap_or_default();
            anyhow::anyhow!(
                "{}: the pass over the published setting types failed: {e}{cause}",
                Self::MODULE_NAME
            )
        })?;
        Self::report_published(&reconciled);
        Ok(())
        // @cpt-end:cpt-cf-settings-service-flow-module-contributions-published:p1:inst-mc-pub-7
    }

    /// The contribution door and the pass over the published setting types.
    ///
    /// Gears that declare by a call register their declarations through
    /// `SettingsContributionClient` from their own start, so it is bound into
    /// the hub here. The same client then declares, before this init returns,
    /// every setting a gear published as a type. Every pass of either kind
    /// ends through the `coherence` hook, so the peers evict what it changed.
    async fn bind_contributions(
        &self,
        ctx: &GearCtx,
        audit: crate::infra::storage::audit_store::AuditStore,
        coherence: Arc<crate::domain::coherence::CoherencePublisher>,
        process_types: Arc<ProcessPublishedSettings>,
        registry_types: Arc<RegistryPublishedSettings>,
        secrets: Arc<dyn crate::domain::ports::SecretManager>,
    ) -> anyhow::Result<()> {
        let contributions = Arc::new(
            crate::domain::contribution::ContributionService::new(
                crate::infra::storage::declaration_repo::DeclarationRepo,
                crate::infra::storage::category_repo::CategoryRepo,
                crate::infra::storage::value_repo::ValueRepo,
                self.validator()?,
                Arc::new(
                    crate::infra::setting_type_registrar::TypesRegistryRegistrar::new(
                        self.types()?,
                    ),
                ),
                audit,
            )
            .with_secrets(secrets),
        );
        let contribution_client = Arc::new(
            crate::infra::contribution_client::ContributionClient::new(
                self.db()?,
                contributions,
                self.cache()?,
                self.change_publisher()?,
            )
            .with_published_settings(Arc::clone(&process_types) as _)
            .with_coherence(coherence),
        );
        ctx.client_hub().register::<dyn SettingsContributionClient>(
            Arc::clone(&contribution_client) as Arc<dyn SettingsContributionClient>,
        );
        let published: Arc<dyn PublishedSettingsPass> = contribution_client;
        Self::declare_published(published.as_ref()).await?;
        self.published
            .set(published)
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
        // Compared with the registry once the gear serves, not here: see
        // `published_types_watched_until_cancelled`.
        let watch = Arc::new(PublishedTypeWatch::new(registry_types, process_types));
        self.published_watch
            .set(watch)
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))
    }

    /// The local effective-value cache, bounded by `cache_ttl_seconds` and
    /// `cache_max_entries`, both refused out of their bounds.
    fn bind_cache(
        &self,
        config: &SettingsServiceConfig,
    ) -> anyhow::Result<Arc<crate::domain::resolution::EffectiveCache>> {
        if config.cache_max_entries == 0 {
            return Err(anyhow::anyhow!(
                "cache_max_entries must be at least 1: a cache that holds nothing puts every read \
                 on the database"
            ));
        }
        // The TTL is the design's ceiling on staleness, not the operator's:
        // a deployment may shorten the backstop, never widen it, and a zero
        // would put every read on the database like a cache of no entries.
        let ttl_ceiling = crate::domain::resolution::EffectiveCache::TTL_CEILING.as_secs();
        if config.cache_ttl_seconds == 0 || config.cache_ttl_seconds > ttl_ceiling {
            anyhow::bail!(
                "{}: cache_ttl_seconds is {} but must be between 1 and {}, the design's backstop \
                 on how stale a replica may serve after a missed invalidation",
                Self::MODULE_NAME,
                config.cache_ttl_seconds,
                ttl_ceiling
            );
        }
        let cache = Arc::new(crate::domain::resolution::EffectiveCache::bounded(
            std::time::Duration::from_secs(config.cache_ttl_seconds),
            config.cache_max_entries,
        ));
        self.cache.get_or_init(|| Arc::clone(&cache));
        Ok(cache)
    }

    /// Refuse a configuration the gear cannot run under.
    fn check_config(ctx: &GearCtx, config: &SettingsServiceConfig) -> anyhow::Result<()> {
        // The two SDK traits are bound in process and have no remote contract
        // to reach, so a deployment that wires one remotely is refused here
        // rather than left with a binding that resolves to nothing.
        crate::config::check_in_process_bindings(ctx.config_provider(), ctx.gear_name())
            .map_err(|reason| anyhow::anyhow!("{}: {reason}", Self::MODULE_NAME))?;
        // @cpt-begin:cpt-cf-settings-service-flow-replica-coherence-lifecycle:p1:inst-rc-lifecycle-1
        // The broker is not resolved here and never waited for; only the bound
        // on how long a request waits for it is checked.
        if let Err(reason) = config.check_publish_timeout() {
            anyhow::bail!("{}: {reason}", Self::MODULE_NAME);
        }
        // @cpt-end:cpt-cf-settings-service-flow-replica-coherence-lifecycle:p1:inst-rc-lifecycle-1
        if config.audit_retention_days < crate::audit::MIN_RETENTION_DAYS {
            anyhow::bail!(
                "{}: audit_retention_days is {} but must not be below {}",
                Self::MODULE_NAME,
                config.audit_retention_days,
                crate::audit::MIN_RETENTION_DAYS
            );
        }
        Ok(())
    }
}

#[async_trait]
impl Gear for SettingsService {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        // @cpt-begin:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-1
        // @cpt-begin:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-2
        // `config`, not `config_or_default`. Bootstrap values are
        // deployment-owned and are never managed settings, so there is nothing
        // to fall back to: an absent required value fails startup here rather
        // than surfacing later as the service enforcing something nobody chose.
        let config: SettingsServiceConfig = ctx.config()?;
        // @cpt-end:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-2
        // @cpt-end:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-1

        self.config
            .set(Arc::new(config))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;

        // @cpt-begin:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-3
        let db: Arc<DBProvider<DbError>> = Arc::new(ctx.db_required()?);
        // @cpt-end:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-3

        self.db
            .set(db)
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;

        // @cpt-begin:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-6
        // The client called during our own init, and therefore a `deps` entry:
        // the type validator and the setting-type registrar built below call the
        // registry, so it must already be up. The gear's own GTS declarations are
        // not part of that: the runtime publishes them before any `init`. A
        // registry that is absent must not first be discovered by a read that
        // has already passed authorization and reached the database.
        let types = ctx
            .client_hub()
            .get::<dyn TypesRegistryClient>()
            .map_err(|e| anyhow::anyhow!("failed to resolve the types registry: {e}"))?;
        self.types
            .set(types)
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
        let registry_types = Self::published_types(ctx)?;
        let process_types = Self::process_types(ctx);
        // Built over the registry client above: validation of a value against
        // its type is the one path that consults the registry per call, and it
        // fails closed on a type the registry does not know.
        self.validator
            .set(Arc::new(
                crate::infra::type_validator::GtsTypeValidator::new(self.types()?)
                    .with_published_types(Arc::clone(&process_types) as _),
            ))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;

        // Consumed, not depended on. The authorization resolver is declared with
        // `#[toolkit::consumes]` on the struct and wired by the proxy-wiring
        // phase *after* init, so resolving it here would fail by construction;
        // the enforcer fetches it from the hub per call and denies when it
        // cannot. The tenant resolver is fetched the same way, on the first
        // platform-scoped mutation that needs the root tenant's id. Neither is
        // an ordering claim on the rest of the platform (DESIGN.md §4.9).
        let hub = ctx.client_hub();
        self.enforcer
            .set(Arc::new(PermissionEnforcer::from_hub(Arc::clone(&hub))))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
        // Actor names on the history read: AM is found in the hub at each pass.
        self.names
            .set(Arc::new(
                crate::infra::actor_names::ActorNameResolver::from_hub(
                    Arc::clone(&hub),
                    Arc::new(crate::infra::actor_name_metrics::OtelActorNameMetrics::new()),
                ),
            ))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
        // The metrics ports the REST surface, the secret path and the audit
        // sink report to, each bound once and shared.
        let security: Arc<dyn crate::domain::ports::SecurityMetrics> =
            Arc::new(crate::infra::security_metrics::OtelSecurityMetrics::new());
        self.security
            .set(Arc::clone(&security))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
        let read_metrics: Arc<dyn crate::domain::ports::ReadMetrics> =
            Arc::new(crate::infra::read_metrics::OtelReadMetrics::new());
        let platform_scope: Arc<dyn PlatformScope> =
            Arc::new(crate::infra::platform_scope::HubPlatformScope::new(&hub));
        self.bind_event_broker(ctx, &platform_scope)?;
        // @cpt-end:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-6

        // The audit sink: the gear's own table, written in each mutation's
        // transaction. The retention default is validated here because a store
        // configured below twelve months would prune what the platform must keep.
        Self::check_config(ctx, self.config()?.as_ref())?;
        let audit = crate::infra::storage::audit_store::AuditStore::new(Arc::clone(&security));
        self.categories
            .set(Arc::new(crate::domain::category::CategoryService::new(
                crate::infra::storage::category_repo::CategoryRepo,
                audit.clone(),
            )))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;

        // The contribution door: gears register their declarations through this
        // trait from their own init, so it is bound into the hub here and each
        // caller names `settings-service` in its `deps` to initialize after us.
        // The read path: the local effective-value cache — this gear's
        // `cache_ttl_seconds` and `cache_max_entries` are its knobs — the
        // tenant hierarchy port over the tenant resolver, the resolver over
        // both repositories, and the in-process reader bound into the hub for
        // every consuming gear.
        let config = self.config()?;
        let cache = self.bind_cache(&config)?;
        let hierarchy: Arc<dyn crate::domain::resolution::TenantHierarchy> = Arc::new(
            crate::infra::tenant_hierarchy::HubTenantHierarchy::new(&ctx.client_hub()),
        );
        self.hierarchy
            .set(Arc::clone(&hierarchy))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
        let hierarchy_for_access = Arc::clone(&hierarchy);
        let resolver = Arc::new(crate::domain::resolution::ValueResolver::new(
            crate::infra::storage::declaration_repo::DeclarationRepo,
            crate::infra::storage::value_repo::ValueRepo,
            crate::infra::storage::access_repo::AccessRepo,
            hierarchy,
            Arc::clone(&platform_scope),
            self.validator()?,
            Arc::clone(&cache),
        ));
        self.resolver
            .set(Arc::clone(&resolver))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
        let locks = self.bind_locks(&config).await?;
        let notifier = self.bind_notifications(&config, &audit, resolver.hierarchy())?;
        self.bind_access(
            &hierarchy_for_access,
            &platform_scope,
            &cache,
            &locks,
            &audit,
        )?;

        // The write path: the step-up verifier over the platform's AuthN
        // resolver, fetched from the hub at first use — never here, and the
        // resolver is not in `deps` (DESIGN.md §4.9). Always bound: an absent
        // `step_up` section is the default policy, not the absence of a
        // verifier. Init refuses a window above five minutes.
        let step_up: Arc<dyn crate::domain::stepup::StepUpVerifier> =
            Arc::new(crate::infra::step_up::AuthnStepUpVerifier::from_config(
                ctx.client_hub(),
                &config.step_up,
            )?);
        // `credstore` is in `deps`, so its client is available here.
        let credstore = ctx
            .client_hub()
            .get::<dyn credstore_sdk::CredStoreClientV2>()
            .map_err(|e| anyhow::anyhow!("{}: credstore client: {e}", Self::MODULE_NAME))?;
        let secrets: Arc<dyn crate::domain::ports::SecretManager> = Arc::new(
            crate::infra::secret_manager::CredStoreSecretManager::new(credstore),
        );
        let step_up_for_admin = Arc::clone(&step_up);
        // One counter set for the write path and the declaration admin, so
        // `settings_step_up_total` is one series per operation.
        let write_metrics: Arc<dyn crate::domain::ports::WriteMetrics> =
            Arc::new(crate::infra::write_metrics::OtelWriteMetrics::new());
        let secrets_for_admin = Arc::clone(&secrets);
        let secrets_for_contributions = Arc::clone(&secrets);
        // The end-of-request publish hook every writing path calls once its
        // request ends. It reads the broker client's cached state; nothing
        // here resolves the broker.
        let coherence = Arc::new(
            crate::domain::coherence::CoherencePublisher::new(
                self.event_broker()?,
                Arc::new(crate::infra::coherence_metrics::OtelBroadcastMetrics::new()),
            )
            .with_notifier(notifier),
        );
        let writer = Arc::new(crate::domain::writes::ValueWriter::new(
            crate::infra::storage::value_repo::ValueRepo,
            Arc::clone(&resolver),
            self.validator()?,
            audit.clone(),
            step_up,
            Arc::clone(&secrets),
            crate::infra::storage::pending_secret_repo::PendingSecretRepo,
            self.change_publisher()?,
            Arc::clone(&write_metrics),
        ));
        let activation = self.bind_activation(&resolver, &secrets, &locks, &audit)?;
        self.writes
            .set(Arc::new(
                crate::infra::value_writes::WriteCoordinator::new(
                    self.db()?,
                    writer,
                    audit.clone(),
                )
                .with_coherence(Arc::clone(&coherence))
                .with_activation(activation),
            ))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;

        // @cpt-begin:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-7
        // The machine-only plaintext path behind the reader: per-setting PEP
        // gate, the Secret Manager, and the audit store for `secret_use`.
        let secret_resolver = Arc::new(
            crate::domain::secrets::SecretResolver::new(
                Arc::clone(&resolver),
                Arc::clone(&secrets),
                Arc::new(crate::infra::secret_manager::PepSecretGate::new(
                    self.enforcer()?,
                    Arc::clone(&security),
                )),
                audit.clone(),
                Arc::clone(&security),
            )
            .with_publisher(self.change_publisher()?),
        );
        let reader: Arc<dyn SettingsReaderClient> =
            Arc::new(crate::infra::reader_client::ReaderClient::new(
                self.db()?,
                Arc::clone(&resolver),
                secret_resolver,
                read_metrics,
            ));
        ctx.client_hub()
            .register::<dyn SettingsReaderClient>(Arc::clone(&reader));
        self.bind_activation_client(ctx, reader)?;

        self.bind_contributions(
            ctx,
            audit.clone(),
            Arc::clone(&coherence),
            process_types,
            registry_types,
            secrets_for_contributions,
        )
        .await?;
        // @cpt-end:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-7

        self.declarations
            .set(Arc::new(
                crate::domain::declaration::DeclarationService::new(
                    crate::infra::storage::declaration_repo::DeclarationRepo,
                    self.types()?,
                )
                .with_validator(self.validator()?),
            ))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;

        self.bind_declaration_admin(
            step_up_for_admin,
            secrets_for_admin,
            write_metrics,
            Arc::clone(&cache),
            audit,
            Arc::clone(&coherence),
        )?;

        // @cpt-begin:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-12
        info!("Settings Service gear initialized");
        // @cpt-end:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-12

        Ok(())
    }
}

impl SettingsService {
    /// Remove the stale lock markers on the single-process `SQLite` profile:
    /// the scan lock's and the mutation lock of every declared key. A no-op on
    /// every other backend, which reads no declaration at all.
    async fn clear_startup_lock_markers(&self) -> anyhow::Result<()> {
        use crate::domain::declaration::DeclarationRepository as _;
        let db = self.db()?;
        if db.db().backend() != sea_orm::DbBackend::Sqlite {
            return Ok(());
        }
        let conn = db.conn()?;
        let keys = crate::infra::storage::declaration_repo::DeclarationRepo
            .find_by_key_prefix(&conn, &toolkit_security::AccessScope::allow_all(), "")
            .await
            .map_err(|e| anyhow::anyhow!("{}: declared keys: {e}", Self::MODULE_NAME))?
            .into_iter()
            .map(|declaration| declaration.key);
        let removed = crate::infra::mutation_lock::clear_startup_markers(&db, keys)
            .await
            .map_err(|e| anyhow::anyhow!("{}: stale lock markers: {e}", Self::MODULE_NAME))?;
        if removed > 0 {
            info!(removed, "stale lock markers removed at start-up");
        }
        Ok(())
    }
}

impl RestApiCapability for SettingsService {
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: axum::Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<axum::Router> {
        let service = self
            .categories
            .get()
            .ok_or_else(|| anyhow::anyhow!("category service not initialized"))?
            .clone();
        let declarations = self
            .declarations
            .get()
            .ok_or_else(|| anyhow::anyhow!("declaration service not initialized"))?
            .clone();
        let router = crate::api::rest::routes::register_routes(
            router,
            openapi,
            service,
            self.resolver()?,
            self.db()?,
            self.enforcer()?,
        );
        let admin = self
            .declaration_admin
            .get()
            .ok_or_else(|| anyhow::anyhow!("declaration admin not initialized"))?
            .clone();
        let router = crate::api::rest::declaration_routes::register_routes(
            router,
            openapi,
            declarations,
            admin,
            self.resolver()?,
            self.db()?,
            self.enforcer()?,
        );
        let router = crate::api::rest::setting_routes::register_routes(
            router,
            openapi,
            self.resolver()?,
            self.db()?,
            self.enforcer()?,
            self.names()?,
        );
        let router = crate::api::rest::activation_routes::register_routes(
            router,
            openapi,
            self.resolver()?,
            self.recorder()?,
            self.enforcer()?,
        );
        let router = crate::api::rest::value_routes::register_routes(
            router,
            openapi,
            self.writes()?,
            self.enforcer()?,
        );
        let router = crate::api::rest::access_routes::register_routes(
            router,
            openapi,
            self.access()?,
            self.db()?,
            self.enforcer()?,
        );
        // Search: the dialect is the database's, decided here once, where the
        // provider is at hand; the service is otherwise stateless.
        let db = self.db()?;
        let search = Arc::new(crate::domain::search::service::SearchService::new(
            crate::infra::storage::search_repo::SearchRepo::new(db.db().backend()),
        ));
        let router = crate::api::rest::search_routes::register_routes(
            router,
            openapi,
            search,
            self.resolver()?,
            db,
            self.enforcer()?,
        );
        // The security-metrics port, beside the enforcer every route carries:
        // each handler that asks for an access scope counts its refusals on it.
        Ok(router.layer(axum::Extension(self.security()?)))
    }
}

impl DatabaseCapability for SettingsService {
    // @cpt-begin:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-4
    // @cpt-begin:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-5
    /// The gear's migrations, run to completion before it serves.
    ///
    /// `ToolKit` runs whatever is outstanding here and aborts startup if one
    /// fails, so steps 4 and 5 of gear init are satisfied by handing over the
    /// list rather than by driving it here — and a partially migrated schema is
    /// unreachable because no request is accepted until every migration has
    /// succeeded.
    fn migrations(&self) -> Vec<Box<dyn MigrationTrait>> {
        use sea_orm_migration::MigratorTrait;
        crate::infra::storage::migrations::Migrator::migrations()
    }
    // @cpt-end:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-5
    // @cpt-end:cpt-cf-settings-service-algo-gear-foundation-gear-init:p1:inst-gf-init-4
}

#[cfg(test)]
#[path = "gear_tests.rs"]
mod gear_tests;
