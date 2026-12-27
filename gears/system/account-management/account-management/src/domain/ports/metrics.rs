//! AM observability ports — typed, segregated metric-emission traits.
//!
//! Each trait owns one cohesive subdomain of the AM metric catalog
//! declared in [`crate::domain::metrics`]. A single infra adapter
//! (introduced in a follow-up PR) implements every trait on one
//! OpenTelemetry-backed struct; DI hands each service the trait(s) it
//! actually needs.
//!
//! ## Design choices
//!
//! * **Trait segregation.** Narrow traits instead of one fat trait
//!   — each service depends on the minimum surface it needs. The
//!   adapter struct still implements all of them; only the `dyn Trait`
//!   views are split.
//! * **Typed label values.** Each `&str` label that was previously
//!   passed as a literal becomes a typed enum or a sealed newtype with
//!   `pub const` literals. The compiler enforces the closed set; no
//!   typo can leak into a dashboard.
//! * **Bridging existing failure types.** Label values that are derived
//!   from SDK failure enums via `<Failure>::as_metric_label()` are
//!   modelled as sealed newtype wrappers (`BootstrapClassification`,
//!   `DependencyOutcome`, `TenantRetentionOutcome`) with `From<&Failure>`
//!   impls — the variant→string mapping continues to live on the
//!   failure type and is not duplicated here.
//! * **Cardinality discipline.** No label accepts a free `&str`.
//!   Numeric labels (`threshold` on `hierarchy_depth_exceedance`) are
//!   typed primitives; the adapter renders them at emit time.
//! * **Metric names** are the full, literal Prometheus names
//!   (`am_dependency_health_total`, `am_bootstrap_lifecycle_total`)
//!   from [`crate::domain::metrics`], with the OTel→Prometheus suffix
//!   baked in (counters `_total`; quantity gauges / histograms carry
//!   the unit word, e.g. `_seconds` / `_milliseconds`). No
//!   `.with_unit()` hint is set on the adapter, so the rendered name is
//!   identical regardless of the collector's `add_metric_suffixes`
//!   setting.

use account_management_sdk::idp::{IdpDeprovisionFailure, IdpProvisionFailure};
use account_management_sdk::idp_user::IdpUserOperationFailure;
use std::time::Duration;
use toolkit_macros::domain_model;

use crate::domain::tenant::integrity::IntegrityCategory;
use crate::domain::tenant::retention::HardDeleteOutcome;
use crate::domain::user::pending_deprovision::DeletionPhase;
use crate::domain::user::point_read::PointReadFailure;

// ════════════════════════════════════════════════════════════════════
//  Label-value taxonomy
// ════════════════════════════════════════════════════════════════════
//
//  Enums for closed, statically-known value sets; sealed newtypes
//  (`pub struct X(&'static str)`) for value sets that need to bridge
//  existing SDK/domain failure types via `as_metric_label()`.

// ── am.bootstrap_lifecycle ──────────────────────────────────────────

/// `phase` label on `am.bootstrap_lifecycle`.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootstrapPhase {
    IdpPrecheck,
    IdpProvisioning,
    IdpWaiting,
    ProvisioningWait,
    GtsPreflight,
    RootCreating,
    Step3Compensation,
    StuckRecovery,
    AmbiguousProvisioning,
    Completed,
    Failed,
}

impl BootstrapPhase {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::IdpPrecheck => "idp_precheck",
            Self::IdpProvisioning => "idp_provisioning",
            Self::IdpWaiting => "idp_waiting",
            Self::ProvisioningWait => "provisioning_wait",
            Self::GtsPreflight => "gts_preflight",
            Self::RootCreating => "root_creating",
            Self::Step3Compensation => "step3_compensation",
            Self::StuckRecovery => "stuck_recovery",
            Self::AmbiguousProvisioning => "ambiguous_provisioning",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

/// `outcome` label on `am.bootstrap_lifecycle`.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootstrapOutcome {
    Success,
    Failure,
    Retry,
    Timeout,
    Available,
    DeferredToReaper,
    Reclassify,
}

impl BootstrapOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Retry => "retry",
            Self::Timeout => "timeout",
            Self::Available => "available",
            Self::DeferredToReaper => "deferred_to_reaper",
            Self::Reclassify => "reclassify",
        }
    }
}

