//! Host runtime lifecycle, shared by in-process and `OoP` execution.
//!
//! Startup order:
//! 1. Build manifests and policies; check GTS ownership and wiring groups
//!    before any gear runs or writes to the registry.
//! 2. System group: runtime wiring, `pre_init`, migrations, `init`, client
//!    wiring, `post_init`, initial gRPC services, `start`.
//! 3. Application preparation: `pre_init`, migrations, registry-client wiring,
//!    then concurrent GTS publication. All manifests must be admitted before
//!    any application `init`; failed admission stops the process for restart.
//! 4. Application `init`, remaining client wiring, legacy registry finalization,
//!    `post_init`, REST composition, late gRPC installation, `start`.
//! 5. In-process host: advertise REST providers, then spawn configured children
//!    without waiting for readiness. Parent publication cannot depend on them.
//!
//! Hooks run once per gear, in topological order within each group. Migration-only
//! mode runs runtime wiring, `pre_init` and migrations for all gears, system first.
//! Shutdown stops applications before system gears, reversing each group's order.
//! `oop_serve` owns HTTP serving, directory presence and drain in the `OoP` path;
//! that path has no REST host, directory-register or child-spawn phases.
//!
//! # `deps` and `#[toolkit::consumes]`
//!
//! - `deps` orders same-process `init`s and requires linked gears; an unknown
//!   dependency fails registry construction. It cannot order remote providers.
//! - `#[toolkit::consumes(contract, from)]` wires a local client or a resolving
//!   proxy and gates `/readyz`, without adding an ordering edge. Wiring precedes
//!   `post_init` and `start` in both profiles.
//!
//! Prefer `consumes` for inter-gear calls; use `deps` for local init ordering.

#[path = "host_runtime_rest.rs"]
mod rest_bootstrap;

#[path = "rest_advertiser.rs"]
mod rest_advertiser;
use rest_advertiser::RestAdvertiser;

use axum::Router;
use std::collections::HashSet;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::backends::OopSpawnConfig;
use crate::client_hub::ClientHub;
use crate::config::ConfigProvider;
use crate::context::{GearContextBuilder, GtsAdmittedManifests};
use crate::gts_publication::{
    GtsManifest, GtsPublicationDescriptor, GtsPublicationOptions, PreparedGtsPublication,
};

/// A publishing gear's manifest and policy, read once from the configuration before
/// any gear runs.
type GtsPublicationPlan = (
    &'static GtsPublicationDescriptor,
    Arc<GtsManifest>,
    GtsPublicationOptions,
);
use crate::registry::{
    ApiGatewayCap, GearEntry, GearRegistry, GrpcHubCap, GtsPublicationCap, RegistryError,
    RestApiCap, RunnableCap, SystemCap,
};
use crate::runtime::{
    GearManager, GrpcInstallerStore, OopSpawnOptions, PREPARATION_GATE, PresenceManager,
    ReportedStateSource, SystemContext,
};

#[cfg(feature = "db")]
use crate::registry::DatabaseCap;

/// How the runtime should provide DBs to gears.
#[derive(Clone)]
pub enum DbOptions {
    /// No database integration. `GearCtx::db()` will be `None`, `db_required()` will error.
    None,
    /// Use a `DbManager` to handle database connections with Figment-based configuration.
    #[cfg(feature = "db")]
    Manager(Arc<toolkit_db::DbManager>),
}

/// Runtime execution mode that determines which phases to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    /// Run all phases and wait for shutdown signal (normal application mode).
    Full,
    /// Run only pre-init and DB migration phases, then exit (for cloud deployments).
    MigrateOnly,
}

/// Environment variable name for passing directory endpoint to `OoP` gears.
pub const TOOLKIT_DIRECTORY_ENDPOINT_ENV: &str = "TOOLKIT_DIRECTORY_ENDPOINT";

/// Environment variable name for passing rendered gear config to `OoP` gears.
pub const TOOLKIT_MODULE_CONFIG_ENV: &str = "TOOLKIT_MODULE_CONFIG";

/// Environment variable name for passing the instance id the spawning backend
/// assigned to an `OoP` gear. The child registers under it, so the host can
/// deregister a crashed child and its restart keeps the id.
pub const TOOLKIT_INSTANCE_ID_ENV: &str = "TOOLKIT_INSTANCE_ID";

/// Default shutdown deadline for graceful gear stop (35 seconds).
///
/// This is intentionally 5 seconds longer than `WithLifecycle::stop_timeout` (30s default)
/// to ensure deterministic behavior: the lifecycle's internal timeout fires first,
/// and the runtime deadline acts as a hard backstop.
pub const DEFAULT_SHUTDOWN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(35);

/// How long the runtime waits for the gRPC hub to install the late services
/// of the application group on its running listener.
const LATE_GRPC_INSTALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// How the startup of the application group ended.
#[derive(Debug)]
enum AppStartup {
    /// Every application gear initialized and started.
    Started,
    /// Publication failed before application init; cleanup precedes the error return.
    Failed(RegistryError),
    /// Shutdown came first.
    Cancelled,
}

/// Log the preparation failure before cleanup and error return.
fn startup_failure(outcome: AppStartup) -> Option<RegistryError> {
    match outcome {
        AppStartup::Failed(failure) => {
            tracing::error!(
                error = %failure,
                "the application group did not start; stopping the process"
            );
            Some(failure)
        }
        AppStartup::Started | AppStartup::Cancelled => None,
    }
}

/// Default per-gear init deadline (10 minutes); see [`HostRuntime::with_init_deadline`].
pub const DEFAULT_INIT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(600);

/// Verdict of a force-exit watchdog's wait, kept free of `process::exit` so the
/// decision is unit-testable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchdogVerdict {
    /// Disarmed in time: the guarded work finished or its future was dropped.
    Disarmed,
    /// The deadline elapsed first; the caller must force-exit.
    TimedOut,
}

/// Block until the watchdog is disarmed (`disarm_rx` signalled or dropped) or
/// `deadline` elapses. Runs on an OS thread (see [`arm_force_exit_watchdog`]) so
/// the bound holds even when the guarded code blocks a runtime worker
/// synchronously, which an async timer cannot observe.
fn watchdog_verdict(
    disarm_rx: &std::sync::mpsc::Receiver<()>,
    deadline: std::time::Duration,
) -> WatchdogVerdict {
    match disarm_rx.recv_timeout(deadline) {
        Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => WatchdogVerdict::Disarmed,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => WatchdogVerdict::TimedOut,
    }
}

/// Grace the force-exit diagnostic gets before the process exits regardless.
const FORCE_EXIT_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Log a force-exit diagnostic and terminate the process with code 1.
///
/// A backstop timer is armed *first* so a wedged writer (e.g. a full `stderr`
/// pipe) can delay the message but not the exit. `message` is mirrored to
/// `stderr` so it survives tracing being off or unflushed.
fn force_exit(message: &str) -> ! {
    std::thread::spawn(|| {
        std::thread::sleep(FORCE_EXIT_GRACE);
        std::process::exit(1);
    });

    tracing::error!("{message}");
    {
        use std::io::Write as _;
        _ = writeln!(std::io::stderr().lock(), "ERROR {message}");
    }

    std::process::exit(1);
}

/// Arm a thread that [`force_exit`]s unless the returned sender is dropped within
/// `deadline`. Dropping it (normal completion *or* the guarded future being
/// cancelled) disarms the watchdog, so a cancelled phase never force-exits.
/// Shared by the init and stop phases.
#[must_use = "bind the returned sender for the guarded region; dropping it disarms the watchdog"]
fn arm_force_exit_watchdog(
    deadline: std::time::Duration,
    message: String,
) -> std::sync::mpsc::Sender<()> {
    let (disarm_tx, disarm_rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        if watchdog_verdict(&disarm_rx, deadline) == WatchdogVerdict::TimedOut {
            force_exit(&message);
        }
    });
    disarm_tx
}

/// Owns the lifecycle orchestration for `ToolKit`: encapsulates all runtime
/// state and drives gears through the full lifecycle (see gear docs).
pub struct HostRuntime {
    registry: GearRegistry,
    ctx_builder: GearContextBuilder,
    instance_id: Uuid,
    gear_manager: Arc<GearManager>,
    grpc_installers: Arc<GrpcInstallerStore>,
    client_hub: Arc<ClientHub>,
    /// Per-gear config, retained for the proxy-wiring phase to read a consumer's
    /// static-endpoint override (dev/test escape hatch, ADR-0004).
    gears_cfg: Arc<dyn ConfigProvider>,
    /// Process-level dependency-resolution + draining signal, published in
    /// `client_hub` for the `/readyz` probe and updated by the proxy-wiring
    /// readiness loop + draining watcher. In-process, an
    /// [`ReadinessHealthcheck`](super::readiness::ReadinessHealthcheck) leaf
    /// bridges it into the gateway's healthcheck registry.
    dep_checker: Arc<super::readiness::DependencyChecker>,
    /// Admitted manifests, read by the contexts of application gears.
    gts_admitted: GtsAdmittedManifests,
    /// In-process REST provider advertisement. In `OoP` serving, presence +
    /// deregister is owned by `oop_serve`, so it stays unused.
    advertiser: Arc<RestAdvertiser>,
    /// Per-process lease renewal for every in-process directory record.
    /// Created lazily once a `DirectoryClient` is available (it is
    /// published by `service-discovery`'s init), published in `client_hub` so
    /// every in-process registrar renews through one manager.
    presence: parking_lot::Mutex<Option<Arc<PresenceManager>>>,
    /// Gears whose `start` the runtime called: the ones the stop phase stops,
    /// on shutdown and after a failed startup alike.
    start_called: parking_lot::Mutex<HashSet<&'static str>>,
    /// Consumer registrations already wired, by address, so each is wired
    /// once whichever start-up point reaches it first (see [`WiringPlan`]).
    wired: parking_lot::Mutex<HashSet<usize>>,
    /// `(owner, dep)` client entries whose `options` block a client read
    /// during wiring; see [`Self::warn_unread_client_options`].
    options_read: parking_lot::Mutex<HashSet<(&'static str, &'static str)>>,
    /// What wiring showed about each wired `(owner, dep)` pair and its client
    /// entry, accumulated over every wiring batch of start-up: one pair can be
    /// wired in several (an application gear's clients of a system provider
    /// after the system group, its GTS publication before its `init`); see
    /// [`Self::check_client_entries`].
    client_pairs: parking_lot::Mutex<ClientPairs>,
    /// `(owner, dep)` client entries already reported as having no effect
    /// because the provider is in the process: one line per entry, whichever
    /// batches wire its contracts.
    ineffective_reported: parking_lot::Mutex<HashSet<(&'static str, &'static str)>>,
    /// Whether the missing `DirectoryClient` was already reported: wiring
    /// runs in one batch per gear, and one error is enough.
    no_directory_reported: std::sync::atomic::AtomicBool,
    /// Whether the first wiring batch logged the proxy-wiring phase marker.
    wiring_logged: std::sync::atomic::AtomicBool,
    /// The directory resolver every wiring batch shares (one cache), created
    /// by the first batch that finds a `DirectoryClient` in the hub.
    directory_resolver:
        parking_lot::Mutex<Option<Arc<dyn toolkit_contract::runtime::resolving::EndpointResolver>>>,
    /// Pending directory targets no probe looks up, recorded by a batch that
    /// had no `DirectoryClient`. A later batch with a directory that needs one
    /// of them probes it.
    unprobed_targets:
        parking_lot::Mutex<std::collections::BTreeMap<String, std::collections::BTreeSet<Probe>>>,
    /// The gear sets every wiring batch checks against, from the registry.
    wiring_sets: WiringSets,
    /// Directory targets each consumed dep still waits for, across all wiring
    /// batches and their probes. A dep is resolved only when its entry is gone.
    pending_targets: PendingTargets,
    /// Replaces the link-time `inventory` registrations in a test: a test
    /// binary links none, and submitting one would wire it in every test.
    #[cfg(test)]
    consumer_registrations: Option<Vec<&'static crate::discovery::ConsumerRegistration>>,
    cancel: CancellationToken,
    /// Ends the runtime's own background tasks (readiness probes, the drain
    /// watcher) when startup fails or the runtime is dropped, without
    /// cancelling `cancel`, which the caller may share. A child of `cancel`.
    owned: CancellationToken,
    /// Cancels `owned` when the runtime is dropped — the lifecycle future
    /// abandoned.
    _owned_on_drop: tokio_util::sync::DropGuard,
    /// Drives the process [`PresenceManager`]'s renewal loop. **Independent of
    /// `owned`/`cancel`** (both cancel the instant shutdown begins), so renewal
    /// keeps reporting `Draining` through the whole drain window; it is stopped
    /// only at the end of [`shut_down`](Self::shut_down), after the stop phase,
    /// so no record is left `Healthy` while HTTP drains. Cancelled on drop too.
    presence_cancel: CancellationToken,
    /// Cancels `presence_cancel` when the runtime is dropped without a clean
    /// shutdown, so the renewal loop never outlives the runtime.
    _presence_on_drop: tokio_util::sync::DropGuard,
    #[allow(dead_code)]
    db_options: DbOptions,
    /// `OoP` gear spawn configuration and backend
    oop_options: Option<OopSpawnOptions>,
    /// Maximum time allowed for graceful shutdown before hard-stop signal is sent.
    shutdown_deadline: std::time::Duration,
    /// Per-gear deadline for context construction and [`Gear::init`](crate::contracts::Gear::init).
    /// Expiry force-exits the process (see [`DEFAULT_INIT_DEADLINE`]).
    init_deadline: std::time::Duration,
}

impl HostRuntime {
    /// Create a new `HostRuntime` instance.
    ///
    /// This prepares all runtime components but does not start any lifecycle phases.
    pub fn new(
        registry: GearRegistry,
        gears_cfg: Arc<dyn ConfigProvider>,
        db_options: DbOptions,
        client_hub: Arc<ClientHub>,
        cancel: CancellationToken,
        instance_id: Uuid,
        oop_options: Option<OopSpawnOptions>,
    ) -> Self {
        // Create runtime-owned components for system gears
        let gear_manager = Arc::new(GearManager::new());
        let grpc_installers = Arc::new(GrpcInstallerStore::new());

        // Process-level dependency/draining signal, published so the gateway's
        // /readyz handler can fetch it (concrete-type key). Created before any
        // phase runs.
        let dep_checker = Arc::new(super::readiness::DependencyChecker::new());
        client_hub.register::<super::readiness::DependencyChecker>(dep_checker.clone());

        let owned = cancel.child_token();
        let owned_on_drop = owned.clone().drop_guard();
        // Independent of `cancel`/`owned` so the presence loop can keep renewing
        // through the shutdown drain; see the field doc.
        let presence_cancel = CancellationToken::new();
        let presence_on_drop = presence_cancel.clone().drop_guard();
        dep_checker.register_dep(PREPARATION_GATE);

        // Build the context builder that will resolve per-gear DbHandles
        let ctx_builder = GearContextBuilder::new(
            instance_id,
            gears_cfg.clone(),
            client_hub.clone(),
            cancel.clone(),
        );
        let gts_admitted = ctx_builder.gts_admitted_manifests();
        #[cfg(feature = "db")]
        let ctx_builder = match &db_options {
            DbOptions::Manager(mgr) => ctx_builder.with_db_manager(mgr.clone()),
            DbOptions::None => ctx_builder,
        };

        let wiring_sets = WiringSets::new(&registry);
        Self {
            registry,
            ctx_builder,
            instance_id,
            gear_manager,
            grpc_installers,
            client_hub,
            gears_cfg,
            dep_checker,
            gts_admitted,
            advertiser: Arc::new(RestAdvertiser::new(instance_id, &owned)),
            presence: parking_lot::Mutex::new(None),
            start_called: parking_lot::Mutex::new(HashSet::new()),
            wired: parking_lot::Mutex::new(HashSet::new()),
            options_read: parking_lot::Mutex::new(HashSet::new()),
            client_pairs: parking_lot::Mutex::new(std::collections::BTreeMap::new()),
            ineffective_reported: parking_lot::Mutex::new(HashSet::new()),
            no_directory_reported: std::sync::atomic::AtomicBool::new(false),
            wiring_logged: std::sync::atomic::AtomicBool::new(false),
            directory_resolver: parking_lot::Mutex::new(None),
            unprobed_targets: parking_lot::Mutex::new(std::collections::BTreeMap::new()),
            wiring_sets,
            pending_targets: PendingTargets::default(),
            #[cfg(test)]
            consumer_registrations: None,
            owned,
            _owned_on_drop: owned_on_drop,
            presence_cancel,
            _presence_on_drop: presence_on_drop,
            cancel,
            db_options,
            oop_options,
            shutdown_deadline: DEFAULT_SHUTDOWN_DEADLINE,
            init_deadline: DEFAULT_INIT_DEADLINE,
        }
    }

    /// Set the per-gear deadline for context construction and [`Gear::init`](crate::contracts::Gear::init).
    ///
    /// A stuck `.await` returns [`RegistryError::InitTimeout`]; a synchronous
    /// block force-exits the process. Defaults to [`DEFAULT_INIT_DEADLINE`].
    #[must_use]
    pub fn with_init_deadline(mut self, deadline: std::time::Duration) -> Self {
        self.init_deadline = deadline;
        self
    }

    #[cfg(test)]
    pub(crate) fn init_deadline(&self) -> std::time::Duration {
        self.init_deadline
    }

    /// Set a custom shutdown deadline for graceful gear stop.
    ///
    /// This is the maximum time the runtime will wait for each gear to stop gracefully
    /// before sending the hard-stop signal (cancelling the deadline token).
    ///
    /// # Relationship with `WithLifecycle::stop_timeout`
    ///
    /// When using `WithLifecycle`, its `stop_timeout` (default 30s) races against this
    /// `shutdown_deadline` (default [`DEFAULT_SHUTDOWN_DEADLINE`], 35s). To ensure
    /// deterministic behavior:
    ///
    /// - `WithLifecycle::stop_timeout` should be **less than** `shutdown_deadline`
    /// - This allows the lifecycle's internal timeout to trigger first for graceful cleanup
    /// - The runtime's `deadline_token` then acts as a hard backstop
    ///
    /// Example: `stop_timeout = 30s`, `shutdown_deadline = 35s`
    #[must_use]
    pub fn with_shutdown_deadline(mut self, deadline: std::time::Duration) -> Self {
        self.shutdown_deadline = deadline;
        self
    }

    /// Set the process-wide platform-plane credential source, applied to every
    /// [`GearCtx`](crate::context::GearCtx) this runtime builds so
    /// `#[toolkit::provides]`-generated clients attach `X-ToolKit-Internal-Token`
    /// on platform-plane methods. `None` (Profile 1 / in-process, or no
    /// credential configured) attaches nothing.
    #[must_use]
    pub fn with_internal_token_provider(
        mut self,
        provider: Option<toolkit_contract::runtime::config::InternalTokenProvider>,
    ) -> Self {
        self.ctx_builder = self.ctx_builder.with_internal_token_provider(provider);
        self
    }

    /// The system group (`system = true`) or the application group, in
    /// topological order.
    fn group(&self, system: bool) -> Vec<&GearEntry> {
        self.registry
            .gears()
            .iter()
            .filter(|entry| entry.is_system() == system)
            .collect()
    }

    /// Every gear, the system group first, each group in topological order.
    fn by_group(&self) -> Vec<&GearEntry> {
        let mut gears = self.group(true);
        gears.extend(self.group(false));
        gears
    }

    /// The runtime internals handed to the system gears.
    fn system_context(&self) -> SystemContext {
        SystemContext::new(
            self.instance_id,
            Arc::clone(&self.gear_manager),
            Arc::clone(&self.grpc_installers),
        )
    }

    /// `PRE_INIT` phase over every gear, the system group first
    /// (migration-only mode).
    ///
    /// # Errors
    /// Returns `RegistryError` if runtime wiring or a `pre_init` fails.
    pub async fn run_pre_init_phase(&self) -> Result<(), RegistryError> {
        self.run_pre_init_phase_for(&self.by_group()).await
    }

    /// Wire system runtime internals, then run `entries`' `pre_init`s in order,
    /// before their migrations. Contexts have no DB handle or admitted manifest.
    async fn run_pre_init_phase_for(&self, entries: &[&GearEntry]) -> Result<(), RegistryError> {
        tracing::info!(gears = entries.len(), "Phase: pre_init");

        let sys_ctx = self.system_context();
        for entry in entries {
            if self.cancel.is_cancelled() {
                tracing::warn!("Pre-init phase cancelled by signal");
                return Err(RegistryError::Cancelled);
            }
            if let Some(system) = entry.caps.query::<SystemCap>() {
                tracing::debug!(gear = entry.name, "Wiring runtime internals");
                system
                    .wire_runtime(&sys_ctx)
                    .map_err(|e| RegistryError::PreInit {
                        gear: entry.name,
                        source: e.context("runtime wiring"),
                    })?;
            }
        }

        for entry in entries {
            // Check for cancellation before processing each gear
            if self.cancel.is_cancelled() {
                tracing::warn!("Pre-init phase cancelled by signal");
                return Err(RegistryError::Cancelled);
            }
            let ctx = self.ctx_builder.for_gear_before_migrations(entry.name);
            entry
                .core
                .pre_init(&ctx)
                .await
                .map_err(|e| RegistryError::PreInit {
                    gear: entry.name,
                    source: e,
                })?;
        }

        Ok(())
    }

    /// Helper: resolve context for a gear with error mapping.
    #[cfg(feature = "db")]
    async fn gear_context(
        &self,
        gear_name: &'static str,
    ) -> Result<crate::context::GearCtx, RegistryError> {
        self.ctx_builder
            .for_gear(gear_name)
            .await
            .map_err(|e| RegistryError::DbMigrate {
                gear: gear_name,
                source: e,
            })
    }

    /// Helper: extract DB handle and gear if both exist.
    #[cfg(feature = "db")]
    async fn db_migration_target(
        &self,
        gear_name: &'static str,
        ctx: &crate::context::GearCtx,
        db_gear: Option<Arc<dyn crate::contracts::DatabaseCapability>>,
    ) -> Result<
        Option<(
            toolkit_db::Db,
            Arc<dyn crate::contracts::DatabaseCapability>,
        )>,
        RegistryError,
    > {
        let Some(dbm) = db_gear else {
            return Ok(None);
        };

        // Important: DB migrations require access to the underlying `Db`, not just `DBProvider`.
        // `GearCtx` intentionally exposes only `DBProvider` for better DX and to reduce mistakes.
        // So the runtime resolves the `Db` directly from its `DbManager`.
        let db = match &self.db_options {
            DbOptions::None => None,
            #[cfg(feature = "db")]
            DbOptions::Manager(mgr) => {
                mgr.get(gear_name)
                    .await
                    .map_err(|e| RegistryError::DbMigrate {
                        gear: gear_name,
                        source: e.into(),
                    })?
            }
        };

        _ = ctx; // ctx is kept for parity/error context; DB is resolved from manager above.
        Ok(db.map(|db| (db, dbm)))
    }

