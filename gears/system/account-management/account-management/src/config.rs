//! Configuration for the Account Management gear.
//!
//! Operator-facing knobs consumed by
//! [`crate::domain::tenant::service::TenantService`]. The schema is
//! grouped into sub-sections (matching the YAML layout in
//! `docs/config-example.yaml`) so related knobs travel together and
//! future additions land in the right namespace without renaming.
//!
//! Each section uses `#[serde(default, deny_unknown_fields)]`: any
//! omitted field falls back to its [`Default`] value, and any
//! unknown key surfaces as a loud `init` failure instead of silently
//! ignored configuration.

use serde::Deserialize;

use crate::domain::bootstrap::BootstrapConfig;
use crate::domain::integrity_check::IntegrityCheckConfig;
use crate::domain::root_type::RootTypeConfig;
use crate::domain::user_group::grants::GrantMode;
use crate::domain::user_group::membership::model::{ADMISSION_LIFETIME, MAX_GROUPS_PER_USER};

/// Gear configuration for `cf-gears-account-management`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AccountManagementConfig {
    /// Pagination clamps for collection endpoints (currently
    /// `listChildren` only).
    pub listing: ListingConfig,

    /// Tenant-hierarchy depth gating
    /// (DESIGN §3.1 / `algo-depth-threshold-evaluation`).
    pub hierarchy: HierarchyConfig,

    /// Soft-delete + hard-delete pipeline knobs.
    pub retention: RetentionConfig,

    /// Provisioning-row reaper pipeline knobs.
    pub reaper: ReaperConfig,

    /// External `IdP` integration policy.
    pub idp: IdpConfig,

    /// Conversion-request lifecycle knobs (approval TTL, resolved-row
    /// retention window, cleanup tick cadence). Defaults match
    /// `cpt-cf-account-management-adr-conversion-approval` (ADR-0003)
    /// and PRD §5.4.
    pub conversion: ConversionConfig,

    /// AM-owned concrete platform-root tenant-type contract. Independent from
    /// tenant bootstrap so a deployment that creates its root out of band still
    /// registers the shared schema during startup.
    pub root_tenant_type: Option<RootTypeConfig>,

    /// Optional platform-bootstrap saga configuration. `None` means no
    /// in-process bootstrap on this platform start (deployment is
    /// expected to bootstrap the root tenant out of band, e.g. CI smoke
    /// tests, multi-region splits, or a unit-test harness). The
    /// surrounding `BootstrapConfig` carries `strict` to control whether
    /// a runtime bootstrap failure is fatal.
    pub bootstrap: Option<BootstrapConfig>,

    /// Periodic hierarchy-integrity check job configuration. Default
    /// is `enabled = true` with a 1-hour cadence; setting `enabled
    /// = false` is a clean opt-out — the loop is not spawned at
    /// all.
    pub integrity_check: IntegrityCheckConfig,

    /// In-process Tenant Resolver plugin registration knobs.
    pub tr_plugin: TrPluginConfig,

    /// AM as a provider behind the Identity Resolver.
    pub identity_plugin: IdentityPluginConfig,

    /// Tenant-owned user groups.
    pub user_groups: UserGroupsConfig,
}

/// Pagination knobs for collection endpoints.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ListingConfig {
    /// Hard cap on `$top` for `listChildren` — clamped at the REST
    /// layer before the service call. Matches `OpenAPI`
    /// `Top.maximum` = 200. `validate()` rejects `0` (would empty every
    /// page).
    pub max_top: u32,
}

impl Default for ListingConfig {
    fn default() -> Self {
        Self { max_top: 200 }
    }
}

/// Tenant-hierarchy depth gating.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HierarchyConfig {
    /// Strict-mode reject switch. When `true`, attempts to create a
    /// child tenant at `depth > depth_threshold` are rejected with
    /// `tenant_depth_exceeded`. When `false`, the service emits an
    /// advisory log + metric at the same boundary and proceeds. Both
    /// branches fire at the same threshold per
    /// `algo-depth-threshold-evaluation`.
    pub depth_strict_mode: bool,

    /// Hierarchy depth threshold. Defaults to `10` (DESIGN §3.1 /
    /// PRD). Hard upper bound
    /// [`AccountManagementConfig::MAX_DEPTH_THRESHOLD`] guards the
    /// saga's `parent.depth + 1` arithmetic against silent saturation.
    pub depth_threshold: u32,
}

impl Default for HierarchyConfig {
    fn default() -> Self {
        Self {
            depth_strict_mode: false,
            depth_threshold: 10,
        }
    }
}

