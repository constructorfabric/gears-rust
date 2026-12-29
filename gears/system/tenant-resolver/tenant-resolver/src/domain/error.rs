//! Resolver errors and [`normalize_backend_error`]: fixed messages per
//! category. Plugin and registry text never reaches a caller or a log line.

use tenant_resolver_sdk::error::not_found_tenant_id;
use tenant_resolver_sdk::tenant_not_found;
use toolkit_canonical_errors::{CanonicalError, resource_error};
use toolkit_macros::domain_model;

/// Error scope of the resolver's own refusals.
#[domain_model]
#[resource_error(toolkit_gts::gts_id!("cf.core.am.tenant.v1~"))]
pub(crate) struct TenantRequest;

/// Plugin selection failures.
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

    #[error("internal error: {0}")]
    Internal(String),
}

impl DomainError {
    /// A fixed code for logs: tells a vendor typo, a bad plugin instance and a
    /// registry outage apart without the variant's text (registry and parser
    /// text can carry content-derived values).
    #[must_use]
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::TypesRegistryUnavailable(_) => "registry_unavailable",
            Self::PluginNotFound { .. } => "plugin_not_found",
            Self::InvalidPluginInstance { .. } => "invalid_plugin_instance",
            Self::PluginUnavailable { .. } => "plugin_unavailable",
            Self::Internal(_) => "internal",
        }
    }

    /// The canonical form: a fixed message per category. A missing or
    /// unavailable plugin and a registry outage are retryable (`503`).
    #[must_use]
    pub fn into_canonical(self) -> CanonicalError {
        match self {
            Self::TypesRegistryUnavailable(_)
            | Self::PluginNotFound { .. }
            | Self::PluginUnavailable { .. } => CanonicalError::service_unavailable()
                .with_detail("no tenant resolver plugin is available")
                .create(),
            Self::InvalidPluginInstance { .. } | Self::Internal(_) => {
                CanonicalError::internal("the tenant resolver failed").create()
            }
        }
    }
}

/// The answer to a caller for a plugin's error: the documented categories with
/// fixed messages, everything else `Internal`.
///
/// - a tenant `NotFound` stays a tenant `NotFound` of the same id;
/// - `InvalidArgument` keeps its category (the resolver validated the request
///   before the call, so this is the plugin refusing it);
/// - `ServiceUnavailable` keeps its retry hint;
/// - `PermissionDenied` (reserved for a plugin that refuses a caller) keeps its
///   category with a fixed reason;
/// - anything else, including a `NotFound` of another resource and a plugin's
///   `DeadlineExceeded` (`504` is the call's own deadline, the consumer's or
///   the host's), is `Internal` (tenant-resolver DESIGN §3.3).
#[must_use]
pub fn normalize_backend_error(err: &CanonicalError) -> CanonicalError {
    if let Some(id) = not_found_tenant_id(err) {
        return tenant_not_found(id);
    }
    match err {
        CanonicalError::InvalidArgument { .. } => TenantRequest::invalid_argument()
            .with_constraint("the tenant resolver plugin refused the request as invalid")
            .create(),
        CanonicalError::ServiceUnavailable { .. } => {
            let mut unavailable = CanonicalError::service_unavailable()
                .with_detail("the tenant resolver plugin is unavailable");
            if let Some(seconds) = err.retry_after_seconds() {
                unavailable = unavailable.with_retry_after_seconds(seconds);
            }
            unavailable.create()
        }
        CanonicalError::PermissionDenied { .. } => TenantRequest::permission_denied()
            .with_reason("TENANT_RESOLVER_CALL_DENIED")
            .create(),
        _ => CanonicalError::internal("the tenant resolver plugin failed").create(),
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

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "error_tests.rs"]
mod error_tests;