/// `classification` label on `am.bootstrap_lifecycle`.
///
/// Sealed newtype: the closed set of literals lives as `pub const`
/// associated constants, and `From<&IdpProvisionFailure>` bridges
/// the SDK failure enum whose `as_metric_label()` helper already
/// owns the variant→string mapping. No public constructor — values
/// must come from a constant or a `From` impl, so the cardinality
/// surface stays closed.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootstrapClassification(&'static str);

impl BootstrapClassification {
    /// The root that was about to be compensated is active.
    pub const ALREADY_ACTIVE: Self = Self("already_active");
    pub const FRESH: Self = Self("fresh");
    pub const IDP_TIMEOUT: Self = Self("idp_timeout");
    /// The row of the root is gone and could not be put back. The `IdP` part
    /// that this run has created may remain.
    pub const IDP_UNCONFIRMED: Self = Self("idp_unconfirmed");
    pub const IN_PROGRESS_ELSEWHERE: Self = Self("in_progress_elsewhere");
    pub const INVALID_TENANT_TYPE: Self = Self("invalid_tenant_type");
    pub const INVARIANT_VIOLATION: Self = Self("invariant_violation");
    pub const NO_ROOT_POST_DEADLINE: Self = Self("no_root_post_deadline");
    /// The root could not be claimed for a compensation.
    pub const NOT_CLAIMED: Self = Self("not_claimed");
    pub const RACE_LOSER: Self = Self("race_loser");
    pub const ROOT_ID_DRIFT: Self = Self("root_id_drift");
    pub const SERVICE_UNAVAILABLE: Self = Self("service_unavailable");
    pub const SKIPPED: Self = Self("skipped");
    pub const TIMEOUT: Self = Self("timeout");
    pub const TYPE_NOT_ALLOWED: Self = Self("type_not_allowed");
    pub const UNSUPPORTED_REQUIRED: Self = Self("unsupported_required");
    pub const DEFERRED_TO_REAPER: Self = Self("deferred_to_reaper");

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

impl From<&IdpProvisionFailure> for BootstrapClassification {
    fn from(f: &IdpProvisionFailure) -> Self {
        Self(f.as_metric_label())
    }
}

// ── am.conversion_lifecycle ─────────────────────────────────────────

/// `op` label on `am.conversion_lifecycle`.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversionOp {
    ExpirePending,
    ListInboundForParentNameLookup,
}

impl ConversionOp {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExpirePending => "expire_pending",
            Self::ListInboundForParentNameLookup => "list_inbound_for_parent_name_lookup",
        }
    }
}

/// `outcome` label on `am.conversion_lifecycle`.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversionOutcome {
    DegradedSnapshotFallback,
    PerRowFailure,
}

impl ConversionOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DegradedSnapshotFallback => "degraded_snapshot_fallback",
            Self::PerRowFailure => "per_row_failure",
        }
    }
}

// ── am.dependency_health ────────────────────────────────────────────

/// `target` label on `am.dependency_health`.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DependencyTarget {
    Idp,
    ResourceGroup,
    Gts,
    TypesRegistry,
    MetadataUpsert,
    /// The grant guard of user groups, which another gear implements.
    GrantGuard,
    /// AM's own answers to authorization about user groups. Authorization
    /// depends on them, and it cannot tell why there is none.
    UserGroupReader,
}

impl DependencyTarget {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idp => "idp",
            Self::ResourceGroup => "resource_group",
            Self::Gts => "gts",
            Self::TypesRegistry => "types_registry",
            Self::MetadataUpsert => "metadata_upsert",
            Self::GrantGuard => "grant_guard",
            Self::UserGroupReader => "user_group_reader",
        }
    }
}

/// `op` label on `am.dependency_health`.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DependencyOp {
    ProvisionTenant,
    DeprovisionTenant,
    CreateType,
    GetType,
    GetTypeSchemasByUuid,
    ListGroups,
    RegisterUserGroupType,
    RegisterUserGroupTypeRaceReread,
    UniqueViolationRace,
    GetUser,
    CascadeListGroups,
    CascadeDeleteGroup,
    CascadeCleanup,
    UserCleanupListGroups,
    UserCleanupMemberships,
    UserCleanupRemoveMembership,
    CheckMemberAddition,
    HasBlockingAssignments,
    GetDirectGroupIds,
    GetGroupState,
}

