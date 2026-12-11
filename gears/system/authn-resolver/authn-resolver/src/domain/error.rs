//! Domain errors for the `AuthN` resolver and their canonical form.
//!
//! What crosses the contract is a `CanonicalError` built here or by
//! [`normalize_backend_error`]: a fixed message per category, never a plugin's
//! or the registry's text (which may echo a credential or the `IdP`'s answer).

use toolkit_canonical_errors::{CanonicalError, resource_error};
use toolkit_macros::domain_model;

/// Error scope of the resolver's own refusals.
#[resource_error(toolkit_gts::gts_id!("cf.core.authn_resolver.request.v1~"))]
pub(crate) struct AuthNRequest;

/// Plugin selection and request validation failures.
#[domain_model]
#[derive(thiserror::Error, Debug)]
pub enum DomainError {
    #[error("types registry is not available: {0}")]
    TypesRegistryUnavailable(String),

    #[error("no plugin instances found for vendor '{vendor}'")]
    PluginNotFound { vendor: String },

    #[error("invalid plugin instance content for '{gts_id}': {reason}")]
    InvalidPluginInstance { gts_id: String, reason: String },

    #[error("plugin not available for '{gts_id}': {reason}")]
    PluginUnavailable { gts_id: String, reason: String },

    /// A required request field is empty. Names the field, never its value.
    #[error("{field} must not be empty")]
    EmptyField { field: &'static str },

    /// A request field breaks its syntax. Names the field and the rule, never
    /// its value.
    #[error("{field} {rule}")]
    MalformedField {
        field: &'static str,
        rule: &'static str,
    },

    #[error("internal error: {0}")]
    Internal(String),
}

impl DomainError {
    /// The canonical form: a fixed message per category. A missing or
    /// unavailable plugin and a registry outage are retryable (`503`).
    #[must_use]
    pub fn into_canonical(self) -> CanonicalError {
        match self {
            Self::TypesRegistryUnavailable(_)
            | Self::PluginNotFound { .. }
            | Self::PluginUnavailable { .. } => CanonicalError::service_unavailable()
                .with_detail("no AuthN plugin is available")
                .create(),
            Self::EmptyField { field } => AuthNRequest::invalid_argument()
                .with_field_violation(field, "must not be empty", "EMPTY")
                .create(),
            Self::MalformedField { field, rule } => AuthNRequest::invalid_argument()
                .with_field_violation(field, rule, "MALFORMED")
                .create(),
            Self::InvalidPluginInstance { .. } | Self::Internal(_) => {
                CanonicalError::internal("the AuthN resolver failed").create()
            }
        }
    }
}

/// A backend (plugin) error in the form the resolver returns and logs.
///
/// The documented categories pass with a fixed message and their retry hint;
/// a backend `DeadlineExceeded` becomes `ServiceUnavailable` (`504` is the
/// consumer's own transport deadline); anything else — notably
/// `Unauthenticated`, which would break the `401` invariant — becomes `Internal`.
#[must_use]
pub fn normalize_backend_error(err: &CanonicalError) -> CanonicalError {
    match err {
        CanonicalError::InvalidArgument { .. } => AuthNRequest::invalid_argument()
            .with_constraint("the AuthN plugin refused the request as invalid")
            .create(),
        CanonicalError::Unimplemented { .. } => {
            AuthNRequest::unimplemented("the AuthN plugin does not support this operation").create()
        }
        CanonicalError::ServiceUnavailable { .. } | CanonicalError::DeadlineExceeded { .. } => {
            let mut unavailable = CanonicalError::service_unavailable()
                .with_detail("the AuthN plugin is unavailable");
            if let Some(seconds) = err.retry_after_seconds() {
                unavailable = unavailable.with_retry_after_seconds(seconds);
            }
            unavailable.create()
        }
        _ => CanonicalError::internal("the AuthN plugin failed").create(),
    }
}

// TODO(DE1302): `DomainError::Internal` only carries a String, so the From
// impls below drop the source error. Extend the variant to hold a boxed
// source (or introduce typed variants) so `.source()` returns the original
// error, then remove this allow.
#[allow(unknown_lints, de1302_error_from_to_string)]
mod error_froms {
    use super::DomainError;

    impl From<toolkit_canonical_errors::CanonicalError> for DomainError {
        fn from(e: toolkit_canonical_errors::CanonicalError) -> Self {
            Self::Internal(e.diagnostic().map_or_else(|| e.to_string(), str::to_owned))
        }
    }

    impl From<toolkit::client_hub::ClientHubError> for DomainError {
        fn from(e: toolkit::client_hub::ClientHubError) -> Self {
            Self::Internal(e.to_string())
        }
    }

    impl From<serde_json::Error> for DomainError {
        fn from(e: serde_json::Error) -> Self {
            Self::Internal(e.to_string())
        }
    }
}

impl From<toolkit::plugins::ChoosePluginError> for DomainError {
    fn from(e: toolkit::plugins::ChoosePluginError) -> Self {
        match e {
            toolkit::plugins::ChoosePluginError::InvalidPluginInstance { gts_id, reason } => {
                Self::InvalidPluginInstance { gts_id, reason }
            }
            toolkit::plugins::ChoosePluginError::PluginNotFound { vendor, .. } => {
                Self::PluginNotFound { vendor }
            }
        }
    }
}
