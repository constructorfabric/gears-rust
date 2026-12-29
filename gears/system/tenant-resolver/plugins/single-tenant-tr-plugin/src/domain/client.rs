// Updated: 2026-12-15 by Constructor Tech
//! Client implementation for the single-tenant resolver plugin.
//!
//! Implements `TenantResolverPluginBackend` with single-tenant (flat)
//! semantics:
//! - there is only one tenant, the configured one; any other id does not exist;
//! - it has no parent and no children;
//! - nothing is taken from the caller's context.

use async_trait::async_trait;
use tenant_resolver_sdk::{
    GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions, GetDescendantsPage,
    GetRootTenantOptions, GetRootTenantResponse, GetTenantOptions, GetTenantResponse,
    GetTenantsRequest, GetTenantsResponse, IsAncestorOptions, IsAncestorResponse, TenantId,
    TenantRef, TenantResolverPluginBackend, matches_status, paginate,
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
        self.tenant(id).cloned().map(GetTenantResponse::new)
    }

    async fn get_root_tenant(
        &self,
        _ctx: PlatformSecurityContext,
        _options: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError> {
        // The sole tenant is the root by definition.
        Ok(GetRootTenantResponse::new(self.tenant.clone()))
    }

    async fn get_tenants(
        &self,
        _ctx: PlatformSecurityContext,
        req: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError> {
        req.validate()?;
        // Only the configured tenant exists; it is answered once however
        // often it is asked for, and other ids are skipped.
        let tenants =
            if req.ids.contains(&self.tenant.id) && matches_status(&self.tenant, &req.status) {
                vec![self.tenant.clone()]
            } else {
                Vec::new()
            };
        Ok(GetTenantsResponse::new(tenants))
    }

    async fn get_ancestors(
        &self,
        _ctx: PlatformSecurityContext,
        id: TenantId,
        _options: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        // The tenant is the root: no ancestors in either barrier mode.
        let tenant = self.tenant(id)?;
        Ok(GetAncestorsResponse::new(tenant.into(), Vec::new()))
    }

    async fn get_descendants(
        &self,
        _ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        // No descendants; `paginate` still checks the limit and the cursor.
        let tenant = self.tenant(id)?;
        paginate(tenant.into(), std::iter::empty::<TenantRef>(), &options)
    }

    async fn is_ancestor(
        &self,
        _ctx: PlatformSecurityContext,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        _options: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError> {
        // The ancestor first: it is the one reported when both are missing.
        self.tenant(ancestor_id)?;
        self.tenant(descendant_id)?;
        // Both are the one tenant, which is not its own ancestor.
        Ok(IsAncestorResponse::new(false))
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "client_tests.rs"]
mod client_tests;
