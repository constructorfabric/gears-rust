//! Canonical failures at the commercial provider boundary.
use crate::{authz::AuthzError, infra::storage::RepoError};
use bss_pricing_sdk::acceptance::CommercialReason;
use toolkit_canonical_errors::CanonicalError;

#[toolkit_canonical_errors::resource_error(gts_id!("cf.bss.pricing.acceptance.v1~"))]
struct AcceptanceResource;

/// Named missing dependencies are configuration errors, never commercial refusals.
#[derive(Debug, thiserror::Error)]
#[error("unconfigured dependency: {dependency}")]
pub struct UnconfiguredDependency {
    /// Required provider contract.
    pub dependency: &'static str,
}
impl From<UnconfiguredDependency> for CanonicalError {
    fn from(error: UnconfiguredDependency) -> Self {
        AcceptanceResource::failed_precondition()
            .with_precondition_violation(
                error.dependency,
                format!("unconfigured dependency: {}", error.dependency),
                "UNCONFIGURED_DEPENDENCY",
            )
            .create()
    }
}

pub(super) fn authorization(error: AuthzError) -> CanonicalError {
    match error {
        AuthzError::Denied(attempt) => AcceptanceResource::permission_denied()
            .with_reason(attempt.reason)
            .create(),
        AuthzError::Unavailable(reason) => {
            tracing::warn!(%reason, "commercial authorization unavailable");
            CanonicalError::service_unavailable()
                .with_detail("AuthZResolverApi: authorization unavailable")
                .create()
        }
        // Logged where it was classified; the detail stays off the wire.
        AuthzError::Internal(detail) => CanonicalError::internal(detail).create(),
    }
}

pub(super) fn storage(error: RepoError) -> CanonicalError {
    match error {
        RepoError::Conflict { code } => {
            AcceptanceResource::aborted(code).with_reason(code).create()
        }
        RepoError::CorruptRow(reason) => {
            tracing::error!(%reason, "invalid stored commercial receipt");
            CanonicalError::internal("invalid stored commercial receipt").create()
        }
        error => {
            tracing::warn!(%error, "commercial storage unavailable");
            CanonicalError::service_unavailable()
                .with_detail("PricingStorage: receipt storage unavailable")
                .create()
        }
    }
}

/// A purchase assessment's failure to read the stored catalog (D-568): it reads no receipt, so
/// its faults name the catalog. Exhausted contention is the plan read's retryable conflict.
pub(super) fn catalog_storage(error: RepoError) -> CanonicalError {
    match error {
        RepoError::Conflict { code } => crate::infra::pricing_reads::plan_conflict(code),
        RepoError::CorruptRow(reason) => {
            tracing::error!(%reason, "invalid stored catalog row read by a purchase assessment");
            CanonicalError::internal("invalid stored catalog row").create()
        }
        error => {
            tracing::warn!(%error, "pricing catalog storage unavailable to a purchase assessment");
            CanonicalError::service_unavailable()
                .with_detail("PricingStorage: catalog storage unavailable")
                .create()
        }
    }
}

/// The commercial reason on a canonical error: [`CommercialReason::as_str`](bss_pricing_sdk::acceptance::CommercialReason::as_str).
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn commercial_reason(error: &CanonicalError) -> Option<String> {
    use toolkit_canonical_errors::context::InvalidArgument;
    match error {
        CanonicalError::Aborted { ctx, .. } => Some(ctx.reason.clone()),
        CanonicalError::PermissionDenied { ctx, .. } => Some(ctx.reason.clone()),
        CanonicalError::NotFound { detail, .. } => Some(detail.clone()),
        CanonicalError::InvalidArgument { ctx, .. } => match ctx {
            InvalidArgument::FieldViolations { field_violations } => field_violations
                .first()
                .map(|violation| violation.reason.clone()),
            InvalidArgument::Constraint { constraint } => Some(constraint.clone()),
            InvalidArgument::Format { format } => Some(format.clone()),
        },
        _ => None,
    }
}

/// A usage type that usage rating cannot rate yet (D-574): the refusal of a term outside the
/// new-sale profile, whose description says which SKU and meter.
pub(super) fn unsupported_meter(why: String) -> CanonicalError {
    AcceptanceResource::invalid_argument()
        .with_field_violation(
            "commercial_terms",
            why,
            CommercialReason::UnsupportedTerms.as_str(),
        )
        .create()
}

/// Keep definite Products refusals; transient contention and outages are unavailable.
pub(super) fn products(error: CanonicalError) -> CanonicalError {
    if crate::infra::reference_work::definite_refusal(&error) {
        error
    } else {
        crate::api::rest::authoring::support::registry_unavailable(&error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_authorization_outage_does_not_echo_the_resolver_text() {
        let error = authorization(crate::authz::AuthzError::Unavailable(
            "secret policy text".into(),
        ));
        assert_eq!(error.status_code(), 503);
        let body =
            serde_json::to_string(&toolkit_canonical_errors::Problem::from_error(&error).unwrap())
                .unwrap();
        assert!(!body.contains("secret policy text"), "{body}");
        assert!(body.contains("authorization unavailable"), "{body}");
    }
}
