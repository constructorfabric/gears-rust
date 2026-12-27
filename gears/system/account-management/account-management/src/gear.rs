//! Account Management gear — multi-tenant lifecycle, `IdP` integration,
//! and tenant relations.
//!
//! Lifecycle:
//! - publication (`gts_publication(...)`, run by the runtime before any application `init`):
//!   AM's and its SDK's declarations, the configured root type, AM's membership
//!   guard for Resource Group and the optional instances of the TR plugin and of
//!   the two plugins of the Identity Resolver, admitted with the rest of the
//!   process's manifests.
//! - `init`: validates config and the local root binding,
//!   constructs every service over both registry APIs (wired before the
//!   application group, local or remote), binds the membership guard and the
//!   enabled plugins to their admitted instances and starts the outbox of user
//!   groups; idempotent.
//! - `post_init`: resolves the grant guard of user groups and accepts the
//!   configured grant mode, or stops the startup. Only then does the plugin for
//!   complete facts that `init` has bound give answers. The plugin for a viewer
//!   does not depend on the grant mode.
//! - `serve`: runs the bootstrap saga (with its `idp_wait_timeout` and `strict`
//!   policy), then retention/reaper/integrity/conversion/retirement ticks under
//!   one shared cancel-token, and reports ready. A panic in any tick cancels the
//!   rest, and `serve` ends with an error when the process stops. Until then the
//!   outbox goes on, because the requests do. However it ends, it stops the outbox
//!   last.
//!
//! Hard dep on tenant-resolver: the in-crate `tr_plugin` publishes the TR
//! contract from AM's local DB to avoid a cross-gear read fan-out. Trade-off:
//! AM-internal `Provisioning` rows are filtered server-side before crossing the
//! TR boundary.
//!
//! The host links a database-backed types-registry, or wires both of its APIs from a
//! remote one (`gts_publication(...)` consumes the platform API, `#[toolkit::consumes]` the
//! request API); either way both are in the hub before `init`.

use std::sync::{Arc, OnceLock};

use anyhow::Context as _;
use parking_lot::Mutex;

use async_trait::async_trait;
use authz_resolver_sdk::{AuthZResolverApi, PolicyEnforcer, models::Capability};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use toolkit::api::OpenApiRegistry;
use toolkit::contracts::DatabaseCapability;
use toolkit::lifecycle::ReadySignal;
use toolkit::{Gear, GearCtx, RestApiCapability};
use toolkit_db::outbox::{Outbox, OutboxHandle};
use tracing::info;

use crate::api::rest::routes as rest_routes;

use account_management_sdk::{IdpPluginClient, UserGroupGrantGuardSpecV1};
use identity_resolver_sdk::{
    IdentityDirectoryPluginBackend, IdentityDirectoryPluginSpecV1, IdentityResolverPluginBackend,
    IdentityResolverPluginSpecV1,
};

use crate::config::{AccountManagementConfig, IdentityPluginConfig, UserGroupsConfig};
use crate::domain::bootstrap::BootstrapService;
use crate::domain::conversion::repo::ConversionRepo;
use crate::domain::conversion::service::{ConversionScope, ConversionService};
use crate::domain::directory::service::DirectoryService;
use crate::domain::error::DomainError;
use crate::domain::integrity_check::{IntegrityChecker, run_integrity_check_loop};
use crate::domain::metadata::registry::MetadataSchemaRegistry;
use crate::domain::metadata::repo::MetadataRepo;
use crate::domain::metadata::service::MetadataService;
use crate::domain::metrics::install_facade_bridge;
use crate::domain::principal_lifecycle::PrincipalLifecycleNotifier;
use crate::domain::root_type::validate_root_binding;
use crate::domain::service_account::service::ServiceAccountService;
use crate::domain::tenant::TenantRepo;
use crate::domain::tenant::hooks::TenantHardDeleteHook;
use crate::domain::tenant::resource_checker::{AllOwnershipCheckers, ResourceOwnershipChecker};
use crate::domain::tenant::service::TenantService;
use crate::domain::tenant_type::TenantTypeChecker;
use crate::domain::user::pending_deprovision::PendingDeprovisionRepo;
use crate::domain::user::point_read::UserPointRead;
use crate::domain::user::retirement::UserDeletionSweep;
use crate::domain::user::service::UserService;
use crate::domain::user_group::deletion::repo::GroupDeletionRepo;
use crate::domain::user_group::deletion::service::UserGroupDeletionService;
use crate::domain::user_group::deletion::sweep::UserGroupDeletionSweep;
use crate::domain::user_group::grants::GrantMode;
use crate::domain::user_group::membership::model::AdmissionLimits;
use crate::domain::user_group::membership::service::UserGroupMembershipService;
use crate::domain::user_group::orphans::OrphanReport;
use crate::domain::user_group::reader::UserGroupReader;
use crate::domain::user_group::repo::UserGroupRepo;
use crate::domain::user_group::service::UserGroupService;
use crate::gts::plugin_instance;
use crate::identity_plugin::{DIRECTORY_SEGMENT, DirectoryPlugin, FACTS_SEGMENT, FactsPlugin};
use crate::infra::idp::LazyIdpProvider;
use crate::infra::lease::LeaseManager;
use crate::infra::metrics::{AmMetricsMeter, build_default_adapter};
use crate::infra::retirement::RetirementSweep;
use crate::infra::rg::{RgResourceOwnershipChecker, RgUserGroupGuard};
use crate::infra::storage::integrity::coordinator::IntegrityCoordinator;
use crate::infra::storage::migrations::Migrator;
use crate::infra::storage::repo_impl::{
    AmDbProvider, ConversionRepoImpl, GrantModeRepoImpl, GroupDeletionRepoImpl, LinkedUserRepoImpl,
    MembershipReadRepoImpl, MetadataRepoImpl, PendingDeprovisionRepoImpl,
    TenantHierarchyReadAdapter, TenantRepoImpl, UserGroupMembershipRepoImpl, UserGroupRepoImpl,
};
use crate::infra::tenant_lifecycle::TenantLifecycleDispatcher;
use crate::infra::types_registry::root_type::desired_root_schema;
use crate::infra::types_registry::{GtsMetadataSchemaRegistry, GtsTenantTypeChecker};
use crate::infra::user_group::guard::PublishedGrantGuard;
use crate::tr_plugin::PluginImpl as TrPluginImpl;
use resource_group_sdk::{MembershipGuardSpecV1, MembershipGuardV1};
use tenant_resolver_sdk::{TenantResolverPluginClient, TenantResolverPluginSpecV1};
use toolkit::gts_publication::GtsPublicationInputs;
use types_registry_sdk::GtsId;

type ConcreteService = TenantService<TenantRepoImpl>;

const ROOT_BINDING_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long the stop waits for the writes that have begun. One of them can wait
/// ten seconds for a lock. It counts from the beginning of the stop, so the time
/// that the background tasks need is a part of it. The other half of
/// `stop_timeout` is for the outbox after it.
const WRITES_END_WITHIN: std::time::Duration = std::time::Duration::from_secs(15);

/// Bootstrap dependencies captured in `init()` and consumed by `serve`.
/// Separating validation (fast, in `init`) from execution (slow,
/// cancellable) keeps `init()` fail-fast and lets the orchestrator mark the
/// pod as live before the `IdP` wait begins.
struct BootstrapParams {
    config: crate::domain::bootstrap::BootstrapConfig,
    root_type: crate::domain::root_type::RootTypeConfig,
    idp_required: bool,
    provisioning_timeout: std::time::Duration,
    repo: Arc<TenantRepoImpl>,
    idp: Arc<dyn IdpPluginClient>,
    types_registry: Arc<dyn types_registry_sdk::PlatformTypesRegistryApi>,
}

/// The GTS segment of AM's co-located tenant-resolver plugin instance.
const TR_PLUGIN_SEGMENT: &str = "cf.builtin.account_management_tenant_resolver.plugin.v1";

// Conversion lifecycle knobs (`approval_ttl`, `resolved_retention`,
// `cleanup_interval`, batch sizes) live on `cfg.conversion` per
// `ConversionConfig`. Defaults match `cpt-cf-account-management-adr-
// conversion-approval` (ADR-0003 §1) — `init` validates each before
// the conversion service is wired and `serve` spawns the cleanup
// tick.

