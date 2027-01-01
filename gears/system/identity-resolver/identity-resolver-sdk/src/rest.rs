//! REST projection of the contract (identity-resolver DESIGN 3.3).
//!
//! The routes are tenant-authenticated: the caller presents the bearer of the viewer
//! and nothing else. No route is marked as exposed.
//!
//! All are reads, and all are a `POST` with the ids in the body: the id of a person
//! must not get into a URL and from there into an access log.
//!
//! The generated clients and the generated registration stay private to this
//! module. The crate exports the ones of `rest_client` and `rest_server`, so
//! that nobody can reach a client whose errors carry the text of a peer, or a
//! route whose errors quote a request.

use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;

use crate::contract::IdentityResolverApi;
use crate::models::{
    GetUsersRequest, GetUsersResponse, IsUserInTenantRequest, IsUserInTenantResponse,
};

/// HTTP projection of [`IdentityResolverApi`].
#[toolkit::rest_contract(base_path = "/identity-resolver/v1", require_full_coverage)]
pub trait IdentityResolverApiRest: IdentityResolverApi {
    /// `POST /identity-resolver/v1/users/lookup`: the users in the body, as
    /// far as the viewer may see them.
    #[post("/users/lookup")]
    async fn get_users(
        &self,
        ctx: SecurityContext,
        req: GetUsersRequest,
    ) -> Result<GetUsersResponse, CanonicalError>;

    /// `POST /identity-resolver/v1/user-in-tenant/lookup`: whether the user in
    /// the body belongs to the tenant.
    #[post("/user-in-tenant/lookup")]
    async fn is_user_in_tenant(
        &self,
        ctx: SecurityContext,
        req: IsUserInTenantRequest,
    ) -> Result<IsUserInTenantResponse, CanonicalError>;
}
