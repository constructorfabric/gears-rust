//! The plugin contract over the [`Service`].

use async_trait::async_trait;
use identity_resolver_sdk::{
    GetUsersRequest, GetUsersResponse, IdentityResolverPluginBackend, IsUserInTenantRequest,
    IsUserInTenantResponse, UserRef,
};
use toolkit_canonical_errors::{CanonicalError, resource_error};
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;

use super::service::Service;

/// Error scope of a viewer who may not use an operation.
#[domain_model]
#[resource_error(toolkit_gts::gts_id!("cf.builtin.static_identity.request.v1~"))]
struct StaticIdentityRequest;

/// Says nothing about the user that somebody asked for.
fn denied() -> CanonicalError {
    StaticIdentityRequest::permission_denied()
        .with_reason("NOT_ALLOWED_IN_THIS_TENANT")
        .create()
}

#[async_trait]
impl IdentityResolverPluginBackend for Service {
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

    async fn is_user_in_tenant(
        &self,
        ctx: SecurityContext,
        req: IsUserInTenantRequest,
    ) -> Result<IsUserInTenantResponse, CanonicalError> {
        // Before the user is looked up: the refusal must not depend on the answer.
        if !self.may_verify(&ctx, req.tenant_id) {
            return Err(denied());
        }
        let user = UserRef::new(req.tenant_id, req.user_id);
        Ok(IsUserInTenantResponse::new(self.is_user(&user)))
    }
}