#[toolkit::consumes(contract = types_registry_sdk::TypesRegistryApi, from = "types-registry")]
#[toolkit::gear(
    name = "account-management",
    deps = [authz_resolver, resource_group, tenant_resolver],
    capabilities = [db, rest, stateful],
    lifecycle(entry = "serve", stop_timeout = "30s", await_ready),
    gts_publication(
        crates = [crate, account_management_sdk],
        entities = Self::configured_entities,
    ),
)]
pub struct AccountManagementGear {
    service: OnceLock<Arc<ConcreteService>>,
    /// Conversion-request domain service handle, published alongside
    /// [`Self::service`] so SDK consumers and the REST surface can
    /// drive the dual-consent
    /// `pending -> {approved, cancelled, rejected, expired}` lifecycle
    /// without re-discovering its dependencies. Wired during
    /// [`Gear::init`]; remains unset until init runs.
    conversion_service: OnceLock<Arc<ConversionService>>,
    /// `IdP` user-operations domain service handle, published alongside
    /// [`Self::service`] so SDK consumers and the REST surface for
    /// `/tenants/{id}/users` can drive provision / deprovision / list
    /// flows without re-discovering the resolved `IdpPluginClient`.
    /// Wired during [`Gear::init`]; remains unset until init runs.
    user_service: OnceLock<Arc<UserService>>,
    /// Service-account domain service handle, published alongside
    /// [`Self::service`] so the REST surface for
    /// `/tenants/{id}/service-accounts` can drive provision / list /
    /// rotate / revoke without re-discovering the resolved
    /// `IdpPluginClient`. Wired during [`Gear::init`]; remains unset
    /// until init runs.
    service_account_service: OnceLock<Arc<ServiceAccountService>>,
    /// User-group domain service handle, published alongside
    /// [`Self::service`] for the REST surface of
    /// `/tenants/{id}/user-groups`. Wired during [`Gear::init`]; remains
    /// unset until init runs.
    user_group_service: OnceLock<Arc<UserGroupService>>,
    /// The domain service for the deletion of user groups. Wired during
    /// [`Gear::init`]; remains unset until init runs.
    user_group_deletion_service: OnceLock<Arc<UserGroupDeletionService>>,
    /// The domain service for the members of user groups. Wired during
    /// [`Gear::init`]; remains unset until init runs.
    user_group_membership_service: OnceLock<Arc<UserGroupMembershipService>>,
    /// The grant authority of user groups. [`Gear::init`] collects the guards
    /// that were published and [`Gear::post_init`] starts it.
    user_group_grants: OnceLock<Arc<PublishedGrantGuard>>,
    /// Finishes the deletions of users and of user groups that nobody goes on
    /// with. [`Gear::init`] builds it and `serve` runs it.
    retirement_sweep: OnceLock<Arc<RetirementSweep>>,
    /// The running outbox of user groups, from [`Gear::init`] until `serve` takes
    /// it over.
    user_group_outbox: Mutex<Option<OutboxHandle>>,
    /// Tenant-metadata domain service handle, published alongside
    /// [`Self::service`] so SDK consumers and the REST surface for
    /// `/tenants/{id}/metadata` can drive the list / get / put /
    /// delete / resolve flows without re-discovering the resolved
    /// `TypesRegistryApi`. Wired during [`Gear::init`]; remains
    /// unset until init runs.
    metadata_service: OnceLock<Arc<MetadataService>>,
    /// Hooks registered before [`Gear::init`] has set up the service.
    /// Drained into the service inside `init` before the `OnceLock` is
    /// populated, so siblings can call `register_hard_delete_hook`
    /// regardless of init ordering between gears. Always locked
    /// briefly; never held across `await`.
    pending_hard_delete_hooks: Mutex<Vec<TenantHardDeleteHook>>,
    bootstrap_params: Mutex<Option<BootstrapParams>>,
    /// Concrete [`TenantRepoImpl`] handle, published in `init()` so
    /// `serve()` can construct the
    /// [`crate::domain::integrity_check::coordinator::IntegrityCoordinator`]
    /// without re-deriving the repo from the service surface (the
    /// `Arc<dyn TenantRepo>` projection would lose the concrete type
    /// the coordinator needs to call `repo.provider()`).
    repo: OnceLock<Arc<TenantRepoImpl>>,
}

impl Default for AccountManagementGear {
    fn default() -> Self {
        Self {
            service: OnceLock::new(),
            conversion_service: OnceLock::new(),
            user_service: OnceLock::new(),
            service_account_service: OnceLock::new(),
            user_group_service: OnceLock::new(),
            user_group_deletion_service: OnceLock::new(),
            user_group_membership_service: OnceLock::new(),
            user_group_grants: OnceLock::new(),
            retirement_sweep: OnceLock::new(),
            user_group_outbox: Mutex::new(None),
            metadata_service: OnceLock::new(),
            pending_hard_delete_hooks: Mutex::new(Vec::new()),
            bootstrap_params: Mutex::new(None),
            repo: OnceLock::new(),
        }
    }
}

impl AccountManagementGear {
    /// Hooks registered before `init` are buffered, drained inside `init`
    /// under the same lock, and forwarded directly after `init` — single
    /// atomic switch with no lost-callback window.
    pub fn register_hard_delete_hook(&self, hook: TenantHardDeleteHook) {
        // Lock the buffer first, *then* check the OnceLock: this
        // ordering is the atomic switch with `init`, which drains
        // the buffer under the same lock before publishing the
        // service to the OnceLock. See `init` for the matching
        // sequence. Without the lock around the OnceLock check,
        // a hook registered concurrently with `init` could land in
        // the buffer *after* the drain ran, never reaching the
        // service.
        let mut pending = self.pending_hard_delete_hooks.lock();
        if let Some(svc) = self.service.get() {
            // Drop the lock before forwarding so a hook that calls
            // back into the gear cannot deadlock on us. The
            // buffer is already empty (drained in `init`) and the
            // service exists, so nothing else needs the lock.
            drop(pending);
            svc.register_hard_delete_hook(hook);
        } else {
            pending.push(hook);
        }
    }

