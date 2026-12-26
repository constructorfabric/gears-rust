//! REST projections of both contracts (identity-resolver DESIGN 3.3).
//!
//! The routes of [`IdentityResolverApi`] are platform-authenticated: the caller
//! presents the `X-ToolKit-Internal-Token` of its process and nothing else. Those of
//! [`IdentityDirectoryApi`] are tenant-authenticated: the bearer of the viewer and
//! nothing else. No route is marked as exposed.
//!
//! All are reads, and all are a `POST` with the ids in the body: the id of a person
//! must not get into a URL and from there into an access log.
//!
//! The generated clients and the generated registration stay private to this
//! module. The crate exports the ones of `rest_client` and `rest_server`, so
//! that nobody can reach a client whose errors carry the text of a peer, or a
//! route whose errors quote a request.

use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{PlatformSecurityContext, SecurityContext};

use crate::contract::IdentityResolverApi;
use crate::directory::{
    GetGroupsRequest, GetGroupsResponse, GetUsersRequest, GetUsersResponse, IdentityDirectoryApi,
    IsUserInTenantRequest, IsUserInTenantResponse,
};
use crate::models::{
    GetDirectGroupIdsRequest, GetDirectGroupIdsResponse, GetGroupStateRequest,
    GetGroupStateResponse,
};

/// HTTP projection of [`IdentityResolverApi`].
#[toolkit::rest_contract(base_path = "/identity-resolver/v1", require_full_coverage)]
pub trait IdentityResolverApiRest: IdentityResolverApi {
    /// `POST /identity-resolver/v1/direct-groups/lookup`: the groups of the user
    /// in the body.
    #[post("/direct-groups/lookup")]
    async fn get_direct_group_ids(
        &self,
        ctx: PlatformSecurityContext,
        req: GetDirectGroupIdsRequest,
    ) -> Result<GetDirectGroupIdsResponse, CanonicalError>;

    /// `POST /identity-resolver/v1/group-state/lookup`: the state of the group in the
    /// body.
    #[post("/group-state/lookup")]
    async fn get_group_state(
        &self,
        ctx: PlatformSecurityContext,
        req: GetGroupStateRequest,
    ) -> Result<GetGroupStateResponse, CanonicalError>;
}

/// HTTP projection of [`IdentityDirectoryApi`].
#[toolkit::rest_contract(base_path = "/identity-resolver/v1/directory", require_full_coverage)]
pub trait IdentityDirectoryApiRest: IdentityDirectoryApi {
    /// `POST /identity-resolver/v1/directory/users/lookup`: the users in the body, as
    /// far as the viewer may see them.
    #[post("/users/lookup")]
    async fn get_users(
        &self,
        ctx: SecurityContext,
        req: GetUsersRequest,
    ) -> Result<GetUsersResponse, CanonicalError>;

    /// `POST /identity-resolver/v1/directory/groups/lookup`: the groups in the body, as
    /// far as the viewer may see them.
    #[post("/groups/lookup")]
    async fn get_groups(
        &self,
        ctx: SecurityContext,
        req: GetGroupsRequest,
    ) -> Result<GetGroupsResponse, CanonicalError>;

    /// `POST /identity-resolver/v1/directory/user-in-tenant/lookup`: whether the user in
    /// the body belongs to the tenant.
    #[post("/user-in-tenant/lookup")]
    async fn is_user_in_tenant(
        &self,
        ctx: SecurityContext,
        req: IsUserInTenantRequest,
    ) -> Result<IsUserInTenantResponse, CanonicalError>;
}
