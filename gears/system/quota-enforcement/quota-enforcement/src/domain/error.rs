//! Closed domain error of the gear and its lifts from dependency errors.
//!
//! Chain: `StorageError -> DomainError -> CanonicalError`. The canonical lift
//! lives in `infra::canonical_mapping`; this module stays free of transport
//! and database types.

use std::fmt;

use authz_resolver_sdk::{AccessDenial, EnforcerError};
use quota_enforcement_sdk::engine::DebitPlanInvariant;
use quota_enforcement_sdk::{
    LeaseToken, PolicyId, PolicyScope, QuotaMetadataViolation, StorageError,
};
use toolkit::plugins::ChoosePluginError;
use toolkit_macros::domain_model;

use super::tokens;

/// A refusal of a request's caller by types-registry, kept as the registry
/// answered it. Two refusals are equal when they read the same.
#[domain_model]
#[derive(Debug, Clone)]
pub struct RegistryRefusal(pub Box<toolkit_canonical_errors::CanonicalError>);

impl PartialEq for RegistryRefusal {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_string() == other.0.to_string()
    }
}

impl Eq for RegistryRefusal {}

impl fmt::Display for RegistryRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Which plugin family a binding error is about.
///
/// Singleton coordination is not a plugin family: the gear consumes the
/// platform `cluster` gear's leader election (ADR-0006).
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginKind {
    /// `QuotaEnforcementStoragePluginV1`.
    Storage,
    /// `QuotaNotificationSinkV1`.
    NotificationSink,
}

impl fmt::Display for PluginKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Storage => "storage",
            Self::NotificationSink => "notification sink",
        })
    }
}

/// A bootstrap dependency, as surfaced in the health endpoint.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dependency {
    /// The storage plugin.
    Storage,
    /// The platform `cluster` gear (sweeper leader election).
    Cluster,
    /// The PDP (`authz-resolver`).
    Pdp,
    /// The types registry.
    TypesRegistry,
    /// The metric catalogue.
    Catalog,
    /// The statically registered resolution engines and their artifacts.
    Engine,
    /// The registered notification sinks.
    NotificationSinks,
}

impl Dependency {
    /// Stable lowercase label for health codes and logs.
    #[must_use]
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::Storage => "storage",
            Self::Cluster => "cluster",
            Self::Pdp => "pdp",
            Self::TypesRegistry => "types_registry",
            Self::Catalog => "catalog",
            Self::Engine => "engine",
            Self::NotificationSinks => "notification_sinks",
        }
    }
}

impl fmt::Display for Dependency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_label())
    }
}

/// Resource family of a not-found error. Selects the GTS resource type of
/// the canonical envelope.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceKind {
    /// A Quota record.
    Quota,
    /// A Quota Resolution Policy.
    Policy,
    /// A two-phase lease.
    Lease,
    /// An operation-log record.
    Operation,
}

impl fmt::Display for ResourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Quota => "quota",
            Self::Policy => "policy",
            Self::Lease => "lease",
            Self::Operation => "operation",
        })
    }
}