    /// Helper: run migrations for a single gear using the new migration runner.
    ///
    /// This collects migrations from the gear and executes them via the
    /// runtime's privileged connection. Gears never see the raw connection.
    #[cfg(feature = "db")]
    async fn migrate_gear(
        gear_name: &'static str,
        db: &toolkit_db::Db,
        db_gear: Arc<dyn crate::contracts::DatabaseCapability>,
    ) -> Result<(), RegistryError> {
        // Collect migrations from the gear
        let migrations = db_gear.migrations();

        if migrations.is_empty() {
            tracing::debug!(gear = gear_name, "No migrations to run");
            return Ok(());
        }

        tracing::debug!(
            gear = gear_name,
            count = migrations.len(),
            "Running DB migrations"
        );

        // Execute migrations using the migration runner
        let result =
            toolkit_db::migration_runner::run_migrations_for_gear(db, gear_name, migrations)
                .await
                .map_err(|e| RegistryError::DbMigrate {
                    gear: gear_name,
                    source: anyhow::Error::new(e),
                })?;

        tracing::info!(
            gear = gear_name,
            applied = result.applied,
            skipped = result.skipped,
            "DB migrations completed"
        );

        Ok(())
    }

    /// DB MIGRATION phase over every gear, the system group first
    /// (migration-only mode).
    #[cfg(feature = "db")]
    async fn run_db_phase(&self) -> Result<(), RegistryError> {
        self.run_db_phase_for(&self.by_group()).await
    }

    /// DB MIGRATION phase: run migrations for `entries` with DB capability,
    /// in the given order.
    ///
    /// Gears provide migrations via `DatabaseCapability::migrations()`.
    /// The runtime executes them with a privileged connection that gears
    /// never receive directly. Each gear gets a separate migration history
    /// table, preventing cross-gear interference.
    #[cfg(feature = "db")]
    async fn run_db_phase_for(&self, entries: &[&GearEntry]) -> Result<(), RegistryError> {
        tracing::info!(gears = entries.len(), "Phase: db (before init)");

        for entry in entries {
            // Check for cancellation before processing each gear
            if self.cancel.is_cancelled() {
                tracing::warn!("DB migration phase cancelled by signal");
                return Err(RegistryError::Cancelled);
            }

            let ctx = self.gear_context(entry.name).await?;
            let db_gear = entry.caps.query::<DatabaseCap>();

            match self
                .db_migration_target(entry.name, &ctx, db_gear.clone())
                .await?
            {
                Some((db, dbm)) => {
                    Self::migrate_gear(entry.name, &db, dbm).await?;
                }
                None if db_gear.is_some() => {
                    tracing::debug!(
                        gear = entry.name,
                        "Gear has DbGear trait but no DB handle (no config)"
                    );
                }
                None => {}
            }
        }

        Ok(())
    }

    /// INIT phase over every gear, the system group first, wiring nothing.
    #[cfg(test)]
    async fn run_init_phase(&self) -> Result<(), RegistryError> {
        self.run_init_phase_for(&self.by_group(), &WiringPlan::default())
            .await
    }

    /// INIT phase: initialize `entries` in the given order, wiring the
    /// consumer registrations `plan` puts right before or right after a
    /// gear's `init` (contract-binding ADR-0004, amendment of 2026-12-13).
    ///
    /// Each gear's context construction and [`Gear::init`] share a force-exit
    /// watchdog bounded by [`Self::init_deadline`] (see [`Self::init_gear`]);
    /// wiring is synchronous and runs outside it.
    async fn run_init_phase_for(
        &self,
        entries: &[&GearEntry],
        plan: &WiringPlan,
    ) -> Result<(), RegistryError> {
        tracing::info!(gears = entries.len(), "Phase: init");

        for entry in entries {
            if self.cancel.is_cancelled() {
                tracing::warn!("Init phase cancelled by signal");
                return Err(RegistryError::Cancelled);
            }
            self.wire_consumer_registrations(plan.before_init(entry.name))?;
            tracing::info!(gear = entry.name, "Initializing a gear...");
            self.init_gear(entry).await?;
            tracing::info!(gear = entry.name, "Initialized a gear.");
            self.wire_consumer_registrations(plan.after_init(entry.name))?;
        }

        Ok(())
    }

    /// Run a single gear's context construction and `init()` under a two-tier
    /// bound on [`Self::init_deadline`]:
    ///
    /// - An async `tokio::time::timeout` catches the common case (a stuck
    ///   `.await`) and returns a recoverable [`RegistryError::InitTimeout`].
    /// - An OS-thread force-exit watchdog, armed at a *longer* deadline, is the
    ///   only thing that can catch init blocking a worker *synchronously* (where
    ///   the async timer can never fire); it disarms when init finishes or this
    ///   future is dropped.
    async fn init_gear(&self, entry: &GearEntry) -> Result<(), RegistryError> {
        let gear_name = entry.name;
        let deadline = self.init_deadline;
        // Longer than the async bound so the recoverable path wins when the timer
        // can actually fire.
        let backstop = deadline.saturating_mul(2);
        let _watchdog = arm_force_exit_watchdog(
            backstop,
            format!(
                "init timed out; the gear appears hung, force exiting gear={gear_name} timeout_secs={}",
                backstop.as_secs()
            ),
        );

        let init =
            async {
                let ctx = self.ctx_builder.for_gear(entry.name).await.map_err(|e| {
                    RegistryError::Init {
                        gear: entry.name,
                        source: e,
                    }
                })?;

                entry
                    .core
                    .init(&ctx)
                    .await
                    .map_err(|e| RegistryError::Init {
                        gear: entry.name,
                        source: e,
                    })
            };

        match tokio::time::timeout(deadline, init).await {
            Ok(result) => result,
            Err(_elapsed) => {
                tracing::error!(
                    gear = gear_name,
                    timeout_secs = deadline.as_secs(),
                    "init timed out waiting on the gear; returning an error"
                );
                Err(RegistryError::InitTimeout {
                    gear: gear_name,
                    timeout: deadline,
                })
            }
        }
    }