    /// Lifecycle entry. Runs [`Self::run_background_tasks`], waits for the writes
    /// that have begun and then stops the outbox of user groups, also when a task
    /// or the bootstrap failed. The workers of the outbox do not listen to
    /// `cancel`.
    ///
    /// The runtime aborts this when it takes longer than `stop_timeout`. So the
    /// handle of the outbox is here from the beginning: whatever ends this
    /// future drops the handle, and that ends the workers.
    #[allow(
        clippy::redundant_pub_crate,
        reason = "gear-private serve entry-point invoked by the toolkit runtime"
    )]
    pub(crate) async fn serve(
        self: Arc<Self>,
        cancel: CancellationToken,
        ready: ReadySignal,
    ) -> anyhow::Result<()> {
        let outbox = self.user_group_outbox.lock().take();
        let tasks = self.run_background_tasks(cancel.clone(), ready);
        let (result, stopped) = run_and_see_stop(tasks, &cancel).await;
        let until = stopped + WRITES_END_WITHIN;
        if let Some(repo) = self.repo.get()
            && !repo.provider().finish_writes(until).await
        {
            tracing::warn!(
                target: "am.lifecycle",
                "changes of user groups, of user deletions or of tenants are still in the \
                 database while account management stops; nobody will say whether they were made"
            );
        }
        if let Some(outbox) = outbox {
            outbox.stop().await;
        }
        result
    }

    /// Spawns retention/reaper/integrity/conversion/retirement ticks
    /// under a shared child token of `cancel`; a panic in one task cancels
    /// the rest, see [`run_until_stop`].
    #[allow(
        clippy::cognitive_complexity,
        reason = "five symmetric tick-task spawns (retention, reaper, integrity, conversion, retirement), each with its own logging"
    )]
    #[allow(
        clippy::too_many_lines,
        reason = "linear orchestration: bootstrap saga + five parallel tick-task spawns (retention, reaper, integrity, conversion, retirement) each with their own logging + one join; splitting fragments the panic-cascade contract documented above each spawn"
    )]
    async fn run_background_tasks(
        &self,
        cancel: CancellationToken,
        ready: ReadySignal,
    ) -> anyhow::Result<()> {
        let Some(svc) = self.service.get().cloned() else {
            anyhow::bail!("account-management: serve invoked before init");
        };

        // Phase 1: run bootstrap saga before tick loops. The saga
        // gets the runtime's CancellationToken so IdP-wait sleeps
        // are interruptible on SIGTERM. The guarantee "active root
        // row exists before the loops observe the platform" is
        // preserved — loops are not spawned until after this resolves.
        let bootstrap_params = self.bootstrap_params.lock().take();
        if let Some(params) = bootstrap_params {
            run_bootstrap_saga(params, cancel.child_token()).await?;
        }

        let retention_tick = svc.retention_tick();
        let reaper_tick = svc.reaper_tick();
        let batch_size = svc.hard_delete_batch_size();
        let provisioning_timeout = svc.provisioning_timeout();
        let integrity_cfg = svc.integrity_check_config();
        // Conversion service handle is published by `init` alongside
        // the tenant service — if `init` ran successfully (which is
        // the only path that reaches `serve`), it MUST be present.
        // Bail out instead of silently skipping conversion ticks so a
        // misconfigured deployment fails loudly at startup rather
        // than letting pending conversions accumulate forever.
        let conversion_svc = self.conversion_service.get().cloned().ok_or_else(|| {
            anyhow::anyhow!(
                "account-management: serve invoked before conversion service was published"
            )
        })?;

        // Shared child token — cancelled by either the runtime
        // (normal shutdown via `cancel`) or by `serve()` itself when
        // one of the tick tasks dies (early-fail). All five tick
        // tasks observe the same token so a panic in one shuts down
        // the others deterministically instead of leaving them
        // running for up to one full tick beyond `serve()`'s return.
        let tasks_cancel = cancel.child_token();
        let retention_cancel = tasks_cancel.clone();
        let reaper_cancel = tasks_cancel.clone();
        let integrity_cancel = tasks_cancel.clone();
        let conversion_cancel = tasks_cancel.clone();
        let retirement_cancel = tasks_cancel.clone();
        let retention_svc = svc.clone();
        let retention_groups = self.user_group_service.get().cloned().ok_or_else(|| {
            anyhow::anyhow!(
                "account-management: serve invoked before user-group service was published"
            )
        })?;
        let retention_members = self
            .user_group_membership_service
            .get()
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "account-management: serve invoked before user-group membership service was \
                     published"
                )
            })?;
        let reaper_svc = svc.clone();
        // The integrity coordinator owns the AM-local lease for the
        // whole check + maybe-repair cycle. TTL and renewal period
        // come from `cfg.integrity_check` (bounded by
        // `IntegrityCheckConfig::validate`).
        let integrity_repo = self.repo.get().cloned().ok_or_else(|| {
            anyhow::anyhow!("account-management: serve invoked before repo was published in init")
        })?;
        let integrity_checker: Arc<dyn IntegrityChecker> = Arc::new(IntegrityCoordinator::new(
            integrity_repo,
            integrity_cfg.lease_ttl(),
            integrity_cfg.lease_renew_period(),
        ));
        let retirement = self.retirement_sweep.get().cloned().ok_or_else(|| {
            anyhow::anyhow!("account-management: serve invoked before retirement sweep was built")
        })?;
        drop(svc);

        let retention_handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(retention_tick);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                // `biased;` ensures cancellation is checked before
                // `interval.tick()` when both are ready. Without it,
                // tokio's random branch selection can let the tick win
                // after a cancel signal is already pending, firing one
                // extra `hard_delete_batch` after shutdown was
                // signalled (delaying the lifecycle drain by up to one
                // batch's worth of cascade-hooks + IdP round-trips).
                tokio::select! {
                    biased;
                    () = retention_cancel.cancelled() => break,
                    _instant = interval.tick() => {
                        let result = retention_svc.hard_delete_batch(batch_size).await;
                        if result.processed > 0 {
                            info!(
                                target: "am.lifecycle",
                                processed = result.processed,
                                cleaned = result.cleaned,
                                deferred = result.deferred,
                                failed = result.failed,
                                "hard_delete_batch tick"
                            );
                        }
                        delete_expired_user_group_rows(
                            &retention_groups,
                            &retention_members,
                            &retention_cancel,
                        )
                        .await;
                    }
                }
            }
        });

        let reaper_handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(reaper_tick);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                // `biased;` — same rationale as the retention loop
                // above: cancellation is checked first so a stale
                // tick cannot fire one more `reap_stuck_provisioning`
                // pass (and its IdP `deprovision_tenant` calls) after
                // shutdown was signalled.
                tokio::select! {
                    biased;
                    () = reaper_cancel.cancelled() => break,
                    _instant = interval.tick() => {
                        let result = reaper_svc.reap_stuck_provisioning(provisioning_timeout).await;
                        if result.scanned > 0 {
                            info!(
                                target: "am.lifecycle",
                                scanned = result.scanned,
                                compensated = result.compensated,
                                already_absent = result.already_absent,
                                terminal = result.terminal,
                                deferred = result.deferred,
                                "reap_stuck_provisioning tick"
                            );
                        }
                        // Refresh the live tenant-inventory gauge
                        // (am_tenants) each reaper tick — cheap
                        // per-(status, self_managed) COUNTs.
                        reaper_svc.refresh_tenant_inventory().await;
                    }
                }
            }
        });

        // Hierarchy-integrity check loop. The loop itself is the
        // entire task body — it owns its initial-delay sleep, the
        // jittered post-tick sleep, the per-tick error policy
        // (gate-conflict → skip; other err → warn-and-continue), and
        // the cancellation observation. When `cfg.enabled = false`
        // the loop short-circuits to `cancel.cancelled().await` so
        // this `JoinHandle` retains the same lifecycle shape as
        // retention / reaper (it never resolves before shutdown),
        // keeping the `select!` arms below symmetric.
        let integrity_enabled = integrity_cfg.enabled;
        let integrity_handle = tokio::spawn(async move {
            run_integrity_check_loop(integrity_checker, integrity_cfg, integrity_cancel).await;
        });

        // Conversion-request expire + retention loop. Two cleanups
        // share one tick because each is bounded by its own
        // `batch_size` cap and both run against the same table — the
        // alternative (two extra spawns) would only buy independent
        // backpressure for two reads / writes that are already
        // light. Pure background work, no caller scope; uses
        // `AccessScope::allow_all` like the other AM reaper paths.
        // Errors from either method are warn-logged; the loop never
        // exits short of cancellation so a transient DB blip cannot
        // permanently silence the reaper.
        let conversion_loop_svc = Arc::clone(&conversion_svc);
        let conversion_resolved_retention = conversion_svc.resolved_retention();
        let conversion_cleanup_interval = conversion_svc.cleanup_interval();
        let conversion_expire_batch = conversion_svc.expire_batch_size();
        let conversion_retention_batch = conversion_svc.retention_batch_size();
        let conversion_handle = tokio::spawn(async move {
            // Dedicated `cleanup_interval` cadence per ADR-0003 §1 —
            // distinct from `retention_tick` so an operator dialing
            // tenant hard-delete down does NOT slow conversion expiry
            // / retention along with it.
            let mut interval = tokio::time::interval(conversion_cleanup_interval);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    biased;
                    () = conversion_cancel.cancelled() => break,
                    _instant = interval.tick() => {
                        // Gate `soft_delete_resolved` on
                        // `expire_pending` returning `Ok(_)`: when
                        // the expire pass returns `Err(_)` at the
                        // scan level (the `query_expired` call
                        // itself failed — DB unreachable,
                        // serialization timeout on the scan TX),
                        // running retention on the same tick
                        // doubles the load on an already-stressed
                        // backend. Defer the retention sweep to the
                        // next tick instead.
                        //
                        // Per-row failures inside `expire_pending`
                        // do NOT propagate as `Err` — they are
                        // logged on `am.domain` and the function
                        // still returns `Ok(transitioned)`, so this
                        // gate stays open under per-row degradation
                        // and retention proceeds normally. That
                        // asymmetry is deliberate: scan-level
                        // failure is total (no progress this tick),
                        // whereas per-row failure is partial and
                        // the surviving rows still benefit from a
                        // retention pass.
                        let expire_ok = match conversion_loop_svc
                            .expire_pending(
                                &ConversionScope::system_sweep(),
                                conversion_expire_batch,
                                &conversion_cancel,
                            )
                            .await
                        {
                            Ok(transitioned) => {
                                if transitioned > 0 {
                                    info!(
                                        target: "am.lifecycle",
                                        transitioned,
                                        "conversion expire_pending tick"
                                    );
                                }
                                true
                            }
                            Err(err) => {
                                tracing::warn!(
                                    target: "am.lifecycle",
                                    error = %err,
                                    "conversion expire_pending tick failed; skipping \
                                     soft_delete_resolved this tick to avoid doubling \
                                     load on an already-stressed backend"
                                );
                                false
                            }
                        };
                        if expire_ok {
                            match conversion_loop_svc
                                .soft_delete_resolved(
                                    &ConversionScope::system_sweep(),
                                    conversion_resolved_retention,
                                    conversion_retention_batch,
                                )
                                .await
                            {
                                Ok(soft_deleted) if soft_deleted > 0 => {
                                    info!(
                                        target: "am.lifecycle",
                                        soft_deleted,
                                        "conversion soft_delete_resolved tick"
                                    );
                                }
                                Ok(_) => {}
                                Err(err) => {
                                    tracing::warn!(
                                        target: "am.lifecycle",
                                        error = %err,
                                        "conversion soft_delete_resolved tick failed"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        });

        // Deletions of users and of user groups that have stopped on the way. A
        // task of its own, so that a slow retention tick does not hold it up.
        let retirement_handle =
            tokio::spawn(async move { retirement.run(&retirement_cancel).await });

        // Running-but-not-yet-ticked race per `toolkit::lifecycle::ReadySignal`:
        // bounded by the `cancelled()` arm of each tick's `select!` — no work
        // is missed.
        ready.notify();
        info!(
            target: "am.lifecycle",
            retention_tick_secs = retention_tick.as_secs(),
            reaper_tick_secs = reaper_tick.as_secs(),
            integrity_check_enabled = integrity_enabled,
            conversion_tick_secs = conversion_cleanup_interval.as_secs(),
            "account-management background ticks started"
        );

        let ended = run_until_stop(
            [
                ("retention", retention_handle),
                ("reaper", reaper_handle),
                ("integrity", integrity_handle),
                ("conversion", conversion_handle),
                ("retirement", retirement_handle),
            ],
            &tasks_cancel,
            &cancel,
        )
        .await;
        info!(
            target: "am.lifecycle",
            "account-management background ticks cancelled"
        );
        ended
    }
}

/// Run `work` to its end. The time is that of the `stop`, or that of the end when
/// it came first.
async fn run_and_see_stop<T>(
    work: impl Future<Output = T>,
    stop: &CancellationToken,
) -> (T, tokio::time::Instant) {
    let mut work = std::pin::pin!(work);
    tokio::select! {
        biased;
        result = &mut work => return (result, tokio::time::Instant::now()),
        () = stop.cancelled() => {}
    }
    let stopped = tokio::time::Instant::now();
    (work.await, stopped)
}

/// Run the background `tasks` until `stop`. When one of them has panicked, the
/// others end too, and nothing else happens until `stop`: `serve` stops the outbox
/// after this, and the process goes on with requests whose audit events the outbox
/// delivers.
async fn run_until_stop<const N: usize>(
    tasks: [(&'static str, JoinHandle<()>); N],
    cancel: &CancellationToken,
    stop: &CancellationToken,
) -> anyhow::Result<()> {
    let ended = join_background_tasks(tasks, cancel).await;
    if ended.is_err() {
        stop.cancelled().await;
    }
    ended
}

/// Wait for the first of the `tasks` that ends, cancel the others and wait for
/// them too. The first failure is the result.
///
/// The first end, not the end of all: a panic in one task would otherwise stay
/// invisible for up to a full tick before any other finishes.
async fn join_background_tasks<const N: usize>(
    tasks: [(&'static str, JoinHandle<()>); N],
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    let tasks = tasks.map(|(name, task)| {
        Box::pin(async move {
            let ended = task.await;
            // At once, because the others can need a while to stop.
            check_task_join(name, ended)
        })
    });
    let (first, _, survivors) = futures::future::select_all(tasks).await;
    cancel.cancel();
    let survivors = futures::future::join_all(survivors).await;
    std::iter::once(first).chain(survivors).collect()
}

/// Delete the stored answers of user-group requests that have expired, and the
/// removals of members that no addition can have missed any more. Such rows no
/// longer count, so a failure can wait for the next tick, and so can the rest when
/// `stop` is cancelled.
async fn delete_expired_user_group_rows(
    groups: &UserGroupService,
    members: &UserGroupMembershipService,
    stop: &CancellationToken,
) {
    for (rows, deleted) in [
        ("answers", groups.delete_expired_operations(stop).await),
        ("removals", members.delete_old_removals(stop).await),
    ] {
        match deleted {
            Ok(0) => {}
            Ok(deleted) => info!(
                target: "am.lifecycle",
                rows,
                deleted,
                "expired rows of user groups deleted"
            ),
            Err(err) => tracing::warn!(
                target: "am.lifecycle",
                rows,
                error = %err.for_log(),
                "expired rows of user groups could not be deleted; the next tick tries again"
            ),
        }
    }
}

/// Inspect the join result of a `serve`-spawned background task. A
/// `JoinError` here always indicates a panic / abort — cooperative
/// cancel-token shutdown returns `Ok(())` — so we surface it as an
/// `error!` log and propagate as an `anyhow` error.
///
/// The process goes on answering requests. So the log says what is missing from now
/// on.
fn check_task_join(
    name: &'static str,
    res: Result<(), tokio::task::JoinError>,
) -> anyhow::Result<()> {
    match res {
        Ok(()) => Ok(()),
        Err(e) => {
            tracing::error!(
                target: "am.lifecycle",
                task = name,
                error = %e,
                "a background task of account management has panicked, and the others stop with \
                 it: until this process is restarted it sweeps no unfinished deletions of users \
                 and user groups, and runs no retention, reaper, integrity check or conversion \
                 cleanup. The audit events of user groups are still delivered"
            );
            Err(anyhow::anyhow!("{name} task panicked: {e}"))
        }
    }
}

#[async_trait]
impl Gear for AccountManagementGear {
    #[tracing::instrument(skip_all, fields(gear = "account-management"))]
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let cfg: AccountManagementConfig = ctx.config_or_default()?;
        // Validate fields whose misconfiguration would panic or
        // produce undefined behavior at runtime — currently the
        // retention + reaper tick intervals (`tokio::time::interval`
        // panics on a zero `Duration`). Surfacing the bad value here
        // turns a misconfig into a clean `init` failure instead of a
        // background-task abort the host runtime sees as a panic.
        cfg.validate()
            .map_err(|err| anyhow::anyhow!("account-management config invalid: {err}"))?;
        let root_type = cfg
            .resolved_root_type()
            .map_err(|err| anyhow::anyhow!("account-management root-type config invalid: {err}"))?;
        info!(
            max_list_children_top = cfg.listing.max_top,
            depth_strict_mode = cfg.hierarchy.depth_strict_mode,
            depth_threshold = cfg.hierarchy.depth_threshold,
            "initializing account-management gear"
        );

        // Clear any stale pre-init hook buffer from a previous failed
        // `init` attempt before this run can re-register its own
        // cascade cleanup hook below. Without this clear, a retry of
        // `init` after a mid-init failure would observe its own
        // `register_hard_delete_hook(build_cascade_cleanup_hook(...))`
        // call append a SECOND copy of the cascade hook into the
        // buffer, and the later drain into `TenantService` would run
        // RG cascade twice on every tenant hard-delete (double cleanup
        // + double-counted dependency metrics).
        //
        // Externally-registered sibling-gear hooks landed before AM
        // init are also discarded here — siblings are expected to
        // either tolerate AM init failure (no hook → no cascade) or
        // re-register after AM publishes the `service` handle (the
        // post-publish path in `register_hard_delete_hook` forwards
        // directly to the live service without touching the buffer).
        self.pending_hard_delete_hooks.lock().clear();

        // Install the OpenTelemetry-backed metrics adapter as the
        // process-wide facade bridge unconditionally. The bridge is
        // built against `opentelemetry::global::meter_with_scope(...)`
        // at call time — when toolkit bootstrap has installed an SDK
        // meter provider before AM init runs (the production order),
        // the instruments bind to the real provider; when the global
        // is still `NoopMeterProvider`, instruments bind to no-op and
        // every emit silently drops with one bounded `KeyValue`
        // allocation. The cost is acceptable for AM's emit volume
        // (bootstrap / retention / integrity loops, not request-hot).
        //
        // Embedders MUST install the global meter provider BEFORE AM
        // init. The OTel instruments AmMetricsMeter caches at construction
        // stay bound to whichever provider was global then, and the
        // sweeps, the grant guard and the reader of user groups keep this
        // adapter for the life of the process. A later call of
        // `install_facade_bridge` does not reach them.
        //
        // `install_facade_bridge` returns `false` if it replaced a
        // previously-installed bridge — typically a parallel test
        // harness sharing the global meter provider, or an AM re-init
        // after a provider swap. The branch is informational, not an
        // error.
        let metrics = build_default_adapter();
        if !install_facade_bridge(Arc::clone(&metrics) as _) {
            info!(
                target: "am.lifecycle",
                kind = "metrics_bridge_replaced",
                "facade metrics bridge replaced an existing installation (likely a \
                 parallel gear init or meter-provider hot-swap)"
            );
        }

        // AM-specific DBProvider parameterized over DomainError.
        let db_raw = ctx.db_required()?;
        let db: Arc<AmDbProvider> = Arc::new(AmDbProvider::new(db_raw.db()));

        let repo = Arc::new(TenantRepoImpl::new(Arc::clone(&db)));

        // Both registry APIs, in the hub before any application `init`: the
        // registry's own local clients where it runs here, its resolving REST
        // clients otherwise (`gts_publication(...)` and `#[toolkit::consumes]` wire both
        // with the infrastructure). Request reads use `request_registry` with
        // each caller's context (types-registry SPEC §8.4). Bootstrap, retention and the reaper use
        // `platform_registry`. Process-wide IdP selection, principal-lifecycle
        // hook discovery and TR hierarchy reads are named platform exceptions;
        // see `tr_plugin::plugin_impl` and `infra::principal_lifecycle`.
        let request_registry = ctx
            .client_hub()
            .get::<dyn types_registry_sdk::TypesRegistryApi>()
            .map_err(|e| {
                anyhow::anyhow!(
                    "account-management: the types-registry tenant API is not wired: {e}"
                )
            })?;
        let platform_registry = ctx
            .client_hub()
            .get::<dyn types_registry_sdk::PlatformTypesRegistryApi>()
            .map_err(|e| {
                anyhow::anyhow!(
                    "account-management: the types-registry platform API is not wired: {e}"
                )
            })?;

        // The root-type contract is published by the `startup` task with AM's
        // declarations, independently from the optional bootstrap saga and its
        // `strict` policy, and admitted before bootstrap reads it. Its stored
        // binding is local and validated here, before any registry write.
        if let Some(root_cfg) = root_type.as_ref() {
            // `tenant_type_uuid` is the durable create-once binding between an
            // existing root row and its configured GTS contract. Reject drift
            // before any registry write and before non-strict bootstrap policy
            // can suppress it.
            let root_scope = toolkit_db::secure::AccessScope::allow_all();
            let existing_root = tokio::select! {
                () = ctx.cancellation_token().cancelled() => {
                    return Err(anyhow::anyhow!(
                        "account-management root binding validation cancelled during init"
                    ));
                }
                result = tokio::time::timeout(
                    ROOT_BINDING_READ_TIMEOUT,
                    repo.find_platform_root(&root_scope),
                ) => {
                    result
                        .map_err(|_| anyhow::anyhow!(
                            "account-management root binding validation timed out after {}s during init",
                            ROOT_BINDING_READ_TIMEOUT.as_secs()
                        ))??
                }
            };
            if let Some(existing_root) = existing_root {
                validate_root_binding(
                    &existing_root,
                    cfg.bootstrap.as_ref().map(|boot_cfg| boot_cfg.root_id),
                    cfg.bootstrap
                        .as_ref()
                        .is_some_and(|boot_cfg| boot_cfg.validate().is_ok()),
                    root_cfg,
                )?;
            }
        }

        info!("types-registry client resolved from client hub; enabling GTS tenant-type checker");
        let tenant_type_checker: Arc<dyn TenantTypeChecker + Send + Sync> =
            Arc::new(GtsTenantTypeChecker::new(Arc::clone(&request_registry)));

        // IdP provider plugin — lazy vendor-based selection.
        //
        // Every IdP plugin instance is admitted to the managed
        // registry before any application `init` (the GTS barrier),
        // but each plugin binds its scoped client in its own `init`,
        // which may run after AM's: there is no `deps` edge to the
        // selected plugin. So resolution happens later, on first need
        // (the bootstrap saga or an API call) — symmetric with how
        // `authn-resolver` uses `GtsPluginSelector::get_or_init`.
        //
        // We hold `Arc<LazyIdpProvider>` instead of the resolved
        // `Arc<dyn IdpPluginClient>` directly. The wrapper
        // implements `IdpPluginClient` itself and forwards each
        // call to the catalogue-resolved underlying plugin, lazily
        // resolved + cached on first need. Plugins register
        // **only** the scoped trait object
        // (`register_scoped::<dyn IdpPluginClient>(
        //     ClientScope::gts_id(&instance_id))`) keyed on the
        // same `instance_id` they publish to types-registry, and
        // the lazy wrapper finds the trait object via
        // `try_get_scoped` keyed on the gts_id
        // `choose_plugin_instance` selects for `cfg.idp.vendor`.
        //
        // `cfg.idp.required` semantics shift slightly but stay
        // honest:
        //   * `required = true`  → wrapper surfaces
        //                          `CleanFailure` /
        //                          `Retryable` / `Unavailable` per
        //                          IdP-side trait when the catalogue
        //                          hasn't yet (or no longer)
        //                          advertises a matching vendor. The
        //                          saga compensates, the wire surface
        //                          is `503` `service_unavailable` —
        //                          retryable, distinct from the
        //                          permanent `UnsupportedOperation`
        //                          shape.
        //   * `required = false` → wrapper internally delegates to
        //                          `NoopIdpProvider`, preserving the
        //                          existing dev / test posture.
        //
        // The shift: under `required = true`, a misconfigured deploy
        // surfaces at first IdP-touching API call (503), not at init.
        // The pre-existing "fail closed at init" contract documented
        // around this site is intentionally relaxed because the
        // catalogue cannot be probed at init time — see the
        // `LazyIdpProvider` gear docs for the full rationale.
        // @cpt-begin:cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation:p1:inst-algo-ici-resolve-plugin
        let lazy_idp = Arc::new(LazyIdpProvider::new(
            ctx.client_hub(),
            Arc::clone(&platform_registry),
            cfg.idp.vendor.clone(),
            cfg.idp.required,
        ));
        let idp: Arc<dyn IdpPluginClient> = lazy_idp;
        info!(
            configured_vendor = %cfg.idp.vendor,
            required = cfg.idp.required,
            "idp provider plugin wrapped in LazyIdpProvider; resolution deferred to first call"
        );
        // @cpt-end:cpt-cf-account-management-algo-idp-user-operations-contract-idp-contract-invocation:p1:inst-algo-ici-resolve-plugin

        // The PEP-gated RG client backs user-membership cleanup on
        // `delete_user`, which runs under the caller's context.
        // resource-group is declared in `deps` so the runtime guarantees
        // init ordering; a missing client is fatal.
        let rg_client: Arc<dyn resource_group_sdk::ResourceGroupClient + Send + Sync> = ctx
            .client_hub()
            .get::<dyn resource_group_sdk::ResourceGroupClient>()
            .map_err(|e| anyhow::anyhow!("failed to get ResourceGroupClient: {e}"))?;

        // Soft-delete ownership precondition (DESIGN §3.5). The answer
        // must not depend on the deleting caller, so no source carries the
        // caller's context. Both sources are always asked, groups first:
        //   * the built-in check over the tenant's RG groups, through RG's
        //     un-gated tenant-ownership read: a group blocks unless its type's
        //     publisher declares it cleans those groups up at hard delete (the
        //     `blocks_tenant_deletion` type trait);
        //   * every registered tenant-lifecycle hook, resolved on each call
        //     (a hook's gear may init after AM); their cleanup joins the
        //     hard-delete hooks below. An unreachable hook fails closed
        //     (503 / deferred cleanup).
        // A missing RG ownership client would silently admit soft-delete of
        // tenants that still own groups, so it is fatal at init rather
        // than replaced by an inert fallback. (Tests construct the service
        // directly with `InertResourceOwnershipChecker`.)
        let rg_ownership: Arc<dyn resource_group_sdk::ResourceGroupTenantOwnership + Send + Sync> =
            ctx.client_hub()
                .get::<dyn resource_group_sdk::ResourceGroupTenantOwnership>()
                .map_err(|e| anyhow::anyhow!("failed to get ResourceGroupTenantOwnership: {e}"))?;
        let rg_checker: Arc<dyn ResourceOwnershipChecker> =
            Arc::new(RgResourceOwnershipChecker::new(rg_ownership));
        let tenant_lifecycle = Arc::new(TenantLifecycleDispatcher::new(
            ctx.client_hub(),
            Arc::clone(&platform_registry),
        ));
        let resource_checker: Arc<dyn ResourceOwnershipChecker> =
            Arc::new(AllOwnershipCheckers::new(vec![
                rg_checker,
                Arc::clone(&tenant_lifecycle) as Arc<dyn ResourceOwnershipChecker>,
            ]));

        // PEP boundary (DESIGN §4.2). Hard-fail when no `AuthZResolverApi`
        // is registered: DESIGN §4.3 mandates fail-closed for protected
        // operations and explicitly forbids a local authorization fallback.
        let authz = ctx
            .client_hub()
            .get::<dyn AuthZResolverApi>()
            .map_err(|e| anyhow::anyhow!("failed to get AuthZ resolver: {e}"))?;
        // Advertise `TenantHierarchy` to the PDP so it returns the
        // native `InTenantSubtree` predicate (gears-rust#1813)
        // instead of degrading to a pre-resolved `In` over the
        // descendant id set. The AM database hosts `tenant_closure`,
        // so the secure-extension layer can compile the predicate
        // into the canonical
        // `tenants.id IN (SELECT descendant_id FROM tenant_closure
        //   WHERE ancestor_id = :root AND barrier = 0)` JOIN at
        // query time — far cheaper than fanning out a full subtree
        // resolve per PDP call.
        let enforcer =
            PolicyEnforcer::new(authz).with_capabilities(vec![Capability::TenantHierarchy]);
        info!("authz-resolver client resolved from client hub; PolicyEnforcer wired");

        // FEATURE 2.6 — AM publishes its group and membership schemas
        // (`crate::gts::rg_types`) before init. RG reads them from Types Registry.

        // FEATURE 2.6 — register the cascade cleanup hook so
        // tenant hard-delete removes the tenant's user-group subtree
        // via RG before the `tenants` row is deleted.
        // @cpt-begin:cpt-cf-account-management-flow-user-groups-cascade-cleanup-trigger:p1:inst-flow-cascade-entry
        let rg_tenant_cleanup: Arc<
            dyn resource_group_sdk::ResourceGroupTenantCleanup + Send + Sync,
        > = ctx
            .client_hub()
            .get::<dyn resource_group_sdk::ResourceGroupTenantCleanup>()
            .map_err(|e| anyhow::anyhow!("failed to get ResourceGroupTenantCleanup: {e}"))?;
        self.register_hard_delete_hook(crate::domain::user_groups::build_cascade_cleanup_hook(
            rg_tenant_cleanup,
        ));
        // @cpt-end:cpt-cf-account-management-flow-user-groups-cascade-cleanup-trigger:p1:inst-flow-cascade-entry

        // Every tenant-lifecycle hook's cleanup, registered after AM's own
        // user-group cleanup, so it runs after it, before the IdP deprovision
        // and row delete. It runs even when the user-group cleanup failed:
        // hooks do not stop one another (see `domain::tenant::hooks`).
        self.register_hard_delete_hook(tenant_lifecycle.cleanup_hook());

        // Principal-lifecycle hooks: other gears register a hook to hear
        // about user deletions and tenant erasures. One dispatcher serves the
        // `delete_user` path (wired into `UserService` below) and the tenant
        // erasure (wired into `TenantService` below), which also delivers
        // `TenantErased` again from the hard-delete pipeline before the
        // cleanup hooks above run. The dispatcher resolves hooks on every
        // delivery, so it is safe to build before the registry has committed
        // the hooks' instances.
        let principal_lifecycle: Arc<dyn PrincipalLifecycleNotifier> =
            Arc::new(crate::infra::principal_lifecycle::HookDispatcher::new(
                ctx.client_hub(),
                Arc::clone(&platform_registry),
            ));

        // Validate bootstrap config (fast, fail-fast) and store
        // params for `serve`. The saga itself runs there, under the
        // lifecycle's cancellation, so IdP-wait sleeps are interruptible
        // on SIGTERM and the pod's liveness probe can respond meanwhile.
        if let Some(boot_cfg) = cfg.bootstrap.clone() {
            if let Err(err) = boot_cfg.validate() {
                if boot_cfg.strict {
                    return Err(anyhow::anyhow!(
                        "bootstrap configuration invalid (strict mode): {err}"
                    ));
                }
                tracing::warn!(
                    error = %err,
                    "bootstrap configuration invalid (non-strict); skipping bootstrap"
                );
            } else {
                let root_type = root_type.clone().ok_or_else(|| {
                    anyhow::anyhow!("validated bootstrap is missing its root_tenant_type contract")
                })?;
                *self.bootstrap_params.lock() = Some(BootstrapParams {
                    config: boot_cfg,
                    root_type,
                    idp_required: cfg.idp.required,
                    provisioning_timeout: std::time::Duration::from_secs(
                        cfg.reaper.provisioning_timeout_secs,
                    ),
                    repo: Arc::clone(&repo),
                    idp: Arc::clone(&idp),
                    types_registry: Arc::clone(&platform_registry),
                });
            }
        }

        // Capture the conversion section before `cfg` is moved into
        // `TenantService::new` below — the conversion service is
        // constructed afterwards and needs the same validated values.
        let conversion_cfg = cfg.conversion.clone();
        // `cfg` is moved into `TenantService::new` below. Capture the
        // tr_plugin knobs the block at the bottom of `init` reads.
        let tr_plugin_enabled = cfg.tr_plugin.enabled;
        let tr_plugin_priority = cfg.tr_plugin.priority;
        let identity_plugin_cfg = cfg.identity_plugin.clone();
        let user_groups_cfg = cfg.user_groups.clone();

        // Clone the enforcer for the other services before moving the
        // original into `TenantService::new`.
        // `PolicyEnforcer` is `Clone`, so all the services share
        // the same authz-resolver client and capability set
        // (`TenantHierarchy`) without any duplicated wiring.
        let user_enforcer = enforcer.clone();
        let service_account_enforcer = enforcer.clone();
        let user_group_enforcer = enforcer.clone();
        let metadata_enforcer = enforcer.clone();
        let conversion_enforcer = enforcer.clone();
        // Snapshot `cfg.listing.max_top` before `cfg` moves into
        // `TenantService::new` below — the conversion service wiring
        // (constructed after the tenant service) plumbs the same cap
        // through `with_listing_max_top`.
        let listing_max_top = cfg.listing.max_top;
        let mut service = TenantService::new(
            Arc::clone(&repo),
            Arc::clone(&idp),
            resource_checker,
            Arc::clone(&tenant_type_checker),
            enforcer,
            cfg,
        );
        service = service
            .with_types_registry(
                Arc::clone(&request_registry),
                Arc::clone(&platform_registry),
            )
            .with_principal_lifecycle(Arc::clone(&principal_lifecycle));

        // The TR plugin is opt-in (`cfg.tr_plugin.enabled`, default false), so an
        // incidental AM dependency cannot become the sole resolver candidate.
        // It shares AM's DB and platform registry client (DESIGN §1.1).
        //
        // Its instance is published with AM's manifest (`configured_entities`)
        // and admitted before this `init`; its scoped client is bound to the
        // admitted instance below.
        let tr_publication = if tr_plugin_enabled {
            // `tr_plugin` is enabled — emit a startup audit warning to
            // make the in-process Tenant Resolver plugin visible in
            // logs and pin the deviation from DESIGN §3.5: the plugin
            // shares AM's normal connection pool rather than a
            // dedicated read-only role. Provisioning a separate role
            // is an operator concern that lands together with a
            // `connection-pool-per-role` abstraction in `toolkit-db`;
            // until that exists, an `enabled = true` deploy reads
            // through the writer-grade pool. Operators should be aware
            // of this when granting AM's connection role.
            tracing::warn!(
                target: "am.tr_plugin.audit",
                priority = tr_plugin_priority,
                "AM tr_plugin enabled -- registering against shared writer pool \
                 (DESIGN section 3.5 read-only role not yet provisioned)"
            );
            let hierarchy_read_adapter = Arc::new(TenantHierarchyReadAdapter::new(Arc::clone(&db)));
            let tr_plugin = Arc::new(TrPluginImpl::new(
                hierarchy_read_adapter,
                Arc::clone(&platform_registry),
            ));
            Some(tr_plugin as Arc<dyn TenantResolverPluginClient>)
        } else {
            info!(
                "tenant-resolver plugin (AM-co-located) is disabled by config; \
                 set `account-management.tr_plugin.enabled = true` to opt in"
            );
            None
        };
        if let Some(tr_plugin) = tr_publication {
            bind_to_own_instances::<TenantResolverPluginSpecV1, _>(ctx, &tr_plugin)?;
        }

        // Resource Group asks this guard before it adds a member to a group. It
        // looks for the client in its own `post_init` and does not start
        // without it, so the guard is bound whatever the setting is.
        let rg_guard: Arc<dyn MembershipGuardV1> =
            Arc::new(RgUserGroupGuard::new(user_groups_cfg.enabled));
        bind_to_own_instances::<MembershipGuardSpecV1, _>(ctx, &rg_guard)?;

        // Build the conversion-request domain service alongside the
        // tenant service. The service owns the
        // `TenantTypeChecker` dependency — type compatibility is
        // evaluated at the domain layer BEFORE the repo's apply TX
        // opens, with a TX-side TOCTOU guard on
        // `tenants.tenant_type_uuid` carried in
        // `ApplyConversionApprovalInput`. The repo therefore
        // shares only the live `AmDbProvider`.
        let conversion_repo: Arc<dyn ConversionRepo> =
            Arc::new(ConversionRepoImpl::new(Arc::clone(&db)));
        let conversion_service = Arc::new(
            ConversionService::new(
                conversion_repo,
                Arc::clone(&repo) as Arc<dyn TenantRepo>,
                Arc::clone(&tenant_type_checker),
                conversion_enforcer,
                std::time::Duration::from_secs(conversion_cfg.approval_ttl_secs),
                std::time::Duration::from_secs(conversion_cfg.resolved_retention_secs),
            )
            .with_cleanup_lifecycle(
                std::time::Duration::from_secs(conversion_cfg.cleanup_interval_secs),
                conversion_cfg.expire_batch_size,
                conversion_cfg.retention_batch_size,
            )
            // Plumb the per-deployment `listing.max_top` so the
            // conversion listing endpoints share the platform-wide
            // operator cap with `list_children` / `list_metadata` /
            // `list_users` instead of the in-impl default of 200.
            .with_listing_max_top(listing_max_top),
        );
        // Audit events of user groups leave the database through this
        // pipeline. If `init` fails below, dropping the handle stops it.
        let user_group_outbox = crate::infra::user_group::outbox::start(db.db())
            .await
            .context("user group outbox failed to start")?;

        // Build the user-operations domain service alongside the
        // conversion service. Shares the same `TenantRepoImpl` for
        // tenant-existence resolution; the resolved
        // `IdpPluginClient` plugin came in via `ClientHub`
        // earlier in this `init`. Per
        // `cpt-cf-account-management-constraint-no-user-storage` the
        // service stores no user data -- every read and write of a user
        // is a live pass-through to the IdP. Its one storage handle is
        // the record of user deletions (ids and times, kept only until a
        // deletion is over), an operation marker rather than user data.
        let pending_deprovisions: Arc<dyn PendingDeprovisionRepo> =
            Arc::new(PendingDeprovisionRepoImpl::new(
                Arc::clone(&db),
                Arc::clone(user_group_outbox.outbox()),
            ));
        let user_service = Arc::new(
            UserService::new(
                Arc::clone(&repo) as Arc<dyn TenantRepo>,
                Arc::clone(&idp),
                Arc::clone(&request_registry),
                user_enforcer,
                // Records each deletion before the IdP call, so a retry or the
                // sweep can finish one the IdP has already carried out and a
                // DELETE for a user the tenant does not have stays a no-op.
                Arc::clone(&pending_deprovisions),
            )
            // Wire RG-membership cleanup so `delete_user` removes
            // dangling rows from RG's `resource_group_membership` table
            // referencing the deleted AM user. Without this, hard-
            // deleted users leave orphaned `(group_id,
            // gts.cf.core.am.user.v1~, user_uuid)`
            // rows that surface in group-member listings until the
            // RG-side cleanup pipeline catches up.
            .with_rg_membership_cleanup(Arc::clone(&rg_client))
            // Tell other gears' principal-lifecycle hooks the user is
            // gone, so their state keyed by the user goes with it.
            .with_principal_lifecycle(Arc::clone(&principal_lifecycle))
            // Plumb the per-deployment `listing.max_top` so the user
            // listing surface honors the operator knob uniformly with
            // tenant / conversion / metadata listings.
            .with_listing_max_top(listing_max_top),
        );
        // Build the service-account domain service. Shares the same
        // `TenantRepoImpl` + request registry client the user service uses
        // for the tenant guard, and the same resolved `IdpPluginClient`
        // — machine identities are a separate PEP resource type, not a
        // separate provider. Holds no storage handles: like the user
        // surface it is a pure pass-through, and it never persists a
        // credential.
        let service_account_service = Arc::new(ServiceAccountService::new(
            Arc::clone(&repo) as Arc<dyn TenantRepo>,
            Arc::clone(&idp),
            Arc::clone(&request_registry),
            service_account_enforcer,
        ));

        let user_groups = wire_user_groups(
            ctx,
            UserGroupInputs {
                config: user_groups_cfg,
                identity_plugin: identity_plugin_cfg,
                listing_max_top,
                db: Arc::clone(&db),
                repo: Arc::clone(&repo),
                idp: Arc::clone(&idp),
                request_registry: Arc::clone(&request_registry),
                platform_registry: Arc::clone(&platform_registry),
                enforcer: user_group_enforcer,
                metrics,
                outbox: Arc::clone(user_group_outbox.outbox()),
                user_service: Arc::clone(&user_service),
                user_deletions: pending_deprovisions,
            },
        )?;

        // Metadata always uses the request registry, independently of `idp.required`.
        // The production adapter reads effective `inheritance_policy` for each caller;
        // only "inherit" overrides the default "override_only" (FEATURE §3.1).
        let metadata_repo: Arc<dyn MetadataRepo> = Arc::new(MetadataRepoImpl::new(Arc::clone(&db)));
        let schema_registry: Arc<dyn MetadataSchemaRegistry> = Arc::new(
            GtsMetadataSchemaRegistry::new(Arc::clone(&request_registry)),
        );
        let metadata_service = Arc::new(
            MetadataService::new(
                metadata_repo,
                Arc::clone(&repo) as Arc<dyn TenantRepo>,
                schema_registry,
                metadata_enforcer,
            )
            // Plumb the per-deployment `listing.max_top` so the
            // metadata listing surface honors the operator knob
            // uniformly with tenant / conversion / user listings.
            .with_listing_max_top(listing_max_top),
        );

        // Atomic publish of all eight `OnceLock` handles together,
        // ordered so a half-published state is unobservable:
        //
        // 1. Acquire the pre-init hook buffer lock and drain it into
        //    the primary `TenantService` (the `register_hard_delete_hook`
        //    contract: any concurrent registration either runs before
        //    we acquire the lock — lands in the buffer; we drain it —
        //    or after we publish `self.service` — sees `service.get()
        //    == Some(_)` and forwards directly).
        // 2. Publish primary `self.service` first so any caller that
        //    observes one of the secondary handles (conversion / user /
        //    service-account / user-group / user-group deletion / user-group members /
        //    metadata) and then probes the primary sees a published state (or the
        //    same `init` failure path on a re-entry).
        // 3. Publish the seven secondary handles after the primary.
        //    Failure to set any of them (init re-entered) returns
        //    `Err` with no rollback of the already-set primary; the
        //    second `init` is supposed to fail closed anyway per the
        //    `OnceLock` contract.
        let tenant_service = {
            let mut buf = self.pending_hard_delete_hooks.lock();
            for hook in buf.drain(..) {
                service.register_hard_delete_hook(hook);
            }
            let arc = Arc::new(service);
            self.service
                .set(Arc::clone(&arc))
                .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
            arc
        };
        self.conversion_service
            .set(Arc::clone(&conversion_service))
            .map_err(|_| {
                anyhow::anyhow!(
                    "{} gear already initialized (conversion service)",
                    Self::MODULE_NAME
                )
            })?;
        self.user_service
            .set(Arc::clone(&user_service))
            .map_err(|_| {
                anyhow::anyhow!(
                    "{} gear already initialized (user service)",
                    Self::MODULE_NAME
                )
            })?;
        self.service_account_service
            .set(Arc::clone(&service_account_service))
            .map_err(|_| {
                anyhow::anyhow!(
                    "{} gear already initialized (service-account service)",
                    Self::MODULE_NAME
                )
            })?;
        self.user_group_service
            .set(Arc::clone(&user_groups.groups))
            .map_err(|_| {
                anyhow::anyhow!(
                    "{} gear already initialized (user-group service)",
                    Self::MODULE_NAME
                )
            })?;
        self.user_group_deletion_service
            .set(Arc::clone(&user_groups.deletions))
            .map_err(|_| {
                anyhow::anyhow!(
                    "{} gear already initialized (user-group deletion service)",
                    Self::MODULE_NAME
                )
            })?;
        self.user_group_membership_service
            .set(Arc::clone(&user_groups.memberships))
            .map_err(|_| {
                anyhow::anyhow!(
                    "{} gear already initialized (user-group membership service)",
                    Self::MODULE_NAME
                )
            })?;
        self.metadata_service
            .set(Arc::clone(&metadata_service))
            .map_err(|_| {
                anyhow::anyhow!(
                    "{} gear already initialized (metadata service)",
                    Self::MODULE_NAME
                )
            })?;
        self.retirement_sweep.set(user_groups.sweep).map_err(|_| {
            anyhow::anyhow!(
                "{} gear already initialized (retirement sweep)",
                Self::MODULE_NAME
            )
        })?;
        *self.user_group_outbox.lock() = Some(user_group_outbox);
        self.user_group_grants
            .set(user_groups.grants)
            .map_err(|_| {
                anyhow::anyhow!(
                    "{} gear already initialized (user-group grants)",
                    Self::MODULE_NAME
                )
            })?;
        // Publish the concrete `TenantRepoImpl` so `serve()` can
        // construct the `IntegrityCoordinator` (which needs
        // `repo.provider()` to materialize a `LeaseManager`). The
        // service surface erases the concrete type behind
        // `Arc<dyn TenantRepo>`, which is not enough for the
        // coordinator's lease wiring.
        self.repo.set(Arc::clone(&repo)).map_err(|_| {
            anyhow::anyhow!(
                "{} gear already initialized (repo handle)",
                Self::MODULE_NAME
            )
        })?;

        // Publish the SDK-facing `AccountManagementClient` via
        // `ClientHub` so sibling gears resolve AM's tenant, user,
        // service-account, user-group, and metadata surfaces through the
        // trait, not the impl-side domain services directly.
        // Mirrors the registration pattern in
        // `tenant-resolver`, `authn-resolver`, `authz-resolver`,
        // `nodes-registry`, and `types-registry`.
        //
        // Registered last so a consumer that observes the client
        // (via `client_hub().get::<dyn AccountManagementClient>()`)
        // sees a fully-published init state: every backing service
        // is already in its `OnceLock`, and the cascade hooks
        // already drained.
        let am_client: Arc<dyn account_management_sdk::AccountManagementClient> =
            Arc::new(crate::client::AccountManagementClientImpl::new(
                Arc::clone(&tenant_service),
                Arc::clone(&user_service),
                Arc::clone(&service_account_service),
                user_groups.groups,
                user_groups.deletions,
                user_groups.memberships,
                Arc::clone(&metadata_service),
            ));
        ctx.client_hub()
            .register::<dyn account_management_sdk::AccountManagementClient>(am_client);

        Ok(())
    }

    /// Accept the grant mode of user groups. It needs the guard of another
    /// gear, and every gear has bound its clients by now. An error stops the
    /// startup before AM serves a request.
    async fn post_init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let grants = self.user_group_grants.get().ok_or_else(|| {
            anyhow::anyhow!("{} user-group grants not initialized", Self::MODULE_NAME)
        })?;
        let repo = self
            .repo
            .get()
            .ok_or_else(|| anyhow::anyhow!("{} repo not initialized", Self::MODULE_NAME))?;
        let modes = GrantModeRepoImpl::new(Arc::clone(repo.provider()));
        // It hears of a cancel itself, because it may have a mode to put back.
        grants
            .start(&ctx.client_hub(), &modes, ctx.cancellation_token())
            .await
            .map_err(|err| err.context("account-management: user group grants"))
    }
}

/// What [`wire_user_groups`] needs from `init`.
struct UserGroupInputs {
    config: UserGroupsConfig,
    identity_plugin: IdentityPluginConfig,
    listing_max_top: u32,
    db: Arc<AmDbProvider>,
    repo: Arc<TenantRepoImpl>,
    idp: Arc<dyn IdpPluginClient>,
    request_registry: Arc<dyn types_registry_sdk::TypesRegistryApi>,
    platform_registry: Arc<dyn types_registry_sdk::PlatformTypesRegistryApi>,
    enforcer: PolicyEnforcer,
    metrics: Arc<AmMetricsMeter>,
    /// Of the running pipeline. It takes the audit events.
    outbox: Arc<Outbox>,
    user_service: Arc<UserService>,
    /// The records that `user_service` writes.
    user_deletions: Arc<dyn PendingDeprovisionRepo>,
}

/// What `init` publishes of the user groups.
struct UserGroupWiring {
    groups: Arc<UserGroupService>,
    deletions: Arc<UserGroupDeletionService>,
    memberships: Arc<UserGroupMembershipService>,
    /// For the grant mode in `post_init`.
    grants: Arc<PublishedGrantGuard>,
    /// For `serve`.
    sweep: Arc<RetirementSweep>,
}

/// Wire the user groups, the plugins behind the Identity Resolver and the sweep over
/// unfinished deletions.
///
/// What depends on what:
///
/// * The outbox runs and the user service is built before this. Every repository that
///   commits audit events takes that one outbox, and the sweep goes on with the
///   deletions that the user service has recorded.
/// * The grant guards were published before `init`, and the documents are taken here.
///   Their clients are looked up in `post_init`, once every gear has bound them. Until
///   then the grants answer every question as unavailable.
/// * The reader and the services share these grants, so all of them see the mode that
///   `post_init` accepts.
/// * The plugins are bound here and not later, because the Identity Resolver looks for
///   them after every `init`. This is the only step that can fail.
fn wire_user_groups(ctx: &GearCtx, inputs: UserGroupInputs) -> anyhow::Result<UserGroupWiring> {
    let UserGroupInputs {
        config,
        identity_plugin,
        listing_max_top,
        db,
        repo,
        idp,
        request_registry,
        platform_registry,
        enforcer,
        metrics,
        outbox,
        user_service,
        user_deletions,
    } = inputs;
    let tenants: Arc<dyn TenantRepo> = repo;
    let point_read = UserPointRead::new(Arc::clone(&tenants), idp, request_registry);

    let grants = Arc::new(
        PublishedGrantGuard::new(
            config.grants.mode,
            std::time::Duration::from_millis(config.grants.guard_timeout_ms),
            ctx.admitted_plugin_instances::<UserGroupGrantGuardSpecV1>(),
        )
        .with_metrics(Arc::clone(&metrics) as _),
    );
    let group_repo: Arc<dyn UserGroupRepo> =
        Arc::new(UserGroupRepoImpl::new(Arc::clone(&db), Arc::clone(&outbox)));

    if identity_plugin.enabled {
        let facts: Arc<dyn IdentityResolverPluginBackend> =
            Arc::new(FactsPlugin::new(UserGroupReader::new(
                Arc::new(MembershipReadRepoImpl::new(Arc::clone(&db))),
                Arc::clone(&grants) as _,
                std::time::Duration::from_millis(config.read_timeout_ms),
                Arc::clone(&metrics) as _,
            )));
        bind_to_own_instances::<IdentityResolverPluginSpecV1, _>(ctx, &facts)?;
        let directory: Arc<dyn IdentityDirectoryPluginBackend> =
            Arc::new(DirectoryPlugin::new(DirectoryService::new(
                point_read.clone(),
                Arc::clone(&tenants),
                Arc::clone(&group_repo),
                enforcer.clone(),
            )));
        bind_to_own_instances::<IdentityDirectoryPluginSpecV1, _>(ctx, &directory)?;
        info!(
            target: "am.lifecycle",
            vendor = %identity_plugin.vendor,
            priority = identity_plugin.priority,
            "account management is a provider behind the Identity Resolver"
        );
    } else {
        report_identity_plugin_off(&config);
    }

    let groups = Arc::new(UserGroupService::new(
        Arc::clone(&tenants),
        Arc::clone(&group_repo),
        enforcer.clone(),
        listing_max_top,
        config.enabled,
    ));
    let deletion_repo: Arc<dyn GroupDeletionRepo> = Arc::new(GroupDeletionRepoImpl::new(
        Arc::clone(&db),
        Arc::clone(&outbox),
    ));
    let deletions = Arc::new(UserGroupDeletionService::new(
        Arc::clone(&tenants),
        Arc::clone(&deletion_repo),
        Arc::clone(&grants) as _,
        enforcer.clone(),
    ));
    let memberships = Arc::new(UserGroupMembershipService::new(
        tenants,
        group_repo,
        Arc::new(UserGroupMembershipRepoImpl::new(
            Arc::clone(&db),
            outbox,
            AdmissionLimits::new(config.max_groups_per_user),
        )),
        point_read.clone(),
        Arc::clone(&grants) as _,
        enforcer,
        listing_max_top,
        config.enabled,
    ));

    let sweep = Arc::new(RetirementSweep::new(
        UserDeletionSweep::new(
            user_service,
            Arc::clone(&user_deletions),
            point_read.clone(),
            Arc::clone(&platform_registry),
            Arc::clone(&metrics) as _,
        ),
        UserGroupDeletionSweep::new(
            Arc::clone(&deletions),
            deletion_repo,
            Arc::clone(&metrics) as _,
        ),
        OrphanReport::new(
            Arc::new(LinkedUserRepoImpl::new(Arc::clone(&db))),
            user_deletions,
            point_read,
            platform_registry,
            Arc::clone(&metrics) as _,
            config.orphan_check_batch,
        ),
        LeaseManager::new(db.db()),
        metrics,
    ));
    Ok(UserGroupWiring {
        groups,
        deletions,
        memberships,
        grants,
        sweep,
    })
}

/// Leave a line that AM is no provider behind the Identity Resolver, and a warning if
/// this deployment uses the user groups of AM.
fn report_identity_plugin_off(user_groups: &UserGroupsConfig) {
    info!(
        target: "am.lifecycle",
        "the plugins for the Identity Resolver are disabled by config; set \
         `account-management.identity_plugin.enabled = true` to make account management a \
         provider of users and groups"
    );
    let grant_mode = user_groups.grants.mode;
    if user_groups.enabled || grant_mode == GrantMode::Required {
        tracing::warn!(
            target: "am.lifecycle",
            user_groups_enabled = user_groups.enabled,
            %grant_mode,
            "user groups are in use and `account-management.identity_plugin.enabled` is off: \
             authorization gets no groups from account management, so nobody has access through \
             one. This is right only if another provider is meant to give the groups"
        );
    }
}

/// Bind `client` to the instances of the plugin type `P` in AM's own manifest,
/// which was admitted before `init`.
fn bind_to_own_instances<P, C>(ctx: &GearCtx, client: &Arc<C>) -> anyhow::Result<()>
where
    P: gts::GtsSchema,
    C: ?Sized + Send + Sync + 'static,
{
    toolkit::plugins::bind_plugin_instances::<P, C>(
        &ctx.client_hub(),
        ctx.gts_publication_manifest()?.documents(),
        client,
    )
}

impl AccountManagementGear {
    /// The documents of the publication that are no declarations: the membership
    /// guard for Resource Group, the configured root type and, when enabled, the
    /// instances of the TR plugin and of the plugins of the Identity Resolver.
    fn configured_entities(
        inputs: &GtsPublicationInputs<'_>,
    ) -> anyhow::Result<Vec<(GtsId, serde_json::Value)>> {
        let cfg: AccountManagementConfig = inputs.config_or_default()?;
        let mut entities = vec![RgUserGroupGuard::registration()?];
        if let Some(root_cfg) = cfg
            .resolved_root_type()
            .map_err(|err| anyhow::anyhow!("account-management root-type config invalid: {err}"))?
        {
            let id = root_cfg.validated_id().map_err(anyhow::Error::msg)?;
            entities.push((GtsId::try_new(id)?, desired_root_schema(&root_cfg)?));
        }
        // `config::TrPluginConfig` says why the vendor and the priority have the
        // defaults that they have.
        if cfg.tr_plugin.enabled {
            entities.push(plugin_instance::<TenantResolverPluginSpecV1>(
                TR_PLUGIN_SEGMENT,
                &cfg.tr_plugin.vendor,
                cfg.tr_plugin.priority,
            )?);
        }
        if cfg.identity_plugin.enabled {
            let (vendor, priority) = (&cfg.identity_plugin.vendor, cfg.identity_plugin.priority);
            entities.extend([
                plugin_instance::<IdentityResolverPluginSpecV1>(FACTS_SEGMENT, vendor, priority)?,
                plugin_instance::<IdentityDirectoryPluginSpecV1>(
                    DIRECTORY_SEGMENT,
                    vendor,
                    priority,
                )?,
            ]);
        }
        Ok(entities)
    }
}

impl DatabaseCapability for AccountManagementGear {
    fn migrations(&self) -> Vec<Box<dyn sea_orm_migration::MigrationTrait>> {
        use sea_orm_migration::MigratorTrait;
        info!("providing account-management database migrations");
        Migrator::migrations()
    }
}

impl RestApiCapability for AccountManagementGear {
    /// Wire the AM REST surface onto the runtime router.
    ///
    /// Ships these endpoint families under `/api/account-management/v1`:
    /// - `tenants` — tenant-hierarchy CRUD + `children` listing
    ///   (`POST /tenants`, `GET / PATCH / DELETE /tenants/{tenant_id}`,
    ///   `GET /tenants/{tenant_id}/children`).
    /// - `tenants/{tenant_id}/metadata*` — tenant-scoped extensible
    ///   metadata + effective-value resolution.
    /// - `tenants/{tenant_id}/users*` — `IdP` user-ops (provision,
    ///   list, deprovision).
    /// - `tenants/{tenant_id}/user-groups*` — tenant-owned user groups
    ///   (create, read, list, rename).
    /// - `tenants/{tenant_id}/conversions*` and
    ///   `tenants/{tenant_id}/child-conversions*` — managed /
    ///   self-managed mode conversion request lifecycle on both
    ///   sides of the dual-consent pair.
    ///
    /// Handlers consume axum extensions instead of resolving services
    /// through `ClientHub`, so this method publishes every wired
    /// service handle here. `init()` MUST have completed — the runtime
    /// calls `register_rest` after `init` per the toolkit lifecycle
    /// contract, so the `OnceLock` reads below are infallible in
    /// practice; the `ok_or_else` guards turn a misordered runtime
    /// into a precise bootstrap failure rather than a panic.
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: axum::Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<axum::Router> {
        info!("registering account-management REST routes");

        let tenant_service = self
            .service
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("TenantService not initialized"))?;
        let metadata_service = self
            .metadata_service
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("MetadataService not initialized"))?;
        let user_service = self
            .user_service
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("UserService not initialized"))?;
        let service_account_service = self
            .service_account_service
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("ServiceAccountService not initialized"))?;
        let user_group_service = self
            .user_group_service
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("UserGroupService not initialized"))?;
        let user_group_deletion_service = self
            .user_group_deletion_service
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("UserGroupDeletionService not initialized"))?;
        let user_group_membership_service = self
            .user_group_membership_service
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("UserGroupMembershipService not initialized"))?;
        let conversion_service = self
            .conversion_service
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("ConversionService not initialized"))?;

        let router = rest_routes::register_routes(
            router,
            openapi,
            tenant_service,
            metadata_service,
            user_service,
            service_account_service,
            user_group_service,
            user_group_deletion_service,
            user_group_membership_service,
            conversion_service,
        );

        info!("account-management REST routes registered");
        Ok(router)
    }
}