/// Authoritative business-error surface of the gear.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DomainError {
    // --- admission ---
    /// The PDP denied the operation, or its constraints could not be compiled.
    #[error("permission denied{}", reason.as_deref().map(|r| format!(": {r}")).unwrap_or_default())]
    PdpDenied {
        /// Closed reason token or PDP-supplied code. Operator-facing only.
        reason: Option<String>,
    },
    /// The PDP could not be reached. Fail closed.
    #[error("authorization service unavailable: {0}")]
    PdpUnavailable(String),
    /// types-registry refused the caller of a Quota or Policy write
    /// (`Unauthenticated` or `PermissionDenied`). Answered to the client as
    /// the registry gave it.
    #[error("types registry refused the caller: {0}")]
    RegistryRefusedCaller(RegistryRefusal),
    /// A public request-shape violation, found before the PDP call.
    #[error("invalid argument {field}: {reason}")]
    InvalidArgument {
        /// The request field.
        field: &'static str,
        /// Closed `UPPER_SNAKE` reason token.
        reason: &'static str,
    },

    // --- engine evaluation (DESIGN section 3.3) ---
    /// The engine reported its wall-time budget spent. The partial Decision
    /// is discarded and no counter moves (`inst-eb-timeout`).
    #[error("engine {engine_id} exceeded its evaluation budget")]
    EngineTimeout {
        /// The engine that ran out of time.
        engine_id: String,
    },
    /// The engine spent its cost budget before finishing.
    #[error("engine {engine_id} exceeded its evaluation cost limit")]
    EngineCostExceeded {
        /// The engine that ran out of budget.
        engine_id: String,
    },
    /// A Decision broke the closed Debit-Plan invariant set; nothing was
    /// mutated (`inst-eb-violation`).
    #[error("engine {engine_id} produced a decision violating {invariant}")]
    InvariantViolation {
        /// The engine whose Decision was refused.
        engine_id: String,
        /// Which invariant, from the closed set of four.
        invariant: DebitPlanInvariant,
    },
    /// The active Policy cannot read the request's metric object or the
    /// metadata of an applicable Quota. No counter moved.
    #[error("engine {engine_id} could not evaluate the policy: {detail}")]
    PolicyEvaluationFailed {
        /// The engine that reported the type error.
        engine_id: String,
        /// What the engine reported, for the log.
        detail: String,
    },
    /// An internal failure inside the engine. The detail is for the log; the
    /// response carries an opaque `Internal`.
    #[error("engine {engine_id} failed: {detail}")]
    EngineFailure {
        /// The engine that failed.
        engine_id: String,
        /// What the engine reported.
        detail: String,
    },

    /// A policy input failed bounded validation before persistence.
    #[error("invalid policy {field}: {reason}: {detail}")]
    InvalidPolicy {
        /// Public field name.
        field: &'static str,
        /// Stable machine-readable reason.
        reason: &'static str,
        /// Safe diagnostic without the submitted configuration.
        detail: String,
    },

    // --- readiness and binding ---
    /// Bootstrap has not completed; the dependency is not usable yet.
    #[error("quota enforcement is not ready: {dependency} is not bound")]
    NotReady {
        /// The unbound dependency.
        dependency: Dependency,
    },
    /// The types registry could not answer.
    #[error("types registry unavailable: {0}")]
    TypesRegistryUnavailable(String),
    /// No plugin instance matched the configured vendor.
    #[error("no {kind} plugin instance registered for vendor {vendor}")]
    PluginNotFound {
        /// Plugin family.
        kind: PluginKind,
        /// Configured vendor.
        vendor: String,
    },
    /// A registered plugin instance did not deserialize as a plugin spec.
    #[error("invalid {kind} plugin instance {gts_id}: {reason}")]
    InvalidPluginInstance {
        /// Plugin family.
        kind: PluginKind,
        /// The instance id.
        gts_id: String,
        /// Deserialization detail.
        reason: String,
    },
    /// The instance is registered but its scoped client is not.
    #[error("{kind} plugin client for {gts_id} is not registered")]
    PluginClientNotRegistered {
        /// Plugin family.
        kind: PluginKind,
        /// The instance id.
        gts_id: String,
    },
    /// The platform `cluster` gear cannot provide the sweeper election: the
    /// `quota-enforcement` profile is unbound, its backend has no linearizable
    /// election, or the election closed.
    #[error("cluster unavailable: {0}")]
    ClusterUnavailable(String),
    /// Storage schema major differs from the contract major (I12).
    #[error("storage schema major {installed} does not match contract major {expected}")]
    SchemaVersionMismatch {
        /// Installed major.
        installed: u32,
        /// Expected major.
        expected: u32,
    },
    /// The storage backend could not be reached.
    #[error("backend unavailable: {0}")]
    BackendUnavailable(String),

    // --- lookups ---
    /// The named resource does not exist in the caller's scope.
    #[error("{kind} {id} not found")]
    NotFound {
        /// Resource family.
        kind: ResourceKind,
        /// Identifier.
        id: String,
    },

    // --- 1:1 lifts of `StorageError` ---
    /// Commit or release against a non-active lease.
    #[error("lease {token} is not active")]
    LeaseNotActive {
        /// The lease token.
        token: LeaseToken,
    },
    /// The per-`(tenant, metric)` active-lease cap is reached.
    #[error("active-lease cap reached for the (tenant, metric) pair")]
    LeaseInflightLimitExceeded,
    /// The acquisition contention timeout elapsed.
    #[error("acquisition contention timeout elapsed")]
    LeaseContentionTimeout,
    /// A batch's evaluation outlasted the batch-level timeout; nothing was
    /// written.
    #[error("batch evaluation exceeded the batch timeout")]
    BatchTimeout,

    // --- batch debit ---
    /// One batch item's field is invalid; the whole envelope is refused.
    #[error("invalid batch item {index} {field}: {reason}")]
    InvalidBatchItem {
        /// The item's position in the request.
        index: usize,
        /// The item field.
        field: &'static str,
        /// Closed `UPPER_SNAKE` reason token.
        reason: &'static str,
    },
    // --- snapshot reads ---
    /// A snapshot request is refused: its shape before the PDP, or a subject
    /// its metric does not admit after it. `index` names the subject when the
    /// refusal is about one.
    #[error("invalid snapshot {field}: {reason}")]
    InvalidSnapshot {
        /// The subject's position in the request, when one is at fault.
        index: Option<usize>,
        /// The request or subject field.
        field: &'static str,
        /// Closed `UPPER_SNAKE` reason token.
        reason: &'static str,
    },
    /// The batch has more items than the configured maximum.
    #[error("batch of {items} items exceeds the maximum of {max}")]
    BulkTooLarge {
        /// Items submitted.
        items: usize,
        /// The configured maximum.
        max: usize,
    },
    /// Commit amount exceeds the reserved amount.
    #[error("commit amount {actual} exceeds reserved amount {reserved}")]
    OverCommitNotAuthorized {
        /// Reserved at acquisition.
        reserved: u64,
        /// Requested at commit.
        actual: u64,
    },
    /// A return asks for more than remains of its charge.
    #[error("return of {requested} exceeds the {remaining} that remains of the charge")]
    ReturnExceedsCharge {
        /// The amount the return asked for.
        requested: u64,
        /// What remains of the charge.
        remaining: u64,
    },
    /// No Quota of the charge can take the returned amount.
    #[error("no quota of the charge can take the returned amount")]
    ReturnNotApplicable,
    /// A return names a metric type other than its charge's.
    #[error("metric type {requested} is not the charge's {charged}")]
    MetricTypeMismatch {
        /// The metric type the request named.
        requested: String,
        /// The metric type of the charge.
        charged: String,
    },
    /// Same idempotency scope, different payload.
    #[error("idempotency key replayed with a different payload")]
    IdempotencyPayloadMismatch,
    /// Optimistic-concurrency version mismatch.
    #[error("version conflict: expected {expected}, found {actual}")]
    VersionConflict {
        /// Expected version.
        expected: u32,
        /// Found version.
        actual: u32,
    },
    /// An active policy already occupies the exact scope.
    #[error("policy scope already occupied: {scope:?}")]
    PolicyScopeOccupied {
        /// Occupied scope.
        scope: PolicyScope,
    },
    /// The policy identifier was never created.
    #[error("policy {policy_id} not found")]
    PolicyNotFound {
        /// Missing policy identifier.
        policy_id: PolicyId,
    },
    /// The policy was soft-deleted and cannot be reactivated.
    #[error("policy {policy_id} is deleted")]
    PolicyDeleted {
        /// Deleted policy identifier.
        policy_id: PolicyId,
    },
    /// The global fallback policy cannot be deleted.
    #[error("cannot delete seeded global policy")]
    CannotDeleteSeededGlobalPolicy,
    /// The named policy version does not exist.
    #[error("unknown version {version} of policy {policy_id}")]
    UnknownPolicyVersion {
        /// The policy.
        policy_id: PolicyId,
        /// The version.
        version: u32,
    },
    /// Rollback target is terminal.
    #[error("version {version} of policy {policy_id} was rolled back")]
    VersionRolledBack {
        /// The policy.
        policy_id: PolicyId,
        /// The version.
        version: u32,
    },
    /// Cap reduction below the consumed amount.
    #[error("cap {new_cap} is below the consumed amount {consumed}")]
    CapBelowConsumed {
        /// Requested cap.
        new_cap: u64,
        /// Consumed amount.
        consumed: u64,
    },
    /// The Quota is deactivated.
    #[error("quota {id} is deactivated")]
    QuotaDeactivated {
        /// The Quota.
        id: String,
    },
    /// The target period is closed.
    #[error("the target period is closed")]
    PeriodClosed,
    /// The metric type is not registered.
    #[error("metric {metric} is not registered")]
    MetricNotRegistered {
        /// The metric type.
        metric: String,
    },
    /// The metric is not quota-gated.
    #[error("metric {metric} is not quota-gated")]
    MetricNotQuotaGated {
        /// The metric.
        metric: String,
    },
    /// The metric has no served catalogue entry: its type is not a valid
    /// metric type.
    #[error("metric {metric} has no served catalogue entry")]
    ProjectionNotResolvable {
        /// The metric type.
        metric: String,
    },
    /// The subject type is not registered.
    #[error("subject type {projection} is not registered")]
    ProjectionNotRegistered {
        /// The subject type.
        projection: String,
    },

    // --- quota lifecycle, decided before storage ---
    /// A reserved capability: the `rate` quota type in P1.
    #[error("{feature} is not yet implemented")]
    NotYetImplemented {
        /// The reserved capability.
        feature: &'static str,
    },
    /// A negative cap. Caps live in `0..=i64::MAX`; `0` and unbounded are valid.
    #[error("cap {cap} is negative")]
    CapMustBeNonNegative {
        /// The requested cap.
        cap: i64,
    },
    /// Notification thresholds on an unbounded cap: percentages of nothing.
    /// Raised by the gear's pre-check and by storage on the merged row (I14).
    #[error("notification thresholds require a bounded cap")]
    ThresholdsRequireBoundedCap,
    /// A condition of the Quota metadata does not fit the metric type;
    /// nothing was written.
    #[error("quota metadata rejected: {} violation(s)", violations.len())]
    QuotaMetadataRejected {
        /// One violation per condition that does not fit, in key order.
        violations: Vec<QuotaMetadataViolation>,
    },

    /// Last-resort opaque failure. Never carries caller-facing detail.
    #[error("internal error: {0}")]
    Internal(String),

    // --- bulk quota CRUD ---
    /// One item of a bulk envelope failed; nothing of the envelope was
    /// applied. The cause keeps its own canonical category.
    #[error("bulk item {index}: {cause}")]
    BulkItem {
        /// The item's position in the request.
        index: usize,
        /// What failed, as the single-item operation reports it.
        cause: Box<Self>,
    },
}