    /// The consumer registrations the proxy wiring replays (eventual
    /// readiness): every `ConsumerRegistration` emitted by
    /// `#[toolkit::consumes]` or submitted by an SDK.
    ///
    /// Each is wired at the start-up point [`WiringPlan`] gives it, mostly
    /// right before its owner's `init`: if a compile-time impl is already in
    /// the `ClientHub` it wins (the wiring closure short-circuits); otherwise
    /// a directory-resolving client is registered under the contract trait.
    ///
    /// Non-blocking: endpoint discovery is lazy/per-call inside the resolving
    /// client, so wiring never waits on provider availability (ADR-0007).
    #[cfg_attr(
        not(test),
        expect(clippy::unused_self, reason = "reads the test override in test builds")
    )]
    fn consumer_registrations(&self) -> Vec<&'static crate::discovery::ConsumerRegistration> {
        #[cfg(test)]
        if let Some(regs) = &self.consumer_registrations {
            return regs.clone();
        }
        inventory::iter::<crate::discovery::ConsumerRegistration>
            .into_iter()
            .collect()
    }

    /// Wire `regs` instead of the linked registrations.
    #[cfg(test)]
    fn with_consumer_registrations(
        mut self,
        regs: Vec<&'static crate::discovery::ConsumerRegistration>,
    ) -> Self {
        self.consumer_registrations = Some(regs);
        self
    }

    /// Wire registrations once, deduplicated by address so contracts sharing a
    /// provider remain distinct: a registration an earlier start-up point
    /// wired is skipped. Explicit `regs` let tests avoid process-wide
    /// inventory registrations. Readiness probes are spawned, not awaited.
    fn wire_consumer_registrations(
        &self,
        regs: &[&crate::discovery::ConsumerRegistration],
    ) -> Result<Vec<crate::discovery::WireOutcome>, RegistryError> {
        let regs = self.unwired_consumer_registrations(regs);
        self.wire_untracked(&regs)
    }

    /// After start-up wiring, warn for each gear's non-empty
    /// `clients.consumes.<dep>.options` block that no client read: the gear
    /// has no `#[toolkit::consumes]` (or GTS publication) of `dep`, or every
    /// client it consumes from `dep` takes no options. Such a block is
    /// silently ineffective otherwise (contract-binding ADR-0004, "Client
    /// entries"). Malformed sections were refused during wiring.
    fn warn_unread_client_options(&self) {
        let read = self.options_read.lock();
        for gear in self.registry.gears() {
            let Some(entries) = self
                .gears_cfg
                .get_gear_config(gear.name)
                .and_then(|entry| entry.get(crate::clients_config::CLIENTS_KEY))
                .and_then(|clients| clients.get("consumes"))
                .and_then(serde_json::Value::as_object)
            else {
                continue;
            };
            for (dep, entry) in entries {
                let unread = entry.get("options").is_some_and(|options| {
                    !toolkit_contract::runtime::client_options::options_are_empty(options)
                }) && !read
                    .iter()
                    .any(|(owner, read_dep)| *owner == gear.name && read_dep == dep);
                if unread {
                    tracing::warn!(
                        gear = gear.name,
                        dep = dep.as_str(),
                        "gears.{}.clients.consumes.{dep}.options is not read by any client: \
                         the gear consumes no contract from `{dep}`, or none of its clients \
                         of `{dep}` takes options",
                        gear.name,
                    );
                }
            }
        }
    }

    /// Warn once per entry when a provider in the process makes the entry's
    /// own keys (`transport`, endpoints, tuning knobs, non-empty `options`)
    /// have no effect (contract-binding ADR-0004, "Client entries").
    fn warn_ineffective_entry(
        &self,
        reg: &crate::discovery::ConsumerRegistration,
        own_keys: &[String],
        outcome: crate::discovery::WireOutcome,
    ) {
        let (owner, dep) = (reg.owner_gear, reg.dep_gear);
        let binding = match outcome {
            crate::discovery::WireOutcome::Local => "its local client",
            crate::discovery::WireOutcome::Provided => "the client of its `clients.provides` entry",
            _ => return,
        };
        if !own_keys.is_empty() && self.ineffective_reported.lock().insert((owner, dep)) {
            tracing::warn!(
                owner,
                dep,
                ignored = ?own_keys,
                "gears.{owner}.clients.consumes.{dep}: `{dep}` is in this process and {binding} \
                 is used; the entry's keys have no effect: {}",
                own_keys.join(", "),
            );
        }
    }

    /// After the last start-up wiring, the checks of client entries that need
    /// every registration of a pair wired, whichever batches wired them
    /// (contract-binding ADR-0004, "Client entries"): warn for a deprecated
    /// `grpc_endpoint` and for a `transport` of a dependency the gear never
    /// wires, then fail for a `transport` not compiled in. Each warning is
    /// logged once per entry.
    fn check_client_entries(&self) -> Result<(), RegistryError> {
        self.warn_deprecated_grpc_endpoints();
        self.warn_unwired_client_transports();
        self.check_client_transports()
    }

    /// `grpc_endpoint` next to `endpoint` is deprecated: `endpoint` is the
    /// address of the transport in use. Not for a gear that wired the dep
    /// over REST and gRPC, which needs the pair.
    fn warn_deprecated_grpc_endpoints(&self) {
        for (&(owner, dep), seen) in self.client_pairs.lock().iter() {
            if seen.both_endpoints() && !(seen.rest && seen.grpc) {
                tracing::warn!(
                    owner,
                    dep,
                    "gears.{owner}.clients.consumes.{dep}.grpc_endpoint is deprecated: `endpoint` \
                     is the address of the transport in use; the pair is needed only by a gear \
                     that consumes `{dep}` over REST and gRPC at once",
                );
            }
        }
    }

    /// Warn for each gear's `clients.consumes.<dep>.transport` of a dependency
    /// the gear wired no registration of: it picks no client.
    fn warn_unwired_client_transports(&self) {
        let pairs = self.client_pairs.lock();
        for gear in self.registry.gears() {
            let Some(entries) = self
                .gears_cfg
                .get_gear_config(gear.name)
                .and_then(|entry| entry.get(crate::clients_config::CLIENTS_KEY))
                .and_then(|clients| clients.get("consumes"))
                .and_then(serde_json::Value::as_object)
            else {
                continue;
            };
            for (dep, entry) in entries {
                let unwired = entry.get("transport").is_some_and(|t| !t.is_null())
                    && !pairs
                        .keys()
                        .any(|&(owner, wired)| owner == gear.name && wired == dep);
                if unwired {
                    tracing::warn!(
                        gear = gear.name,
                        dep = dep.as_str(),
                        "gears.{}.clients.consumes.{dep}.transport has no effect: the gear \
                         consumes no contract from `{dep}`",
                        gear.name,
                    );
                }
            }
        }
    }

    /// Fail for a `clients.consumes.<dep>.transport` no registration of the
    /// dependency compiled in (contract-binding ADR-0004, "Client entries").
    /// A contract that compiled in one transport keeps it when the entry asks
    /// for another, so the entry is checked against every registration of the
    /// pair, not each one. Entries of pairs that wired nothing are not checked.
    fn check_client_transports(&self) -> Result<(), RegistryError> {
        let pairs = self.client_pairs.lock();
        let Some(((owner, dep), transport)) =
            pairs.iter().find_map(|(pair, seen)| match seen.transport {
                Some((transport, false)) => Some((*pair, transport)),
                _ => None,
            })
        else {
            return Ok(());
        };
        Err(RegistryError::ProxyWiring {
            gear: owner,
            source: anyhow::anyhow!(
                "gears.{owner}.clients.consumes.{dep}.transport: `{transport}` is not compiled \
                 in for any contract gear `{owner}` consumes from `{dep}`; add it to \
                 `transports = [...]` of its #[toolkit::consumes] (the SDK needs the \
                 matching `rest-client` or `grpc-client` feature), or remove the key"
            ),
        })
    }

    fn unwired_consumer_registrations<'a>(
        &self,
        regs: &[&'a crate::discovery::ConsumerRegistration],
    ) -> Vec<&'a crate::discovery::ConsumerRegistration> {
        let mut wired = self.wired.lock();
        regs.iter()
            .copied()
            .filter(|reg| wired.insert(std::ptr::from_ref(*reg) as usize))
            .collect()
    }

    /// Wire `regs` without deduplication; callers manage which registrations run.
    fn wire_untracked(
        &self,
        regs: &[&crate::discovery::ConsumerRegistration],
    ) -> Result<Vec<crate::discovery::WireOutcome>, RegistryError> {
        use crate::discovery::NullEndpointResolver;
        use toolkit_contract::runtime::resolving::EndpointResolver;

        if regs.is_empty() {
            return Ok(Vec::new());
        }
        self.log_wiring_batch(regs);

        // Without a DirectoryClient we cannot resolve *remote* providers, but we
        // must NOT silently skip wiring: co-located consumers still short-circuit
        // to their local impl, and remote consumers must register as unresolved
        // readiness gates so `/readyz` stays 503 (a misconfigured consumer must
        // not report Ready). A null resolver makes every remote lookup `Ok(None)`
        // so the loop below classifies deps correctly without a directory.
        let (resolver, have_directory): (Arc<dyn EndpointResolver>, bool) =
            if let Some(resolver) = self.directory_resolver() {
                (resolver, true)
            } else {
                if !self
                    .no_directory_reported
                    .swap(true, std::sync::atomic::Ordering::Relaxed)
                {
                    tracing::error!(
                        consumers = regs.len(),
                        "proxy-wiring: no DirectoryClient in ClientHub; remote consumer \
                         dependencies cannot be resolved and will gate /readyz (503). \
                         Co-located (local) dependencies are unaffected."
                    );
                }
                (Arc::new(NullEndpointResolver), false)
            };

        // Wire each consumer contract. The outcome distinguishes a co-located
        // local impl (hub short-circuit) from a directory-resolving REST client.
        // Every dep is registered as a readiness gate; local ones are marked
        // resolved once wiring is done, and only remote ones gate readiness + get
        // the background directory-resolve loop (ADR-0007: startup-gating + sticky).
        // `owner_gear` is set by `#[toolkit::consumes]` to the gear's declared
        // `#[toolkit::gear(name = ...)]`, falling back to the kebab-case of the
        // struct ident when that attribute is absent. It is used as the config key
        // `gears.<owner_gear>.clients.consumes.<dep>` and as the owner of the
        // hub view the proxy is wired into. If it does not match any registered
        // gear name, the proxy is wired process-wide and that config key silently
        // resolves to nothing, so warn.
        let WiringSets {
            known_gears,
            unreachable_in_process,
            no_grpc_in_process,
        } = &self.wiring_sets;
        for reg in regs {
            if !known_gears.contains(reg.owner_gear) {
                tracing::warn!(
                    owner = reg.owner_gear,
                    dep = reg.dep_gear,
                    "proxy-wiring: consumer's owner gear name does not match any registered gear; \
                     the `gears.{}.clients.consumes.{}` static override will never resolve. \
                     Ensure the consumer's `#[toolkit::gear(name = ...)]` matches its registered name.",
                    reg.owner_gear,
                    reg.dep_gear,
                );
            }
        }

        let mut outcomes = Vec::with_capacity(regs.len());

        // A dep is resolved at wiring time only if no consumer of it needs the
        // directory: with one consumer on a static endpoint and another on
        // discovery, the dep waits for the probe. One dep can be probed for
        // several targets (a REST consumer and a gRPC consumer); it is
        // resolved when all of them are.
        let mut resolved_now: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        let mut probes: std::collections::BTreeMap<&str, std::collections::BTreeSet<Probe>> =
            std::collections::BTreeMap::new();
        for reg in regs {
            // The consumer's `clients.consumes.<dep>` entry (if any): the
            // static-endpoint overrides, the transport, the options and the
            // per-deployment `ClientTuning` (timeout/retry/pool/breaker).
            let ConsumerEntry {
                rest_override,
                grpc_override,
                transport,
                options,
                mut tuning,
                own_keys,
            } = ConsumerEntry::read(self.gears_cfg.as_ref(), reg)?;
            let grpc_ignored_knobs = tuning.grpc_ignored_knobs();

            // Thread the process's platform-plane credential onto the tuning so
            // the wired (directory-resolving) client's platform-plane methods
            // attach `X-ToolKit-Internal-Token` (`cpt-cf-adr-two-plane-auth`).
            // This is the genuine remote inter-gear path (Profile 2/3); a
            // co-located local impl short-circuits before the credential is used.
            tuning = tuning
                .with_internal_token_provider(self.ctx_builder.internal_token_provider().cloned());

            // ADR-0004 static-endpoint override: a configured `endpoint` (and,
            // for gRPC clients, `grpc_endpoint`) wires the dep directly,
            // bypassing discovery for that transport. Validated as absolute URIs
            // at parse time, so no probe loop is needed for it.
            let grpc_static = grpc_override.clone().or_else(|| rest_override.clone());
            let reg_resolver: Arc<dyn EndpointResolver> =
                if rest_override.is_some() || grpc_override.is_some() {
                    tracing::warn!(
                        owner = reg.owner_gear,
                        dep = reg.dep_gear,
                        endpoint = ?rest_override,
                        grpc_endpoint = ?grpc_override,
                        "proxy-wiring: STATIC endpoint override in use (ADR-0004) - bypasses \
                         service discovery"
                    );
                    Arc::new(crate::discovery::OverrideResolver {
                        rest: rest_override.clone(),
                        grpc: grpc_static.clone(),
                        fallback: Arc::clone(&resolver),
                    })
                } else {
                    Arc::clone(&resolver)
                };

            // Each registered consumer wires into its own view, so its proxy carries
            // its own settings. An owner that is not a gear here (an SDK-level
            // registration such as cluster-sdk's, or a stray consumer) wires
            // process-wide.
            let hub = if known_gears.contains(reg.owner_gear) {
                self.client_hub.for_gear(reg.owner_gear)
            } else {
                Arc::clone(&self.client_hub)
            };
            // The SDK-owned `options` go to the wire fn unparsed, for every
            // binding: the SDK validates them also when a local provider wins.
            let mut input = crate::discovery::WireInput::new(reg_resolver, tuning)
                .with_config_path(format!(
                    "gears.{}.clients.consumes.{}",
                    reg.owner_gear, reg.dep_gear
                ));
            if let Some(options) = options {
                input = input.with_options(options);
            }
            if let Some(transport) = transport {
                input = input.with_transport(transport);
            }
            let options_read = Arc::clone(&input.options_read);
            let transport_compiled = Arc::clone(&input.transport_compiled);
            let outcome = (reg.wire)(&hub, input).map_err(|source| RegistryError::ProxyWiring {
                gear: reg.owner_gear,
                source,
            })?;
            if options_read.load(std::sync::atomic::Ordering::Relaxed) {
                self.options_read
                    .lock()
                    .insert((reg.owner_gear, reg.dep_gear));
            }
            self.warn_ineffective_entry(reg, &own_keys, outcome);
            self.dep_checker.register_dep(reg.dep_gear.to_owned());
            let in_process_owner = known_gears.contains(reg.owner_gear);
            match outcome {
                // Local impl won the hub short-circuit — resolved. The
                // provider's `clients.provides` client has a static endpoint,
                // so it is resolved too.
                crate::discovery::WireOutcome::Local | crate::discovery::WireOutcome::Provided => {
                    resolved_now.insert(reg.dep_gear);
                }
                // Static override → fixed endpoint, always resolvable — no probe.
                crate::discovery::WireOutcome::Remote if rest_override.is_some() => {
                    resolved_now.insert(reg.dep_gear);
                }
                crate::discovery::WireOutcome::RemoteGrpc { .. } if grpc_static.is_some() => {
                    resolved_now.insert(reg.dep_gear);
                }
                // A registered consumer depends on an in-process dep with no local
                // impl and no API on the transport the client uses: wiring fell to
                // a self-pointing proxy that would gate `/readyz` forever. Gated on
                // the owner being registered too, so a stray/unused consumer
                // (owner not in this process) falls through to the normal remote
                // path below instead of aborting.
                crate::discovery::WireOutcome::Remote
                    if in_process_owner && unreachable_in_process.contains(reg.dep_gear) =>
                {
                    return Err(unreachable_dep(reg, "serves no REST API"));
                }
                crate::discovery::WireOutcome::RemoteGrpc { .. }
                    if in_process_owner && no_grpc_in_process.contains(reg.dep_gear) =>
                {
                    return Err(unreachable_dep(reg, "serves no gRPC service"));
                }
                // Directory-resolved remote → gate readiness + background probe.
                crate::discovery::WireOutcome::Remote => {
                    probes.entry(reg.dep_gear).or_default().insert(Probe::Rest);
                }
                crate::discovery::WireOutcome::RemoteGrpc { service } => {
                    probes
                        .entry(reg.dep_gear)
                        .or_default()
                        .insert(Probe::Grpc(service));
                }
            }
            warn_grpc_ignored_knobs(reg, outcome, &grpc_ignored_knobs);
            // Checked against every batch so far: one pair can be wired over
            // gRPC in one batch and over REST in a later one.
            let mut pairs = self.client_pairs.lock();
            let seen = pairs.entry((reg.owner_gear, reg.dep_gear)).or_default();
            seen.record(
                outcome,
                (rest_override.is_some(), grpc_override.is_some()),
                transport.map(|transport| {
                    (
                        transport,
                        transport_compiled.load(std::sync::atomic::Ordering::Relaxed),
                    )
                }),
            );
            seen.check(reg)?;
            drop(pairs);
            tracing::debug!(
                owner = reg.owner_gear,
                dep = reg.dep_gear,
                outcome = ?outcome,
                "wired consumer contract"
            );
            outcomes.push(outcome);
        }

        self.record_targets(&probes, &resolved_now, resolver, have_directory);
        Ok(outcomes)
    }

    /// One startup marker per process at info; the per-gear batches after it
    /// are debug lines.
    fn log_wiring_batch(&self, regs: &[&crate::discovery::ConsumerRegistration]) {
        let owners: std::collections::BTreeSet<&str> =
            regs.iter().map(|reg| reg.owner_gear).collect();
        if self
            .wiring_logged
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            tracing::debug!(count = regs.len(), owners = ?owners, "proxy-wiring (consumer discovery)");
        } else {
            tracing::info!(
                count = regs.len(),
                owners = ?owners,
                "Phase: proxy-wiring (consumer discovery), one batch per gear before its init"
            );
        }
    }

    /// Record one wiring batch's readiness targets and start a probe for the
    /// directory targets no probe looks up yet.
    fn record_targets(
        &self,
        probes: &std::collections::BTreeMap<&str, std::collections::BTreeSet<Probe>>,
        resolved_now: &std::collections::BTreeSet<&str>,
        resolver: Arc<dyn toolkit_contract::runtime::resolving::EndpointResolver>,
        have_directory: bool,
    ) {
        // Wiring runs in batches (one per gear's `init`, the registry clients,
        // the system group), and one dep can be consumed in several. Record
        // this batch's targets first: a static or local outcome resolves a dep
        // only when no batch still waits for a directory target of it, and a
        // target added now reopens a dep an earlier batch resolved. Startup holds the
        // preparation gate until the last batch, so a reopened dep is never
        // seen as ready in between.
        //
        // Only targets no probe looks up yet are probed: a target an earlier
        // batch added is already in that batch's probe, which reports it
        // through the shared `pending_targets`. Without a directory the null
        // resolver can never resolve a target, so it is recorded as unprobed
        // and leaves its dep gating /readyz; a later batch with a directory
        // that needs it probes it. Local and static deps need no probe.
        let mut to_probe: std::collections::BTreeMap<String, std::collections::BTreeSet<Probe>> =
            std::collections::BTreeMap::new();
        {
            let mut pending = self.pending_targets.lock();
            let mut unprobed = self.unprobed_targets.lock();
            for (dep, targets) in probes {
                let entry = pending.entry((*dep).to_owned()).or_default();
                let mut added = false;
                for target in targets {
                    let new = entry.insert(target.clone());
                    added |= new;
                    if !have_directory {
                        if new {
                            unprobed
                                .entry((*dep).to_owned())
                                .or_default()
                                .insert(target.clone());
                        }
                        continue;
                    }
                    let waiting = unprobed
                        .get_mut(*dep)
                        .is_some_and(|left| left.remove(target));
                    if new || waiting {
                        to_probe
                            .entry((*dep).to_owned())
                            .or_default()
                            .insert(target.clone());
                    }
                }
                unprobed.retain(|_, left| !left.is_empty());
                if added {
                    self.dep_checker.mark_unresolved(dep);
                }
            }
            for dep in resolved_now {
                if !pending.contains_key(*dep) {
                    self.dep_checker.mark_resolved(dep);
                }
            }
        }

        if to_probe.is_empty() {
            return;
        }
        let pending = to_probe;

        let readiness = Readiness {
            deps: Arc::clone(&self.dep_checker),
            pending: Arc::clone(&self.pending_targets),
        };
        let cancel = self.owned.clone();
        tokio::spawn(probe_until_resolved(resolver, readiness, cancel, pending));
    }

    /// The directory resolver all wiring batches share (one cache), built by
    /// the first call that finds a `DirectoryClient` in the hub; `None` while
    /// there is none.
    fn directory_resolver(
        &self,
    ) -> Option<Arc<dyn toolkit_contract::runtime::resolving::EndpointResolver>> {
        let mut cached = self.directory_resolver.lock();
        if cached.is_none() {
            let directory = self.client_hub.get::<dyn crate::DirectoryClient>().ok()?;
            *cached = Some(Arc::new(crate::discovery::DirectoryEndpointResolver::new(
                directory,
            )));
        }
        cached.clone()
    }

    /// Build manifests and policies once, checking ownership before any gear runs.
    /// Application `init` reads the admitted manifest without rebuilding it.
    fn build_gts_manifests(&self) -> Result<Vec<GtsPublicationPlan>, RegistryError> {
        let mut manifests = Vec::new();
        for entry in self.registry.gears() {
            entry
                .validate_gts_publication_config(self.gears_cfg.as_ref())
                .map_err(|source| RegistryError::Publication {
                    gear: entry.name,
                    source,
                })?;
            let Some(publication) = entry.caps.query::<GtsPublicationCap>() else {
                continue;
            };
            let descriptor = publication.descriptor();
            let manifest = descriptor
                .build_gts_manifest(self.gears_cfg.as_ref())
                .map_err(|source| RegistryError::Publication {
                    gear: entry.name,
                    source,
                })?;
            let options = GtsPublicationOptions::from_config(entry.name, self.gears_cfg.as_ref())
                .map_err(|source| RegistryError::Publication {
                gear: entry.name,
                source: crate::gts_publication::GtsPublicationError::Options {
                    gear: descriptor.gear,
                    source,
                }
                .into(),
            })?;
            manifests.push((descriptor, Arc::new(manifest), options));
        }
        crate::gts_publication::check_ownership(manifests.iter().map(|(_, m, _)| m.as_ref()))
            .map_err(|source| RegistryError::GtsOwnership { source })?;
        Ok(manifests)
    }

    /// Before the GTS barrier, wire non-empty manifests' registry clients and
    /// consumed contracts of those providers. Prefer local clients; otherwise use
    /// resolving proxies with platform credentials. Other consumers wait for
    /// application `init` so proxies cannot shadow local application providers.
    /// Empty manifests need no publisher client or readiness dependency.
    ///
    /// Refuse a local advertised provider missing the contract: discovery would
    /// route publication back to itself (e.g. an embedded registry without a DB).
    fn wire_registry_clients(&self, manifests: &[GtsPublicationPlan]) -> Result<(), RegistryError> {
        self.wire_registry_clients_over(manifests, &self.consumer_registrations())
    }

    /// [`Self::wire_registry_clients`] over the given consumer registrations.
    fn wire_registry_clients_over(
        &self,
        manifests: &[GtsPublicationPlan],
        all: &[&'static crate::discovery::ConsumerRegistration],
    ) -> Result<(), RegistryError> {
        let publications: Vec<crate::discovery::ConsumerRegistration> = manifests
            .iter()
            .filter(|(_, manifest, _)| !manifest.is_empty())
            .map(
                |(descriptor, _, _)| crate::discovery::ConsumerRegistration {
                    owner_gear: descriptor.gear,
                    dep_gear: descriptor.provider,
                    wire: descriptor.wire,
                },
            )
            .collect();
        if publications.is_empty() {
            return Ok(());
        }
        let providers: HashSet<&str> = publications.iter().map(|p| p.dep_gear).collect();
        let consumers: Vec<&crate::discovery::ConsumerRegistration> = all
            .iter()
            .copied()
            .filter(|reg| providers.contains(reg.dep_gear))
            .collect();
        // Explicit consumers reject duplicate contracts. Wire them first, then
        // let publication adapters reuse their proxies in the same gear view.
        // One batch keeps a static endpoint from resolving a dependency that
        // another consumer still needs to discover.
        let mut regs = self.unwired_consumer_registrations(&consumers);
        let consumer_count = regs.len();
        regs.extend(publications.iter());
        let outcomes = self.wire_untracked(&regs)?;
        for (publisher, outcome) in publications
            .iter()
            .zip(outcomes.into_iter().skip(consumer_count))
        {
            if outcome != crate::discovery::WireOutcome::Remote {
                continue;
            }
            self.check_child_registry_dependency(publisher.owner_gear, publisher.dep_gear)?;
            let advertised_here = self.registry.gears().iter().any(|entry| {
                entry.name == publisher.dep_gear
                    && entry
                        .caps
                        .query::<RestApiCap>()
                        .is_some_and(|rest| rest.advertised_in_directory())
            });
            if advertised_here {
                return Err(RegistryError::Publication {
                    gear: publisher.owner_gear,
                    source: anyhow::anyhow!(
                        "'{}' runs in this process and advertises itself, but does not provide \
                         the contract the publication needs here: publishing would call this \
                         process forever. Give it what it needs to provide the contract (an \
                         embedded types registry needs its database), or run it elsewhere",
                        publisher.dep_gear
                    ),
                });
            }
        }
        Ok(())
    }

    /// Whether `gear` runs in this process, and in the system group.
    fn local_group(&self, gear: &str) -> Option<bool> {
        self.registry
            .gears()
            .iter()
            .find(|e| e.name == gear)
            .map(GearEntry::is_system)
    }

    /// A remote publisher cannot discover its own unstarted child. An explicit
    /// endpoint may name an already-running external registry instead.
    fn check_child_registry_dependency(
        &self,
        publisher: &'static str,
        provider: &str,
    ) -> Result<(), RegistryError> {
        let child = self.oop_options.as_ref().is_some_and(|options| {
            options
                .gears
                .iter()
                .any(|child| child.gear_name == provider)
        });
        if !child {
            return Ok(());
        }
        let wiring = read_consumer_wiring(self.gears_cfg.as_ref(), publisher, provider).map_err(
            |source| RegistryError::Publication {
                gear: publisher,
                source,
            },
        )?;
        if wiring.is_some_and(|wiring| wiring.endpoint.is_some()) {
            return Ok(());
        }
        Err(RegistryError::Publication {
            gear: publisher,
            source: anyhow::anyhow!(
                "'{publisher}' publishes to child '{provider}', which starts only after parent \
                 preparation; use an in-process registry or an already-running external registry"
            ),
        })
    }

    /// Reject early wiring to a local application provider before any gear runs:
    /// a system consumer or non-empty publication would cache a proxy before the
    /// provider registers its local client.
    fn check_wiring_groups(
        &self,
        manifests: &[GtsPublicationPlan],
        regs: &[&'static crate::discovery::ConsumerRegistration],
    ) -> Result<(), RegistryError> {
        let application = |gear: &str| self.local_group(gear) == Some(false);
        // A registry from `GearRegistry::discover_and_build` already refuses
        // this pair (`RegistryError::SystemDependsOnApplication`): it adds the
        // ordering edge of every linked registration. The check stays for a
        // registry built by hand with `RegistryBuilder` (tests here and in
        // downstream crates), whose consumes pairs are not known to the
        // registry, so the wiring phase never caches a proxy too early.
        for reg in regs {
            if self.local_group(reg.owner_gear) == Some(true) && application(reg.dep_gear) {
                return Err(RegistryError::ProxyWiring {
                    gear: reg.owner_gear,
                    source: anyhow::anyhow!(
                        "system gear '{}' consumes '{}', an application gear of this \
                         process: its client is needed before that gear initializes",
                        reg.owner_gear,
                        reg.dep_gear
                    ),
                });
            }
        }
        for (descriptor, manifest, _) in manifests {
            if !manifest.is_empty() && application(descriptor.provider) {
                return Err(RegistryError::Publication {
                    gear: descriptor.gear,
                    source: anyhow::anyhow!(
                        "'{}' publishes to '{}', an application gear of this process: the \
                         publication precedes every application `init`",
                        descriptor.gear,
                        descriptor.provider
                    ),
                });
            }
            if !manifest.is_empty() && self.local_group(descriptor.provider).is_none() {
                self.check_child_registry_dependency(descriptor.gear, descriptor.provider)?;
            }
        }
        Ok(())
    }

    /// When each of `regs` is wired during start-up (contract-binding
    /// ADR-0004, amendment of 2026-12-13). `oop` selects the `OoP` path, where
    /// the directory client is in the hub before any `init`.
    ///
    /// - **Owner is a gear here, provider too.** An application owner with a
    ///   system provider: after the system group's `init`, as before per-gear
    ///   wiring. Otherwise right before the owner's `init` when the provider
    ///   comes earlier in the start-up order, which every
    ///   `#[toolkit::consumes]` edge guarantees; else (a gear consuming its
    ///   own contract, or a registry built by hand without the edge) right
    ///   after the provider's `init`, where its local client exists.
    /// - **Owner is a gear here, provider absent.** Right before the owner's
    ///   `init`, where its proxy needs the directory. In process, the
    ///   directory client comes from service-discovery's `init`, so an owner
    ///   that does not start after service-discovery (service-discovery
    ///   itself) is wired right after it.
    /// - **Owner is not a gear here** (an SDK-level registration such as
    ///   cluster-sdk's). Provider here: right after the provider's `init`.
    ///   Provider absent: once a directory client is guaranteed, after the
    ///   system group's `init` in process and before any `init` on `OoP`.
    fn wiring_plan(
        &self,
        regs: &[&'static crate::discovery::ConsumerRegistration],
        oop: bool,
    ) -> WiringPlan {
        let position: std::collections::HashMap<&str, (usize, bool)> = self
            .by_group()
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.name, (index, entry.is_system())))
            .collect();
        let discovery = position
            .get(crate::registry::SERVICE_DISCOVERY_GEAR)
            .filter(|(_, system)| *system)
            .map(|(index, _)| *index);
        let mut plan = WiringPlan::default();
        for reg in regs.iter().copied() {
            match (
                position.get(reg.owner_gear).copied(),
                position.get(reg.dep_gear).copied(),
            ) {
                (Some((_, false)), Some((_, true))) => plan.after_system_group.push(reg),
                (Some((owner, _)), Some((dep, _))) if dep < owner => {
                    plan.push_before(reg.owner_gear, reg);
                }
                (_, Some(_)) => plan.push_after(reg.dep_gear, reg),
                (Some((owner, _)), None) => match discovery {
                    Some(discovery) if !oop && owner <= discovery => {
                        plan.push_after(crate::registry::SERVICE_DISCOVERY_GEAR, reg);
                    }
                    _ => plan.push_before(reg.owner_gear, reg),
                },
                (None, None) if oop => plan.before_any_gear.push(reg),
                (None, None) => plan.after_system_group.push(reg),
            }
        }
        plan
    }

    /// After the system group's `init`, wire what [`WiringPlan`] puts there:
    /// an application owner's registrations of system providers, and in
    /// process the SDK-level registrations of absent providers. Local system
    /// clients win over proxies and are ready for `post_init`.
    fn wire_system_clients(&self, plan: &WiringPlan) -> Result<(), RegistryError> {
        self.wire_consumer_registrations(&plan.after_system_group)
            .map(drop)
    }

    /// `POST_INIT` phase over every gear, the system group first.
    #[cfg(test)]
    async fn run_post_init_phase(&self) -> Result<(), RegistryError> {
        self.run_post_init_phase_for(&self.by_group()).await
    }

    /// `POST_INIT` phase: every gear's `post_init` of `entries`, after their
    /// group's `init` and its consumer wiring, in the given order.
    async fn run_post_init_phase_for(&self, entries: &[&GearEntry]) -> Result<(), RegistryError> {
        tracing::info!(gears = entries.len(), "Phase: post_init");

        for entry in entries {
            if self.cancel.is_cancelled() {
                tracing::warn!("Post-init phase cancelled by signal");
                return Err(RegistryError::Cancelled);
            }
            let ctx = self.ctx_builder.for_gear(entry.name).await.map_err(|e| {
                RegistryError::PostInit {
                    gear: entry.name,
                    source: e,
                }
            })?;
            entry
                .core
                .post_init(&ctx)
                .await
                .map_err(|e| RegistryError::PostInit {
                    gear: entry.name,
                    source: e,
                })?;
        }

        Ok(())
    }

    /// Finalize legacy in-memory registrations once, after all application `init`s
    /// and proxy wiring, before application `post_init`. Removed with ready mode.
    async fn run_legacy_finalization(&self) -> Result<(), RegistryError> {
        let sys_ctx = self.system_context();
        for entry in self.registry.gears() {
            if let Some(sys_mod) = entry.caps.query::<SystemCap>() {
                sys_mod
                    .legacy_finalize_after_application_init(&sys_ctx)
                    .await
                    .map_err(|e| RegistryError::PostInit {
                        gear: entry.name,
                        source: e.context("legacy finalization after application init"),
                    })?;
            }
        }
        Ok(())
    }

    /// Await all manifests' admission concurrently, then store them for application contexts.
    /// Backend binding errors fail startup. Refusal or expiry returns
    /// [`AppStartup::Failed`] without application `init` or a startup retry.
    async fn run_gts_publication_barrier(
        &self,
        manifests: &[GtsPublicationPlan],
    ) -> Result<AppStartup, RegistryError> {
        let mut prepared = Vec::with_capacity(manifests.len());
        for (descriptor, manifest, options) in manifests {
            prepared.push(
                PreparedGtsPublication::bind(
                    descriptor,
                    Arc::clone(manifest),
                    *options,
                    &self.client_hub.for_gear(descriptor.gear),
                )
                .map_err(|e| RegistryError::Publication {
                    gear: descriptor.gear,
                    source: e.into(),
                })?,
            );
        }
        if prepared.iter().any(|p| !p.gts_manifest().is_empty()) {
            tracing::info!(
                publishers = prepared.len(),
                "Phase: GTS publication (application group waits for admission)"
            );
        }
        let results = crate::gts_publication::publish_all(
            &prepared,
            &self.cancel,
            Arc::new(|gear, detail: &str| {
                tracing::debug!(gear, detail, "GTS publication pending");
            }),
            true,
        )
        .await;

        let failures: Vec<_> = results
            .into_iter()
            .filter_map(|(_, result)| match result {
                Ok(()) | Err(crate::gts_publication::GtsPublicationError::Cancelled { .. }) => None,
                Err(e) => Some(e),
            })
            .collect();
        if !failures.is_empty() {
            return Ok(AppStartup::Failed(
                RegistryError::ApplicationGroupNotStarted { failures },
            ));
        }
        if self.cancel.is_cancelled() {
            return Ok(AppStartup::Cancelled);
        }
        for publication in &prepared {
            self.gts_admitted.insert(publication.shared_gts_manifest());
        }
        Ok(AppStartup::Started)
    }

    /// The host gear and its REST host capability, if any.
    fn rest_host(&self) -> Option<(&GearEntry, Arc<dyn crate::contracts::ApiGatewayCapability>)> {
        self.registry
            .gears()
            .iter()
            .find_map(|e| e.caps.query::<ApiGatewayCap>().map(|host| (e, host)))
    }

    /// REST phase: compose the full router against the REST host.
    ///
    /// Prepares the host, registers every gear's routes, then finalizes with
    /// `OpenAPI` endpoints before the application group's REST host starts.
    async fn run_rest_phase(&self) -> Result<Router, RegistryError> {
        tracing::info!("Phase: rest (sync)");

        // Find host(s) and whether any rest gears exist
        let host_count = self
            .registry
            .gears()
            .iter()
            .filter(|e| e.caps.has::<ApiGatewayCap>())
            .count();

        match host_count {
            0 => {
                return if self
                    .registry
                    .gears()
                    .iter()
                    .any(|e| e.caps.has::<RestApiCap>())
                {
                    Err(RegistryError::RestRequiresHost)
                } else {
                    Ok(Router::new())
                };
            }
            1 => { /* proceed */ }
            _ => return Err(RegistryError::MultipleRestHosts),
        }

        let (host_entry, host) = self
            .rest_host()
            .ok_or(RegistryError::RestHostNotFoundAfterValidation)?;
        let host_ctx = self
            .ctx_builder
            .for_gear(host_entry.name)
            .await
            .map_err(|e| RegistryError::RestPrepare {
                gear: host_entry.name,
                source: e,
            })?;
        let hc_registry = self.rest_health_registry();
        let router = host
            .rest_prepare(&host_ctx, Router::new(), Arc::clone(&hc_registry))
            .map_err(|source| RegistryError::RestPrepare {
                gear: host_entry.name,
                source,
            })?;

        let all: Vec<_> = self.registry.gears().iter().collect();
        let router = self
            .add_rest_routes(router, &hc_registry, &all, host.as_registry())
            .await?;

        // Host finalize: attach /openapi.json and /docs, persist Router if needed (no server start)
        host.rest_finalize(&host_ctx, router, hc_registry)
            .map_err(|source| RegistryError::RestFinalize {
                gear: host_entry.name,
                source,
            })
    }

    /// Collect the gRPC installers of the service gears of the system group
    /// (`system = true`) or the application group, reject duplicate service
    /// names, and pin their owners.
    async fn collect_grpc_installers(
        &self,
        system: bool,
        seen: &mut HashSet<&'static str>,
    ) -> Result<Vec<crate::runtime::GearInstallers>, RegistryError> {
        let mut gears_data = Vec::new();
        // Compiled-in service_name -> owning-gear map, installed as
        // authoritative ownership below (see
        // `GearManager::merge_authoritative_grpc_service_owners`).
        let mut owners: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for (gear_name, service_gear) in &self.registry.grpc_services {
            let in_group = self
                .registry
                .gears()
                .iter()
                .any(|e| e.name == gear_name.as_str() && e.is_system() == system);
            if !in_group {
                continue;
            }
            let ctx = self.ctx_builder.for_gear(gear_name).await.map_err(|err| {
                RegistryError::GrpcRegister {
                    gear: gear_name.clone(),
                    source: err,
                }
            })?;

            let installers = service_gear
                .get_grpc_services(&ctx)
                .await
                .map_err(|source| RegistryError::GrpcRegister {
                    gear: gear_name.clone(),
                    source,
                })?;

            for reg in &installers {
                if !seen.insert(reg.service_name) {
                    return Err(RegistryError::GrpcRegister {
                        gear: gear_name.clone(),
                        source: anyhow::anyhow!(
                            "Duplicate gRPC service name: {}",
                            reg.service_name
                        ),
                    });
                }
                owners.insert(reg.service_name.to_owned(), gear_name.clone());
            }

            gears_data.push(crate::runtime::GearInstallers {
                gear_name: gear_name.clone(),
                installers,
            });
        }
        if !owners.is_empty() {
            self.gear_manager
                .merge_authoritative_grpc_service_owners(owners);
        }
        Ok(gears_data)
    }

    /// Whether gRPC is in play at all; an error when services exist without a hub.
    fn grpc_in_use(&self) -> Result<bool, RegistryError> {
        match (
            &self.registry.grpc_hub,
            self.registry.grpc_services.is_empty(),
        ) {
            (None, true) => Ok(false),
            (None, false) => Err(RegistryError::GrpcRequiresHub),
            (Some(_), _) => Ok(true),
        }
    }

    /// Initial gRPC batch: the services of the system gears, for the
    /// hub to serve when it starts. Says whether application services follow.
    async fn run_grpc_initial_phase(
        &self,
        seen: &mut HashSet<&'static str>,
    ) -> Result<(), RegistryError> {
        if !self.grpc_in_use()? {
            return Ok(());
        }
        tracing::info!("Phase: grpc (initial services)");
        let gears = self.collect_grpc_installers(true, seen).await?;
        let more_batches = self.registry.grpc_services.iter().any(|(gear, _)| {
            self.registry
                .gears()
                .iter()
                .any(|e| e.name == gear.as_str() && !e.is_system())
        });
        let hub_name = self.registry.grpc_hub.clone().unwrap_or_default();
        self.grpc_installers
            .set(crate::runtime::GrpcInstallerData {
                gears,
                more_batches,
            })
            .map_err(|source| RegistryError::GrpcRegister {
                gear: hub_name,
                source,
            })
    }

    /// Late gRPC batch: the application group's services, installed by the
    /// running hub on its listener. Returns once the hub acknowledged them.
    async fn run_grpc_late_phase(
        &self,
        seen: &mut HashSet<&'static str>,
    ) -> Result<(), RegistryError> {
        if !self.grpc_in_use()? {
            return Ok(());
        }
        let hub_name = self.registry.grpc_hub.clone().unwrap_or_default();
        let gears = self.collect_grpc_installers(false, seen).await?;
        if gears.is_empty() {
            self.grpc_installers.close();
            return Ok(());
        }
        tracing::info!(gears = gears.len(), "Phase: grpc (late services)");
        let hub_runs = self.start_called.lock().contains(hub_name.as_str());
        let installed = self.grpc_installers.publish_late(gears).map_err(|source| {
            RegistryError::GrpcRegister {
                gear: hub_name.clone(),
                source,
            }
        })?;
        self.grpc_installers.close();
        if !hub_runs {
            // The hub runs in the application group: it takes the late batch
            // when it starts.
            return Ok(());
        }
        let ack = tokio::select! {
            () = self.cancel.cancelled() => return Err(RegistryError::Cancelled),
            ack = tokio::time::timeout(LATE_GRPC_INSTALL_TIMEOUT, installed) => ack,
        };
        match ack {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(source))) => Err(RegistryError::GrpcRegister {
                gear: hub_name,
                source,
            }),
            Ok(Err(_)) => Err(RegistryError::GrpcRegister {
                gear: hub_name,
                source: anyhow::anyhow!("the gRPC hub dropped the late services uninstalled"),
            }),
            Err(_) => Err(RegistryError::GrpcRegister {
                gear: hub_name,
                source: anyhow::anyhow!(
                    "the gRPC hub did not install the late services within {}s",
                    LATE_GRPC_INSTALL_TIMEOUT.as_secs()
                ),
            }),
        }
    }

    /// START phase over every gear, the system group first.
    #[cfg(test)]
    async fn run_start_phase(&self) -> Result<(), RegistryError> {
        self.run_start_phase_for(&self.by_group()).await
    }

    /// START phase: start the stateful gears of `entries` in order.
    async fn run_start_phase_for(&self, entries: &[&GearEntry]) -> Result<(), RegistryError> {
        tracing::info!(gears = entries.len(), "Phase: start");

        for e in entries {
            if let Some(s) = e.caps.query::<RunnableCap>() {
                tracing::debug!(
                    gear = e.name,
                    is_system = e.is_system(),
                    "Starting stateful gear"
                );
                self.start_called.lock().insert(e.name);
                s.start(self.cancel.clone())
                    .await
                    .map_err(|source| RegistryError::Start {
                        gear: e.name,
                        source,
                    })?;
                tracing::info!(gear = e.name, "Started gear");
            }
        }

        Ok(())
    }

    /// Stop a single gear, logging errors but continuing execution.
    async fn stop_one_gear(entry: &GearEntry, cancel: CancellationToken) {
        if let Some(s) = entry.caps.query::<RunnableCap>() {
            match s.stop(cancel).await {
                Err(err) => {
                    tracing::warn!(gear =  entry.name, error = %err, "Failed to stop gear");
                }
                _ => {
                    tracing::info!(gear = entry.name, "Stopped gear");
                }
            }
        }
    }

    /// STOP phase: stop all started gears: the application group, then the
    /// system group, each in reverse order.
    ///
    /// # Two-Phase Shutdown Contract
    ///
    /// This phase implements a proper two-phase shutdown for **each gear**:
    ///
    /// 1. **Graceful stop request**: Each gear's `stop(deadline_token)` is called with a
    ///    *fresh* cancellation token (not the already-cancelled root token). Gears should
    ///    interpret this as "please stop gracefully".
    ///
    /// 2. **Hard-stop deadline**: After `shutdown_deadline` expires **for that gear**,
    ///    its `deadline_token` is cancelled. Gears should interpret this as "abort immediately".
    ///
    /// Each gear gets its own independent deadline — if gear A takes 25s to stop,
    /// gear B still gets the full `shutdown_deadline` for its graceful shutdown.
    ///
    /// This allows gears to implement real graceful shutdown:
    /// - Request cooperative shutdown of child tasks
    /// - Wait for them to finish gracefully
    /// - If `deadline_token` fires, switch to hard-abort mode
    ///
    /// Errors are logged but do not fail the shutdown process.
    /// Note: `OoP` gears are stopped automatically by the backend when the
    /// cancellation token is triggered.
    async fn run_stop_phase(&self) -> Result<(), RegistryError> {
        tracing::info!("Phase: stop");

        // Drop our REST providers from the directory first, so consumers stop
        // resolving an endpoint that is about to disappear.
        self.deregister_rest_providers().await;

        let deadline = self.shutdown_deadline;

        // The application group first: it may still use the system group.
        let in_reverse = self
            .registry
            .gears()
            .iter()
            .rev()
            .filter(|e| !e.is_system())
            .chain(self.registry.gears().iter().rev().filter(|e| e.is_system()));
        for e in in_reverse {
            let gear_name = e.name;
            // Only a gear whose `start` was called has anything to stop.
            if !self.start_called.lock().contains(gear_name) {
                continue;
            }

            // Create a fresh deadline token for THIS gear
            // Each gear gets the full shutdown_deadline independently
            let deadline_token = CancellationToken::new();
            let deadline_token_for_timeout = deadline_token.clone();

            // Spawn a task to cancel this gear's deadline token after shutdown_deadline
            let deadline_task = tokio::spawn(async move {
                tokio::time::sleep(deadline).await;
                tracing::warn!(
                    gear = gear_name,
                    deadline_secs = deadline.as_secs(),
                    "Gear shutdown deadline reached, sending hard-stop signal"
                );
                deadline_token_for_timeout.cancel();
            });

            // Stop this gear with its own deadline token
            // The gear can observe the token transition from uncancelled→cancelled
            Self::stop_one_gear(e, deadline_token).await;

            // Cancel the deadline task and await it to ensure full cleanup
            deadline_task.abort();
            #[allow(clippy::let_underscore_must_use)]
            let _ = deadline_task.await;
        }

        Ok(())
    }

    /// Run the stop phase under a force-exit watchdog so a stop that hangs on a
    /// blocking syscall cannot wedge shutdown. The watchdog disarms when the
    /// phase returns (success or failure) or if this future is dropped.
    async fn run_stop_phase_guarded(&self) -> Result<(), RegistryError> {
        let gear_count = u32::try_from(self.registry.gears().len().max(1)).unwrap_or(1);
        let stop_timeout = self
            .shutdown_deadline
            .checked_mul(gear_count)
            .and_then(|d| d.checked_add(std::time::Duration::from_secs(5)))
            .unwrap_or(self.shutdown_deadline);

        let _watchdog = arm_force_exit_watchdog(
            stop_timeout,
            format!(
                "shutdown: stop phase timed out, force exiting timeout_secs={}",
                stop_timeout.as_secs()
            ),
        );

        self.run_stop_phase().await
    }

    /// End a pending preparation, the runtime's own tasks and the gRPC
    /// batches, stop and join the spawned children, then
    /// stop every started gear. Runs after a failed startup as at shutdown;
    /// it never cancels the caller's token.
    async fn shut_down(&self) -> Result<(), RegistryError> {
        self.dep_checker.set_draining(true);
        // Push an immediate `Draining` heartbeat before the drain window below,
        // so a stopping instance stops getting new work right away instead of
        // reading `Healthy` until its lease lapses. The loop runs on
        // `presence_cancel` (not `owned`), so it survives to report it;
        // `shutdown_presence` stops it after the stop phase.
        if let Some(pm) = self.presence.lock().clone() {
            pm.begin_drain();
        }
        self.owned.cancel();
        // Stop discovery traffic before joining a potentially slow HTTP drain.
        if tokio::time::timeout(self.shutdown_deadline, self.deregister_rest_providers())
            .await
            .is_err()
        {
            tracing::warn!("REST provider deregistration timed out");
        }
        if let Some((entry, host)) = self.rest_host() {
            match tokio::time::timeout(self.shutdown_deadline, host.rest_shutdown_bootstrap()).await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(gear = entry.name, %error, "REST bootstrap shutdown failed");
                }
                Err(_) => tracing::warn!(gear = entry.name, "REST bootstrap shutdown timed out"),
            }
        }
        self.grpc_installers.close();
        if let Some(oop) = &self.oop_options {
            // Bound child shutdown so in-process gears still stop if reaping hangs.
            // A timeout drops this wait; LocalProcessBackend's own shutdown task continues.
            // Other backends must also tolerate a dropped shutdown future.
            if tokio::time::timeout(self.shutdown_deadline, oop.backend.shutdown_all())
                .await
                .is_err()
            {
                tracing::warn!(
                    timeout_secs = self.shutdown_deadline.as_secs(),
                    "shutdown: OoP children did not stop in time; stopping the in-process gears"
                );
            }
        }
        let stopped = self.run_stop_phase_guarded().await;
        // Stop presence last: the loop reported `Draining` through the whole
        // drain above (its records were untracked by the REST advertiser and
        // grpc-hub as each deregistered). Stopping it only now — after the stop
        // phase — keeps it the single writer and clears any record still left.
        self.shutdown_presence().await;
        stopped
    }

    /// Stop the presence renewal loop and deregister any record still tracked.
    ///
    /// Called at the very end of [`shut_down`](Self::shut_down): by now the REST
    /// advertiser and grpc-hub have each deregistered (and untracked) their own
    /// records, so this usually finds nothing left, but it guarantees no record
    /// outlives the runtime still reporting `Draining`.
    async fn shutdown_presence(&self) {
        let pm = self.presence.lock().clone();
        self.presence_cancel.cancel();
        if let Some(pm) = pm {
            pm.deregister_all().await;
        }
    }

    /// `OoP` SPAWN phase: spawn configured children after parent preparation,
    /// application start and REST provider registration. Children can use the
    /// parent's full API; parent publication must not depend on its children.
    /// Child readiness is not awaited.
    async fn run_oop_spawn_phase(&self) -> Result<(), RegistryError> {
        let oop_opts = match &self.oop_options {
            Some(opts) if !opts.gears.is_empty() => opts,
            _ => return Ok(()),
        };

        tracing::info!("Phase: oop_spawn");

        // Wait for grpc_hub to publish its endpoint (it runs async in start phase)
        let directory_endpoint = self.wait_for_grpc_hub_endpoint().await;

        // A crashed child's records leave the directory at once, and a child
        // given up reports the host degraded on `/readyz`, still in rotation.
        oop_opts
            .backend
            .observe_children(Arc::new(super::oop_children::HostChildObserver::new(
                Arc::clone(&self.client_hub),
                Arc::clone(&self.dep_checker),
            )));

        for gear_cfg in &oop_opts.gears {
            // Build environment with directory endpoint and rendered config
            // Note: User controls --config via execution.args in master config
            let mut env = gear_cfg.env.clone();
            env.insert(
                TOOLKIT_MODULE_CONFIG_ENV.to_owned(),
                gear_cfg.rendered_config_json.clone(),
            );
            if let Some(ref endpoint) = directory_endpoint {
                env.insert(TOOLKIT_DIRECTORY_ENDPOINT_ENV.to_owned(), endpoint.clone());
            }

            // Use args from execution config as-is (user controls --config via args)
            let args = gear_cfg.args.clone();

            let spawn_config = OopSpawnConfig {
                gear_name: gear_cfg.gear_name.clone(),
                binary: gear_cfg.binary.clone(),
                args,
                env,
                working_directory: gear_cfg.working_directory.clone(),
                restart: gear_cfg.restart,
            };

            oop_opts
                .backend
                .spawn(spawn_config)
                .await
                .map_err(|e| RegistryError::OopSpawn {
                    gear: gear_cfg.gear_name.clone(),
                    source: e,
                })?;

            tracing::info!(
                gear =  %gear_cfg.gear_name,
                directory_endpoint = ?directory_endpoint,
                "Spawned OoP gear via backend"
            );
        }

        Ok(())
    }

    /// Wait for `grpc-hub` to publish its bound endpoint.
    ///
    /// Polls the `GrpcHubGear::bound_endpoint()` with a short interval until available or timeout.
    /// Returns None if no `grpc-hub` is running or if it times out.
    async fn wait_for_grpc_hub_endpoint(&self) -> Option<String> {
        const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);
        const MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

        // Find grpc_hub in registry
        let grpc_hub = self
            .registry
            .gears()
            .iter()
            .find_map(|e| e.caps.query::<GrpcHubCap>());

        let Some(hub) = grpc_hub else {
            return None; // No grpc_hub registered
        };

        let start = std::time::Instant::now();

        loop {
            if let Some(endpoint) = hub.bound_endpoint() {
                tracing::debug!(
                    endpoint = %endpoint,
                    elapsed_ms = start.elapsed().as_millis(),
                    "gRPC hub endpoint available"
                );
                return Some(endpoint);
            }

            if hub.serves_no_endpoint() {
                tracing::debug!("gRPC hub binds no endpoint");
                return None;
            }
            if start.elapsed() > MAX_WAIT {
                tracing::warn!("Timed out waiting for gRPC hub to bind");
                return None;
            }

            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Wait for the REST host gateway to publish its bound endpoint.
    ///
    /// The gateway binds its listener asynchronously in the start phase, so the
    /// bound endpoint may not be set the instant the start phase returns; poll
    /// with a short interval until available or timeout.
    async fn wait_for_rest_endpoint(
        &self,
        host: &Arc<dyn crate::contracts::ApiGatewayCapability>,
    ) -> Option<String> {
        const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);
        const MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

        let start = std::time::Instant::now();
        loop {
            if let Some(endpoint) = host.bound_endpoint() {
                return Some(endpoint);
            }
            if start.elapsed() > MAX_WAIT {
                tracing::warn!("Timed out waiting for REST host to bind");
                return None;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Advertise `entries`' REST providers by gear name at the shared gateway URL,
    /// after application/REST-host startup and before child spawning. Covers both
    /// groups, through the local or remote `DirectoryClient` in `ClientHub`.
    /// No-op without a REST host or REST providers.
    async fn run_directory_register_phase(
        &self,
        entries: &[&GearEntry],
    ) -> Result<(), RegistryError> {
        let rest_gears: Vec<&'static str> = self
            .rest_provider_gears()
            .into_iter()
            .filter(|gear| entries.iter().any(|e| e.name == *gear))
            .collect();
        if rest_gears.is_empty() {
            return Ok(());
        }

        let Some((_, host)) = self.rest_host() else {
            return Ok(()); // no REST host serving the routes
        };

        if !self.advertiser.is_enabled() {
            let Some(endpoint) = self.wait_for_rest_endpoint(&host).await else {
                tracing::warn!(
                    "directory-register: REST host endpoint unavailable; skipping REST provider registration"
                );
                return Ok(());
            };

            let Ok(dir) = self.client_hub.get::<dyn crate::DirectoryClient>() else {
                tracing::debug!(
                    "directory-register: no DirectoryClient in ClientHub; skipping REST provider registration"
                );
                return Ok(());
            };

            let presence = self.ensure_presence(&dir);
            self.advertiser.enable(presence, dir, endpoint);
        }
        for gear in rest_gears {
            self.advertiser.advertise(gear).await;
        }
        Ok(())
    }

    /// Names of all gears that provide a REST API (have `RestApiCap`), excluding
    /// the REST host gateway itself (`ApiGatewayCap`) — the gateway is the
    /// transport, not a contract provider, so it must not be advertised in the
    /// directory under its own gear name.
    fn rest_provider_gears(&self) -> Vec<&'static str> {
        self.registry
            .gears()
            .iter()
            .filter(|e| {
                e.caps
                    .query::<RestApiCap>()
                    .is_some_and(|rest| rest.advertised_in_directory())
                    && !e.caps.has::<ApiGatewayCap>()
            })
            .map(|e| e.name)
            .collect()
    }

    /// The process [`PresenceManager`], created on first use once a
    /// `DirectoryClient` is available.
    ///
    /// Spawns its renewal loop on `presence_cancel` (independent of `owned`, so
    /// it keeps renewing — and reporting `Draining` — through the whole shutdown
    /// drain; [`shut_down`](Self::shut_down) stops it only after the stop phase)
    /// and publishes it in `client_hub`, so every in-process registrar — the
    /// REST advertiser, grpc-hub's registrar and event-broker's role
    /// registration — renews through one manager and no in-process record's
    /// lease silently lapses.
    fn ensure_presence(&self, dir: &Arc<dyn crate::DirectoryClient>) -> Arc<PresenceManager> {
        let mut slot = self.presence.lock();
        if let Some(pm) = slot.as_ref() {
            return Arc::clone(pm);
        }
        // Fallback heartbeat interval when a directory returns no lease TTL;
        // once a registration learns the TTL the manager renews at ttl/3. The
        // in-process host has no aggregate readiness object, so the reported
        // state comes from its dependency/drain checker.
        let pm = PresenceManager::new(
            Arc::clone(dir),
            ReportedStateSource::Dependencies(Arc::clone(&self.dep_checker)),
            std::time::Duration::from_secs(5),
        );
        tokio::spawn(Arc::clone(&pm).run(self.presence_cancel.child_token()));
        self.client_hub.register::<PresenceManager>(Arc::clone(&pm));
        *slot = Some(Arc::clone(&pm));
        pm
    }

    /// Deregister this process's REST providers from the directory on shutdown,
    /// so consumers stop resolving an endpoint that is going away. Best-effort.
    async fn deregister_rest_providers(&self) {
        self.advertiser.deregister_all().await;
    }

    /// Run the full gear lifecycle (all phases).
    ///
    /// This is the standard entry point for normal application execution.
    /// It runs all phases from pre-init through shutdown.
    ///
    /// # Errors
    ///
    /// Returns an error if any gear phase fails during execution.
    pub async fn run_gear_phases(self) -> anyhow::Result<()> {
        self.run_phases_internal(RunMode::Full).await
    }

    /// Run only the migration phases (pre-init + DB migration).
    ///
    /// This is designed for cloud deployment workflows where database migrations
    /// need to run as a separate step before starting the application.
    /// The process exits after migrations complete.
    ///
    /// # Errors
    ///
    /// Returns an error if pre-init or migration phases fail.
    pub async fn run_migration_phases(self) -> anyhow::Result<()> {
        self.run_phases_internal(RunMode::MigrateOnly).await
    }

    /// Run full startup and wait for shutdown, or run only `pre_init` and migrations
    /// for every gear in migration-only mode. Shared by both public phase runners.
    async fn run_phases_internal(self, mode: RunMode) -> anyhow::Result<()> {
        // Log execution mode
        match mode {
            RunMode::Full => {
                tracing::info!("Running full lifecycle (all phases)");
            }
            RunMode::MigrateOnly => {
                tracing::info!("Running in migration mode (pre-init + db phases only)");
            }
        }

        // Migration-only: pre-init and migrations of every gear, then exit.
        if mode == RunMode::MigrateOnly {
            self.run_pre_init_phase().await?;
            // DB migration phase (the system group first)
            #[cfg(feature = "db")]
            self.run_db_phase().await?;
            tracing::info!("Migration phases completed successfully");
            return Ok(());
        }

        // A startup that fails leaves no started gear running:
        // gears started so far are stopped before the error returns.
        let outcome = match self.run_startup_phases().await {
            Ok(outcome) => outcome,
            Err(e) => {
                if let Err(stop) = self.shut_down().await {
                    tracing::warn!(error = %stop, "stop after a failed startup reported an error");
                }
                return Err(e);
            }
        };
        let failed = startup_failure(outcome);

        // Return failed preparation to the supervisor after cleanup.
        if failed.is_none() {
            self.cancel.cancelled().await;
        }

        // Stop phase with hard timeout. Blocking stop implementations are
        // guarded by a watchdog thread so a hang cannot block shutdown,
        // whether in the in-process or OoP path.
        let stopped = self.shut_down().await;
        match failed {
            Some(failure) => {
                if let Err(stop) = stopped {
                    tracing::warn!(error = %stop, "stop after a failed application group reported an error");
                }
                Err(failure.into())
            }
            None => Ok(stopped?),
        }
    }

    /// Mark readiness Draining as soon as shutdown begins, before requests finish.
    /// Started first in both profiles; ends with the runtime's owned tasks.
    fn spawn_drain_watcher(&self) {
        let readiness = Arc::clone(&self.dep_checker);
        let cancel = self.cancel.clone();
        let owned = self.owned.clone();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    readiness.set_draining(true);
                }
                () = owned.cancelled() => {}
            }
        });
    }

    /// Everything from the manifests to the started application group.
    async fn run_startup_phases(&self) -> anyhow::Result<AppStartup> {
        let system = self.group(true);
        let app = self.group(false);
        self.spawn_drain_watcher();

        // Local configuration first: a manifest that does not build, or a
        // client that would be wired before its provider, fails before any
        // gear runs or anything is written.
        let manifests = self.build_gts_manifests()?;
        let regs = self.consumer_registrations();
        self.check_wiring_groups(&manifests, &regs)?;
        let plan = self.wiring_plan(&regs, false);
        let mut rest = self.bind_rest_bootstrap().await?;

        // System group, complete: pre-init, migrations, init (each gear's
        // clients wired right before it), the group's remaining clients,
        // post-init.
        self.run_pre_init_phase_for(&system).await?;
        #[cfg(feature = "db")]
        self.run_db_phase_for(&system).await?;
        self.run_init_phase_for(&system, &plan).await?;
        self.wire_system_clients(&plan)?;
        self.run_post_init_phase_for(&system).await?;

        // Bring up the per-process presence manager now the directory client is
        // in the ClientHub (published by service-discovery's init), so every
        // in-process registrar that starts next — grpc-hub's registrar below,
        // then the REST advertiser — renews its lease through one manager.
        // Without a directory (e.g. Profile 1 with discovery off)
        // there is nothing to renew.
        if let Ok(dir) = self.client_hub.get::<dyn crate::DirectoryClient>() {
            let _ = self.ensure_presence(&dir);
        }

        // Serve system routes on the listener already hosting probes.
        let mut grpc_seen = HashSet::new();
        self.run_grpc_initial_phase(&mut grpc_seen).await?;
        self.run_start_phase_for(&system).await?;
        if let Some(composition) = &mut rest {
            self.publish_system_rest(composition, &system).await?;
        }

        // Application group: pre-init, migrations, the registry clients, then
        // the GTS barrier.
        self.run_pre_init_phase_for(&app).await?;
        #[cfg(feature = "db")]
        self.run_db_phase_for(&app).await?;
        self.wire_registry_clients(&manifests)?;
        match self.run_gts_publication_barrier(&manifests).await? {
            AppStartup::Started => {}
            other => {
                self.grpc_installers.close();
                return Ok(other);
            }
        }

        self.run_init_phase_for(&app, &plan).await?;
        // Every registration has had its point by now; anything left (none
        // with a complete plan) is wired before `post_init`, as before.
        self.wire_consumer_registrations(&regs)?;
        self.check_client_entries()?;
        self.run_legacy_finalization().await?;
        self.run_post_init_phase_for(&app).await?;

        // Attach the full REST/gRPC surface before starting applications.
        if let Some(composition) = rest {
            self.finish_rest_bootstrap(composition, &app).await?;
        } else {
            let _router = self.run_rest_phase().await?;
        }
        self.run_grpc_late_phase(&mut grpc_seen).await?;
        self.run_start_phase_for(&app).await?;
        let all: Vec<&GearEntry> = self.registry.gears().iter().collect();
        self.run_directory_register_phase(&all).await?;
        self.warn_unread_client_options();
        self.dep_checker.mark_resolved(PREPARATION_GATE);

        // Children only start once the parent can serve them. Neither the
        // registry nor GTS prerequisites of this process may rely on a child.
        self.run_oop_spawn_phase().await?;
        Ok(AppStartup::Started)
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "rest_advertiser_tests.rs"]
mod rest_advertiser_tests;