/// Retention + hard-delete pipeline knobs.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetentionConfig {
    /// Retention-pipeline tick period in seconds. Must be `> 0`
    /// ([`tokio::time::interval`] panics on zero).
    pub tick_secs: u64,

    /// Default retention window applied at soft-delete time when the
    /// caller does not specify one. `0` disables retention (immediate
    /// hard-delete eligibility), which leaves next to no time to erase a
    /// deleted tenant's name: an erasure works only until the hard delete.
    pub default_window_secs: u64,

    /// Maximum tenants processed per retention tick. Must be `> 0`
    /// (`LIMIT 0` would scan zero rows forever).
    pub hard_delete_batch_size: usize,

    /// Max parallel hard-delete tasks within one retention tick.
    /// Default `4`. `0` is **rejected by
    /// [`AccountManagementConfig::validate`]** at gear init so a
    /// misconfigured deployment fails loud rather than silently
    /// single-flighting; the call site in
    /// `domain::tenant::service::retention` additionally clamps
    /// `.max(1)` as defense-in-depth for tests that bypass `validate`.
    ///
    /// A value above the number of places for the writers of all tenants gains
    /// nothing (4 in a pool of 10 connections, 12 in one of 20). It only makes
    /// the queue longer in which the requests wait too.
    pub hard_delete_concurrency: usize,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            tick_secs: 60,
            // 90 days in seconds.
            default_window_secs: 90 * 86_400,
            hard_delete_batch_size: 64,
            hard_delete_concurrency: 4,
        }
    }
}

/// Provisioning-row reaper pipeline knobs.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReaperConfig {
    /// Reaper tick period in seconds. Must be `> 0`
    /// ([`tokio::time::interval`] panics on zero).
    pub tick_secs: u64,

    /// Provisioning-row staleness threshold in seconds — rows older
    /// than this are eligible for reaper compensation. Must be `> 0`
    /// (zero would make every fresh `Provisioning` row instantly
    /// reaper-eligible and trigger premature compensation).
    pub provisioning_timeout_secs: u64,

    /// Maximum provisioning rows processed per reaper tick. Must be
    /// `> 0` (`LIMIT 0` would scan zero rows forever).
    pub batch_size: usize,

    /// Per-tick concurrency for the `IdP` `deprovision_tenant`
    /// classification fan-out. Must be `> 0`. The reaper `IdP` call is
    /// the dominant per-row cost (full provider round-trip,
    /// hundreds of ms typical, multi-second on degraded providers);
    /// fan-out keeps one tick's wall-clock to roughly
    /// `(batch_size / deprovision_concurrency) × IdP_RTT` instead of
    /// `batch_size × IdP_RTT`. The DB-side actions
    /// (`compensate_provisioning_row` / `mark_terminal_provisioning_row` /
    /// `release_claim`) still run sequentially after the classify
    /// fan-out, since they share write paths and serializing them
    /// avoids per-row contention with no meaningful latency cost
    /// (DB writes are 10–100× faster than the `IdP` RTT they
    /// replace).
    pub deprovision_concurrency: usize,
}

impl Default for ReaperConfig {
    fn default() -> Self {
        Self {
            tick_secs: 30,
            provisioning_timeout_secs: 300,
            batch_size: 64,
            deprovision_concurrency: 8,
        }
    }
}

/// Conversion-request lifecycle configuration.
///
/// Owns the three lifecycle windows operators tune for the dual-consent
/// `pending -> {approved, cancelled, rejected, expired}` flow:
/// `approval_ttl_secs`, `resolved_retention_secs`, and the background
/// `cleanup_interval_secs`. Defaults and bounds are pinned in
/// `cpt-cf-account-management-adr-conversion-approval` (ADR-0003) and
/// PRD §5.4 — see [`ConversionConfig::validate`] for the per-field
/// bounds enforced by `AccountManagementGear::init`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConversionConfig {
    /// Approval TTL applied at `request_conversion` time as
    /// `expires_at = now() + approval_ttl`. Default `259_200` (72h)
    /// per ADR-0003. Range `[3600, 2_592_000]` (1h to 30d). Below the
    /// floor the approver-response window becomes unusable; above the
    /// ceiling a pending request can outlive any reasonable resolved-
    /// retention setting and bloat the partial unique index.
    pub approval_ttl_secs: u64,

    /// Resolved-row retention window applied by the soft-delete
    /// reaper as `cutoff = now() - resolved_retention`. Default
    /// `2_592_000` (30d) per ADR-0003. Range `[86_400, 31_536_000]`
    /// (1d to 365d). Below the floor history disappears faster than
    /// typical audit reads; above the ceiling the table grows
    /// unbounded without operator intent. Cross-validated against the
    /// tenant retention window — see [`ConversionConfig::validate`].
    pub resolved_retention_secs: u64,

    /// Cleanup tick cadence for the dedicated conversion reaper that
    /// drives `expire_pending` and `soft_delete_resolved`. Default
    /// `60` (60s) per ADR-0003. Range `[10, 600]` (10s to 10m).
    /// Mirrors the tenant retention pipeline's tick bounds. Distinct
    /// from `retention.tick_secs` so an operator can dial tenant
    /// hard-delete down without delaying conversion expiry alongside.
    pub cleanup_interval_secs: u64,

    /// Per-tick bound on rows the conversion expiry reaper scans.
    /// `LIMIT 0` would scan zero rows forever and is rejected.
    /// Upper bound `MAX_BATCH_SIZE` keeps the SQL `IN(...)` clause
    /// for the candidate-id list well below Postgres's 65 535
    /// prepared-parameter ceiling — see `MAX_BATCH_SIZE` comment.
    pub expire_batch_size: u32,

    /// Per-tick bound on rows the conversion retention sweep
    /// soft-deletes. Same `LIMIT 0` and `MAX_BATCH_SIZE` rejections
    /// as `expire_batch_size`. The retention sweep loads candidate
    /// ids into an `IN(...)` UPDATE filter — staying under the PG
    /// parameter ceiling is the load-bearing reason for the cap.
    pub retention_batch_size: u32,
}