impl DomainError {
    /// A dependency did not answer: the same call can succeed later. A
    /// cluster failure is not one here: the election is resolved from the
    /// bound profile, so it fails on configuration.
    #[must_use]
    pub const fn is_dependency_outage(&self) -> bool {
        matches!(
            self,
            Self::PdpUnavailable(_)
                | Self::TypesRegistryUnavailable(_)
                | Self::BackendUnavailable(_)
        )
    }

    /// Closed reason token when the PDP permit carried no usable constraints.
    pub const CONSTRAINT_COMPILE_FAILED: &'static str = "CONSTRAINT_COMPILE_FAILED";
    /// Closed reason token when the PDP permitted a scope that matches nothing.
    pub const SCOPE_MATCHES_NOTHING: &str = "SCOPE_MATCHES_NOTHING";
    /// Closed reason token when a metric has no served catalogue entry.
    pub const PROJECTION_NOT_RESOLVABLE: &'static str = "PROJECTION_NOT_RESOLVABLE";
    /// Closed reason token when storage caught a subject outside the scope.
    pub const SUBJECT_OUT_OF_SCOPE: &'static str = "SUBJECT_OUT_OF_SCOPE";

    /// Lift a plugin-selection failure for one plugin family.
    #[must_use]
    pub fn plugin_selection(kind: PluginKind, err: ChoosePluginError) -> Self {
        match err {
            ChoosePluginError::InvalidPluginInstance { gts_id, reason } => {
                Self::InvalidPluginInstance {
                    kind,
                    gts_id,
                    reason,
                }
            }
            ChoosePluginError::PluginNotFound { vendor, .. } => {
                Self::PluginNotFound { kind, vendor }
            }
        }
    }
}

