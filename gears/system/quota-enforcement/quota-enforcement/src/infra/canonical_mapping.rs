//! `From<DomainError> for CanonicalError`: the boundary lift of DESIGN
//! section 3.3, "Error Model". The HTTP status is a property of the canonical
//! category; fine-grained discriminators ride as reason tokens.
//!
//! Kept out of `domain/`: the lift names GTS resource types and, later, may
//! classify backend failures with `toolkit-db` helpers the domain layer must
//! not import.

use quota_enforcement_sdk::QuotaMetadataViolation;
use toolkit_canonical_errors::{CanonicalError, resource_error};

use crate::domain::error::{DomainError, RegistryRefusal, ResourceKind};

/// A Quota, the resource a canonical error names.
#[resource_error(gts_id!("cf.core.qe.quota.v1~"))]
pub(crate) struct QuotaResource;

/// A Policy, the resource a canonical error names.
#[resource_error(gts_id!("cf.core.qe.policy.v1~"))]
pub(crate) struct PolicyResource;

/// A lease, the resource a canonical error names.
#[resource_error(gts_id!("cf.core.qe.lease.v1~"))]
pub(crate) struct LeaseResource;

/// A recorded operation, the resource a canonical error names.
#[resource_error(gts_id!("cf.core.qe.operation.v1~"))]
pub(crate) struct OperationResource;

/// Closed reason tokens of the canonical envelope.
pub mod reason {
    /// PDP denial or constraint compile failure.
    pub const AUTHZ: &str = "AUTHZ";
    /// Bootstrap has not completed.
    pub const NOT_READY: &str = "NOT_READY";
    /// A dependency is unreachable.
    pub const DEPENDENCY_UNAVAILABLE: &str = "DEPENDENCY_UNAVAILABLE";
    /// A reserved capability (`rate` Quotas in P1).
    pub const NOT_YET_IMPLEMENTED: &str = "NOT_YET_IMPLEMENTED";
    /// An engine Decision broke the closed Debit-Plan invariant set. Carried
    /// as the leading sub-token of an `Internal` detail (DESIGN section 3.3).
    pub const INVARIANT_VIOLATION: &str = "INVARIANT_VIOLATION";
}

