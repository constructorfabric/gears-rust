//! Errors of the resolver, and what becomes of the error of a plugin. A caller gets a
//! fixed text for each category: the text of a plugin or of the registry can have
//! data in it that is not for the caller.

use toolkit::plugins::{ChoosePluginError, ContainedFailure};
use toolkit_canonical_errors::{CanonicalError, resource_error};
use toolkit_macros::domain_model;

use super::ports::Outcome;

/// Error scope of the refusals of the resolver.
#[domain_model]
#[resource_error(toolkit_gts::gts_id!("cf.core.identity_resolver.request.v1~"))]
struct IdentityResolverRequest;

/// Why no plugin is selected.
#[domain_model]
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum DomainError {
    /// The gears of the process are not initialized yet, so a plugin can still
    /// come that is better than those that are there.
    #[error("the process is starting up")]
    StartingUp,

    /// The registry is not there, does not answer in time or is down.
    #[error("the types registry is not available")]
    RegistryUnavailable,

    /// The registry refused the call, or its answer cannot be used.
    #[error("the types registry gave no usable answer")]
    RegistryFailed,

    /// No plugin of the vendor runs in this process.
    #[error("no plugin of the configured vendor runs in this process")]
    PluginNotFound,

    /// The published instance of a plugin cannot be read.
    #[error("the published plugin instance '{gts_id}' cannot be read")]
    InvalidPluginInstance {
        /// The instance.
        gts_id: String,
    },

    /// The selected plugin has no client in this process.
    #[error("the selected plugin '{gts_id}' has no client in this process")]
    PluginNotBound {
        /// The instance.
        gts_id: String,
    },
}

impl DomainError {
    /// A fixed code for logs. It tells a wrong vendor, a bad instance and an
    /// outage of the registry apart.
    #[must_use]
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::StartingUp => "starting_up",
            Self::RegistryUnavailable => "registry_unavailable",
            Self::RegistryFailed => "registry_failed",
            Self::PluginNotFound => "plugin_not_found",
            Self::InvalidPluginInstance { .. } => "invalid_plugin_instance",
            Self::PluginNotBound { .. } => "plugin_not_bound",
        }
    }

    /// The error that a caller gets. A start-up, a plugin that is not there and an
    /// outage of the registry can pass, so they are `ServiceUnavailable`.
    #[must_use]
    pub fn into_canonical(self) -> CanonicalError {
        match self {
            Self::StartingUp
            | Self::RegistryUnavailable
            | Self::PluginNotFound
            | Self::PluginNotBound { .. } => CanonicalError::service_unavailable()
                .with_detail("no identity plugin is available")
                .create(),
            Self::RegistryFailed | Self::InvalidPluginInstance { .. } => {
                CanonicalError::internal("the identity resolver failed").create()
            }
        }
    }
}

impl From<ChoosePluginError> for DomainError {
    fn from(err: ChoosePluginError) -> Self {
        match err {
            ChoosePluginError::InvalidPluginInstance { gts_id, .. } => {
                Self::InvalidPluginInstance { gts_id }
            }
            ChoosePluginError::PluginNotFound { .. } => Self::PluginNotFound,
        }
    }
}

/// The error of a plugin as the caller gets it, and how the call is counted.
///
/// An outage is `ServiceUnavailable`, with the hint when to retry: the plugin says
/// `ServiceUnavailable`, or its source was too slow (`DeadlineExceeded`).
/// `InvalidArgument` stays. Everything else is `Internal`: a `NotFound` must not
/// look like "no groups", and an `Unauthenticated` not like a refused token of the
/// caller. The text is always a fixed one.
#[must_use]
pub fn normalize_plugin_error(err: &CanonicalError) -> (Outcome, CanonicalError) {
    match err {
        CanonicalError::InvalidArgument { .. } => (
            Outcome::PluginError,
            IdentityResolverRequest::invalid_argument()
                .with_constraint("the identity plugin refused the request as invalid")
                .create(),
        ),
        CanonicalError::ServiceUnavailable { .. } | CanonicalError::DeadlineExceeded { .. } => {
            let unavailable = CanonicalError::service_unavailable()
                .with_detail("the identity plugin is unavailable");
            let unavailable = match err.retry_after_seconds() {
                Some(seconds) => unavailable.with_retry_after_seconds(seconds).create(),
                None => unavailable.create(),
            };
            (Outcome::PluginUnavailable, unavailable)
        }
        _ => (
            Outcome::PluginError,
            CanonicalError::internal("the identity plugin failed").create(),
        ),
    }
}

/// As [`normalize_plugin_error`], for a plugin of the identity directory. There a
/// `PermissionDenied` and an `Unauthenticated` are answers about the viewer and stay.
/// Each says the same for a record that exists and for one that does not.
#[must_use]
pub fn normalize_directory_plugin_error(err: &CanonicalError) -> (Outcome, CanonicalError) {
    match err {
        CanonicalError::PermissionDenied { .. } => (
            Outcome::Denied,
            IdentityResolverRequest::permission_denied()
                .with_reason("IDENTITY_DIRECTORY_DENIED")
                .create(),
        ),
        CanonicalError::Unauthenticated { .. } => (
            Outcome::ViewerUnauthenticated,
            CanonicalError::unauthenticated()
                .with_reason("IDENTITY_DIRECTORY_VIEWER_UNAUTHENTICATED")
                .create(),
        ),
        _ => normalize_plugin_error(err),
    }
}

/// The error for a plugin that gave no result at all, and how the call is
/// counted. A slow plugin can be faster the next time. A panic is a defect.
#[must_use]
pub fn no_result(failure: ContainedFailure) -> (Outcome, CanonicalError) {
    match failure {
        ContainedFailure::Elapsed => (
            Outcome::PluginTimeout,
            CanonicalError::service_unavailable()
                .with_detail("the identity plugin did not answer in time")
                .create(),
        ),
        ContainedFailure::Panicked => (
            Outcome::PluginPanic,
            CanonicalError::internal("the identity plugin failed").create(),
        ),
    }
}

/// The error for an answer of a plugin that breaks the contract.
#[must_use]
pub fn invalid_answer() -> CanonicalError {
    CanonicalError::internal("the identity plugin gave an invalid answer").create()
}