impl DependencyOp {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProvisionTenant => "provision_tenant",
            Self::DeprovisionTenant => "deprovision_tenant",
            Self::CreateType => "create_type",
            Self::GetType => "get_type",
            Self::GetTypeSchemasByUuid => "get_type_schemas_by_uuid",
            Self::ListGroups => "list_groups",
            Self::RegisterUserGroupType => "register_user_group_type",
            Self::RegisterUserGroupTypeRaceReread => "register_user_group_type_race_reread",
            Self::UniqueViolationRace => "unique_violation_race",
            Self::GetUser => "get_user",
            Self::CascadeListGroups => "cascade_list_groups",
            Self::CascadeDeleteGroup => "cascade_delete_group",
            Self::CascadeCleanup => "cascade_cleanup",
            Self::UserCleanupListGroups => "user_cleanup_list_groups",
            Self::UserCleanupMemberships => "user_cleanup_memberships",
            Self::UserCleanupRemoveMembership => "user_cleanup_remove_membership",
            Self::CheckMemberAddition => "check_member_addition",
            Self::HasBlockingAssignments => "has_blocking_assignments",
            Self::GetDirectGroupIds => "get_direct_group_ids",
            Self::GetGroupState => "get_group_state",
        }
    }
}

/// `outcome` label on `am.dependency_health`.
///
/// Sealed newtype bridging the closed set of literal outcomes
/// produced directly at call sites and the SDK failure enums
/// (`IdpProvisionFailure`, `IdpDeprovisionFailure`, `IdpUserOperationFailure`,
/// `DeprovisionUserOutcome`) that own their own
/// `as_metric_label()` mappings. The (op, outcome) tuple stays the
/// stable dimension downstream dashboards key on.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DependencyOutcome(&'static str);

impl DependencyOutcome {
    pub const SUCCESS: Self = Self("success");
    pub const ERROR: Self = Self("error");
    pub const RETRY: Self = Self("retry");
    pub const TIMEOUT: Self = Self("timeout");
    pub const ALREADY_DELETED: Self = Self("already_deleted");
    pub const ALREADY_GONE: Self = Self("already_gone");
    pub const ALREADY_PRESENT: Self = Self("already_present");
    pub const BUDGET_EXCEEDED: Self = Self("budget_exceeded");
    pub const REGISTERED_NEW: Self = Self("registered_new");
    pub const RETRIES_EXHAUSTED: Self = Self("retries_exhausted");
    /// The dependency refused what it was asked about. It does its work.
    pub const REFUSED: Self = Self("refused");
    /// The dependency said that it cannot decide.
    pub const UNAVAILABLE: Self = Self("unavailable");
    pub const PANICKED: Self = Self("panicked");
    /// An internal error, and asking again does not help: a user is in too many
    /// groups, a stored value cannot be decoded, the database refuses the
    /// statement, or the question came from inside a transaction. An outage of the
    /// database is [`Self::UNAVAILABLE`].
    pub const INCONSISTENT: Self = Self("inconsistent");

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

impl From<&IdpProvisionFailure> for DependencyOutcome {
    fn from(f: &IdpProvisionFailure) -> Self {
        Self(f.as_metric_label())
    }
}

impl From<&IdpDeprovisionFailure> for DependencyOutcome {
    fn from(f: &IdpDeprovisionFailure) -> Self {
        Self(f.as_metric_label())
    }
}

impl From<&IdpUserOperationFailure> for DependencyOutcome {
    fn from(f: &IdpUserOperationFailure) -> Self {
        Self(f.as_metric_label())
    }
}

impl From<&PointReadFailure> for DependencyOutcome {
    fn from(f: &PointReadFailure) -> Self {
        Self(f.kind())
    }
}

// ── am.hierarchy_depth_exceedance ───────────────────────────────────

/// `mode` label on `am.hierarchy_depth_exceedance`.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HierarchyDepthMode {
    Strict,
    Advisory,
}

impl HierarchyDepthMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Advisory => "advisory",
        }
    }
}

/// `outcome` label on `am.hierarchy_depth_exceedance`.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HierarchyDepthOutcome {
    Reject,
    Warn,
}

impl HierarchyDepthOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reject => "reject",
            Self::Warn => "warn",
        }
    }
}

// ── am.hierarchy_integrity_* ────────────────────────────────────────

