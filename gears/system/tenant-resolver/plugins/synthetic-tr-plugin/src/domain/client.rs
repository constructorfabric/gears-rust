//! Client implementation for the synthetic tenant resolver plugin.

use std::collections::HashSet;

use async_trait::async_trait;
use tenant_resolver_sdk::{
    GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions, GetDescendantsResponse,
    GetTenantsOptions, IsAncestorOptions, TenantId, TenantInfo, TenantRef, TenantResolverError,
    TenantResolverPluginClient, matches_status,
};
use toolkit_security::SecurityContext;

use super::service::{Place, Service};

impl Service {
    fn placed(&self, id: TenantId) -> Result<Place, TenantResolverError> {
        self.place(id)
            .ok_or(TenantResolverError::TenantNotFound { tenant_id: id })
    }
}

// No tenant is a barrier, so the barrier mode of a request changes nothing.
#[async_trait]
impl TenantResolverPluginClient for Service {
    async fn get_tenant(
        &self,
        _ctx: &SecurityContext,
        id: TenantId,
    ) -> Result<TenantInfo, TenantResolverError> {
        Ok(self.tenant(self.placed(id)?))
    }

    async fn get_root_tenant(
        &self,
        _ctx: &SecurityContext,
    ) -> Result<TenantInfo, TenantResolverError> {
        Ok(self.tenant(Place::Root))
    }

    async fn get_tenants(
        &self,
        _ctx: &SecurityContext,
        ids: &[TenantId],
        options: &GetTenantsOptions,
    ) -> Result<Vec<TenantInfo>, TenantResolverError> {
        let mut seen = HashSet::new();
        Ok(ids
            .iter()
            .filter(|id| seen.insert(**id))
            // An id that is no tenant is skipped.
            .filter_map(|id| self.place(*id))
            .map(|place| self.tenant(place))
            .filter(|tenant| matches_status(tenant, &options.status))
            .collect())
    }

    async fn get_ancestors(
        &self,
        _ctx: &SecurityContext,
        id: TenantId,
        _options: &GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, TenantResolverError> {
        let place = self.placed(id)?;
        let ancestors = self
            .above(place)
            .map(|above| TenantRef::from(&self.tenant(above)))
            .collect();
        Ok(GetAncestorsResponse {
            tenant: (&self.tenant(place)).into(),
            ancestors,
        })
    }

    async fn get_descendants(
        &self,
        _ctx: &SecurityContext,
        id: TenantId,
        options: &GetDescendantsOptions,
    ) -> Result<GetDescendantsResponse, TenantResolverError> {
        let place = self.placed(id)?;
        // The status filter is not for the tenant that was asked about.
        let descendants = self
            .below(place, options.max_depth)
            .map(|below| self.tenant(below))
            .filter(|tenant| matches_status(tenant, &options.status))
            .map(|tenant| TenantRef::from(&tenant))
            .collect();
        Ok(GetDescendantsResponse {
            tenant: (&self.tenant(place)).into(),
            descendants,
        })
    }

    async fn is_ancestor(
        &self,
        _ctx: &SecurityContext,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        _options: &IsAncestorOptions,
    ) -> Result<bool, TenantResolverError> {
        let ancestor = self.placed(ancestor_id)?;
        let descendant = self.placed(descendant_id)?;
        Ok(self.above(descendant).any(|above| above == ancestor))
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "client_tests.rs"]
mod client_tests;
