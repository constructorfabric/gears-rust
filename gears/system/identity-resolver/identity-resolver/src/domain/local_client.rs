//! The client of the resolver for gears in the same process.

use std::sync::Arc;

use async_trait::async_trait;
use identity_resolver_sdk::{
    GetUsersRequest, GetUsersResponse, IdentityResolverApi, IsUserInTenantRequest,
    IsUserInTenantResponse,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;

use super::Service;

/// [`IdentityResolverApi`] over the [`Service`]. The routes use it as well, so
/// both ways give the same answer.
#[domain_model]
pub struct IdentityResolverLocalClient {
    svc: Arc<Service>,
}

impl IdentityResolverLocalClient {
    /// A client of `svc`.
    #[must_use]
    pub fn new(svc: Arc<Service>) -> Self {
        Self { svc }
    }
}

#[async_trait]
impl IdentityResolverApi for IdentityResolverLocalClient {
    async fn get_users(
        &self,
        ctx: SecurityContext,
        req: GetUsersRequest,
    ) -> Result<GetUsersResponse, CanonicalError> {
        self.svc.get_users(ctx, req).await
    }

    async fn is_user_in_tenant(
        &self,
        ctx: SecurityContext,
        req: IsUserInTenantRequest,
    ) -> Result<IsUserInTenantResponse, CanonicalError> {
        self.svc.is_user_in_tenant(ctx, req).await
    }
}