impl DomainError {
    /// Fail-closed lift of the PEP outcome: a denial and a compile failure are
    /// both denials; only a transport failure is an availability error; an
    /// unknown outcome class is an internal failure.
    ///
    /// A named constructor rather than `From`: the domain error is `Clone + Eq`
    /// and crosses the layer boundary as a value, so the transport cause is
    /// kept as text here and logged in full at the admission site.
    #[must_use]
    pub fn from_enforcer(err: EnforcerError) -> Self {
        match err {
            EnforcerError::AccessDenied(AccessDenial::Pdp { reason }) => Self::PdpDenied {
                reason: reason.map(|r| r.error_code),
            },
            EnforcerError::AccessDenied(AccessDenial::ScopeMatchesNothing) => Self::PdpDenied {
                reason: Some(Self::SCOPE_MATCHES_NOTHING.to_owned()),
            },
            // A PEP-local reason this gear has no closed token for yet: still
            // a denial, and it carries no PDP reason to report.
            EnforcerError::AccessDenied(_) => Self::PdpDenied { reason: None },
            EnforcerError::CompileFailed(_) => Self::PdpDenied {
                reason: Some(Self::CONSTRAINT_COMPILE_FAILED.to_owned()),
            },
            EnforcerError::EvaluationFailed(cause) => Self::PdpUnavailable(cause.to_string()),
            // The cause is logged here; the domain error carries only a
            // generic message.
            unknown => {
                tracing::error!(error = %unknown, "authz failed with an unknown outcome");
                Self::Internal("authorization failed with an unknown outcome".to_owned())
            }
        }
    }
}