impl Default for ConversionConfig {
    fn default() -> Self {
        // 72h = 259_200s, 30d = 2_592_000s, 60s tick — pinned in
        // ADR-0003 §1 (Decision: Configurable lifecycle windows).
        Self {
            approval_ttl_secs: 72 * 60 * 60,
            resolved_retention_secs: 30 * 24 * 60 * 60,
            cleanup_interval_secs: 60,
            expire_batch_size: 256,
            retention_batch_size: 256,
        }
    }
}

impl ConversionConfig {
    /// Lower / upper bounds pinned in DESIGN §3.2 (`ConversionService`
    /// configuration bounds).
    pub(crate) const MIN_APPROVAL_TTL_SECS: u64 = 60 * 60; // 1h
    /// Minimum accepted approval TTL, in seconds (1 hour).
    pub(crate) const MAX_APPROVAL_TTL_SECS: u64 = 30 * 24 * 60 * 60; // 30d
    /// Maximum accepted approval TTL, in seconds (30 days).
    pub(crate) const MIN_RESOLVED_RETENTION_SECS: u64 = 24 * 60 * 60; // 1d
    /// Minimum accepted resolved-request retention, in seconds (1 day).
    pub(crate) const MAX_RESOLVED_RETENTION_SECS: u64 = 365 * 24 * 60 * 60; // 365d
    /// Maximum accepted resolved-request retention, in seconds (365 days).
    pub(crate) const MIN_CLEANUP_INTERVAL_SECS: u64 = 10;
    /// Minimum accepted cleanup-sweep interval, in seconds.
    pub(crate) const MAX_CLEANUP_INTERVAL_SECS: u64 = 10 * 60; // 10m
    /// Upper bound on per-tick batch sizes (`expire_batch_size` /
    /// `retention_batch_size`). The retention sweep lowers candidate
    /// ids into an `IN(...)` `UPDATE` filter — Postgres caps prepared
    /// statements at 65 535 parameters, so the cap stays well below
    /// that ceiling with headroom for other parameters in the
    /// statement (`status` / `deleted_at` / scope clauses). The
    /// production default of 256 is more than sufficient for typical
    /// pending / resolved-row volumes; operators tuning higher can
    /// raise it up to this ceiling.
    pub(crate) const MAX_BATCH_SIZE: u32 = 4_096;