impl From<DomainError> for CanonicalError {
    fn from(err: DomainError) -> Self {
        log_dropped_cause(&err);
        match err {
            // --- bulk envelopes: the item's own error, pointed at the item ---
            DomainError::BulkItem { index, cause } => at_item(index, Self::from(*cause)),

            // --- quota lifecycle, decided before storage (400 / 501) ---
            DomainError::CapMustBeNonNegative { .. }
            | DomainError::ThresholdsRequireBoundedCap
            | DomainError::QuotaMetadataRejected { .. }
            | DomainError::NotYetImplemented { .. } => quota_lifecycle(err),

            DomainError::InvalidPolicy {
                field,
                reason,
                detail,
            } => PolicyResource::invalid_argument()
                .with_field_violation(field, detail, reason)
                .create(),

            // --- 400 InvalidArgument ---
            DomainError::InvalidArgument { field, reason } => QuotaResource::invalid_argument()
                .with_field_violation(field, format!("invalid argument {field}: {reason}"), reason)
                .create(),
            DomainError::InvalidBatchItem { .. }
            | DomainError::BulkTooLarge { .. }
            | DomainError::BatchTimeout => batch(err),
            DomainError::InvalidSnapshot {
                index,
                field,
                reason,
            } => snapshot_violation(index, field, reason),
            DomainError::ProjectionNotRegistered { projection } => {
                QuotaResource::invalid_argument()
                    .with_field_violation(
                        "subject.type",
                        format!("subject type {projection} is not registered"),
                        "PROJECTION_NOT_REGISTERED",
                    )
                    .with_resource(projection)
                    .create()
            }
            DomainError::ReturnExceedsCharge { .. }
            | DomainError::ReturnNotApplicable
            | DomainError::MetricTypeMismatch { .. } => charge_return(err),
            DomainError::MetricNotRegistered { metric } => QuotaResource::invalid_argument()
                .with_field_violation(
                    "metric",
                    format!("metric type {metric} is not registered"),
                    "METRIC_NOT_REGISTERED",
                )
                .with_resource(metric)
                .create(),

            // --- 400 FailedPrecondition ---
            DomainError::LeaseNotActive { token } => LeaseResource::failed_precondition()
                .with_precondition_violation(
                    token.to_string(),
                    format!("lease {token} is not active"),
                    "LEASE_NOT_ACTIVE",
                )
                .create(),
            DomainError::OverCommitNotAuthorized { reserved, actual } => {
                LeaseResource::failed_precondition()
                    .with_precondition_violation(
                        "actual_amount",
                        format!("commit amount {actual} exceeds reserved amount {reserved}"),
                        "OVER_COMMIT_NOT_AUTHORIZED",
                    )
                    .create()
            }
            DomainError::CapBelowConsumed { new_cap, consumed } => {
                QuotaResource::failed_precondition()
                    .with_precondition_violation(
                        "cap",
                        format!("cap {new_cap} is below the consumed amount {consumed}"),
                        "CAP_BELOW_CONSUMED",
                    )
                    .create()
            }
            DomainError::QuotaDeactivated { id } => QuotaResource::failed_precondition()
                .with_precondition_violation(
                    id.clone(),
                    format!("quota {id} is deactivated"),
                    "QUOTA_DEACTIVATED",
                )
                .create(),
            DomainError::PeriodClosed => QuotaResource::failed_precondition()
                .with_precondition_violation(
                    "period",
                    "the target period is closed",
                    "PERIOD_CLOSED",
                )
                .create(),
            DomainError::MetricNotQuotaGated { metric } => QuotaResource::failed_precondition()
                .with_precondition_violation(
                    metric.clone(),
                    format!("metric {metric} is not quota-gated"),
                    "METRIC_NOT_QUOTA_GATED",
                )
                .create(),
            DomainError::ProjectionNotResolvable { metric } => QuotaResource::failed_precondition()
                .with_precondition_violation(
                    metric.clone(),
                    format!("metric {metric} has no served catalogue entry"),
                    DomainError::PROJECTION_NOT_RESOLVABLE,
                )
                .create(),
            DomainError::PolicyEvaluationFailed { .. } => PolicyResource::failed_precondition()
                .with_precondition_violation(
                    "policy",
                    "the active policy cannot evaluate the request",
                    "POLICY_EVALUATION_FAILED",
                )
                .create(),
            // --- engine evaluation (504 / 429 / 500) ---
            DomainError::EngineTimeout { .. }
            | DomainError::EngineCostExceeded { .. }
            | DomainError::InvariantViolation { .. }
            | DomainError::EngineFailure { .. } => engine(err),

            // --- policy lifecycle, operator surface (404 / 409 / 400) ---
            DomainError::PolicyScopeOccupied { .. }
            | DomainError::PolicyNotFound { .. }
            | DomainError::PolicyDeleted { .. }
            | DomainError::CannotDeleteSeededGlobalPolicy
            | DomainError::UnknownPolicyVersion { .. }
            | DomainError::VersionRolledBack { .. } => policy(err),

            // --- 403 PermissionDenied (no PDP detail on the wire) ---
            DomainError::PdpDenied { .. } => QuotaResource::permission_denied()
                .with_reason(reason::AUTHZ)
                .create(),

            // --- 401 / 403 as types-registry answered the caller ---
            DomainError::RegistryRefusedCaller(RegistryRefusal(refusal)) => *refusal,

            // --- 404 NotFound ---
            DomainError::NotFound { kind, id } => not_found(kind, id),

            // --- 409 AlreadyExists (a retry with the same key does not pass) ---
            DomainError::IdempotencyPayloadMismatch => OperationResource::already_exists(
                "IDEMPOTENCY_PAYLOAD_MISMATCH: idempotency key replayed with a different payload",
            )
            .with_resource("idempotency_key")
            .create(),

            // --- 409 Aborted (safe to retry) ---
            DomainError::VersionConflict { expected, actual } => PolicyResource::aborted(format!(
                "version conflict: expected {expected}, found {actual}"
            ))
            .with_reason("VERSION_CONFLICT")
            .create(),
            DomainError::LeaseContentionTimeout => {
                LeaseResource::aborted("acquisition contention timeout elapsed")
                    .with_reason("LEASE_CONTENTION_TIMEOUT")
                    .create()
            }

            // --- 429 ResourceExhausted ---
            DomainError::LeaseInflightLimitExceeded => LeaseResource::resource_exhausted(
                "active-lease cap reached for the (tenant, metric) pair",
            )
            .with_quota_violation("(tenant, metric)", "LEASE_INFLIGHT_LIMIT_EXCEEDED")
            .create(),

            // --- 503 ServiceUnavailable ---
            DomainError::NotReady { dependency } => CanonicalError::service_unavailable()
                .with_detail(format!(
                    "{}: quota enforcement is not ready ({dependency})",
                    reason::NOT_READY
                ))
                .create(),
            DomainError::PdpUnavailable(_) => CanonicalError::service_unavailable()
                .with_detail(format!(
                    "{}: authorization service unavailable",
                    reason::DEPENDENCY_UNAVAILABLE
                ))
                .create(),
            DomainError::BackendUnavailable(_) => CanonicalError::service_unavailable()
                .with_detail(format!(
                    "{}: storage backend unavailable",
                    reason::DEPENDENCY_UNAVAILABLE
                ))
                .create(),
            DomainError::TypesRegistryUnavailable(_) => CanonicalError::service_unavailable()
                .with_detail(format!(
                    "{}: types registry unavailable",
                    reason::DEPENDENCY_UNAVAILABLE
                ))
                .create(),
            DomainError::PluginNotFound { kind, .. }
            | DomainError::PluginClientNotRegistered { kind, .. }
            | DomainError::InvalidPluginInstance { kind, .. } => {
                CanonicalError::service_unavailable()
                    .with_detail(format!(
                        "{}: {kind} plugin unavailable",
                        reason::DEPENDENCY_UNAVAILABLE
                    ))
                    .create()
            }
            DomainError::ClusterUnavailable(_) => CanonicalError::service_unavailable()
                .with_detail(format!(
                    "{}: cluster unavailable",
                    reason::DEPENDENCY_UNAVAILABLE
                ))
                .create(),

            // --- 500 Internal (opaque; never carries internal detail) ---
            DomainError::SchemaVersionMismatch { .. } | DomainError::Internal(_) => {
                CanonicalError::internal("internal error").create()
            }
        }
    }
}

