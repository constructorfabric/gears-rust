//! What one viewer may see of users and groups: the records with their names.
//!
//! Records of the platform often have the id of a user in them, for example of the one
//! who made a change. [`IdentityDirectoryApi`] gives the names for such ids, by tenant
//! and id, as far as the viewer may see them. It is a contract of its own, beside
//! [`IdentityResolverApi`](crate::IdentityResolverApi): that one gives complete facts and
//! filters nothing. One contract with a mode would let a caller take the wrong one by
//! mistake.

pub mod contract;
pub mod ext;
pub mod models;

use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;

pub use contract::{
    IdentityDirectoryApi, IdentityDirectoryPluginBackend, identity_directory_api_ir,
    identity_directory_plugin_backend_ir,
};
pub use ext::IdentityDirectoryApiExt;
pub use models::{
    GetGroupsRequest, GetGroupsResponse, GetUsersRequest, GetUsersResponse, GroupInfo,
    InvalidRecord, IsUserInTenantRequest, IsUserInTenantResponse, MAX_DIRECTORY_REQUEST_BODY_BYTES,
    MAX_LOOKUP_IDS, UserInfo,
};

/// Checks that the context names somebody. The resolver and the REST clients call
/// it: what a viewer may see cannot be said of nobody.
///
/// # Errors
///
/// `Unauthenticated` for an anonymous context.
pub fn require_viewer(ctx: &SecurityContext) -> Result<(), CanonicalError> {
    if ctx.is_anonymous() {
        return Err(no_viewer());
    }
    Ok(())
}

/// The error for a call without a viewer.
pub(crate) fn no_viewer() -> CanonicalError {
    CanonicalError::unauthenticated()
        .with_reason("IDENTITY_DIRECTORY_NO_VIEWER")
        .create()
}