/// 1:1 lift of the storage contract errors (DESIGN section 3.3).
// @cpt-algo:cpt-cf-quota-enforcement-algo-evaluation-pipeline:p1
impl From<StorageError> for DomainError {
    fn from(err: StorageError) -> Self {
        match err {
            StorageError::LeaseNotFound { token } => Self::NotFound {
                kind: ResourceKind::Lease,
                id: token.to_string(),
            },
            StorageError::LeaseNotActive { token } => Self::LeaseNotActive { token },
            StorageError::LeaseInflightLimitExceeded => Self::LeaseInflightLimitExceeded,
            StorageError::LeaseContentionTimeout => Self::LeaseContentionTimeout,
            StorageError::BatchTimeout => Self::BatchTimeout,
            StorageError::OverCommitNotAuthorized { reserved, actual } => {
                Self::OverCommitNotAuthorized { reserved, actual }
            }
            StorageError::ReturnExceedsCharge {
                requested,
                remaining,
            } => Self::ReturnExceedsCharge {
                requested,
                remaining,
            },
            StorageError::ReturnNotApplicable => Self::ReturnNotApplicable,
            StorageError::MetricTypeMismatch { requested, charged } => {
                Self::MetricTypeMismatch { requested, charged }
            }
            StorageError::IdempotencyPayloadMismatch => Self::IdempotencyPayloadMismatch,
            StorageError::VersionConflict { expected, actual } => {
                Self::VersionConflict { expected, actual }
            }
            StorageError::PolicyScopeOccupied { scope } => Self::PolicyScopeOccupied { scope },
            StorageError::PolicyNotFound { policy_id } => Self::PolicyNotFound { policy_id },
            StorageError::PolicyDeleted { policy_id } => Self::PolicyDeleted { policy_id },
            StorageError::CannotDeleteSeededGlobalPolicy => Self::CannotDeleteSeededGlobalPolicy,
            StorageError::UnknownPolicyVersion { policy_id, version } => {
                Self::UnknownPolicyVersion { policy_id, version }
            }
            StorageError::VersionRolledBack { policy_id, version } => {
                Self::VersionRolledBack { policy_id, version }
            }
            StorageError::CapBelowConsumed { new_cap, consumed } => {
                Self::CapBelowConsumed { new_cap, consumed }
            }
            StorageError::ThresholdsRequireBoundedCap => Self::ThresholdsRequireBoundedCap,
            StorageError::QuotaNotFound { id } => Self::NotFound {
                kind: ResourceKind::Quota,
                id: id.to_string(),
            },
            StorageError::QuotaDeactivated { id } => Self::QuotaDeactivated { id: id.to_string() },
            // Keep missing, non-mutating, and unauthorized operations indistinguishable.
            StorageError::OperationNotFound { key } => Self::NotFound {
                kind: ResourceKind::Operation,
                id: key,
            },
            StorageError::PeriodClosed => Self::PeriodClosed,
            StorageError::MetricNotRegistered { metric } => Self::MetricNotRegistered { metric },
            StorageError::MetricNotQuotaGated { metric } => Self::MetricNotQuotaGated { metric },
            StorageError::ProjectionNotRegistered { projection } => {
                Self::ProjectionNotRegistered { projection }
            }
            // Storage-layer defense in depth caught what the PDP should have.
            StorageError::SubjectOutOfScope => Self::PdpDenied {
                reason: Some(Self::SUBJECT_OUT_OF_SCOPE.to_owned()),
            },
            StorageError::InvalidCursor => Self::InvalidArgument {
                field: "cursor",
                reason: tokens::CURSOR_INVALID,
            },
            // The transaction has already rolled back this evaluation failure.
            // @cpt-begin:cpt-cf-quota-enforcement-algo-evaluation-pipeline:p1:inst-pipe-fail
            StorageError::EvaluationFailed { engine_id, failure } => {
                super::engines::lift_evaluation(&engine_id, failure)
            }
            // @cpt-end:cpt-cf-quota-enforcement-algo-evaluation-pipeline:p1:inst-pipe-fail
            // Reaching this lift means the preparation retry budget was exhausted.
            StorageError::PreparationRequired { policy_id, version } => Self::Internal(format!(
                "artifact for policy {policy_id} version {version} was never prepared"
            )),
            StorageError::Unavailable(detail) => Self::BackendUnavailable(detail),
            // A post-bootstrap mismatch violates the storage contract.
            StorageError::SchemaVersionMismatch {
                installed,
                expected,
            } => Self::Internal(format!(
                "storage reported schema major {installed} (expected {expected}) after bootstrap"
            )),
            StorageError::Internal(detail) => Self::Internal(detail),
            StorageError::BulkItem { index, cause } => Self::from(*cause).at_item(index),
        }
    }
}

impl DomainError {
    /// `self` as the failure of the bulk envelope's item at `index`.
    #[must_use]
    pub fn at_item(self, index: usize) -> Self {
        Self::BulkItem {
            index,
            cause: Box::new(self),
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "error_tests.rs"]
mod error_tests;