    /// Validate per-field bounds. Cross-field constraints
    /// (`resolved_retention <= retention.default_window_secs` so
    /// resolved-conversion history cannot outlive the tenant row
    /// it cascades from) are evaluated by
    /// [`AccountManagementConfig::validate`] which has both sub-
    /// sections in scope.
    ///
    /// # Errors
    ///
    /// Returns a human-readable string naming each invalid field.
    pub fn validate(&self) -> Result<(), String> {
        let mut bad: Vec<String> = Vec::new();
        if !(Self::MIN_APPROVAL_TTL_SECS..=Self::MAX_APPROVAL_TTL_SECS)
            .contains(&self.approval_ttl_secs)
        {
            bad.push(format!(
                "conversion.approval_ttl_secs (must be in [{}, {}]; got {})",
                Self::MIN_APPROVAL_TTL_SECS,
                Self::MAX_APPROVAL_TTL_SECS,
                self.approval_ttl_secs,
            ));
        }
        if !(Self::MIN_RESOLVED_RETENTION_SECS..=Self::MAX_RESOLVED_RETENTION_SECS)
            .contains(&self.resolved_retention_secs)
        {
            bad.push(format!(
                "conversion.resolved_retention_secs (must be in [{}, {}]; got {})",
                Self::MIN_RESOLVED_RETENTION_SECS,
                Self::MAX_RESOLVED_RETENTION_SECS,
                self.resolved_retention_secs,
            ));
        }
        if !(Self::MIN_CLEANUP_INTERVAL_SECS..=Self::MAX_CLEANUP_INTERVAL_SECS)
            .contains(&self.cleanup_interval_secs)
        {
            bad.push(format!(
                "conversion.cleanup_interval_secs (must be in [{}, {}]; got {})",
                Self::MIN_CLEANUP_INTERVAL_SECS,
                Self::MAX_CLEANUP_INTERVAL_SECS,
                self.cleanup_interval_secs,
            ));
        }
        if self.expire_batch_size == 0 || self.expire_batch_size > Self::MAX_BATCH_SIZE {
            bad.push(format!(
                "conversion.expire_batch_size (must be in [1, {}]; got {}; zero would scan no \
                 rows forever and values above the cap risk PG IN(...) prepared-parameter \
                 ceiling)",
                Self::MAX_BATCH_SIZE,
                self.expire_batch_size,
            ));
        }
        if self.retention_batch_size == 0 || self.retention_batch_size > Self::MAX_BATCH_SIZE {
            bad.push(format!(
                "conversion.retention_batch_size (must be in [1, {}]; got {}; zero would scan \
                 no rows forever and values above the cap risk PG IN(...) prepared-parameter \
                 ceiling)",
                Self::MAX_BATCH_SIZE,
                self.retention_batch_size,
            ));
        }
        if bad.is_empty() {
            Ok(())
        } else {
            Err(bad.join(", "))
        }
    }
}

/// In-process Tenant Resolver plugin registration knobs.
///
/// AM can register its co-located `tr_plugin` as a
/// `PluginV1<TenantResolverPluginSpecV1>` instance in
/// types-registry. While the AM plugin is still in build-out,
/// registration is **opt-in**: a deploy that incidentally pulls AM
/// into its binary MUST NOT have AM start serving tenant-resolver
/// traffic without an explicit operator decision. The `priority`
/// knob is a secondary defense (see below) but is not sufficient
/// on its own — in an AM-only binary AM would be the sole
/// candidate for the configured vendor and `choose_plugin_instance`
/// would pick it regardless of priority value.
///
/// When the plugin is feature-complete a single switch-over commit
/// flips the `enabled` default to `true` (and lowers `priority`);
/// until then operators opt in by setting `enabled = true`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TrPluginConfig {
    /// Master switch for the AM-co-located TR plugin. `false` (the
    /// default) skips both the types-registry instance registration
    /// and the `ClientHub` bind, so the gateway never sees AM as a
    /// candidate plugin. Operators flip this to `true` to opt the
    /// deploy into the AM-served tenant-resolver path.
    pub enabled: bool,

    /// Plugin vendor — registered alongside the GTS instance and
    /// used by the TR gateway's `choose_plugin_instance` to filter
    /// candidates. **Must match `tenant-resolver.vendor`** in the
    /// same deploy or AM's instance is registered but never
    /// selectable. Defaults to `"constructorfabric"` to align with
    /// `TenantResolverConfig::default()`; deploys that override
    /// `tenant-resolver.vendor` MUST override this knob to the
    /// same value.
    pub vendor: String,

    /// Plugin selection priority — only consulted when `enabled =
    /// true`. Lower wins. Signed `i16` mirrors the wire format of
    /// `PluginV1.priority`. The wide range
    /// (−32 768 … 32 767) is deliberate: deploys that need to
    /// guarantee AM wins regardless of any future plugin can pin
    /// `priority = i16::MIN`, and the "I want AM to lose" knob is
    /// `priority = i16::MAX`. The default sits well above the
    /// in-tree alternatives (`rg-tr-plugin` = 50,
    /// `static-tr-plugin` = 100) so an AM-included deploy that
    /// flips `enabled = true` without picking a priority still
    /// loses to those plugins when they coexist.
    pub priority: i16,
}

impl Default for TrPluginConfig {
    fn default() -> Self {
        Self {
            // Opt-in: registration is skipped entirely until the
            // operator flips this to `true`.
            enabled: false,
            // Matches `TenantResolverConfig::default().vendor`.
            // Deploys that override the resolver vendor MUST
            // override this knob to the same value.
            vendor: "constructorfabric".to_owned(),
            // 1000 — well above the 50 / 100 of in-tree
            // alternatives, leaves headroom for future plugins,
            // fits in `i16`.
            priority: 1000,
        }
    }
}

