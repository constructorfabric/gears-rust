//! The clients of the resolver for gears in the same process, one for each contract.

use std::sync::Arc;

use async_trait::async_trait;
use identity_resolver_sdk::{
    GetDirectGroupIdsRequest, GetDirectGroupIdsResponse, GetGroupStateRequest,
    GetGroupStateResponse, GetGroupsRequest, GetGroupsResponse, GetUsersRequest, GetUsersResponse,
    IdentityDirectoryApi, IdentityResolverApi, IsUserInTenantRequest, IsUserInTenantResponse,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_macros::domain_model;
use toolkit_security::{PlatformSecurityContext, SecurityContext};

use super::{DirectoryService, Service};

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
    async fn get_direct_group_ids(
        &self,
        ctx: PlatformSecurityContext,
        req: GetDirectGroupIdsRequest,
    ) -> Result<GetDirectGroupIdsResponse, CanonicalError> {
        self.svc.get_direct_group_ids(ctx, req).await
    }

    async fn get_group_state(
        &self,
        ctx: PlatformSecurityContext,
        req: GetGroupStateRequest,
    ) -> Result<GetGroupStateResponse, CanonicalError> {
        self.svc.get_group_state(ctx, req).await
    }
}

/// [`IdentityDirectoryApi`] over the [`DirectoryService`]. The routes use it as well.
#[domain_model]
pub struct IdentityDirectoryLocalClient {
    svc: Arc<DirectoryService>,
}

impl IdentityDirectoryLocalClient {
    /// A client of `svc`.
    #[must_use]
    pub fn new(svc: Arc<DirectoryService>) -> Self {
        Self { svc }
    }
}

#[async_trait]
impl IdentityDirectoryApi for IdentityDirectoryLocalClient {
    async fn get_users(
        &self,
        ctx: SecurityContext,
        req: GetUsersRequest,
    ) -> Result<GetUsersResponse, CanonicalError> {
        self.svc.get_users(ctx, req).await
    }

    async fn get_groups(
        &self,
        ctx: SecurityContext,
        req: GetGroupsRequest,
    ) -> Result<GetGroupsResponse, CanonicalError> {
        self.svc.get_groups(ctx, req).await
    }

    async fn is_user_in_tenant(
        &self,
        ctx: SecurityContext,
        req: IsUserInTenantRequest,
    ) -> Result<IsUserInTenantResponse, CanonicalError> {
        self.svc.is_user_in_tenant(ctx, req).await
    }
}