fn handle_bootstrap_failure(err: DomainError, strict: bool) -> anyhow::Result<()> {
    match err {
        mismatch @ DomainError::RootBindingMismatch { .. } => Err(anyhow::anyhow!(
            "platform bootstrap detected a lifecycle-fatal root binding mismatch: {mismatch}"
        )),
        err if strict => Err(anyhow::anyhow!(
            "platform bootstrap saga failed (strict mode): {err}"
        )),
        err => {
            tracing::warn!(
                error = %err,
                "platform bootstrap saga failed (non-strict); proceeding without root"
            );
            Ok(())
        }
    }
}

/// Run a validated bootstrap saga with cancellation support.
/// Called from `serve()` with the runtime's `CancellationToken`.
async fn run_bootstrap_saga(
    params: BootstrapParams,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    let strict = params.config.strict;
    let mut bootstrap = BootstrapService::new(
        params.repo,
        params.idp,
        params.config,
        params.root_type,
        params.provisioning_timeout,
    );
    bootstrap = bootstrap
        .with_types_registry(params.types_registry)
        .with_idp_required(params.idp_required)
        .with_cancel(cancel);
    match bootstrap.run().await {
        Ok(root) => {
            info!(root_id = %root.id, "platform bootstrap saga completed");
            Ok(())
        }
        Err(err) => handle_bootstrap_failure(err, strict),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "gear_tests.rs"]
mod gear_tests;