/// AM as a provider behind the Identity Resolver, the gear that others ask about
/// users and user groups. The section holds for every plugin that AM has for it.
///
/// The plugins work only where the gear `identity-resolver` runs in the process of
/// AM. AM starts without that gear too, and then nobody asks its plugins.
///
/// At startup AM needs the GTS types of the plugins in the types registry. A
/// registry in the same process has them from the beginning. One in another process
/// gets them from the gear `identity-resolver`. AM waits for that, and does not
/// start without them. It waits two minutes, or as long as
/// `gts_publication.timeout` says, which can be up to ten minutes.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IdentityPluginConfig {
    /// Whether AM is a provider in this deployment. While it is off, AM
    /// publishes no plugin. The resolver selects another one, or it has none, and
    /// then every question to it is an error. So leave it on as long as groups of
    /// AM give access, also while [`UserGroupsConfig::enabled`] is off: existing
    /// links go on counting then.
    pub enabled: bool,

    /// The vendor of the published plugins. It must be the one that
    /// `identity-resolver` has in `vendor`, or in `directory.vendor` for what a
    /// viewer sees. Otherwise the resolver never selects AM.
    pub vendor: String,

    /// The resolver selects the plugin of the vendor with the lowest value. The
    /// default is below the one of the static plugin (100), so that AM is
    /// selected where both are there.
    pub priority: i16,
}

impl Default for IdentityPluginConfig {
    fn default() -> Self {
        Self {
            // Authorization has one source of groups, and the operator selects
            // it.
            enabled: false,
            // The default of the Identity Resolver.
            vendor: "constructorfabric".to_owned(),
            priority: 50,
        }
    }
}

/// External `IdP` integration policy.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IdpConfig {
    /// When `true`, gear init fails closed if no
    /// `IdpPluginClient` is registered in `ClientHub`.
    /// When `false` (default), AM falls back to the no-op
    /// `NoopIdpProvider`, in which case `create_tenant` returns
    /// [`crate::domain::error::DomainError::UnsupportedOperation`] at
    /// runtime if the saga reaches the `IdP` step. Production
    /// deployments that need `IdP` integration MUST set this to `true`
    /// so the missing-plugin condition surfaces as a clean init
    /// failure instead of a runtime error on every create. The
    /// default is `false` so dev / test deployments without an `IdP`
    /// plugin keep booting without changing existing config.
    pub required: bool,

    /// Plugin vendor used to select the `IdpPluginClient` instance
    /// from the types-registry catalogue at gear init. AM enumerates
    /// every registered `PluginV1<IdpPluginSpecV1>` instance, filters
    /// by `vendor`, and tie-breaks by `priority` (lower wins — see
    /// `toolkit::plugins::choose_plugin_instance` for the canonical
    /// algorithm shared with Tenant Resolver / `AuthN` Resolver).
    ///
    /// Defaults to `"cf"` so a stock deploy that ships
    /// `static-idp-plugin` (vendor = `"cf"`, the in-process echo)
    /// resolves out-of-the-box. Deployments that integrate with a
    /// real `IdP` (a downstream-supplied plugin advertising its own
    /// vendor identifier) MUST override this knob to match the
    /// running plugin's vendor; otherwise the lazy resolver
    /// surfaces `CleanFailure` on every IdP-touching call (when
    /// `idp.required = true`) or silently falls back to the no-op
    /// provider.
    ///
    /// Symmetric with [`TrPluginConfig::vendor`] — same selection
    /// machinery, same string format, same priority semantics.
    pub vendor: String,
}

impl Default for IdpConfig {
    fn default() -> Self {
        Self {
            // Dev / test default — AM boots without an external IdP.
            required: false,
            // Aligns with `StaticIdpPluginConfig::default().vendor`
            // so a fresh deploy that ships only the static echo
            // plugin resolves the plugin without per-deploy
            // configuration. Production deploys override.
            vendor: "cf".to_owned(),
        }
    }
}

/// Tenant-owned user groups that AM stores itself.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UserGroupsConfig {
    /// Whether this deployment uses the groups of AM. A deployment has one
    /// source of groups, so turn it on only where every gear that assigns or
    /// evaluates roles reads the groups of AM and not those of Resource Group.
    ///
    /// While it is on, nobody can be added to a user group in Resource Group
    /// (`USER_GROUP_RG_TYPE_CODE` or a type derived from it). AM is asked about
    /// that only where Resource Group runs in its process.
    ///
    /// While it is off, AM refuses to create a group and to add a member.
    /// Existing groups can still be read, renamed, emptied and deleted.
    pub enabled: bool,

    /// The most groups that one user can be a member of, in one tenant.
    /// 1 to 10,000. A lower value takes no group away: a user who is in more
    /// groups stays in all of them, and only cannot join another one.
    pub max_groups_per_user: u32,

    /// How long AM may take to give the Identity Resolver the groups of a user or
    /// the state of a group, in milliseconds. 1 to 30,000. The wait for a
    /// database connection counts too. Without an answer in time the call is an
    /// error, and never an empty set.
    ///
    /// It must be below `plugin_timeout_ms` of the gear `identity-resolver`
    /// (5,000 by default). Otherwise the resolver gives up first and drops the
    /// call. Its caller gets the same error, but AM knows nothing of it: there is
    /// no warning of AM, and `am_dependency_health_total` does not count the
    /// call. AM cannot check this, because it does not see the setting of another
    /// gear. That setting ends at 25,000, so a value of 25,000 or more here never
    /// takes effect for the plugin: the resolver always gives up first.
    pub read_timeout_ms: u64,

    /// How many members of groups AM checks once a minute, to report those who
    /// do not exist in the identity provider any more. 0 to 1,000. Each one is a
    /// read at the provider, and `0` turns the check off. Nothing is removed.
    pub orphan_check_batch: u32,

    /// Roles that people get through a group. Independent of `enabled`,
    /// because groups can have members while it is off.
    pub grants: GrantsConfig,
}