/// `outcome` label on `am.hierarchy_integrity_runs` and
/// `am.hierarchy_integrity_repair_runs`. The set is documented as
/// fixed in [`crate::domain::metrics`].
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegrityRunOutcome {
    Completed,
    SkippedInProgress,
    Failed,
}

impl IntegrityRunOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::SkippedInProgress => "skipped_in_progress",
            Self::Failed => "failed",
        }
    }
}

/// `phase` label on `am.hierarchy_integrity_duration`.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegrityPhase {
    Check,
    Repair,
}

impl IntegrityPhase {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Repair => "repair",
        }
    }
}

/// `bucket` label on `am.hierarchy_integrity_repaired`.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegrityBucket {
    Repaired,
    Deferred,
}

impl IntegrityBucket {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Repaired => "repaired",
            Self::Deferred => "deferred",
        }
    }
}

/// `event` label on `am.integrity_lock_events`.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegrityLockEvent {
    EvictedBySweep,
}

impl IntegrityLockEvent {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EvictedBySweep => "evicted_by_sweep",
        }
    }
}

// ── am.tenant_retention ─────────────────────────────────────────────

/// `job` label on `am.tenant_retention`.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TenantRetentionJob {
    ProvisioningReaper,
    HardDelete,
    SagaCompensation,
}

impl TenantRetentionJob {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProvisioningReaper => "provisioning_reaper",
            Self::HardDelete => "hard_delete",
            Self::SagaCompensation => "saga_compensation",
        }
    }
}

/// `outcome` label on `am.tenant_retention`.
///
/// Sealed newtype: literal call-site outcomes as `pub const` plus a
/// `From<HardDeleteOutcome>` bridge whose
/// [`HardDeleteOutcome::as_metric_label`] owns the per-variant
/// mapping. Sources that compute the outcome string via local helpers
/// (e.g. saga compensation paths) construct via the appropriate
/// constant; no free-form `&str` constructor is exposed.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TenantRetentionOutcome(&'static str);

impl TenantRetentionOutcome {
    /// The tenant that was about to be compensated is active: only the
    /// answer of its activation was lost.
    pub const ALREADY_ACTIVE: Self = Self("already_active");
    pub const CLAIM_CLEAR_FAILED: Self = Self("claim_clear_failed");
    pub const COMPENSATE_FAILED: Self = Self("compensate_failed");
    pub const IDP_UNCONFIRMED: Self = Self("idp_unconfirmed");
    pub const PARK_FAILED: Self = Self("park_failed");
    pub const RETRYABLE: Self = Self("retryable");
    pub const SCAN_FAILED: Self = Self("scan_failed");
    pub const TERMINAL: Self = Self("terminal");
    pub const TERMINAL_LOST_CLAIM: Self = Self("terminal_lost_claim");
    pub const TERMINAL_MARK_FAILED: Self = Self("terminal_mark_failed");
    pub const UNKNOWN: Self = Self("unknown");
    pub const UNSUPPORTED_REQUIRED: Self = Self("unsupported_required");

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

impl From<&HardDeleteOutcome> for TenantRetentionOutcome {
    fn from(o: &HardDeleteOutcome) -> Self {
        Self(o.as_metric_label())
    }
}

// ── am.user_deletion_sweep ──────────────────────────────────────────

/// `outcome` label on `am.user_deletion_sweep`.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UserDeletionSweepOutcome {
    /// The user is gone, and everything that follows is done now.
    Finished,
    /// The user still exists, so the deletion was forgotten.
    Withdrawn,
    /// Somebody else has gone on with the deletion in the meantime, or has deleted
    /// the tenant.
    Superseded,
    /// The provider, the cleanup, a hook or the database gave no answer or was
    /// not ready. A later pass tries again.
    Undecided,
    /// An error that waiting does not help against, for example a hook that refuses
    /// for good or a provider that has no read of a single user. A later pass tries
    /// again and can meet it again. A pass that cannot read the unfinished deletions
    /// for such a reason counts once.
    Broken,
    /// The record of a finished deletion was removed.
    Expired,
}

impl UserDeletionSweepOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Finished => "finished",
            Self::Withdrawn => "withdrawn",
            Self::Superseded => "superseded",
            Self::Undecided => "undecided",
            Self::Broken => "broken",
            Self::Expired => "expired",
        }
    }
}

// ── am.user_group_deletion_sweep ────────────────────────────────────