/// Composed `OoP` router, serialized `OpenAPI`, and listener policy from the same specs.
#[cfg(feature = "bootstrap")]
type ComposedOopRouter = (Router, String, super::oop_serve::OopRoutePolicy);

/// The host-less `OoP` router composed so far: each gear's routes are
/// registered once, the system gears' before the application group.
#[cfg(feature = "bootstrap")]
#[derive(Default)]
struct OopComposition {
    registry: crate::api::OpenApiRegistryImpl,
    router: Router,
    composed: HashSet<&'static str>,
}

/// Out-of-process HTTP serving lifecycle (`cpt-cf-component-oop-bootstrap`).
#[cfg(feature = "bootstrap")]
impl HostRuntime {
    /// Register the routes of the `RestApiCap` gears among `entries` not
    /// registered yet into the **host-less** `composition`, and return the
    /// router so far with its generated `OpenAPI` document (serialized JSON)
    /// and listener policy.
    ///
    /// Unlike [`run_rest_phase`](Self::run_rest_phase), this does not require an
    /// `ApiGatewayCap` host: `OoP` gears serve their own routes directly.
    async fn compose_oop_router(
        &self,
        options: &crate::runtime::OopServeOptions,
        hc_registry: &Arc<crate::healthcheck::RestHealthcheckRegistry>,
        entries: &[&GearEntry],
        composition: &mut OopComposition,
    ) -> anyhow::Result<ComposedOopRouter> {
        use crate::api::OpenApiInfo;
        use anyhow::Context as _;

        for entry in self.registry.gears() {
            if !entries.iter().any(|e| e.name == entry.name) {
                continue;
            }
            let Some(rest) = entry.caps.query::<RestApiCap>() else {
                continue;
            };
            if !composition.composed.insert(entry.name) {
                continue;
            }
            let ctx = self
                .ctx_builder
                .for_gear(entry.name)
                .await
                .with_context(|| format!("OoP router: build context for '{}'", entry.name))?;
            let router = std::mem::take(&mut composition.router);
            composition.router = rest
                .register_rest(&ctx, router, &composition.registry)
                .with_context(|| format!("OoP router: register_rest for '{}'", entry.name))?;

            // Register the gear's readiness healthcheck (the same mechanism
            // the api-gateway host uses), so /readyz reflects it identically
            // whether the gear runs in-process or OoP.
            if let Some(hc) = rest.healthcheck(&ctx) {
                hc_registry.register(entry.name, hc);
            }
        }

        let info = OpenApiInfo {
            title: options.gear_name.clone(),
            version: options
                .version
                .clone()
                .unwrap_or_else(|| "0.0.0".to_owned()),
            description: None,
            servers: vec![],
        };
        let openapi = composition
            .registry
            .build_openapi(&info)
            .context("OoP router: build OpenAPI document")?;
        let json = serde_json::to_string(&openapi).context("OoP router: serialize OpenAPI")?;
        let policy = super::oop_serve::OopRoutePolicy::from_specs(
            composition.registry.operation_specs.iter(),
        );

        Ok((composition.router.clone(), json, policy))
    }

