// Updated: 2026-12-15 by Constructor Tech
//! Client implementation for the static tenant resolver plugin.
//!
//! Implements `TenantResolverPluginBackend` using the domain service. The
//! answers depend only on the configured tenants, never on `ctx`.

use std::collections::HashSet;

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
        self.tenant(id).cloned().map(GetTenantResponse::new)
    }

    async fn get_root_tenant(
        &self,
        _ctx: PlatformSecurityContext,
        _options: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError> {
        Ok(GetRootTenantResponse::new(self.root.clone()))
    }

    async fn get_tenants(
        &self,
        _ctx: PlatformSecurityContext,
        req: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError> {
        req.validate()?;
        let mut seen = HashSet::new();
        let tenants = req
            .ids
            .iter()
            .filter(|id| seen.insert(**id)) // each tenant once
            .filter_map(|id| self.tenants.get(id)) // missing ids are skipped
            .filter(|tenant| matches_status(*tenant, &req.status))
            .cloned()
            .collect();
        Ok(GetTenantsResponse::new(tenants))
    }

    async fn get_ancestors(
        &self,
        _ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        let tenant = self.tenant(id)?;
        let ancestors = self.collect_ancestors(id, options.barrier_mode());
        Ok(GetAncestorsResponse::new(tenant.into(), ancestors))
    }

    async fn get_descendants(
        &self,
        _ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        self.descendants_page(id, &options)
    }

    async fn is_ancestor(
        &self,
        _ctx: PlatformSecurityContext,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        options: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError> {
        self.is_ancestor_of(ancestor_id, descendant_id, options.barrier_mode())
            .map(IsAncestorResponse::new)
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "client_tests.rs"]
mod client_tests;
