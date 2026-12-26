//! The errors of the plugins.

use toolkit_canonical_errors::CanonicalError;

use crate::domain::error::DomainError;
use crate::infra::sdk_error_mapping::TenantResource;

/// The error of a question for complete facts.
///
/// An outage, a read that took too long and a grant mode that is not settled are
/// `ServiceUnavailable`: they end without a change of the code or of the data.
/// Everything else is `Internal`, also what would be a refusal elsewhere. A
/// `NotFound`, for example, could look like an answer about a group. The reason is
/// in the log of the reader, and the caller gets a fixed text.
pub(super) fn to_canonical(err: DomainError) -> CanonicalError {
    match err {
        DomainError::ServiceUnavailable { .. } => err.into(),
        _ => CanonicalError::internal("the user groups could not be read").create(),
    }
}

/// The error of a question of a viewer. [`DirectoryService`] says which one stands for
/// what: a refusal is always `CrossTenantDenied`, and only the types registry refuses a
/// credential. Everything that is neither a refusal nor an outage is `Internal` with a
/// fixed text, and the reason is in the log of the service.
///
/// The general mapping of AM is not used for the first two. It counts each refusal in
/// `am_cross_tenant_denial_total`, which can raise a security alert, and here a viewer
/// without a right is normal use. And it writes a second line about an outage of the
/// identity provider.
///
/// [`DirectoryService`]: crate::domain::directory::service::DirectoryService
pub(super) fn to_canonical_for_viewer(err: DomainError) -> CanonicalError {
    match err {
        DomainError::CrossTenantDenied { .. } => TenantResource::permission_denied()
            .with_reason("VIEWER_NOT_ALLOWED")
            .create(),
        DomainError::IdpUnavailable { .. } => CanonicalError::service_unavailable()
            .with_detail("the identity provider did not answer")
            .create(),
        DomainError::ServiceUnavailable { .. } => err.into(),
        DomainError::RegistryRefusedCaller(CanonicalError::Unauthenticated { .. }) => {
            CanonicalError::unauthenticated()
                .with_reason("VIEWER_CREDENTIAL_NOT_ACCEPTED")
                .create()
        }
        _ => CanonicalError::internal("the users or groups could not be read").create(),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "error_map_tests.rs"]
mod error_map_tests;