impl Default for UserGroupsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_groups_per_user: 200,
            read_timeout_ms: 2_000,
            orphan_check_batch: 20,
            grants: GrantsConfig::default(),
        }
    }
}

impl UserGroupsConfig {
    const MAX_READ_TIMEOUT_MS: u64 = 30_000;
    const MAX_ORPHAN_CHECK_BATCH: u32 = 1_000;

    fn validate(&self) -> Result<(), String> {
        let mut bad = Vec::new();
        if !(1..=MAX_GROUPS_PER_USER).contains(&self.max_groups_per_user) {
            bad.push(format!(
                "user_groups.max_groups_per_user (must be 1 to {MAX_GROUPS_PER_USER}; got {})",
                self.max_groups_per_user
            ));
        }
        if !(1..=Self::MAX_READ_TIMEOUT_MS).contains(&self.read_timeout_ms) {
            bad.push(format!(
                "user_groups.read_timeout_ms (must be 1 to {}; got {})",
                Self::MAX_READ_TIMEOUT_MS,
                self.read_timeout_ms
            ));
        }
        if self.orphan_check_batch > Self::MAX_ORPHAN_CHECK_BATCH {
            bad.push(format!(
                "user_groups.orphan_check_batch (must be at most {}; got {})",
                Self::MAX_ORPHAN_CHECK_BATCH,
                self.orphan_check_batch
            ));
        }
        if self.grants.guard_timeout_ms == 0 {
            bad.push(
                "user_groups.grants.guard_timeout_ms (must be > 0; with zero no guard could \
                 answer in time)"
                    .to_owned(),
            );
        }
        let deadline = ADMISSION_LIFETIME.whole_milliseconds();
        if i128::from(self.grants.guard_timeout_ms) >= deadline {
            bad.push(format!(
                "user_groups.grants.guard_timeout_ms (must be below {deadline} ms, the time that \
                 an addition has from its snapshot to its commit; got {})",
                self.grants.guard_timeout_ms
            ));
        }
        if bad.is_empty() {
            Ok(())
        } else {
            Err(bad.join(", "))
        }
    }
}

/// Roles that people get through a user group.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GrantsConfig {
    /// `required` when roles can be assigned to groups: AM starts only with
    /// the guard of the grant authority and asks it before each new member and
    /// before it deletes a group.
    /// `disabled` when they cannot. All replicas must have the same value.
    ///
    /// AM keeps the accepted mode in its database. It changes `required` to
    /// `disabled` only if the guard confirms that no group has a role left.
    pub mode: GrantMode,

    /// How long one call to the guard may take, in milliseconds. A call that
    /// takes longer counts as no answer. The addition of a member fails then
    /// (HTTP 503), and the deletion of a group stays pending (HTTP 202) until
    /// the sweep gets an answer. Below 60,000, because a new member must be
    /// stored within 60 seconds.
    pub guard_timeout_ms: u64,
}

impl Default for GrantsConfig {
    fn default() -> Self {
        Self {
            mode: GrantMode::default(),
            guard_timeout_ms: 10_000,
        }
    }
}