/// `outcome` label on `am.user_group_deletion_sweep`.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UserGroupDeletionSweepOutcome {
    /// The group is gone now.
    Deleted,
    /// The group has a role and is active again.
    Blocked,
    /// Somebody else has ended the deletion in the meantime.
    Superseded,
    /// Nobody could say whether the group can go. A later pass tries again.
    Undecided,
    /// An error that waiting does not help against: the stored data contradict each
    /// other, or the database refuses a statement. A later pass tries again and can
    /// meet it again. A pass that cannot read the unfinished deletions for such a
    /// reason counts once. A panic of the grant authority is [`Self::Undecided`],
    /// because the published guard contains it.
    Broken,
}

impl UserGroupDeletionSweepOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Deleted => "deleted",
            Self::Blocked => "blocked",
            Self::Superseded => "superseded",
            Self::Undecided => "undecided",
            Self::Broken => "broken",
        }
    }
}

// ── am.user_group_orphan_checks ─────────────────────────────────────

/// `outcome` label on `am.user_group_orphan_checks`.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OrphanCheckOutcome {
    /// The provider has the user.
    Present,
    /// The provider does not have the user, and AM has no deletion of it.
    Absent,
    /// The check ended early, because a question had no answer.
    Failed,
}

impl OrphanCheckOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::Absent => "absent",
            Self::Failed => "failed",
        }
    }
}

// ── am.retirement_sweep_passes ──────────────────────────────────────

/// `outcome` label on `am.retirement_sweep_passes`.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RetirementPassOutcome {
    /// Every part has come to its end.
    Done,
    /// Another replica had the lease.
    Held,
    /// Another replica has taken the lease over during the pass.
    Lost,
    /// A part did not end in time.
    CutOff,
    /// The database did not give the lease, or a part has panicked.
    Failed,
}

impl RetirementPassOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Held => "held",
            Self::Lost => "lost",
            Self::CutOff => "cut_off",
            Self::Failed => "failed",
        }
    }
}

// ── am.serializable_retry ───────────────────────────────────────────

/// `outcome` label on `am.serializable_retry`. The repo helper emits
/// only a single terminal outcome today; further variants land
/// alongside their call sites.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SerializableRetryOutcome {
    Exhausted,
}

impl SerializableRetryOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Exhausted => "exhausted",
        }
    }
}

// ════════════════════════════════════════════════════════════════════
//  Port traits — one per subdomain
// ════════════════════════════════════════════════════════════════════
//
//  Method names mirror the family path (`am.<family>`) with the
//  dot dropped. Counter methods have no return-typed result and no
//  numeric argument; gauge methods carry the value (`i64` for counts,
//  `i64` epoch-seconds for timestamps); histogram methods carry the
//  observation (`f64`, with the unit fixed by the family — `ms` for
//  duration).

/// `am.bootstrap_lifecycle` — root-tenant bootstrap saga telemetry.
///
/// See [`crate::domain::metrics::AM_BOOTSTRAP_LIFECYCLE`] for the
/// catalog entry. `classification` is optional because ~10 of today's
/// call sites emit only `(phase, outcome)` — preserving the existing
/// shape during migration.
pub trait BootstrapMetricsPort: Send + Sync + 'static {
    fn bootstrap_lifecycle(
        &self,
        phase: BootstrapPhase,
        outcome: BootstrapOutcome,
        classification: Option<BootstrapClassification>,
    );
}

/// `am.conversion_lifecycle` — mode-conversion request transitions.
///
/// See [`crate::domain::metrics::AM_CONVERSION_LIFECYCLE`].
pub trait ConversionMetricsPort: Send + Sync + 'static {
    fn conversion_lifecycle(&self, op: ConversionOp, outcome: ConversionOutcome);
}

/// `am.dependency_health` — outbound dependency-call health
/// (`IdP` / Resource Group / Types Registry / lifecycle hooks / grant guard), the
/// races of the metadata upsert, and the answers of the user group reader to
/// authorization.
///
/// See [`crate::domain::metrics::AM_DEPENDENCY_HEALTH`]. `outcome` is
/// optional because one call site (`infra/types_registry/checker.rs`)
/// emits only `(op, target)` today — preserved by `None`.
pub trait DependencyMetricsPort: Send + Sync + 'static {
    fn dependency_health(
        &self,
        op: DependencyOp,
        target: DependencyTarget,
        outcome: Option<DependencyOutcome>,
    );
}