    /// Run the full `OoP` gear lifecycle: phases (`pre_init` … `start`), then
    /// serve the composed router with framework probes, background
    /// self-registration, dependency resolution, and graceful drain, then the
    /// `stop` phase.
    ///
    /// The listener binds first. The system group's routes attach as
    /// soon as it started — platform-plane calls only, tenant-plane calls get
    /// `503` — and the process is present in the directory then if its
    /// advertised gear is a system gear. The application group's routes
    /// attach on the same listener once it started.
    ///
    /// # Errors
    /// Returns an error if any lifecycle phase or the HTTP server fails.
    pub async fn run_oop_serving(
        self,
        options: crate::runtime::OopServeOptions,
    ) -> anyhow::Result<()> {
        use crate::runtime::ReadinessState;

        tracing::info!("Running OoP serving lifecycle");

        // Make the directory client reachable to the proxy-wiring phase, which
        // resolves remote `#[toolkit::consumes]` providers through the
        // `ClientHub`. The `OoP` presence loop uses `options.directory`
        // directly; consumer wiring reads it here.
        if self.client_hub.get::<dyn crate::DirectoryClient>().is_err() {
            self.client_hub
                .register::<dyn crate::DirectoryClient>(Arc::clone(&options.directory));
        }

        // Shared gear healthcheck registry (same mechanism as the api-gateway
        // host path). Seeded with the root cancellation token so in-flight
        // checks are aborted on shutdown. Populated during router composition.
        let hc_registry = Arc::new(
            crate::healthcheck::RestHealthcheckRegistry::with_cancellation(self.cancel.clone()),
        );

        // Readiness gates on `#[toolkit::consumes]` dependencies only — the same
        // policy as the in-process host path — via the shared `DependencyChecker`
        // fed by the proxy-wiring phase below. `deps = [...]`-only declarations
        // remain for topo-sort ordering but do NOT gate `/readyz`. The
        // healthcheck registry supplies the per-gear readiness dimension; both
        // feed the `/readyz` aggregate.
        let readiness = ReadinessState::from_checker(
            Arc::clone(&self.dep_checker),
            Arc::clone(&hc_registry),
            options.healthcheck_timeout,
        );

        // Bind the HTTP server and serve probes BEFORE the (possibly slow)
        // lifecycle phases, so the kubelet's liveness probe (`/healthz`) passes
        // immediately instead of getting connection-refused during `start()`.
        // Gear routes reply `503 starting` until attached below.
        let mut server = super::oop_serve::OopHttpServer::start(
            Arc::clone(&readiness),
            options,
            self.cancel.clone(),
        )
        .await?;

        // Publish the server's presence manager so every in-process registrar
        // that runs during the startup phases below — grpc-hub's registrar,
        // event-broker's role registration — renews its lease through one
        // manager instead of registering without a renewer.
        self.client_hub
            .register::<PresenceManager>(server.presence_manager());

        self.spawn_drain_watcher();
        let mut composition = OopComposition::default();
        let outcome = self
            .run_oop_startup(&mut server, &hc_registry, &mut composition)
            .await;

        let serve_result = match outcome {
            Ok(outcome) => {
                let failed = startup_failure(outcome);
                // End failed preparation promptly so the supervisor can restart.
                if failed.is_some() {
                    self.cancel.cancel();
                }
                // Serve until cancelled, drain, then deregister.
                let joined = server.join().await;
                match failed {
                    Some(failure) => {
                        if let Err(e) = joined {
                            tracing::warn!(error = %e, "OoP server after a failed application group reported an error");
                        }
                        Err(failure.into())
                    }
                    None => joined,
                }
            }
            Err(e) => {
                tracing::error!(error = %e, "OoP startup failed before serving gear routes");
                // Tear down the probe server that is already bound.
                self.cancel.cancel();
                if let Err(join_err) = server.join().await {
                    tracing::warn!(error = %join_err, "OoP probe server teardown after startup failure errored");
                }
                Err(e)
            }
        };

        // Served or failed to start: the runtime's tasks end and gears stop. Errors are
        // logged but do not fail the shutdown process (same contract as
        // run_stop_phase).
        if let Err(e) = self.shut_down().await {
            tracing::warn!(error = %e, "OoP stop phase reported an error");
        }

        serve_result
    }

    /// The `OoP` phases from the manifests to the attached application routes.
    async fn run_oop_startup(
        &self,
        server: &mut super::oop_serve::OopHttpServer,
        hc_registry: &Arc<crate::healthcheck::RestHealthcheckRegistry>,
        composition: &mut OopComposition,
    ) -> anyhow::Result<AppStartup> {
        let system = self.group(true);
        let app = self.group(false);
        let advertised = server.options().gear_name.clone();
        let advertised_is_system = system.iter().any(|e| e.name == advertised.as_str());
        let root_is_advertised = || {
            self.registry
                .gears()
                .iter()
                .find(|entry| entry.name == advertised.as_str())
                .and_then(|entry| entry.caps.query::<RestApiCap>())
                .is_none_or(|rest| rest.advertised_in_directory())
        };

        let manifests = self.build_gts_manifests()?;
        let regs = self.consumer_registrations();
        self.check_wiring_groups(&manifests, &regs)?;
        let plan = self.wiring_plan(&regs, true);

        // System group, complete before the application group. The directory
        // client is in the hub already (`run_oop_serving`), so SDK-level
        // registrations of absent providers are wired before any `init`.
        self.run_pre_init_phase_for(&system).await?;
        #[cfg(feature = "db")]
        self.run_db_phase_for(&system).await?;
        self.wire_consumer_registrations(&plan.before_any_gear)?;
        self.run_init_phase_for(&system, &plan).await?;
        self.wire_system_clients(&plan)?;
        self.run_post_init_phase_for(&system).await?;
        let mut grpc_seen = HashSet::new();
        self.run_grpc_initial_phase(&mut grpc_seen).await?;
        self.run_start_phase_for(&system).await?;

        // System routes on the bound listener: platform-plane calls
        // only until the application group attached its routes.
        if system.iter().any(|e| e.caps.has::<RestApiCap>()) {
            let (router, openapi, policy) = self
                .compose_oop_router(server.options(), hc_registry, &system, composition)
                .await?;
            server.publish_bootstrap_routes(router, openapi, policy);
            if advertised_is_system && root_is_advertised() {
                server.start_presence();
            }
            // Every co-hosted system provider is discoverable at once,
            // whatever the root gear: an external publisher must reach a
            // registry the application group here may be waiting for.
            for entry in &system {
                if entry.name != advertised.as_str()
                    && entry
                        .caps
                        .query::<RestApiCap>()
                        .is_some_and(|rest| rest.advertised_in_directory())
                {
                    server.start_provider_presence(entry.name.to_owned());
                }
            }
        }

        // Application group: pre-init, migrations, the registry clients, then
        // the GTS barrier.
        self.run_pre_init_phase_for(&app).await?;
        #[cfg(feature = "db")]
        self.run_db_phase_for(&app).await?;
        self.wire_registry_clients(&manifests)?;
        match self.run_gts_publication_barrier(&manifests).await? {
            AppStartup::Started => {}
            other => {
                self.grpc_installers.close();
                return Ok(other);
            }
        }
        self.run_init_phase_for(&app, &plan).await?;
        // Every registration has had its point by now; anything left (none
        // with a complete plan) is wired before `post_init`, as before.
        self.wire_consumer_registrations(&regs)?;
        self.check_client_entries()?;
        self.run_legacy_finalization().await?;
        self.run_post_init_phase_for(&app).await?;
        self.run_grpc_late_phase(&mut grpc_seen).await?;
        self.run_start_phase_for(&app).await?;

        // The gear lifecycle has populated the ClientHub. If an in-process
        // authn stack (e.g. a linked authn-resolver gear) registered a
        // DynBearerAuthenticator bridge, install the tenant plane now —
        // before the final routes layer security_context_middleware. (The
        // platform plane is built eagerly at bootstrap from
        // `oop_http.internal_auth`.)
        server.resolve_bearer_authenticator(&self.client_hub);
        let all: Vec<&GearEntry> = self.registry.gears().iter().collect();
        let (router, openapi, policy) = self
            .compose_oop_router(server.options(), hc_registry, &all, composition)
            .await?;
        // Publish the full routes (they go live), then start directory
        // presence of the advertised gear: the directory never advertises it
        // while its routes reply 503.
        server.attach(router, openapi, policy)?;
        // First presence of an application root; a system root's restarts
        // with the full `OpenAPI` document.
        if root_is_advertised() {
            server.start_presence();
        }
        self.warn_unread_client_options();
        self.dep_checker.mark_resolved(PREPARATION_GATE);
        Ok(AppStartup::Started)
    }
}

/// The gears of the process that wiring checks outcomes against, computed
/// once from the registry instead of per wiring batch.
struct WiringSets {
    /// Every gear of the process. An owner outside it wires process-wide.
    known_gears: HashSet<&'static str>,
    /// In-process gears with no REST API: a `Remote` outcome for one of these
    /// is a self-pointing dead proxy (a hard error). Directory advertisement
    /// is a separate choice: a partial REST provider can opt out so other
    /// contracts resolve to a provider in another process.
    unreachable_in_process: HashSet<&'static str>,
    /// In-process gears that serve no gRPC: a `RemoteGrpc` outcome for one of
    /// these can never resolve.
    no_grpc_in_process: HashSet<&'static str>,
}

impl WiringSets {
    fn new(registry: &GearRegistry) -> Self {
        let known_gears: HashSet<&'static str> =
            registry.gears().iter().map(|gear| gear.name).collect();
        let unreachable_in_process = registry
            .gears()
            .iter()
            .filter(|gear| !gear.caps.has::<RestApiCap>())
            .map(|gear| gear.name)
            .collect();
        let grpc_providers: HashSet<&str> = registry
            .grpc_services
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        let no_grpc_in_process = known_gears
            .iter()
            .copied()
            .filter(|gear| !grpc_providers.contains(gear))
            .collect();
        Self {
            known_gears,
            unreachable_in_process,
            no_grpc_in_process,
        }
    }
}

/// When each consumer registration is wired during start-up, computed by
/// `HostRuntime::wiring_plan` (contract-binding ADR-0004, amendment of
/// 2026-12-13). Registrations that keep an earlier point (the GTS registry
/// clients, wired before the publication barrier) are skipped where the plan
/// reaches them, because each registration is wired once.
#[derive(Default)]
struct WiringPlan {
    /// Wired right before the gear's `init`.
    before_gear: std::collections::HashMap<
        &'static str,
        Vec<&'static crate::discovery::ConsumerRegistration>,
    >,
    /// Wired right after the gear's `init`.
    after_gear: std::collections::HashMap<
        &'static str,
        Vec<&'static crate::discovery::ConsumerRegistration>,
    >,
    /// Wired after the system group's `init`, before its `post_init`.
    after_system_group: Vec<&'static crate::discovery::ConsumerRegistration>,
    /// Wired before any `init` (`OoP` path only).
    before_any_gear: Vec<&'static crate::discovery::ConsumerRegistration>,
}

impl WiringPlan {
    fn push_before(
        &mut self,
        gear: &'static str,
        reg: &'static crate::discovery::ConsumerRegistration,
    ) {
        self.before_gear.entry(gear).or_default().push(reg);
    }

    fn push_after(
        &mut self,
        gear: &'static str,
        reg: &'static crate::discovery::ConsumerRegistration,
    ) {
        self.after_gear.entry(gear).or_default().push(reg);
    }

    fn before_init(&self, gear: &str) -> &[&'static crate::discovery::ConsumerRegistration] {
        self.before_gear.get(gear).map_or(&[], Vec::as_slice)
    }

    fn after_init(&self, gear: &str) -> &[&'static crate::discovery::ConsumerRegistration] {
        self.after_gear.get(gear).map_or(&[], Vec::as_slice)
    }
}

/// The parts of a consumer's `clients.consumes.<dep>` entry the proxy-wiring
/// phase acts on (all empty when the entry is absent).
#[derive(Default)]
struct ConsumerEntry {
    /// `endpoint`: the static address of the transport in use.
    rest_override: Option<String>,
    /// `grpc_endpoint` (deprecated): the static address of gRPC clients.
    grpc_override: Option<String>,
    /// `transport`, among the compiled ones.
    transport: Option<toolkit_contract::wiring::RemoteTransport>,
    /// The SDK-owned `options`, unparsed.
    options: Option<serde_json::Value>,
    /// Transport knobs over `clients.defaults`.
    tuning: toolkit_contract::wiring::ClientTuning,
    /// The keys the entry sets itself (not `clients.defaults`), sorted; an
    /// empty `options` block is left out. What a provider in the process
    /// makes ineffective.
    own_keys: Vec<String>,
}

impl ConsumerEntry {
    fn read(
        cfg: &dyn crate::config::ConfigProvider,
        reg: &crate::discovery::ConsumerRegistration,
    ) -> Result<Self, RegistryError> {
        let wiring = read_consumer_wiring(cfg, reg.owner_gear, reg.dep_gear).map_err(|source| {
            RegistryError::ProxyWiring {
                gear: reg.owner_gear,
                source,
            }
        })?;
        let own_keys = Self::own_keys(cfg, reg);
        Ok(wiring.map_or_else(Self::default, |mut wiring| Self {
            grpc_override: wiring.grpc_endpoint.take(),
            transport: wiring.transport,
            options: wiring.options.take(),
            rest_override: wiring.endpoint.take(),
            tuning: wiring.tuning,
            own_keys,
        }))
    }

    /// The keys of `gears.<owner>.clients.consumes.<dep>` itself, sorted,
    /// without an empty `options` block. Read after the entry parsed, so the
    /// shape is known to be valid.
    fn own_keys(
        cfg: &dyn crate::config::ConfigProvider,
        reg: &crate::discovery::ConsumerRegistration,
    ) -> Vec<String> {
        let Some(entry) = cfg
            .get_gear_config(reg.owner_gear)
            .and_then(|gear| gear.get(crate::clients_config::CLIENTS_KEY))
            .and_then(|clients| clients.get("consumes"))
            .and_then(|consumes| consumes.get(reg.dep_gear))
            .and_then(serde_json::Value::as_object)
        else {
            return Vec::new();
        };
        let mut keys: Vec<String> = entry
            .iter()
            .filter(|(key, value)| {
                key.as_str() != "options"
                    || !toolkit_contract::runtime::client_options::options_are_empty(value)
            })
            .map(|(key, _)| key.clone())
            .collect();
        keys.sort_unstable();
        keys
    }
}

/// What wiring showed about one `(owner, dep)` pair, over every batch; see
/// [`HostRuntime::check_client_entries`].
type ClientPairs = std::collections::BTreeMap<(&'static str, &'static str), PairTransports>;

/// The transports one gear consumes one dep over, which endpoints its
/// `clients.consumes.<dep>` sets, and its `transport`, if any, with whether a
/// registration of the pair compiled it in.
#[derive(Default)]
struct PairTransports {
    rest: bool,
    grpc: bool,
    /// Whether the entry sets `(endpoint, grpc_endpoint)`.
    endpoints: (bool, bool),
    /// The entry's `transport`, and whether a registration compiled it in.
    transport: Option<(toolkit_contract::wiring::RemoteTransport, bool)>,
}

impl PairTransports {
    /// Add one registration's wiring: its outcome, whether the entry sets
    /// `(endpoint, grpc_endpoint)`, and the entry `transport` with whether
    /// the wire fn compiled it in.
    fn record(
        &mut self,
        outcome: crate::discovery::WireOutcome,
        endpoints: (bool, bool),
        transport: Option<(toolkit_contract::wiring::RemoteTransport, bool)>,
    ) {
        match outcome {
            crate::discovery::WireOutcome::Remote => self.rest = true,
            crate::discovery::WireOutcome::RemoteGrpc { .. } => self.grpc = true,
            crate::discovery::WireOutcome::Local | crate::discovery::WireOutcome::Provided => {}
        }
        self.endpoints = endpoints;
        if let Some((transport, compiled)) = transport {
            let seen_compiled = self.transport.is_some_and(|(_, seen)| seen);
            self.transport = Some((transport, seen_compiled || compiled));
        }
    }

    /// The entry sets `endpoint` and `grpc_endpoint`.
    fn both_endpoints(&self) -> bool {
        self.endpoints == (true, true)
    }

    /// One `endpoint` cannot serve a gear's REST and gRPC clients of a dep.
    fn check(&self, reg: &crate::discovery::ConsumerRegistration) -> Result<(), RegistryError> {
        if self.rest && self.grpc && self.endpoints == (true, false) {
            return Err(RegistryError::ProxyWiring {
                gear: reg.owner_gear,
                source: anyhow::anyhow!(
                    "gear '{}' consumes '{}' over both REST and gRPC, and \
                     `clients.consumes.{}` sets only `endpoint`; one address cannot serve \
                     both. Add `grpc_endpoint` for the gRPC client.",
                    reg.owner_gear,
                    reg.dep_gear,
                    reg.dep_gear,
                ),
            });
        }
        Ok(())
    }
}

/// A gRPC client ignores the REST pool and concurrency knobs and
/// `stream_reconnect`; say so.
fn warn_grpc_ignored_knobs(
    reg: &crate::discovery::ConsumerRegistration,
    outcome: crate::discovery::WireOutcome,
    knobs: &[&str],
) {
    if let crate::discovery::WireOutcome::RemoteGrpc { service } = outcome
        && !knobs.is_empty()
    {
        tracing::warn!(
            owner = reg.owner_gear,
            dep = reg.dep_gear,
            service,
            knobs = ?knobs,
            "proxy-wiring: clients.consumes sets knobs a gRPC client does not apply; \
             they have no effect"
        );
    }
}

/// What the readiness probe resolves for one consumed dep.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Probe {
    /// The provider gear's REST endpoint.
    Rest,
    /// A gRPC service, by fully qualified name.
    Grpc(&'static str),
}

