// Created: 2026-04-23 by Constructor Tech
// Updated: 2026-12-15 by Constructor Tech

//! Client implementation for the RG tenant resolver plugin.
//!
//! Implements `TenantResolverPluginBackend` using the domain service. The
//! answers depend only on resource-group, never on `ctx`.

use async_trait::async_trait;
use tenant_resolver_sdk::{
    GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions, GetDescendantsPage,
    GetRootTenantOptions, GetRootTenantResponse, GetTenantOptions, GetTenantResponse,
    GetTenantsRequest, GetTenantsResponse, IsAncestorOptions, IsAncestorResponse, TenantId,
    TenantResolverPluginBackend, matches_status,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

use super::service::Service;

#[async_trait]
impl TenantResolverPluginBackend for Service {
    async fn get_tenant(
        &self,
        _ctx: PlatformSecurityContext,
        id: TenantId,
        _options: GetTenantOptions,
    ) -> Result<GetTenantResponse, CanonicalError> {
        self.resolve_tenant(id).await.map(GetTenantResponse::new)
    }

    async fn get_root_tenant(
        &self,
        _ctx: PlatformSecurityContext,
        _options: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError> {
        self.resolve_root().await.map(GetRootTenantResponse::new)
    }

    async fn get_tenants(
        &self,
        _ctx: PlatformSecurityContext,
        req: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError> {
        req.validate()?;
        // `list_groups` with `id in (...)`, chunked to fit RG's `$filter`
        // limit; missing ids are omitted by RG. Status lives in the group's JSON metadata, which the
        // `$filter` cannot reach, so it is applied here.
        let tenants = self.resolve_tenants_batch(&req.ids).await?;
        Ok(GetTenantsResponse::new(
            tenants
                .into_iter()
                .filter(|tenant| matches_status(tenant, &req.status))
                .collect(),
        ))
    }

    async fn get_ancestors(
        &self,
        _ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        let (tenant, ancestors) = self.resolve_ancestors(id, options.barrier_mode()).await?;
        Ok(GetAncestorsResponse::new(tenant, ancestors))
    }

    async fn get_descendants(
        &self,
        _ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        self.resolve_descendants(id, &options).await
    }

    async fn is_ancestor(
        &self,
        _ctx: PlatformSecurityContext,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        options: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError> {
        self.check_is_ancestor(ancestor_id, descendant_id, options.barrier_mode())
            .await
            .map(IsAncestorResponse::new)
    }
}