/// `am.hierarchy_integrity_*` — periodic integrity-check telemetry.
///
/// Covers the eight families
/// (`runs`, `repair_runs`, `duration`, `last_success`, `last_failure`,
/// `violations`, `repaired`, `integrity_lock_events`) declared in
/// [`crate::domain::metrics`]. Kept on one trait so the integrity
/// service receives a single port.
pub trait IntegrityMetricsPort: Send + Sync + 'static {
    fn hierarchy_integrity_runs(&self, outcome: IntegrityRunOutcome);
    fn hierarchy_integrity_repair_runs(&self, outcome: IntegrityRunOutcome);
    fn hierarchy_integrity_duration_ms(&self, phase: IntegrityPhase, millis: f64);
    fn hierarchy_integrity_last_success(&self, epoch_seconds: i64);
    fn hierarchy_integrity_last_failure(&self, outcome: IntegrityRunOutcome, epoch_seconds: i64);
    fn hierarchy_integrity_violations(&self, category: IntegrityCategory, count: i64);
    fn hierarchy_integrity_repaired(
        &self,
        category: IntegrityCategory,
        bucket: IntegrityBucket,
        count: i64,
    );
    fn integrity_lock_event(&self, event: IntegrityLockEvent);
}

/// `am.metadata_resolution` — tenant-metadata resolution operations.
///
/// See [`crate::domain::metrics::AM_METADATA_RESOLUTION`]. Declared
/// today with no live emitters; the trait reserves the surface so
/// the future repo-side `metadata` adapter can fill in without
/// reshaping DI.
pub trait MetadataMetricsPort: Send + Sync + 'static {}

/// Tenant-lifecycle telemetry — retention, hierarchy-depth thresholds,
/// invalid-window detection, and cross-tenant denials.
///
/// Covers four families:
/// `am.tenant_retention`, `am.retention.invalid_window`,
/// `am.hierarchy_depth_exceedance`, `am.cross_tenant_denial`.
pub trait TenantMetricsPort: Send + Sync + 'static {
    fn tenant_retention(&self, job: TenantRetentionJob, outcome: TenantRetentionOutcome);

    fn retention_invalid_window(&self);

    /// `threshold` is the configured numeric depth limit. The adapter
    /// renders it to a stable string at emit time. Cardinality is
    /// bounded by config-cardinality (one value per deployment), not
    /// per-request.
    fn hierarchy_depth_exceedance(
        &self,
        mode: HierarchyDepthMode,
        outcome: HierarchyDepthOutcome,
        threshold: u32,
    );

    /// Declared today with no live emitters; the trait reserves the
    /// surface for the AuthZ-side cross-tenant denial signal.
    fn cross_tenant_denial(&self);
}

/// `am.user_deletions`, `am.user_deletion_oldest_unfinished` and
/// `am.user_deletion_sweep`: the deletions of users that are recorded, and what
/// the sweep did with them.
pub trait UserDeletionMetricsPort: Send + Sync + 'static {
    /// How many deletions are in this phase.
    fn user_deletions(&self, phase: DeletionPhase, count: u64);

    /// How long ago the oldest deletion that is not completed began. Zero when
    /// there is none.
    fn user_deletion_oldest_unfinished(&self, age: Duration);

    /// This many deletions ended like this.
    fn user_deletion_sweep(&self, outcome: UserDeletionSweepOutcome, deletions: u64);
}

/// `am.user_group_deletions`, `am.user_group_deletion_oldest_unfinished` and
/// `am.user_group_deletion_sweep`: the deletions of user groups that are not
/// over, and what the sweep did with them.
pub trait UserGroupDeletionMetricsPort: Send + Sync + 'static {
    /// How many deletions are not over.
    fn user_group_deletions(&self, unfinished: u64);

    /// How long ago the oldest of them began. Zero when there is none.
    fn user_group_deletion_oldest_unfinished(&self, age: Duration);

    /// The sweep has tried to end a deletion.
    fn user_group_deletion_sweep(&self, outcome: UserGroupDeletionSweepOutcome);
}

/// `am.user_group_orphan_checks`: whether the members of user groups still
/// exist.
pub trait OrphanMetricsPort: Send + Sync + 'static {
    /// This many users were checked with this outcome, or one check failed.
    fn user_group_orphan_check(&self, outcome: OrphanCheckOutcome, number: u64);
}