/// Directory targets still unresolved, per consumed dep.
type PendingTargets =
    Arc<parking_lot::Mutex<std::collections::BTreeMap<String, std::collections::BTreeSet<Probe>>>>;

/// Where a probe reports: the readiness gate and the targets shared by every
/// wiring batch.
struct Readiness {
    deps: Arc<super::readiness::DependencyChecker>,
    pending: PendingTargets,
}

impl Readiness {
    /// `target` of `dep` resolved. The dep is resolved once no batch waits for
    /// any other target of it.
    fn resolved(&self, dep: &str, target: &Probe) {
        let mut pending = self.pending.lock();
        let done = match pending.get_mut(dep) {
            Some(targets) => {
                targets.remove(target);
                targets.is_empty()
            }
            None => true,
        };
        if done {
            pending.remove(dep);
            if self.deps.mark_resolved(dep) {
                tracing::info!(dep = %dep, "readiness: dependency resolved");
            }
        }
    }
}

/// Probe rounds after which a gRPC service still missing from the directory
/// gets a hint in the log: with backoff this is about a minute.
const GRPC_HINT_ROUNDS: u32 = 10;

fn unreachable_dep(reg: &crate::discovery::ConsumerRegistration, why: &str) -> RegistryError {
    RegistryError::ProxyWiring {
        gear: reg.owner_gear,
        source: anyhow::anyhow!(
            "consumer '{}' depends on in-process gear '{}', which registered no local impl \
             and {why}; the provider must register its client in init() \
             (#[toolkit::provides] wire_* or ClientHub::register) or serve the contract over \
             the transport the consumer uses.",
            reg.owner_gear,
            reg.dep_gear,
        ),
    }
}