impl AccountManagementConfig {
    /// Resolve the independent root-type contract, accepting the former
    /// bootstrap fields during migration. Two supplied sources must agree.
    /// Bootstrap requires a root-type contract, but root-type registration
    /// does not require bootstrap.
    ///
    /// # Errors
    /// Returns a diagnostic for conflicting modern/legacy values or an invalid
    /// concrete AM tenant-type identifier.
    pub fn resolved_root_type(&self) -> Result<Option<RootTypeConfig>, String> {
        let legacy = self.bootstrap.as_ref().and_then(|bootstrap| {
            bootstrap
                .root_tenant_type
                .as_ref()
                .map(|gts_id| RootTypeConfig {
                    gts_id: gts_id.clone(),
                    idp_provisioning: bootstrap.root_tenant_type_idp_provisioning.unwrap_or(false),
                })
        });

        if self.bootstrap.as_ref().is_some_and(|bootstrap| {
            bootstrap.root_tenant_type.is_none()
                && bootstrap.root_tenant_type_idp_provisioning.is_some()
        }) {
            return Err(
                "bootstrap.root_tenant_type_idp_provisioning requires bootstrap.root_tenant_type"
                    .to_owned(),
            );
        }

        let resolved = match (&self.root_tenant_type, legacy) {
            (Some(modern), Some(legacy)) => {
                if modern.gts_id != legacy.gts_id {
                    return Err(format!(
                        "root_tenant_type.gts_id `{}` conflicts with deprecated bootstrap.root_tenant_type `{}`",
                        modern.gts_id, legacy.gts_id
                    ));
                }
                if let Some(legacy_idp) = self
                    .bootstrap
                    .as_ref()
                    .and_then(|bootstrap| bootstrap.root_tenant_type_idp_provisioning)
                    && modern.idp_provisioning != legacy_idp
                {
                    return Err(format!(
                        "root_tenant_type.idp_provisioning={} conflicts with deprecated bootstrap.root_tenant_type_idp_provisioning={legacy_idp}",
                        modern.idp_provisioning
                    ));
                }
                Some(modern.clone())
            }
            (Some(modern), None) => Some(modern.clone()),
            (None, Some(legacy)) => Some(legacy),
            (None, None) if self.bootstrap.is_some() => {
                return Err(
                    "bootstrap requires root_tenant_type.gts_id (or deprecated bootstrap.root_tenant_type during migration)"
                        .to_owned(),
                );
            }
            (None, None) => None,
        };

        if let Some(root_type) = resolved.as_ref() {
            root_type.validated_id()?;
        }
        Ok(resolved)
    }

    /// Upper bound on `hierarchy.depth_threshold` so that the
    /// `algo-depth-threshold-evaluation` `parent.depth + 1` arithmetic
    /// in `create_tenant` cannot land on `u32::MAX` and either silently
    /// saturate (via `saturating_add`) or overflow if the
    /// implementation ever switches to checked arithmetic. The 1 M cap
    /// is far past any realistic hierarchy (the design default is 10).
    pub(crate) const MAX_DEPTH_THRESHOLD: u32 = 1_000_000;

