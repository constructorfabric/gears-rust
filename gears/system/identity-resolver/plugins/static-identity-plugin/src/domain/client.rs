//! Both plugin contracts over the [`Service`].

use async_trait::async_trait;
use identity_resolver_sdk::{
    GetDirectGroupIdsRequest, GetDirectGroupIdsResponse, GetGroupStateRequest,
    GetGroupStateResponse, GetGroupsRequest, GetGroupsResponse, GetUsersRequest, GetUsersResponse,
    IdentityDirectoryPluginBackend, IdentityResolverPluginBackend, IsUserInTenantRequest,
    IsUserInTenantResponse,
};
use toolkit_canonical_errors::{CanonicalError, resource_error};
use toolkit_macros::domain_model;
use toolkit_security::{PlatformSecurityContext, SecurityContext};

use super::service::Service;

/// Error scope of a viewer who may not use an operation.
#[domain_model]
#[resource_error(toolkit_gts::gts_id!("cf.builtin.static_identity.directory.v1~"))]
struct StaticDirectory;

/// Says nothing about the user or the group that somebody asked for.
fn denied() -> CanonicalError {
    StaticDirectory::permission_denied()
        .with_reason("NOT_ALLOWED_IN_THIS_TENANT")
        .create()
}

#[async_trait]
impl IdentityResolverPluginBackend for Service {
    async fn get_direct_group_ids(
        &self,
        _ctx: PlatformSecurityContext,
        req: GetDirectGroupIdsRequest,
    ) -> Result<GetDirectGroupIdsResponse, CanonicalError> {
        let answer = GetDirectGroupIdsResponse::new(self.groups_of(&req.user));
        match answer.check() {
            Ok(()) => Ok(answer),
            Err(_) => Err(CanonicalError::internal("the user has too many groups").create()),
        }
    }

    async fn get_group_state(
        &self,
        _ctx: PlatformSecurityContext,
        req: GetGroupStateRequest,
    ) -> Result<GetGroupStateResponse, CanonicalError> {
        Ok(self.state_of(req.tenant_id, req.group_id))
    }
}

#[async_trait]
impl IdentityDirectoryPluginBackend for Service {
    async fn get_users(
        &self,
        ctx: SecurityContext,
        req: GetUsersRequest,
    ) -> Result<GetUsersResponse, CanonicalError> {
        if !Self::may_look_up(&ctx, req.tenant_id) {
            return Err(denied());
        }
        let found = self.users(&ctx, req.tenant_id, req.user_ids);
        Ok(GetUsersResponse::new(found))
    }

    async fn get_groups(
        &self,
        ctx: SecurityContext,
        req: GetGroupsRequest,
    ) -> Result<GetGroupsResponse, CanonicalError> {
        if !Self::may_look_up(&ctx, req.tenant_id) {
            return Err(denied());
        }
        let found = self.groups(&ctx, req.tenant_id, req.group_ids);
        Ok(GetGroupsResponse::new(found))
    }

    async fn is_user_in_tenant(
        &self,
        ctx: SecurityContext,
        req: IsUserInTenantRequest,
    ) -> Result<IsUserInTenantResponse, CanonicalError> {
        // Before the user is looked up: the refusal must not depend on the answer.
        if !self.may_verify(&ctx, req.user.tenant_id) {
            return Err(denied());
        }
        Ok(IsUserInTenantResponse::new(self.is_user(&req.user)))
    }
}