/// `am.retirement_sweep_passes`: whether the sweep over unfinished deletions runs.
pub trait RetirementMetricsPort: Send + Sync + 'static {
    /// A pass has ended like this. One that the stop of the process has ended does
    /// not count.
    fn retirement_sweep_pass(&self, outcome: RetirementPassOutcome);
}

/// Repo-helper telemetry. Hosts `am.serializable_retry`; reserved for
/// further storage-floor metrics that are not tenant- or
/// integrity-specific.
pub trait StorageMetricsPort: Send + Sync + 'static {
    fn serializable_retry(&self, outcome: SerializableRetryOutcome);
}

// ════════════════════════════════════════════════════════════════════
//  No-op default implementation
// ════════════════════════════════════════════════════════════════════

/// No-op implementation of every port. Used:
///
/// * As the safe pre-init default before [`crate::gear`] constructs
///   the real adapter.
/// * As the in-test default for services whose unit tests do not
///   assert on metrics.
///
/// Zero-sized; `Arc<NoopMetrics>` shares cheaply.
#[domain_model]
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopMetrics;

impl BootstrapMetricsPort for NoopMetrics {
    fn bootstrap_lifecycle(
        &self,
        _phase: BootstrapPhase,
        _outcome: BootstrapOutcome,
        _classification: Option<BootstrapClassification>,
    ) {
    }
}

impl ConversionMetricsPort for NoopMetrics {
    fn conversion_lifecycle(&self, _op: ConversionOp, _outcome: ConversionOutcome) {}
}

impl DependencyMetricsPort for NoopMetrics {
    fn dependency_health(
        &self,
        _op: DependencyOp,
        _target: DependencyTarget,
        _outcome: Option<DependencyOutcome>,
    ) {
    }
}

impl IntegrityMetricsPort for NoopMetrics {
    fn hierarchy_integrity_runs(&self, _outcome: IntegrityRunOutcome) {}
    fn hierarchy_integrity_repair_runs(&self, _outcome: IntegrityRunOutcome) {}
    fn hierarchy_integrity_duration_ms(&self, _phase: IntegrityPhase, _millis: f64) {}
    fn hierarchy_integrity_last_success(&self, _epoch_seconds: i64) {}
    fn hierarchy_integrity_last_failure(&self, _outcome: IntegrityRunOutcome, _epoch_seconds: i64) {
    }
    fn hierarchy_integrity_violations(&self, _category: IntegrityCategory, _count: i64) {}
    fn hierarchy_integrity_repaired(
        &self,
        _category: IntegrityCategory,
        _bucket: IntegrityBucket,
        _count: i64,
    ) {
    }
    fn integrity_lock_event(&self, _event: IntegrityLockEvent) {}
}

impl MetadataMetricsPort for NoopMetrics {}

impl TenantMetricsPort for NoopMetrics {
    fn tenant_retention(&self, _job: TenantRetentionJob, _outcome: TenantRetentionOutcome) {}
    fn retention_invalid_window(&self) {}
    fn hierarchy_depth_exceedance(
        &self,
        _mode: HierarchyDepthMode,
        _outcome: HierarchyDepthOutcome,
        _threshold: u32,
    ) {
    }
    fn cross_tenant_denial(&self) {}
}

impl UserDeletionMetricsPort for NoopMetrics {
    fn user_deletions(&self, _phase: DeletionPhase, _count: u64) {}
    fn user_deletion_oldest_unfinished(&self, _age: Duration) {}
    fn user_deletion_sweep(&self, _outcome: UserDeletionSweepOutcome, _deletions: u64) {}
}

impl UserGroupDeletionMetricsPort for NoopMetrics {
    fn user_group_deletions(&self, _unfinished: u64) {}
    fn user_group_deletion_oldest_unfinished(&self, _age: Duration) {}
    fn user_group_deletion_sweep(&self, _outcome: UserGroupDeletionSweepOutcome) {}
}

impl OrphanMetricsPort for NoopMetrics {
    fn user_group_orphan_check(&self, _outcome: OrphanCheckOutcome, _number: u64) {}
}

impl RetirementMetricsPort for NoopMetrics {
    fn retirement_sweep_pass(&self, _outcome: RetirementPassOutcome) {}
}

impl StorageMetricsPort for NoopMetrics {
    fn serializable_retry(&self, _outcome: SerializableRetryOutcome) {}
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "metrics_tests.rs"]
mod metrics_tests;