    /// Reject configurations that would panic the lifecycle tasks or
    /// produce undefined runtime behavior. Called by the gear's
    /// `init` lifecycle hook before `serve` spawns the retention +
    /// reaper background tasks.
    ///
    /// Hard panic gates:
    ///
    /// * `retention.tick_secs == 0` / `reaper.tick_secs == 0` —
    ///   [`tokio::time::interval`] panics on zero.
    /// * `reaper.provisioning_timeout_secs == 0` — would make every
    ///   fresh `Provisioning` row instantly reaper-eligible.
    /// * `retention.hard_delete_batch_size == 0` /
    ///   `reaper.batch_size == 0` — the SQL `LIMIT` clamp evaluates to
    ///   zero and the pipeline ticks scan zero rows forever.
    /// * `retention.hard_delete_concurrency == 0` — would degrade to
    ///   single-flight processing of every batch with no observable
    ///   error. Although the retention call site clamps with
    ///   `.max(1)`, the misconfig is still rejected here so it
    ///   surfaces as an `init` failure instead of a silent rewrite.
    /// * `listing.max_top == 0` — every `listChildren` call returns
    ///   an empty page regardless of the requested `$top`.
    /// * `hierarchy.depth_threshold > MAX_DEPTH_THRESHOLD` — guards
    ///   the saga's `parent.depth + 1` arithmetic against silent
    ///   saturation.
    /// * `user_groups.max_groups_per_user` outside `1..=10_000`,
    ///   `user_groups.read_timeout_ms` outside `1..=30_000`,
    ///   `user_groups.orphan_check_batch` above 1,000, and
    ///   `user_groups.grants.guard_timeout_ms` outside `1..60_000`.
    ///
    /// # Errors
    ///
    /// Returns a human-readable string naming each invalid field.
    /// Callers map this into [`crate::domain::error::DomainError::Internal`]
    /// (a fatal `init` failure).
    pub fn validate(&self) -> Result<(), String> {
        let mut bad: Vec<&'static str> = Vec::new();
        if self.retention.tick_secs == 0 {
            bad.push("retention.tick_secs (must be > 0; tokio::time::interval panics on zero)");
        }
        if self.reaper.tick_secs == 0 {
            bad.push("reaper.tick_secs (must be > 0; tokio::time::interval panics on zero)");
        }
        if self.reaper.provisioning_timeout_secs == 0 {
            bad.push(
                "reaper.provisioning_timeout_secs (must be > 0; zero would make every fresh provisioning row instantly reaper-eligible and trigger premature compensation)",
            );
        }
        if self.retention.hard_delete_batch_size == 0 {
            bad.push(
                "retention.hard_delete_batch_size (must be > 0; zero would scan no rows forever)",
            );
        }
        if self.reaper.batch_size == 0 {
            bad.push("reaper.batch_size (must be > 0; zero would scan no rows forever)");
        }
        if self.retention.hard_delete_concurrency == 0 {
            bad.push("retention.hard_delete_concurrency (must be > 0; zero is normalised to 1 at the call site but rejected here so the misconfig is observable)");
        }
        if self.reaper.deprovision_concurrency == 0 {
            bad.push("reaper.deprovision_concurrency (must be > 0; zero is normalised to 1 at the call site but rejected here so the misconfig is observable)");
        }
        if self.listing.max_top == 0 {
            bad.push("listing.max_top (must be > 0; zero would empty every listChildren response)");
        }
        if self.hierarchy.depth_threshold > Self::MAX_DEPTH_THRESHOLD {
            bad.push(
                "hierarchy.depth_threshold (must be <= MAX_DEPTH_THRESHOLD; protects saga depth arithmetic)",
            );
        }
        if self.tr_plugin.vendor.is_empty() {
            bad.push(
                "tr_plugin.vendor (must be non-empty; an empty string would register an instance the TR gateway can never select)",
            );
        }
        if self.identity_plugin.vendor.is_empty() {
            bad.push(
                "identity_plugin.vendor (must be non-empty; an empty string would publish a plugin that the Identity Resolver can never select)",
            );
        }
        // Conversion sub-section: validate eagerly so a bad
        // approval_ttl / resolved_retention / cleanup_interval / batch
        // surfaces at init time. Cross-field guard
        // `resolved_retention <= retention.default_window_secs` keeps
        // resolved-conversion history from outliving the tenant
        // hard-delete cascade — see DESIGN §3.2 cross-validation
        // requirement and ADR-0003 §1.
        //
        // Edge case: `retention.default_window_secs == 0` means
        // "immediate hard-delete eligibility" for tenants. The
        // FK `conversion_requests.tenant_id REFERENCES tenants(id)
        // ON DELETE CASCADE` already wipes resolved-request rows
        // the moment the tenant is hard-deleted, so a shorter tenant
        // window does NOT let conversion history outlive its tenant.
        // The cross-check therefore only matters when tenant retention
        // is actually enabled (`> 0`); skipping it on `0` keeps
        // deployments with disabled tenant retention from being unable
        // to satisfy the `MIN_RESOLVED_RETENTION_SECS` floor (1 day).
        let conversion_err = self.conversion.validate().err();
        if self.retention.default_window_secs > 0
            && self.conversion.resolved_retention_secs > self.retention.default_window_secs
        {
            bad.push(
                "conversion.resolved_retention_secs (must be <= retention.default_window_secs \
                 when tenant retention is enabled; conversion_requests.tenant_id is ON DELETE \
                 CASCADE so resolved-request history is reclaimed alongside the tenant)",
            );
        }
        // Integrity-check sub-section: validate eagerly so a bad
        // interval / jitter / initial_delay surfaces here rather than
        // panicking inside the spawned loop on `tokio::time::sleep`.
        let integrity_err = self.integrity_check.validate().err();
        let user_groups_err = self.user_groups.validate().err();
        // Root-type resolution is lifecycle-fatal independently of bootstrap's
        // strict mode: a malformed or conflicting schema contract must never be
        // downgraded to best-effort bootstrap behavior.
        let root_type_err = self.resolved_root_type().err();
        // Apart from its root-type contract, the bootstrap sub-section is NOT
        // validated here. Root-type presence, identity, and migration conflicts
        // are lifecycle-fatal regardless of `BootstrapConfig::strict`; schema
        // drift cannot be downgraded to best effort. The remaining bootstrap
        // fields are validated by `AccountManagementGear::init`, which routes a
        // malformed block through the operator-facing `strict` policy. Folding
        // all bootstrap validation into this global check would make
        // `strict = false` unreachable before that branch can warn and skip.
        if bad.is_empty()
            && conversion_err.is_none()
            && integrity_err.is_none()
            && user_groups_err.is_none()
            && root_type_err.is_none()
        {
            Ok(())
        } else {
            let mut parts: Vec<String> = bad.into_iter().map(str::to_owned).collect();
            if let Some(err) = conversion_err {
                parts.push(err);
            }
            if let Some(err) = integrity_err {
                parts.push(err);
            }
            if let Some(err) = user_groups_err {
                parts.push(err);
            }
            if let Some(err) = root_type_err {
                parts.push(err);
            }
            Err(format!(
                "account-management configuration is invalid: {}",
                parts.join(", ")
            ))
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "config_tests.rs"]
mod tests;