/// A server-side failure is answered with its category only; its cause is
/// logged here, the one place every answer passes, so it is not lost. A PDP
/// outage is not logged again: admission logs it, with the actor and the
/// action.
fn log_dropped_cause(err: &DomainError) {
    match err {
        DomainError::SchemaVersionMismatch { .. }
        | DomainError::EngineFailure { .. }
        | DomainError::Internal(_) => {
            tracing::error!(target: "qe.errors", error = %err, "internal error; the answer carries no detail");
        }
        DomainError::BackendUnavailable(_)
        | DomainError::TypesRegistryUnavailable(_)
        | DomainError::PluginNotFound { .. }
        | DomainError::PluginClientNotRegistered { .. }
        | DomainError::InvalidPluginInstance { .. }
        | DomainError::ClusterUnavailable(_) => {
            tracing::warn!(target: "qe.errors", error = %err, "a dependency failed; the answer names only the dependency");
        }
        _ => {}
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "canonical_mapping_tests.rs"]
mod canonical_mapping_tests;

/// The lifts of the quota-lifecycle rejections decided before storage.
/// `err`, the failure of the bulk envelope's item at `index`: its category is
/// kept, and `items[index]` is prefixed where that category says where it
/// failed — every field violation's field, every precondition violation's
/// subject, and the detail. An `Internal` stays opaque.
fn at_item(index: usize, mut err: CanonicalError) -> CanonicalError {
    let at = format!("items[{index}]");
    match &mut err {
        CanonicalError::InvalidArgument {
            ctx: toolkit_canonical_errors::InvalidArgument::FieldViolations { field_violations },
            ..
        } => {
            for violation in field_violations {
                violation.field = format!("{at}.{}", violation.field);
            }
        }
        CanonicalError::FailedPrecondition { ctx, .. } => {
            for violation in &mut ctx.violations {
                violation.subject = format!("{at}.{}", violation.subject);
            }
        }
        _ => {}
    }
    // An `Internal` stays opaque: it falls to the wildcard.
    match &mut err {
        CanonicalError::Cancelled { detail, .. }
        | CanonicalError::Unknown { detail, .. }
        | CanonicalError::InvalidArgument { detail, .. }
        | CanonicalError::DeadlineExceeded { detail, .. }
        | CanonicalError::NotFound { detail, .. }
        | CanonicalError::AlreadyExists { detail, .. }
        | CanonicalError::PermissionDenied { detail, .. }
        | CanonicalError::ResourceExhausted { detail, .. }
        | CanonicalError::FailedPrecondition { detail, .. }
        | CanonicalError::Aborted { detail, .. }
        | CanonicalError::OutOfRange { detail, .. }
        | CanonicalError::Unimplemented { detail, .. }
        | CanonicalError::ServiceUnavailable { detail, .. }
        | CanonicalError::DataLoss { detail, .. }
        | CanonicalError::Unauthenticated { detail, .. } => {
            *detail = format!("{at}: {detail}");
        }
        _ => {}
    }
    err
}

/// A Quota or operation `detail` leads with its `UNKNOWN_*` token.
fn not_found(kind: ResourceKind, id: String) -> CanonicalError {
    let detail = format!("{kind} {id} not found");
    match kind {
        ResourceKind::Quota => QuotaResource::not_found(format!(
            "{}: {detail}",
            crate::domain::tokens::UNKNOWN_QUOTA
        ))
        .with_resource(id)
        .create(),
        ResourceKind::Policy => PolicyResource::not_found(detail).with_resource(id).create(),
        ResourceKind::Lease => LeaseResource::not_found(detail).with_resource(id).create(),
        ResourceKind::Operation => OperationResource::not_found(format!(
            "{}: {detail}",
            crate::domain::tokens::UNKNOWN_OPERATION
        ))
        .with_resource(id)
        .create(),
    }
}

/// The lifts of the rejections of a return or a rollback.
fn charge_return(err: DomainError) -> CanonicalError {
    match err {
        DomainError::ReturnExceedsCharge {
            requested,
            remaining,
        } => OperationResource::failed_precondition()
            .with_precondition_violation(
                "amount",
                format!("return of {requested} exceeds the {remaining} that remains of the charge"),
                "RETURN_EXCEEDS_CHARGE",
            )
            .create(),
        DomainError::ReturnNotApplicable => OperationResource::failed_precondition()
            .with_precondition_violation(
                "amount",
                "no quota of the charge can take the returned amount",
                "RETURN_NOT_APPLICABLE",
            )
            .create(),
        DomainError::MetricTypeMismatch { requested, charged } => {
            OperationResource::invalid_argument()
                .with_field_violation(
                    "metric",
                    format!("metric type {requested} is not the charge's {charged}"),
                    "METRIC_TYPE_MISMATCH",
                )
                .create()
        }
        other => CanonicalError::from(other),
    }
}

const QUOTA_METADATA_REJECTED: &str = "QUOTA_METADATA_REJECTED";

fn quota_lifecycle(err: DomainError) -> CanonicalError {
    match err {
        // --- 400 InvalidArgument ---
        DomainError::CapMustBeNonNegative { cap } => QuotaResource::invalid_argument()
            .with_field_violation(
                "cap",
                format!("cap {cap} is negative; caps live in 0..=i64::MAX"),
                "CAP_MUST_BE_NON_NEGATIVE",
            )
            .create(),
        // --- 400 FailedPrecondition ---
        DomainError::ThresholdsRequireBoundedCap => QuotaResource::failed_precondition()
            .with_precondition_violation(
                "notification_thresholds",
                "notification thresholds require a bounded cap",
                "THRESHOLDS_REQUIRE_BOUNDED_CAP",
            )
            .create(),
        DomainError::QuotaMetadataRejected { violations } => {
            let field = |path: &str| format!("metadata{path}");
            let mut items = violations.into_iter();
            let first = items.next().unwrap_or_else(|| QuotaMetadataViolation {
                path: String::new(),
                reason: "does not fit the metric type".to_owned(),
            });
            items
                .fold(
                    QuotaResource::invalid_argument().with_field_violation(
                        field(&first.path),
                        first.reason,
                        QUOTA_METADATA_REJECTED,
                    ),
                    |builder, item| {
                        builder.with_field_violation(
                            field(&item.path),
                            item.reason,
                            QUOTA_METADATA_REJECTED,
                        )
                    },
                )
                .create()
        }
        // --- 501 Unimplemented ---
        // The builder has no reason slot; the token leads the detail, as the
        // 503 lifts do.
        DomainError::NotYetImplemented { feature } => QuotaResource::unimplemented(format!(
            "{}: {feature} is not yet implemented",
            reason::NOT_YET_IMPLEMENTED
        ))
        .create(),
        other => CanonicalError::from(other),
    }
}

/// A refused snapshot request, naming the subject when one is at fault. A
/// snapshot reads Quota records, so the violation is the Quota resource's.
fn snapshot_violation(
    index: Option<usize>,
    field: &'static str,
    reason: &'static str,
) -> CanonicalError {
    let at = index.map_or_else(
        || field.to_owned(),
        |index| format!("subjects[{index}].{field}"),
    );
    QuotaResource::invalid_argument()
        .with_field_violation(
            at.clone(),
            format!("invalid argument {at}: {reason}"),
            reason,
        )
        .create()
}

/// The batch debit's envelope rejections and its timeout.
fn batch(err: DomainError) -> CanonicalError {
    match err {
        // --- 400 InvalidArgument ---
        DomainError::InvalidBatchItem {
            index,
            field,
            reason,
        } => {
            let at = format!("items[{index}].{field}");
            OperationResource::invalid_argument()
                .with_field_violation(
                    at.clone(),
                    format!("invalid argument {at}: {reason}"),
                    reason,
                )
                .create()
        }
        DomainError::BulkTooLarge { items, max } => OperationResource::invalid_argument()
            .with_field_violation(
                "items",
                format!("a batch of {items} items exceeds the maximum of {max}"),
                "BULK_TOO_LARGE",
            )
            .create(),
        // --- 504 DeadlineExceeded ---
        // The builder has no reason slot; the token leads the detail.
        DomainError::BatchTimeout => OperationResource::deadline_exceeded(
            "BATCH_TIMEOUT: batch evaluation exceeded the batch timeout; nothing was written",
        )
        .create(),
        other => CanonicalError::from(other),
    }
}

/// The engine-evaluation arms (DESIGN section 3.3). The response never carries
/// what the engine said: engine detail can quote operator config or request
/// values, so it goes to the log and the wire gets the class of failure.
fn engine(err: DomainError) -> CanonicalError {
    match err {
        DomainError::EngineTimeout { engine_id } => PolicyResource::deadline_exceeded(format!(
            "engine {engine_id} exceeded its evaluation budget"
        ))
        .create(),
        DomainError::EngineCostExceeded { engine_id } => PolicyResource::resource_exhausted(
            format!("engine {engine_id} exceeded its evaluation cost limit"),
        )
        .with_quota_violation("evaluation cost", "ENGINE_COST_EXCEEDED")
        .create(),
        // The token leads the detail, as the 501 lift does; the invariant name
        // is from the closed set of four and identifies no caller data.
        DomainError::InvariantViolation { invariant, .. } => {
            CanonicalError::internal(format!("{}: {invariant}", reason::INVARIANT_VIOLATION))
                .create()
        }
        DomainError::EngineFailure { .. } => {
            CanonicalError::internal("engine evaluation failed").create()
        }
        other => CanonicalError::from(other),
    }
}

/// The policy-lifecycle arms, split out to keep `From` inside the line budget.
fn policy(err: DomainError) -> CanonicalError {
    match err {
        DomainError::PolicyScopeOccupied { scope } => {
            PolicyResource::already_exists(format!("POLICY_SCOPE_OCCUPIED: {scope:?}"))
                .with_resource(format!("{scope:?}"))
                .create()
        }
        DomainError::PolicyNotFound { policy_id } => {
            PolicyResource::not_found(format!("policy {policy_id} not found"))
                .with_resource(policy_id.to_string())
                .create()
        }
        DomainError::PolicyDeleted { policy_id } => PolicyResource::failed_precondition()
            .with_precondition_violation(
                policy_id.to_string(),
                "policy is deleted",
                "POLICY_DELETED",
            )
            .create(),
        DomainError::CannotDeleteSeededGlobalPolicy => PolicyResource::failed_precondition()
            .with_precondition_violation(
                "global",
                "global policy cannot be deleted",
                "CANNOT_DELETE_SEEDED_GLOBAL_POLICY",
            )
            .create(),
        DomainError::UnknownPolicyVersion { policy_id, version } => {
            PolicyResource::failed_precondition()
                .with_precondition_violation(
                    format!("{policy_id}@{version}"),
                    format!("unknown version {version} of policy {policy_id}"),
                    "UNKNOWN_POLICY_VERSION",
                )
                .create()
        }
        DomainError::VersionRolledBack { policy_id, version } => {
            PolicyResource::failed_precondition()
                .with_precondition_violation(
                    format!("{policy_id}@{version}"),
                    format!("version {version} of policy {policy_id} was rolled back"),
                    "VERSION_ROLLED_BACK",
                )
                .create()
        }
        other => CanonicalError::from(other),
    }
}