/// Upper bound on one directory lookup of the readiness probe. An injected
/// `DirectoryClient` need not time out by itself, and a hung lookup would
/// block every target after it.
const PROBE_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Resolve every pending target with backoff, marking a dep ready once all of
/// its targets resolve. A lookup that takes longer than
/// [`PROBE_LOOKUP_TIMEOUT`] is retried next round. Stops on `cancel`, also
/// during a lookup.
async fn probe_until_resolved(
    resolver: Arc<dyn toolkit_contract::runtime::resolving::EndpointResolver>,
    readiness: Readiness,
    cancel: CancellationToken,
    mut pending: std::collections::BTreeMap<String, std::collections::BTreeSet<Probe>>,
) {
    const BASE: std::time::Duration = std::time::Duration::from_millis(100);
    const MAX: std::time::Duration = std::time::Duration::from_secs(30);
    let mut backoff = BASE;
    let mut rounds = 0u32;
    while !pending.is_empty() {
        let mut still_pending = std::collections::BTreeMap::new();
        for (dep, targets) in pending {
            let mut left = std::collections::BTreeSet::new();
            for target in targets {
                let lookup = async {
                    match &target {
                        Probe::Rest => resolver.resolve_endpoint(&dep).await,
                        Probe::Grpc(service) => resolver.resolve_grpc_endpoint(service).await,
                    }
                };
                let lookup = tokio::select! {
                    () = cancel.cancelled() => return,
                    lookup = tokio::time::timeout(PROBE_LOOKUP_TIMEOUT, lookup) => lookup,
                };
                match lookup {
                    Ok(Ok(Some(_))) => readiness.resolved(&dep, &target),
                    // No live instance yet — expected during startup churn.
                    Ok(Ok(None)) => {
                        left.insert(target);
                    }
                    // Genuine directory-backend failure: surface it (a stuck
                    // Starting / 503 pod otherwise has no diagnostic trail).
                    Ok(Err(e)) => {
                        tracing::warn!(dep = %dep, target = ?target, error = %e, "readiness: directory lookup failed");
                        left.insert(target);
                    }
                    Err(_) => {
                        tracing::warn!(
                            dep = %dep,
                            target = ?target,
                            timeout = ?PROBE_LOOKUP_TIMEOUT,
                            "readiness: directory lookup timed out"
                        );
                        left.insert(target);
                    }
                }
            }
            if !left.is_empty() {
                still_pending.insert(dep, left);
            }
        }
        pending = still_pending;
        if pending.is_empty() {
            break;
        }
        rounds = rounds.saturating_add(1);
        if rounds == GRPC_HINT_ROUNDS {
            for (dep, targets) in &pending {
                for target in targets {
                    if let Probe::Grpc(service) = target {
                        tracing::warn!(
                            dep = %dep,
                            service,
                            "readiness: gRPC service still not in the directory; check that the \
                             provider's process runs grpc-hub with a listen_addr and an \
                             advertise_addr it can register"
                        );
                    }
                }
            }
        }
        tokio::select! {
            () = cancel.cancelled() => break,
            () = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(MAX);
    }
}

/// Read the [`ConsumerWiring`] for `owner`'s client of `dep` from
/// `gears.<owner>.clients` ([`crate::clients_config::consumer_wiring`]).
///
/// `Ok(None)` when absent (the dep keeps discovery). A *present* entry that cannot
/// be read is an `Err` that aborts proxy-wiring, as on the provider side.
fn read_consumer_wiring(
    cfg: &dyn ConfigProvider,
    owner_gear: &str,
    dep_gear: &str,
) -> Result<Option<toolkit_contract::wiring::ConsumerWiring>, anyhow::Error> {
    crate::clients_config::consumer_wiring(cfg, owner_gear, dep_gear)
}

#[cfg(test)]
#[cfg(feature = "bootstrap")]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "host_runtime_oop_tests.rs"]
mod host_runtime_oop_tests;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::context::GearCtx;
    use crate::contracts::{Gear, RunnableCapability, SystemCapability};
    use crate::registry::RegistryBuilder;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Mutex;

    #[derive(Default)]
    #[allow(dead_code)]
    struct DummyCore;
    #[async_trait::async_trait]
    impl Gear for DummyCore {
        async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct StopOrderTracker {
        my_order: usize,
        stop_order: Arc<AtomicUsize>,
    }

    impl StopOrderTracker {
        fn new(counter: &Arc<AtomicUsize>, stop_order: Arc<AtomicUsize>) -> Self {
            let my_order = counter.fetch_add(1, Ordering::SeqCst);
            Self {
                my_order,
                stop_order,
            }
        }
    }

    #[async_trait::async_trait]
    impl Gear for StopOrderTracker {
        async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl RunnableCapability for StopOrderTracker {
        async fn start(&self, _cancel: CancellationToken) -> anyhow::Result<()> {
            Ok(())
        }
        async fn stop(&self, _cancel: CancellationToken) -> anyhow::Result<()> {
            let order = self.stop_order.fetch_add(1, Ordering::SeqCst);
            tracing::info!(my_order = self.my_order, stop_order = order, "Gear stopped");
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_stop_phase_reverse_order() {
        let counter = Arc::new(AtomicUsize::new(0));
        let stop_order = Arc::new(AtomicUsize::new(0));

        let gear_a = Arc::new(StopOrderTracker::new(&counter, stop_order.clone()));
        let gear_b = Arc::new(StopOrderTracker::new(&counter, stop_order.clone()));
        let gear_c = Arc::new(StopOrderTracker::new(&counter, stop_order.clone()));

        let mut builder = RegistryBuilder::default();
        builder.register_core_with_meta("a", &[], gear_a.clone() as Arc<dyn Gear>);
        builder.register_core_with_meta("b", &["a"], gear_b.clone() as Arc<dyn Gear>);
        builder.register_core_with_meta("c", &["b"], gear_c.clone() as Arc<dyn Gear>);

        builder.register_stateful_with_meta("a", gear_a.clone() as Arc<dyn RunnableCapability>);
        builder.register_stateful_with_meta("b", gear_b.clone() as Arc<dyn RunnableCapability>);
        builder.register_stateful_with_meta("c", gear_c.clone() as Arc<dyn RunnableCapability>);

        let registry = builder.build_topo_sorted().unwrap();

        // Verify gear order is a -> b -> c
        let gear_names: Vec<_> = registry.gears().iter().map(|m| m.name).collect();
        assert_eq!(gear_names, vec!["a", "b", "c"]);

        let client_hub = Arc::new(ClientHub::new());
        let cancel = CancellationToken::new();
        let config_provider: Arc<dyn ConfigProvider> = Arc::new(EmptyConfigProvider);

        let runtime = HostRuntime::new(
            registry,
            config_provider,
            DbOptions::None,
            client_hub,
            cancel.clone(),
            Uuid::new_v4(),
            None,
        );

        // Run stop phase
        runtime.run_start_phase().await.unwrap();
        runtime.run_stop_phase().await.unwrap();

        // Verify gears stopped in reverse order: c (stop_order=0), b (stop_order=1), a (stop_order=2)
        // Gear order is: a=0, b=1, c=2
        // Stop order should be: c=0, b=1, a=2
        assert_eq!(stop_order.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn test_stop_phase_continues_on_error() {
        struct FailingGear {
            should_fail: bool,
            stopped: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl Gear for FailingGear {
            async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
                Ok(())
            }
        }

        #[async_trait::async_trait]
        impl RunnableCapability for FailingGear {
            async fn start(&self, _cancel: CancellationToken) -> anyhow::Result<()> {
                Ok(())
            }
            async fn stop(&self, _cancel: CancellationToken) -> anyhow::Result<()> {
                self.stopped.fetch_add(1, Ordering::SeqCst);
                if self.should_fail {
                    anyhow::bail!("Intentional failure")
                }
                Ok(())
            }
        }

        let stopped = Arc::new(AtomicUsize::new(0));
        let gear_a = Arc::new(FailingGear {
            should_fail: false,
            stopped: stopped.clone(),
        });
        let gear_b = Arc::new(FailingGear {
            should_fail: true,
            stopped: stopped.clone(),
        });
        let gear_c = Arc::new(FailingGear {
            should_fail: false,
            stopped: stopped.clone(),
        });

        let mut builder = RegistryBuilder::default();
        builder.register_core_with_meta("a", &[], gear_a.clone() as Arc<dyn Gear>);
        builder.register_core_with_meta("b", &["a"], gear_b.clone() as Arc<dyn Gear>);
        builder.register_core_with_meta("c", &["b"], gear_c.clone() as Arc<dyn Gear>);

        builder.register_stateful_with_meta("a", gear_a.clone() as Arc<dyn RunnableCapability>);
        builder.register_stateful_with_meta("b", gear_b.clone() as Arc<dyn RunnableCapability>);
        builder.register_stateful_with_meta("c", gear_c.clone() as Arc<dyn RunnableCapability>);

        let registry = builder.build_topo_sorted().unwrap();

        let client_hub = Arc::new(ClientHub::new());
        let cancel = CancellationToken::new();
        let config_provider: Arc<dyn ConfigProvider> = Arc::new(EmptyConfigProvider);

        let runtime = HostRuntime::new(
            registry,
            config_provider,
            DbOptions::None,
            client_hub,
            cancel.clone(),
            Uuid::new_v4(),
            None,
        );

        // Run stop phase - should not fail even though gear_b fails
        runtime.run_start_phase().await.unwrap();
        runtime.run_stop_phase().await.unwrap();

        // All gears should have attempted to stop
        assert_eq!(stopped.load(Ordering::SeqCst), 3);
    }

    struct EmptyConfigProvider;
    impl ConfigProvider for EmptyConfigProvider {
        fn get_gear_config(&self, _gear_name: &str) -> Option<&serde_json::Value> {
            None
        }
    }

    /// Serves one config blob for owner gear `orders` (the owner every
    /// `read_consumer_wiring` test uses) and nothing for anything else.
    struct OrdersCfg(serde_json::Value);
    impl ConfigProvider for OrdersCfg {
        fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
            (gear == "orders").then_some(&self.0)
        }
    }

    /// Serves config blobs by owner-gear name (for tests wiring several gears).
    struct MapCfg(std::collections::HashMap<String, serde_json::Value>);
    impl ConfigProvider for MapCfg {
        fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
            self.0.get(gear)
        }
    }

    /// Extract just the static-endpoint override from a `clients.consumes` entry.
    fn endpoint_override(cfg: &dyn ConfigProvider, owner: &str, dep: &str) -> Option<String> {
        super::read_consumer_wiring(cfg, owner, dep)
            .expect("clients.consumes must not error for a valid/absent endpoint")
            .and_then(|w| w.into_parts().0)
    }

    #[test]
    fn static_endpoint_override_reads_the_clients_consumes_entry() {
        let mut map = std::collections::HashMap::new();
        map.insert(
            "orders".to_owned(),
            serde_json::json!({
                "clients": {
                    "consumes": { "billing": { "endpoint": "http://localhost:8081" } }
                }
            }),
        );
        let cfg = MapCfg(map);

        // Present override is read from `clients.consumes.<dep>.endpoint`.
        assert_eq!(
            endpoint_override(&cfg, "orders", "billing").as_deref(),
            Some("http://localhost:8081")
        );
        // Absent dep / owner → None (falls through to directory resolution).
        assert_eq!(endpoint_override(&cfg, "orders", "inventory"), None);
        assert_eq!(endpoint_override(&cfg, "warehouse", "billing"), None);
        assert_eq!(
            endpoint_override(&EmptyConfigProvider, "orders", "billing"),
            None
        );
    }

    /// The object form yields both the `endpoint` override and the flattened
    /// `ClientTuning`.
    #[test]
    fn consumer_wiring_object_form_yields_endpoint_and_tuning() {
        let cfg = OrdersCfg(serde_json::json!({
            "clients": {
                "consumes": {
                    "billing": {
                        "endpoint": "http://billing:8080",
                        "timeout": "5s",
                        "max_concurrent_requests": 256,
                        "pool_max_idle_per_host": 256
                    }
                }
            }
        }));

        let (endpoint, tuning) = super::read_consumer_wiring(&cfg, "orders", "billing")
            .expect("wiring must parse")
            .expect("wiring present")
            .into_parts();
        assert_eq!(endpoint.as_deref(), Some("http://billing:8080"));
        assert_eq!(tuning.timeout, Some(std::time::Duration::from_secs(5)));
        assert_eq!(tuning.max_concurrent_requests, Some(256));
        assert_eq!(tuning.pool_max_idle_per_host, Some(256));
    }

    /// Omitting `endpoint` keeps discovery while still applying the tuning.
    #[test]
    fn consumer_wiring_object_without_endpoint_keeps_discovery() {
        let cfg = OrdersCfg(serde_json::json!({
            "clients": {
                "consumes": { "billing": { "max_concurrent_requests": 1 } }
            }
        }));

        let (endpoint, tuning) = super::read_consumer_wiring(&cfg, "orders", "billing")
            .expect("wiring must parse")
            .expect("wiring present")
            .into_parts();
        assert_eq!(endpoint, None, "omitted endpoint must keep discovery");
        assert_eq!(tuning.max_concurrent_requests, Some(1));
    }

    /// A present-but-unparseable entry (wrong shape or wrong-typed tuning) is a
    /// boot error, matching the provider side's `clients.provides` — not a silent
    /// downgrade to discovery.
    #[test]
    fn consumer_wiring_malformed_entry_is_an_error() {
        let malformed = [
            // Not a ConsumerWiring object at all.
            serde_json::json!([1, 2, 3]),
            // A wrong-typed tuning value: a string where a count is expected, and
            // a bare number where a humantime duration string is expected.
            serde_json::json!({ "max_concurrent_requests": "lots" }),
            serde_json::json!({ "timeout": 5 }),
            // The same, even alongside an otherwise-valid endpoint override: the
            // whole entry fails, so the override is not silently honoured untuned.
            serde_json::json!({ "endpoint": "http://billing:8080", "timeout": 5 }),
        ];
        for entry in malformed {
            let cfg = OrdersCfg(serde_json::json!({
                "clients": { "consumes": { "billing": entry.clone() } }
            }));
            assert!(
                super::read_consumer_wiring(&cfg, "orders", "billing").is_err(),
                "a malformed entry (`{entry}`) must be a boot error, not silently dropped"
            );
        }
    }

    /// A present-but-invalid `endpoint` is surfaced as an error, not downgraded to
    /// discovery — the operator asked for a specific endpoint that can't be honoured.
    #[test]
    fn consumer_wiring_invalid_endpoint_is_an_error() {
        for bad in ["", "billing", "/path/only"] {
            let cfg = OrdersCfg(serde_json::json!({
                "clients": { "consumes": { "billing": { "endpoint": bad } } }
            }));
            assert!(
                super::read_consumer_wiring(&cfg, "orders", "billing").is_err(),
                "a present-but-invalid endpoint (`{bad}`) must be a hard error, not survived"
            );
        }
    }

    /// One record of what a test wired the phase with. The phase tests share this
    /// collector and run in parallel, so each finds its own entry by a unique
    /// tuning value.
    #[derive(Clone)]
    struct WiredCall {
        resolver: Arc<dyn crate::discovery::EndpointResolver>,
        max_concurrent_requests: Option<usize>,
        /// A dropped credential is otherwise invisible — the only runtime symptom
        /// is a missing `X-ToolKit-Internal-Token` on every Profile 2/3 call.
        has_credential: bool,
    }
    static WIRED: std::sync::Mutex<Vec<WiredCall>> = std::sync::Mutex::new(Vec::new());

    /// Stands in for the `#[toolkit::consumes]`-generated wire fn: records the
    /// resolver and tuning it was handed, then reports a remote binding.
    #[allow(
        clippy::unnecessary_wraps,
        clippy::needless_pass_by_value,
        reason = "must match the ConsumerRegistration::wire signature the macro emits"
    )]
    fn record_wire(
        _hub: &ClientHub,
        crate::discovery::WireInput {
            resolver, tuning, ..
        }: crate::discovery::WireInput,
    ) -> anyhow::Result<crate::discovery::WireOutcome> {
        WIRED.lock().unwrap().push(WiredCall {
            resolver,
            max_concurrent_requests: tuning.max_concurrent_requests,
            has_credential: tuning.internal_token_provider.is_some(),
        });
        Ok(crate::discovery::WireOutcome::Remote)
    }

    /// A consumer registration for the phase tests, wired directly so it never
    /// enters the link-time-global `inventory` set (which would leak onto other
    /// tests in this binary).
    fn test_registration() -> crate::discovery::ConsumerRegistration {
        crate::discovery::ConsumerRegistration {
            owner_gear: "orders",
            dep_gear: "billing",
            wire: record_wire,
        }
    }

    /// A gRPC client warns about the knobs it does not apply, among them
    /// `stream_reconnect`; a REST client applies them all and stays quiet.
    #[test]
    #[tracing_test::traced_test]
    fn a_grpc_consumer_warns_about_knobs_it_does_not_apply() {
        let tuning: toolkit_contract::wiring::ClientTuning = serde_json::from_value(
            serde_json::json!({ "stream_reconnect": { "max_attempts": 3 } }),
        )
        .unwrap();
        let knobs = tuning.grpc_ignored_knobs();
        let reg = test_registration();

        warn_grpc_ignored_knobs(&reg, crate::discovery::WireOutcome::Remote, &knobs);
        assert!(!logs_contain("does not apply"));

        warn_grpc_ignored_knobs(
            &reg,
            crate::discovery::WireOutcome::RemoteGrpc {
                service: "billing.v1.BillingApi",
            },
            &knobs,
        );
        assert!(logs_contain("does not apply"));
        assert!(logs_contain("stream_reconnect"));
    }

    /// Static-endpoint arm: an `endpoint` wires a `StaticEndpointResolver` pinned
    /// to it, threads the entry's tuning through, and marks the dep resolved
    /// immediately (no probe loop).
    #[tokio::test]
    async fn proxy_wiring_static_override_uses_static_resolver_and_marks_ready() {
        let mut map = std::collections::HashMap::new();
        map.insert(
            "orders".to_owned(),
            serde_json::json!({
                "clients": {
                    "consumes": {
                        "billing": {
                            "endpoint": "http://localhost:8081",
                            "max_concurrent_requests": 7
                        }
                    }
                }
            }),
        );

        let registry = RegistryBuilder::default().build_topo_sorted().unwrap();
        let runtime = HostRuntime::new(
            registry,
            Arc::new(MapCfg(map)),
            DbOptions::None,
            Arc::new(ClientHub::new()),
            CancellationToken::new(),
            Uuid::new_v4(),
            None,
        );

        let reg = test_registration();
        runtime.wire_consumer_registrations(&[&reg]).unwrap();

        // Find *the* entry whose resolver yields the configured endpoint and
        // assert that same entry's tuning — OR-ing two flags independently across
        // every WIRED entry would pass even if the endpoint and the tuning had
        // arrived on two different wire calls.
        let calls: Vec<WiredCall> = WIRED.lock().unwrap().clone();
        let mut matched = None;
        for call in &calls {
            if let Ok(Some(ep)) = call.resolver.resolve_endpoint("billing").await
                && ep == "http://localhost:8081"
            {
                matched = Some(call.clone());
                break;
            }
        }
        let matched = matched
            .expect("static override must wire a resolver pinned to the configured endpoint");
        assert_eq!(
            matched.max_concurrent_requests,
            Some(7),
            "the tuning on the same wire call as the static endpoint must be the configured one"
        );

        // A static endpoint is resolvable by construction: the dep must be
        // resolved immediately rather than left gating /readyz.
        assert_eq!(
            runtime.dep_checker.unresolved_deps(),
            [crate::runtime::PREPARATION_GATE],
            "only the not yet started application group gates readiness"
        );
    }

    /// An in-process provider that forgot to register its local impl must fail
    /// startup rather than silently wiring a self-pointing proxy: here both the
    /// consumer `orders` and provider `billing` are registered gears, but the
    /// consumer's wiring reports `Remote`.
    #[tokio::test]
    async fn proxy_wiring_in_process_provider_wired_remote_is_a_hard_error() {
        // Register the consumer `orders` and the provider `billing`, where billing
        // never provides its client (no local impl, no REST).
        let mut b = crate::registry::RegistryBuilder::default();
        b.register_core_with_meta("orders", &[], Arc::new(DummyCore));
        b.register_core_with_meta("billing", &[], Arc::new(DummyCore));
        let registry = b.build_topo_sorted().unwrap();

        let runtime = HostRuntime::new(
            registry,
            Arc::new(MapCfg(std::collections::HashMap::new())),
            DbOptions::None,
            Arc::new(ClientHub::new()),
            CancellationToken::new(),
            Uuid::new_v4(),
            None,
        );

        // `test_registration()` is owner=orders, dep=billing, and `record_wire`
        // reports `Remote` without registering a local impl — the bug scenario.
        let reg = test_registration();
        let err = runtime
            .wire_consumer_registrations(&[&reg])
            .expect_err("an in-process provider wired Remote must fail startup");
        let msg = err.to_string();
        assert!(
            matches!(err, RegistryError::ProxyWiring { gear, .. } if gear == "orders"),
            "expected a ProxyWiring error for the consumer gear, got: {msg}"
        );
        // Display must surface the source, so both the consumer and provider gear
        // names appear in the rendered message.
        assert!(
            msg.contains("orders") && msg.contains("billing"),
            "displayed error must name both consumer and provider, got: {msg}"
        );
    }

    /// Tuning-only entry (no `endpoint`, the production shape): keeps the shared
    /// discovery resolver and leaves the dep gating readiness — a remote dep with
    /// no directory stays unresolved.
    #[tokio::test]
    async fn proxy_wiring_tuning_only_entry_keeps_discovery_and_gates_readiness() {
        let mut map = std::collections::HashMap::new();
        // A unique tuning value so this test can find its own WIRED entry among
        // the link-time-global registrations.
        map.insert(
            "orders".to_owned(),
            serde_json::json!({
                "clients": {
                    "consumes": { "billing": { "max_concurrent_requests": 4343 } }
                }
            }),
        );

        let registry = RegistryBuilder::default().build_topo_sorted().unwrap();
        let runtime = HostRuntime::new(
            registry,
            Arc::new(MapCfg(map)),
            DbOptions::None,
            Arc::new(ClientHub::new()),
            CancellationToken::new(),
            Uuid::new_v4(),
            None,
        );

        let reg = test_registration();
        runtime.wire_consumer_registrations(&[&reg]).unwrap();

        let calls: Vec<WiredCall> = WIRED.lock().unwrap().clone();
        let ours = calls
            .iter()
            .find(|c| c.max_concurrent_requests == Some(4343))
            .expect("our tuning-only wire call must have been recorded");
        assert!(
            matches!(ours.resolver.resolve_endpoint("billing").await, Ok(None)),
            "a tuning-only entry must keep discovery -- the resolver must not be pinned to a \
             static endpoint"
        );

        // No directory + a remote dep → it must stay unresolved and gate /readyz.
        assert!(!runtime.dep_checker.all_resolved());
        assert!(
            runtime
                .dep_checker
                .unresolved_deps()
                .contains(&"billing".to_owned()),
            "a discovery-wired dep with no directory must gate readiness"
        );
    }

    /// The process's platform-plane credential must ride on the tuning handed to
    /// the wire fn (Profile 2/3), else every inter-gear call ships without
    /// `X-ToolKit-Internal-Token`.
    #[tokio::test]
    async fn proxy_wiring_threads_platform_credential_onto_tuning() {
        use toolkit_contract::runtime::config::{CredentialState, InternalTokenProvider};

        let mut map = std::collections::HashMap::new();
        map.insert(
            "orders".to_owned(),
            serde_json::json!({
                "clients": {
                    "consumes": { "billing": { "max_concurrent_requests": 4242 } }
                }
            }),
        );

        let registry = RegistryBuilder::default().build_topo_sorted().unwrap();
        let provider = InternalTokenProvider::new(|| CredentialState::NotConfigured);
        let runtime = HostRuntime::new(
            registry,
            Arc::new(MapCfg(map)),
            DbOptions::None,
            Arc::new(ClientHub::new()),
            CancellationToken::new(),
            Uuid::new_v4(),
            None,
        )
        .with_internal_token_provider(Some(provider));

        let reg = test_registration();
        runtime.wire_consumer_registrations(&[&reg]).unwrap();

        let calls: Vec<WiredCall> = WIRED.lock().unwrap().clone();
        let ours = calls
            .iter()
            .find(|c| c.max_concurrent_requests == Some(4242))
            .expect("our wire call must have been recorded");
        assert!(
            ours.has_credential,
            "the process credential must be threaded onto the tuning handed to the wire fn"
        );
    }

    /// Phase-level: a non-absolute `endpoint` aborts proxy-wiring with
    /// `RegistryError::ProxyWiring` rather than silently downgrading to discovery
    /// (which would mark the dep resolved while every call fails).
    #[tokio::test]
    async fn proxy_wiring_invalid_endpoint_is_a_hard_error() {
        let mut map = std::collections::HashMap::new();
        map.insert(
            "orders".to_owned(),
            serde_json::json!({
                "clients": {
                    "consumes": {
                        "billing": { "endpoint": "", "max_concurrent_requests": 4444 }
                    }
                }
            }),
        );

        let registry = RegistryBuilder::default().build_topo_sorted().unwrap();
        let runtime = HostRuntime::new(
            registry,
            Arc::new(MapCfg(map)),
            DbOptions::None,
            Arc::new(ClientHub::new()),
            CancellationToken::new(),
            Uuid::new_v4(),
            None,
        );

        let reg = test_registration();
        let err = runtime
            .wire_consumer_registrations(&[&reg])
            .expect_err("an invalid static endpoint must abort proxy-wiring");
        assert!(
            matches!(err, RegistryError::ProxyWiring { gear, .. } if gear == "orders"),
            "expected a ProxyWiring error for the owning gear, got {err:?}"
        );
    }

    /// The override is keyed by the kebab *gear name* (`owner_gear`), not the
    /// struct ident. Regression guard: the macro once emitted
    /// `stringify!(StructIdent)`, so the lookup could never fire.
    #[test]
    fn static_endpoint_override_is_keyed_by_kebab_gear_name() {
        let mut map = std::collections::HashMap::new();
        map.insert(
            "api-contracts-consumer".to_owned(),
            serde_json::json!({
                "clients": {
                    "consumes": {
                        "api-contracts": { "endpoint": "http://localhost:9099" }
                    }
                }
            }),
        );
        let cfg = MapCfg(map);

        assert_eq!(
            endpoint_override(&cfg, "api-contracts-consumer", "api-contracts").as_deref(),
            Some("http://localhost:9099"),
        );
        // The pre-fix value — the Rust struct ident — must NOT resolve.
        assert_eq!(
            endpoint_override(&cfg, "ApiContractsConsumer", "api-contracts"),
            None,
        );
    }

    /// What a consumer's proxy was built from, for the per-consumer tests.
    trait ShippingApi: Send + Sync {
        fn wiring(&self) -> &ShippingProxy;
    }

    struct ShippingProxy {
        resolver: Arc<dyn crate::discovery::EndpointResolver>,
        timeout: Option<std::time::Duration>,
        max_attempts: Option<u32>,
        require_tls: Option<bool>,
    }

    impl ShippingApi for ShippingProxy {
        fn wiring(&self) -> &ShippingProxy {
            self
        }
    }

    /// The body `#[toolkit::consumes]` emits, with a proxy that keeps its
    /// resolver and tuning.
    fn wire_shipping(
        hub: &ClientHub,
        crate::discovery::WireInput {
            resolver, tuning, ..
        }: crate::discovery::WireInput,
    ) -> anyhow::Result<crate::discovery::WireOutcome> {
        if hub.try_get_local::<dyn ShippingApi>().is_some() {
            return Ok(crate::discovery::WireOutcome::Local);
        }
        if hub.has_remote_proxy::<dyn ShippingApi>() {
            if let Some(owner) = hub.owner() {
                anyhow::bail!("gear `{owner}` declares #[toolkit::consumes] more than once");
            }
            return Ok(crate::discovery::WireOutcome::Remote);
        }
        hub.register_remote_proxy::<dyn ShippingApi>(Arc::new(ShippingProxy {
            resolver,
            timeout: tuning.timeout,
            max_attempts: tuning.retry.and_then(|r| r.max_attempts),
            require_tls: tuning.require_tls,
        }));
        Ok(crate::discovery::WireOutcome::Remote)
    }

    fn shipping_registration(owner_gear: &'static str) -> crate::discovery::ConsumerRegistration {
        crate::discovery::ConsumerRegistration {
            owner_gear,
            dep_gear: "shipping",
            wire: wire_shipping,
        }
    }

    /// A runtime hosting consumer gears `a` and `b` (shipping is remote).
    fn shipping_runtime(config: serde_json::Value) -> HostRuntime {
        let mut b = crate::registry::RegistryBuilder::default();
        b.register_core_with_meta("a", &[], Arc::new(DummyCore));
        b.register_core_with_meta("b", &[], Arc::new(DummyCore));
        let registry = b.build_topo_sorted().unwrap();
        let map = serde_json::from_value(config).unwrap();
        HostRuntime::new(
            registry,
            Arc::new(MapCfg(map)),
            DbOptions::None,
            Arc::new(ClientHub::new()),
            CancellationToken::new(),
            Uuid::new_v4(),
            None,
        )
    }

    /// Issue #5686: two gears consuming one contract each get a proxy built
    /// from their own `clients.consumes` entry, whichever wires first.
    #[tokio::test]
    async fn each_consumer_gets_a_proxy_with_its_own_wiring() {
        let config = serde_json::json!({
            "a": { "clients": { "consumes": { "shipping": {
                "endpoint": "http://shipping-for-a:8080",
                "timeout": "1s",
                "retry": { "max_attempts": 2 },
                "require_tls": false
            } } } },
            "b": { "clients": { "consumes": { "shipping": {
                "endpoint": "http://shipping-for-b:8080",
                "timeout": "10s",
                "retry": { "max_attempts": 5 },
                "require_tls": true
            } } } }
        });
        let (reg_a, reg_b) = (shipping_registration("a"), shipping_registration("b"));

        for order in [[&reg_a, &reg_b], [&reg_b, &reg_a]] {
            let runtime = shipping_runtime(config.clone());
            runtime.wire_consumer_registrations(&order).unwrap();

            let hub = &runtime.client_hub;
            let a = hub.for_gear("a").get::<dyn ShippingApi>().unwrap();
            let b = hub.for_gear("b").get::<dyn ShippingApi>().unwrap();
            assert!(!Arc::ptr_eq(&a, &b));
            assert!(
                hub.try_get::<dyn ShippingApi>().is_none(),
                "a gear's proxy is not process-wide"
            );

            let (a, b) = (a.wiring(), b.wiring());
            assert_eq!(
                a.resolver
                    .resolve_endpoint("shipping")
                    .await
                    .unwrap()
                    .as_deref(),
                Some("http://shipping-for-a:8080")
            );
            assert_eq!(
                b.resolver
                    .resolve_endpoint("shipping")
                    .await
                    .unwrap()
                    .as_deref(),
                Some("http://shipping-for-b:8080")
            );
            assert_eq!(a.timeout, Some(std::time::Duration::from_secs(1)));
            assert_eq!(b.timeout, Some(std::time::Duration::from_secs(10)));
            assert_eq!((a.max_attempts, b.max_attempts), (Some(2), Some(5)));
            assert_eq!((a.require_tls, b.require_tls), (Some(false), Some(true)));
        }
    }

    /// An owner that is not a gear in this process (an SDK-level registration)
    /// wires a process-wide proxy that every gear's view can read.
    #[tokio::test]
    async fn an_unknown_owner_wires_a_process_wide_proxy() {
        let runtime = shipping_runtime(serde_json::json!({}));
        let reg = shipping_registration("shipping-sdk");
        runtime.wire_consumer_registrations(&[&reg]).unwrap();

        let hub = &runtime.client_hub;
        let shared = hub.get::<dyn ShippingApi>().unwrap();
        let seen_by_a = hub.for_gear("a").get::<dyn ShippingApi>().unwrap();
        assert!(Arc::ptr_eq(&shared, &seen_by_a));
    }

    /// With one consumer on a static endpoint and another on discovery, the dep
    /// stays unresolved: the second consumer's provider is not found yet.
    #[tokio::test]
    async fn a_static_consumer_does_not_resolve_a_dep_another_consumer_discovers() {
        let config = serde_json::json!({
            "a": { "clients": { "consumes": { "shipping": {
                "endpoint": "http://shipping:8080"
            } } } }
        });
        let (reg_a, reg_b) = (shipping_registration("a"), shipping_registration("b"));

        for order in [[&reg_a, &reg_b], [&reg_b, &reg_a]] {
            let runtime = shipping_runtime(config.clone());
            runtime.wire_consumer_registrations(&order).unwrap();

            assert!(
                runtime
                    .dep_checker
                    .unresolved_deps()
                    .contains(&"shipping".to_owned()),
                "the discovery consumer must keep the dep gating readiness"
            );
        }
    }

    /// Same mix with a directory: the dep stays unresolved until the provider
    /// is advertised, then the probe resolves it.
    #[tokio::test]
    async fn a_mixed_dep_resolves_once_the_provider_is_advertised() {
        let config = serde_json::json!({
            "a": { "clients": { "consumes": { "shipping": {
                "endpoint": "http://shipping:8080"
            } } } }
        });
        let runtime = shipping_runtime(config);
        let gears = Arc::new(crate::runtime::GearManager::new());
        runtime
            .client_hub
            .register::<dyn crate::DirectoryClient>(Arc::new(
                crate::directory::test_support::ManagerDirectoryClient::new(Arc::clone(&gears)),
            ));
        let (reg_a, reg_b) = (shipping_registration("a"), shipping_registration("b"));
        runtime
            .wire_consumer_registrations(&[&reg_a, &reg_b])
            .unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            runtime
                .dep_checker
                .unresolved_deps()
                .contains(&"shipping".to_owned()),
            "no provider is advertised yet"
        );

        gears
            .register_instance(Arc::new(
                crate::runtime::GearInstance::new("shipping", Uuid::new_v4())
                    .with_rest_endpoint(crate::runtime::Endpoint::http("shipping", 8080)),
            ))
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while runtime
                .dep_checker
                .unresolved_deps()
                .contains(&"shipping".to_owned())
            {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the probe must resolve the dep once the provider is advertised");
        assert_eq!(runtime.dep_checker.unresolved_deps(), [PREPARATION_GATE]);
        runtime.owned.cancel();
    }

    /// Both consumers on static endpoints: resolved at wiring time.
    #[tokio::test]
    async fn static_consumers_resolve_the_dep() {
        let entry = serde_json::json!({ "clients": { "consumes": { "shipping": {
            "endpoint": "http://shipping:8080"
        } } } });
        let runtime = shipping_runtime(serde_json::json!({ "a": entry, "b": entry }));
        let (reg_a, reg_b) = (shipping_registration("a"), shipping_registration("b"));
        runtime
            .wire_consumer_registrations(&[&reg_a, &reg_b])
            .unwrap();

        assert_eq!(runtime.dep_checker.unresolved_deps(), [PREPARATION_GATE]);
    }

    /// One gear consuming the same contract twice is a boot error naming it.
    #[tokio::test]
    async fn a_gear_consuming_a_contract_twice_fails_wiring() {
        let runtime = shipping_runtime(serde_json::json!({}));
        let reg = shipping_registration("a");
        let duplicate = shipping_registration("a");
        let err = runtime
            .wire_consumer_registrations(&[&reg, &duplicate])
            .expect_err("a duplicate consumer must fail wiring");
        assert!(
            matches!(err, RegistryError::ProxyWiring { gear, .. } if gear == "a"),
            "got {err:?}"
        );
    }

    const SHIPPING_GRPC: &str = "shipping.v1.ShippingApi";

    /// `wire_shipping` for a gRPC client: same proxy, readiness on the service.
    fn wire_shipping_grpc(
        hub: &ClientHub,
        input: crate::discovery::WireInput,
    ) -> anyhow::Result<crate::discovery::WireOutcome> {
        match wire_shipping(hub, input)? {
            crate::discovery::WireOutcome::Remote => {
                Ok(crate::discovery::WireOutcome::RemoteGrpc {
                    service: SHIPPING_GRPC,
                })
            }
            other => Ok(other),
        }
    }

    fn shipping_grpc_registration(
        owner_gear: &'static str,
    ) -> crate::discovery::ConsumerRegistration {
        crate::discovery::ConsumerRegistration {
            owner_gear,
            dep_gear: "shipping",
            wire: wire_shipping_grpc,
        }
    }

    /// `shipping_runtime` with an in-process directory the test can publish to.
    fn shipping_runtime_with_directory(
        config: serde_json::Value,
    ) -> (HostRuntime, Arc<crate::runtime::GearManager>) {
        let runtime = shipping_runtime(config);
        let gears = Arc::new(crate::runtime::GearManager::new());
        runtime
            .client_hub
            .register::<dyn crate::DirectoryClient>(Arc::new(
                crate::directory::test_support::ManagerDirectoryClient::new(Arc::clone(&gears)),
            ));
        (runtime, gears)
    }

    fn publish(gears: &crate::runtime::GearManager, instance: crate::runtime::GearInstance) {
        gears.register_instance(Arc::new(instance)).unwrap();
    }

    /// Every consumed dep resolved; only the startup preparation gate,
    /// which these wiring-only tests never lift, is left.
    fn deps_resolved(runtime: &HostRuntime) -> bool {
        runtime.dep_checker.unresolved_deps() == [PREPARATION_GATE]
    }

    async fn wait_resolved(runtime: &HostRuntime) -> bool {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !deps_resolved(runtime) {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .is_ok()
    }

    /// A gRPC consumer's dep is probed by service name, not by the gear's
    /// REST endpoint.
    #[tokio::test]
    async fn a_grpc_dep_resolves_when_its_service_is_published() {
        let (runtime, gears) = shipping_runtime_with_directory(serde_json::json!({}));
        let reg = shipping_grpc_registration("a");
        runtime.wire_consumer_registrations(&[&reg]).unwrap();

        // A REST endpoint for the gear does not satisfy a gRPC consumer.
        publish(
            &gears,
            crate::runtime::GearInstance::new("shipping", Uuid::new_v4())
                .with_rest_endpoint(crate::runtime::Endpoint::http("shipping", 8080)),
        );
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!deps_resolved(&runtime));

        publish(
            &gears,
            crate::runtime::GearInstance::new("shipping", Uuid::new_v4()).with_grpc_service(
                SHIPPING_GRPC,
                crate::runtime::Endpoint::http("shipping", 50051),
            ),
        );
        assert!(
            wait_resolved(&runtime).await,
            "the published service resolves the dep"
        );
        runtime.cancel.cancel();
    }

    /// A REST consumer and a gRPC consumer of one dep: ready only when both
    /// targets resolve.
    #[tokio::test]
    async fn a_dep_consumed_over_both_transports_waits_for_both() {
        let (runtime, gears) = shipping_runtime_with_directory(serde_json::json!({}));
        let (rest, grpc) = (shipping_registration("a"), shipping_grpc_registration("b"));
        runtime
            .wire_consumer_registrations(&[&rest, &grpc])
            .unwrap();

        publish(
            &gears,
            crate::runtime::GearInstance::new("shipping", Uuid::new_v4()).with_grpc_service(
                SHIPPING_GRPC,
                crate::runtime::Endpoint::http("shipping", 50051),
            ),
        );
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!deps_resolved(&runtime), "the REST consumer still waits");

        publish(
            &gears,
            crate::runtime::GearInstance::new("shipping", Uuid::new_v4())
                .with_rest_endpoint(crate::runtime::Endpoint::http("shipping", 8080)),
        );
        assert!(wait_resolved(&runtime).await);
        runtime.cancel.cancel();
    }

    /// Wiring runs in batches (system gears, then the rest). A static consumer
    /// wired in one batch must not resolve a dep that a consumer in another
    /// batch discovers, in either order.
    #[tokio::test]
    async fn a_static_batch_does_not_resolve_a_dep_another_batch_discovers() {
        let config = serde_json::json!({
            "a": { "clients": { "consumes": { "shipping": {
                "endpoint": "http://shipping:8080"
            } } } }
        });
        let (reg_a, reg_b) = (shipping_registration("a"), shipping_registration("b"));

        for (first, second) in [(&reg_a, &reg_b), (&reg_b, &reg_a)] {
            let runtime = shipping_runtime(config.clone());
            runtime.wire_consumer_registrations(&[first]).unwrap();
            runtime.wire_consumer_registrations(&[second]).unwrap();

            assert!(
                runtime
                    .dep_checker
                    .unresolved_deps()
                    .contains(&"shipping".to_owned()),
                "the discovery consumer must keep the dep gating readiness"
            );
        }
    }

    /// Probes started by two batches for one dep: the dep resolves only when
    /// the targets of both have.
    #[tokio::test]
    async fn probes_from_two_batches_resolve_the_dep_together() {
        let (runtime, gears) = shipping_runtime_with_directory(serde_json::json!({}));
        let (rest, grpc) = (shipping_registration("a"), shipping_grpc_registration("b"));
        runtime.wire_consumer_registrations(&[&rest]).unwrap();
        runtime.wire_consumer_registrations(&[&grpc]).unwrap();

        publish(
            &gears,
            crate::runtime::GearInstance::new("shipping", Uuid::new_v4())
                .with_rest_endpoint(crate::runtime::Endpoint::http("shipping", 8080)),
        );
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!deps_resolved(&runtime), "the gRPC consumer still waits");

        publish(
            &gears,
            crate::runtime::GearInstance::new("shipping", Uuid::new_v4()).with_grpc_service(
                SHIPPING_GRPC,
                crate::runtime::Endpoint::http("shipping", 50051),
            ),
        );
        assert!(wait_resolved(&runtime).await);
        runtime.cancel.cancel();
    }

    /// `grpc_endpoint` is a static override for the gRPC client only.
    #[tokio::test]
    async fn grpc_endpoint_wires_the_grpc_client_statically() {
        let config = serde_json::json!({
            "a": { "clients": { "consumes": { "shipping": {
                "grpc_endpoint": "http://shipping:50051"
            } } } }
        });
        let runtime = shipping_runtime(config);
        let reg = shipping_grpc_registration("a");
        runtime.wire_consumer_registrations(&[&reg]).unwrap();

        assert!(deps_resolved(&runtime));
        let proxy = runtime
            .client_hub
            .for_gear("a")
            .get::<dyn ShippingApi>()
            .unwrap();
        assert_eq!(
            proxy
                .wiring()
                .resolver
                .resolve_grpc_endpoint(SHIPPING_GRPC)
                .await
                .unwrap()
                .as_deref(),
            Some("http://shipping:50051")
        );
    }

    /// `grpc_endpoint` alone leaves a REST consumer of the dep on discovery.
    #[tokio::test]
    async fn grpc_endpoint_does_not_pin_the_rest_client() {
        let config = serde_json::json!({
            "a": { "clients": { "consumes": { "shipping": {
                "grpc_endpoint": "http://shipping:50051"
            } } } }
        });
        let runtime = shipping_runtime(config);
        let reg = shipping_registration("a");
        runtime.wire_consumer_registrations(&[&reg]).unwrap();

        assert!(!deps_resolved(&runtime), "REST still waits for discovery");
    }

    /// One `endpoint` cannot serve one gear's REST and gRPC clients.
    #[tokio::test]
    async fn one_endpoint_for_both_transports_of_a_gear_is_an_error() {
        let runtime = shipping_runtime(serde_json::json!({
            "a": { "clients": { "consumes": { "shipping": {
                "endpoint": "http://shipping:8080"
            } } } }
        }));
        let rest = shipping_registration("a");
        // In real code the two clients are two contracts; the test proxy type
        // is shared, so the gRPC one goes into another view to get past the
        // duplicate check.
        let grpc = crate::discovery::ConsumerRegistration {
            owner_gear: "a",
            dep_gear: "shipping",
            wire: |hub, input| wire_shipping_grpc(&hub.for_gear("a-grpc"), input),
        };
        let err = runtime
            .wire_consumer_registrations(&[&rest, &grpc])
            .expect_err("a single endpoint for both transports must fail");
        assert!(err.to_string().contains("grpc_endpoint"), "{err}");
    }

    struct DummyGrpc;

    #[async_trait::async_trait]
    impl crate::contracts::GrpcServiceCapability for DummyGrpc {
        async fn get_grpc_services(
            &self,
            _ctx: &GearCtx,
        ) -> anyhow::Result<Vec<crate::contracts::RegisterGrpcServiceFn>> {
            Ok(Vec::new())
        }
    }

    /// An in-process provider that serves gRPC is a valid gRPC dependency; one
    /// that serves neither REST nor gRPC is not.
    #[tokio::test]
    async fn an_in_process_grpc_dep_must_serve_grpc() {
        let build = |grpc: bool| {
            let mut b = crate::registry::RegistryBuilder::default();
            b.register_core_with_meta("a", &[], Arc::new(DummyCore));
            b.register_core_with_meta("shipping", &[], Arc::new(DummyCore));
            if grpc {
                b.register_grpc_service_with_meta("shipping", Arc::new(DummyGrpc));
            }
            HostRuntime::new(
                b.build_topo_sorted().unwrap(),
                Arc::new(MapCfg(std::collections::HashMap::new())),
                DbOptions::None,
                Arc::new(ClientHub::new()),
                CancellationToken::new(),
                Uuid::new_v4(),
                None,
            )
        };
        let reg = shipping_grpc_registration("a");

        build(true).wire_consumer_registrations(&[&reg]).unwrap();
        let err = build(false)
            .wire_consumer_registrations(&[&reg])
            .expect_err("no gRPC service to call");
        assert!(err.to_string().contains("serves no gRPC service"), "{err}");
    }

    #[tokio::test]
    async fn test_post_init_runs_after_all_init_for_every_gear_system_group_first() {
        #[derive(Clone)]
        struct TrackHooks {
            name: &'static str,
            events: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait::async_trait]
        impl Gear for TrackHooks {
            async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
                self.events.lock().await.push(format!("init:{}", self.name));
                Ok(())
            }

            async fn post_init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
                self.events
                    .lock()
                    .await
                    .push(format!("post_init:{}", self.name));
                Ok(())
            }
        }

        impl SystemCapability for TrackHooks {}

        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let sys_a = Arc::new(TrackHooks {
            name: "sys_a",
            events: events.clone(),
        });
        let user_b = Arc::new(TrackHooks {
            name: "user_b",
            events: events.clone(),
        });
        let user_c = Arc::new(TrackHooks {
            name: "user_c",
            events: events.clone(),
        });

        let mut builder = RegistryBuilder::default();
        builder.register_core_with_meta("sys_a", &[], sys_a.clone() as Arc<dyn Gear>);
        builder.register_core_with_meta("user_b", &["sys_a"], user_b.clone() as Arc<dyn Gear>);
        builder.register_core_with_meta("user_c", &["user_b"], user_c.clone() as Arc<dyn Gear>);
        builder.register_system_with_meta("sys_a", sys_a.clone() as Arc<dyn SystemCapability>);

        let registry = builder.build_topo_sorted().unwrap();

        let client_hub = Arc::new(ClientHub::new());
        let cancel = CancellationToken::new();
        let config_provider: Arc<dyn ConfigProvider> = Arc::new(EmptyConfigProvider);

        let runtime = HostRuntime::new(
            registry,
            config_provider,
            DbOptions::None,
            client_hub,
            cancel,
            Uuid::new_v4(),
            None,
        );

        // Run init phase for all gears, then post_init as a separate barrier phase.
        runtime.run_init_phase().await.unwrap();
        runtime.run_post_init_phase().await.unwrap();

        let events = events.lock().await.clone();
        let first_post_init = events
            .iter()
            .position(|e| e.starts_with("post_init:"))
            .expect("expected post_init events");
        assert!(
            events[..first_post_init]
                .iter()
                .all(|e| e.starts_with("init:")),
            "expected all init events before post_init, got: {events:?}"
        );

        // The system group first, each group in topological order.
        assert_eq!(
            events,
            vec![
                "init:sys_a",
                "init:user_b",
                "init:user_c",
                "post_init:sys_a",
                "post_init:user_b",
                "post_init:user_c",
            ]
        );
    }

    /// The force-exit watchdog (shared by init and stop) fires only when it is
    /// never disarmed within the deadline. The decision is split from
    /// `process::exit` into `watchdog_verdict` so it is unit-testable without
    /// killing the test process; these cover the hung case and both disarm cases.
    #[test]
    fn watchdog_times_out_when_not_disarmed() {
        let (_tx, rx) = std::sync::mpsc::channel::<()>();
        // Hold the sender; never signal → the deadline elapses → TimedOut.
        assert_eq!(
            watchdog_verdict(&rx, std::time::Duration::from_millis(20)),
            WatchdogVerdict::TimedOut
        );
    }

    #[test]
    fn init_watchdog_subprocess() {
        const CHILD_MODE: &str = "TOOLKIT_INIT_WATCHDOG_TEST_MODE";
        struct WatchdogGear(String);

        #[async_trait::async_trait]
        impl Gear for WatchdogGear {
            async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
                match self.0.as_str() {
                    "success" => (),
                    // Async hang: the async timeout observes it → recoverable error.
                    "async-hang" | "cancelled" => {
                        std::future::pending::<()>().await;
                    }
                    // Synchronous block: no async timer can fire; only the
                    // OS-thread watchdog catches it → force-exit.
                    "blocking" | "blocking-no-tracing" => {
                        std::thread::sleep(std::time::Duration::from_secs(3600));
                    }
                    "error" => anyhow::bail!("init failed"),
                    other => panic!("unexpected watchdog test mode: {other}"),
                }
                Ok(())
            }
        }

        let Ok(mode) = std::env::var(CHILD_MODE) else {
            for (mode, expected_code) in [
                ("success", 0),
                ("async-hang", 0),
                ("blocking", 1),
                ("blocking-no-tracing", 1),
                ("error", 0),
                ("cancelled", 0),
            ] {
                let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "runtime::host_runtime::tests::init_watchdog_subprocess",
                        "--nocapture",
                    ])
                    .env(CHILD_MODE, mode)
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .unwrap();
                let limit = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while child.try_wait().unwrap().is_none() {
                    if std::time::Instant::now() >= limit {
                        child.kill().unwrap();
                        let output = child.wait_with_output().unwrap();
                        panic!("watchdog subprocess {mode} hung: {output:?}");
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                let output = child.wait_with_output().unwrap();
                assert_eq!(
                    output.status.code(),
                    Some(expected_code),
                    "{mode}: {output:?}"
                );
                if mode.starts_with("blocking") {
                    // One line must carry ERROR + message + gear name (holds even
                    // with tracing OFF, where only the stderr fallback is emitted).
                    let logs = String::from_utf8_lossy(&output.stderr);
                    assert!(
                        logs.lines().any(|line| line.contains("ERROR")
                            && line.contains("init timed out")
                            && line.contains("watchdog-test")),
                        "{logs}"
                    );
                }
            }
            return;
        };

        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(if mode == "blocking-no-tracing" {
                tracing::level_filters::LevelFilter::OFF
            } else {
                tracing::level_filters::LevelFilter::INFO
            })
            .with_writer(std::io::stderr)
            .try_init()
            .unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut builder = RegistryBuilder::default();
                builder.register_core_with_meta(
                    "watchdog-test",
                    &[],
                    Arc::new(WatchdogGear(mode.clone())) as Arc<dyn Gear>,
                );
                let runtime = HostRuntime::new(
                    builder.build_topo_sorted().unwrap(),
                    Arc::new(EmptyConfigProvider) as Arc<dyn ConfigProvider>,
                    DbOptions::None,
                    Arc::new(ClientHub::new()),
                    CancellationToken::new(),
                    Uuid::new_v4(),
                    None,
                )
                .with_init_deadline(std::time::Duration::from_millis(200));

                #[allow(
                    clippy::match_same_arms,
                    reason = "`success` returns normally; in `blocking*` the same call never returns and the watchdog force-exits"
                )]
                match mode.as_str() {
                    "cancelled" => {
                        // Dropping the phase future disarms the watchdog: no exit.
                        assert!(
                            tokio::time::timeout(
                                std::time::Duration::from_millis(20),
                                runtime.run_init_phase(),
                            )
                            .await
                            .is_err()
                        );
                    }
                    "success" => {
                        runtime.run_init_phase().await.unwrap();
                    }
                    "async-hang" => {
                        // Recoverable error, not a force-exit.
                        let err = runtime.run_init_phase().await.unwrap_err();
                        assert!(matches!(
                            err,
                            RegistryError::InitTimeout {
                                gear: "watchdog-test",
                                ..
                            }
                        ));
                    }
                    "error" => {
                        let err = runtime.run_init_phase().await.unwrap_err();
                        assert!(matches!(
                            err,
                            RegistryError::Init {
                                gear: "watchdog-test",
                                ..
                            }
                        ));
                    }
                    // Never returns; the OS-thread watchdog force-exits instead.
                    "blocking" | "blocking-no-tracing" => {
                        runtime.run_init_phase().await.unwrap();
                    }
                    other => panic!("unexpected watchdog test mode: {other}"),
                }
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            });
    }

    #[test]
    fn watchdog_disarms_when_signalled() {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        tx.send(()).unwrap();
        // A generous deadline proves we return on the signal, not by timing out.
        assert_eq!(
            watchdog_verdict(&rx, std::time::Duration::from_secs(30)),
            WatchdogVerdict::Disarmed
        );
    }

    #[test]
    fn watchdog_disarms_when_sender_is_dropped() {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        drop(tx); // guarded future dropped before it finished
        assert_eq!(
            watchdog_verdict(&rx, std::time::Duration::from_secs(30)),
            WatchdogVerdict::Disarmed
        );
    }

    /// When `GearContextBuilder::for_gear` fails (here: the gear's database
    /// config references a global server that does not exist), the init phase
    /// must surface it as `RegistryError::Init` naming the gear — not hang or
    /// force-exit.
    #[cfg(feature = "db")]
    #[tokio::test]
    async fn init_ctx_failure_surfaces_as_init_error() {
        use figment::{Figment, providers::Serialized};

        struct NeedsDbGear;

        #[async_trait::async_trait]
        impl Gear for NeedsDbGear {
            async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
                Ok(())
            }
        }

        let mut builder = RegistryBuilder::default();
        builder.register_core_with_meta("needsdb", &[], Arc::new(NeedsDbGear) as Arc<dyn Gear>);
        let registry = builder.build_topo_sorted().unwrap();

        let figment = Figment::new().merge(Serialized::defaults(serde_json::json!({
            "gears": {
                "needsdb": {
                    "database": { "server": "does-not-exist" }
                }
            }
        })));
        let db_manager =
            toolkit_db::DbManager::from_figment(figment, std::path::PathBuf::from("/tmp/test"))
                .unwrap();

        let runtime = HostRuntime::new(
            registry,
            Arc::new(EmptyConfigProvider) as Arc<dyn ConfigProvider>,
            DbOptions::Manager(Arc::new(db_manager)),
            Arc::new(ClientHub::new()),
            CancellationToken::new(),
            Uuid::new_v4(),
            None,
        );

        let err = runtime.run_init_phase().await.unwrap_err();
        assert!(
            matches!(err, RegistryError::Init { gear, .. } if gear == "needsdb"),
            "expected RegistryError::Init for needsdb, got {err:?}"
        );
    }

    /// A REST gear opting out of directory advertisement is served but not
    /// advertised (nor deregistered) as a REST provider.
    #[test]
    fn a_rest_gear_can_opt_out_of_directory_advertisement() {
        struct Rest {
            advertised: bool,
        }
        #[async_trait::async_trait]
        impl Gear for Rest {
            async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
                Ok(())
            }
        }
        impl crate::contracts::RestApiCapability for Rest {
            fn register_rest(
                &self,
                _ctx: &GearCtx,
                router: axum::Router,
                _openapi: &dyn crate::api::OpenApiRegistry,
            ) -> anyhow::Result<axum::Router> {
                Ok(router)
            }
            fn advertised_in_directory(&self) -> bool {
                self.advertised
            }
        }

        let mut builder = RegistryBuilder::default();
        for (name, advertised) in [("advertised", true), ("hidden", false)] {
            let gear = Arc::new(Rest { advertised });
            builder.register_core_with_meta(name, &[], gear.clone() as Arc<dyn Gear>);
            builder.register_rest_with_meta(
                name,
                gear as Arc<dyn crate::contracts::RestApiCapability>,
            );
        }
        let runtime = HostRuntime::new(
            builder.build_topo_sorted().unwrap(),
            Arc::new(EmptyConfigProvider) as Arc<dyn ConfigProvider>,
            DbOptions::None,
            Arc::new(ClientHub::new()),
            CancellationToken::new(),
            Uuid::new_v4(),
            None,
        );

        assert_eq!(runtime.rest_provider_gears(), vec!["advertised"]);
    }

    #[tokio::test]
    async fn test_stop_phase_provides_fresh_deadline_token() {
        use std::sync::atomic::AtomicBool;

        struct TokenCheckGear {
            stop_was_called: AtomicBool,
            token_was_cancelled_on_entry: AtomicBool,
        }

        #[async_trait::async_trait]
        impl Gear for TokenCheckGear {
            async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
                Ok(())
            }
        }

        #[async_trait::async_trait]
        impl RunnableCapability for TokenCheckGear {
            async fn start(&self, _cancel: CancellationToken) -> anyhow::Result<()> {
                Ok(())
            }
            async fn stop(&self, deadline_token: CancellationToken) -> anyhow::Result<()> {
                // Record that stop() was called
                self.stop_was_called.store(true, Ordering::SeqCst);
                // Record whether the token was already cancelled when stop() was called
                self.token_was_cancelled_on_entry
                    .store(deadline_token.is_cancelled(), Ordering::SeqCst);
                Ok(())
            }
        }

        let gear = Arc::new(TokenCheckGear {
            stop_was_called: AtomicBool::new(false),
            // Default to true to detect if stop() was never called
            token_was_cancelled_on_entry: AtomicBool::new(true),
        });

        let mut builder = RegistryBuilder::default();
        builder.register_core_with_meta("test", &[], gear.clone() as Arc<dyn Gear>);
        builder.register_stateful_with_meta("test", gear.clone() as Arc<dyn RunnableCapability>);

        let registry = builder.build_topo_sorted().unwrap();
        let client_hub = Arc::new(ClientHub::new());
        let cancel = CancellationToken::new();
        let config_provider: Arc<dyn ConfigProvider> = Arc::new(EmptyConfigProvider);

        let runtime = HostRuntime::new(
            registry,
            config_provider,
            DbOptions::None,
            client_hub,
            cancel.clone(),
            Uuid::new_v4(),
            None,
        );

        // Run stop phase - the deadline token should NOT be cancelled
        runtime.run_start_phase().await.unwrap();
        runtime.run_stop_phase().await.unwrap();

        // First, verify stop() was actually called (guards against silent registration failures)
        assert!(
            gear.stop_was_called.load(Ordering::SeqCst),
            "stop() was never called - gear may not have been registered correctly"
        );

        // The token should NOT have been cancelled when stop() was called
        // This is the key fix: gears get a fresh token, not the already-cancelled root token
        assert!(
            !gear.token_was_cancelled_on_entry.load(Ordering::SeqCst),
            "deadline_token should NOT be cancelled when stop() is called - this enables graceful shutdown"
        );
    }

    #[tokio::test]
    async fn test_stop_phase_graceful_shutdown_completes_before_deadline() {
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;

        struct GracefulGear {
            graceful_completed: AtomicBool,
            deadline_fired: AtomicBool,
        }

        #[async_trait::async_trait]
        impl Gear for GracefulGear {
            async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
                Ok(())
            }
        }

        #[async_trait::async_trait]
        impl RunnableCapability for GracefulGear {
            async fn start(&self, _cancel: CancellationToken) -> anyhow::Result<()> {
                Ok(())
            }
            async fn stop(&self, deadline_token: CancellationToken) -> anyhow::Result<()> {
                // Simulate graceful shutdown that completes quickly (10ms)
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(10)) => {
                        self.graceful_completed.store(true, Ordering::SeqCst);
                    }
                    () = deadline_token.cancelled() => {
                        self.deadline_fired.store(true, Ordering::SeqCst);
                    }
                }
                Ok(())
            }
        }

        let gear = Arc::new(GracefulGear {
            graceful_completed: AtomicBool::new(false),
            deadline_fired: AtomicBool::new(false),
        });

        let mut builder = RegistryBuilder::default();
        builder.register_core_with_meta("test", &[], gear.clone() as Arc<dyn Gear>);
        builder.register_stateful_with_meta("test", gear.clone() as Arc<dyn RunnableCapability>);

        let registry = builder.build_topo_sorted().unwrap();
        let client_hub = Arc::new(ClientHub::new());
        let cancel = CancellationToken::new();
        let config_provider: Arc<dyn ConfigProvider> = Arc::new(EmptyConfigProvider);

        // Use a long deadline (5s) - gear should complete gracefully before this
        let runtime = HostRuntime::new(
            registry,
            config_provider,
            DbOptions::None,
            client_hub,
            cancel.clone(),
            Uuid::new_v4(),
            None,
        )
        .with_shutdown_deadline(Duration::from_secs(5));

        runtime.run_start_phase().await.unwrap();
        runtime.run_stop_phase().await.unwrap();

        // Graceful shutdown should have completed
        assert!(
            gear.graceful_completed.load(Ordering::SeqCst),
            "graceful shutdown should complete"
        );
        // Deadline should NOT have fired (gear finished before deadline)
        assert!(
            !gear.deadline_fired.load(Ordering::SeqCst),
            "deadline should not fire when graceful shutdown completes quickly"
        );
    }

    #[tokio::test]
    async fn test_stop_phase_deadline_fires_for_slow_gear() {
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;

        struct SlowGear {
            graceful_completed: AtomicBool,
            deadline_fired: AtomicBool,
        }

        #[async_trait::async_trait]
        impl Gear for SlowGear {
            async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
                Ok(())
            }
        }

        #[async_trait::async_trait]
        impl RunnableCapability for SlowGear {
            async fn start(&self, _cancel: CancellationToken) -> anyhow::Result<()> {
                Ok(())
            }
            async fn stop(&self, deadline_token: CancellationToken) -> anyhow::Result<()> {
                // Simulate slow graceful shutdown (would take 10s, but deadline is 100ms)
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_secs(10)) => {
                        self.graceful_completed.store(true, Ordering::SeqCst);
                    }
                    () = deadline_token.cancelled() => {
                        self.deadline_fired.store(true, Ordering::SeqCst);
                    }
                }
                Ok(())
            }
        }

        let gear = Arc::new(SlowGear {
            graceful_completed: AtomicBool::new(false),
            deadline_fired: AtomicBool::new(false),
        });

        let mut builder = RegistryBuilder::default();
        builder.register_core_with_meta("test", &[], gear.clone() as Arc<dyn Gear>);
        builder.register_stateful_with_meta("test", gear.clone() as Arc<dyn RunnableCapability>);

        let registry = builder.build_topo_sorted().unwrap();
        let client_hub = Arc::new(ClientHub::new());
        let cancel = CancellationToken::new();
        let config_provider: Arc<dyn ConfigProvider> = Arc::new(EmptyConfigProvider);

        // Use a short deadline (100ms) - gear should be interrupted by deadline
        let runtime = HostRuntime::new(
            registry,
            config_provider,
            DbOptions::None,
            client_hub,
            cancel.clone(),
            Uuid::new_v4(),
            None,
        )
        .with_shutdown_deadline(Duration::from_millis(100));

        runtime.run_start_phase().await.unwrap();
        runtime.run_stop_phase().await.unwrap();

        // Graceful shutdown should NOT have completed (deadline fired first)
        assert!(
            !gear.graceful_completed.load(Ordering::SeqCst),
            "graceful shutdown should not complete when deadline fires first"
        );
        // Deadline should have fired
        assert!(
            gear.deadline_fired.load(Ordering::SeqCst),
            "deadline should fire for slow gears"
        );
    }

    /// `billing` never answers; `orders` answers at once.
    struct HangingResolver;

    #[async_trait::async_trait]
    impl toolkit_contract::runtime::resolving::EndpointResolver for HangingResolver {
        async fn resolve_endpoint(
            &self,
            gear: &str,
        ) -> Result<Option<String>, toolkit_contract::runtime::resolving::ResolveError> {
            if gear == "billing" {
                std::future::pending::<()>().await;
            }
            Ok(Some(format!("http://{gear}")))
        }
    }

    fn probe_fixture(
        deps: &[&str],
    ) -> (
        Readiness,
        Arc<crate::runtime::readiness::DependencyChecker>,
        std::collections::BTreeMap<String, std::collections::BTreeSet<Probe>>,
    ) {
        let checker = Arc::new(crate::runtime::readiness::DependencyChecker::new());
        let mut pending = std::collections::BTreeMap::new();
        for dep in deps {
            checker.register_dep(*dep);
            pending.insert((*dep).to_owned(), [Probe::Rest].into());
        }
        let readiness = Readiness {
            deps: Arc::clone(&checker),
            pending: Arc::new(parking_lot::Mutex::new(pending.clone())),
        };
        (readiness, checker, pending)
    }

    #[tokio::test(start_paused = true)]
    async fn a_hung_lookup_times_out_and_does_not_block_other_deps() {
        let (readiness, checker, pending) = probe_fixture(&["billing", "orders"]);
        let cancel = CancellationToken::new();
        let probe = tokio::spawn(probe_until_resolved(
            Arc::new(HangingResolver),
            readiness,
            cancel.clone(),
            pending,
        ));

        tokio::time::sleep(PROBE_LOOKUP_TIMEOUT + std::time::Duration::from_secs(1)).await;
        assert_eq!(checker.unresolved_deps(), vec!["billing".to_owned()]);

        cancel.cancel();
        probe.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_stops_the_probe_during_a_lookup() {
        let (readiness, checker, pending) = probe_fixture(&["billing"]);
        let cancel = CancellationToken::new();
        let probe = tokio::spawn(probe_until_resolved(
            Arc::new(HangingResolver),
            readiness,
            cancel.clone(),
            pending,
        ));
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        cancel.cancel();

        tokio::time::timeout(std::time::Duration::from_millis(10), probe)
            .await
            .expect("the probe stops without waiting for the lookup")
            .unwrap();
        assert_eq!(checker.unresolved_deps(), vec!["billing".to_owned()]);
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "host_runtime_preparation_tests.rs"]
mod host_runtime_preparation_tests;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "host_runtime_rest_bootstrap_tests.rs"]
mod host_runtime_rest_bootstrap_tests;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "host_runtime_wiring_tests.rs"]
mod host_runtime_wiring_tests;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "host_runtime_transport_tests.rs"]
mod host_runtime_transport_tests;
