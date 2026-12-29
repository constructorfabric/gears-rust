//! [`from_hub`]: the resolver a consumer gear holds.
//!
//! Temporary: `ClientHub::bind` (constructorfabric/gears-rust#6851) hands out
//! the same kind of client for any contract, and replaces this.

use std::sync::Arc;

use async_trait::async_trait;
use toolkit::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

use crate::contract::PlatformTenantResolverApi;
use crate::models::{
    GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions, GetDescendantsPage,
    GetRootTenantOptions, GetRootTenantResponse, GetTenantOptions, GetTenantResponse,
    GetTenantsRequest, GetTenantsResponse, IsAncestorOptions, IsAncestorResponse, TenantId,
};

/// Build this [`PlatformTenantResolverApi`] in `init` with `ctx.client_hub()`. Each call
/// looks up the local or remote resolver, which may register later without a `deps` edge.
/// Calls fail with `ServiceUnavailable` until registration. To distinguish absence from
/// an outage, use `hub.try_get::<dyn PlatformTenantResolverApi>()` directly.
///
/// The proxy retains the gear's hub view because only that view exposes its remote
/// clients and the runtime drops the context after `init`. Registering a service in
/// a hub it owns creates a process-lifetime cycle.
///
/// The resolver and REST clients validate responses
/// ([`check_answered_tenants`](crate::error::check_answered_tenants),
/// [`check_tenant_not_found`](crate::error::check_tenant_not_found)). This client only
/// forwards calls.
///
/// Never register this proxy as `dyn PlatformTenantResolverApi` in its own hub. It would
/// call itself.
#[must_use]
pub fn from_hub(hub: &Arc<ClientHub>) -> Arc<dyn PlatformTenantResolverApi> {
    Arc::new(HubClient {
        hub: Arc::clone(hub),
    })
}

/// The client of [`from_hub`].
struct HubClient {
    hub: Arc<ClientHub>,
}

impl HubClient {
    /// The resolver registered in the hub now.
    fn resolver(&self) -> Result<Arc<dyn PlatformTenantResolverApi>, CanonicalError> {
        self.hub
            .get::<dyn PlatformTenantResolverApi>()
            .map_err(|_| {
                tracing::debug!("no PlatformTenantResolverApi registered in ClientHub");
                CanonicalError::service_unavailable()
                    .with_detail("the tenant resolver is not available")
                    .create()
            })
    }
}

#[async_trait]
impl PlatformTenantResolverApi for HubClient {
    async fn get_tenant(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetTenantOptions,
    ) -> Result<GetTenantResponse, CanonicalError> {
        self.resolver()?.get_tenant(ctx, id, options).await
    }

    async fn get_root_tenant(
        &self,
        ctx: PlatformSecurityContext,
        options: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError> {
        self.resolver()?.get_root_tenant(ctx, options).await
    }

    async fn get_tenants(
        &self,
        ctx: PlatformSecurityContext,
        req: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError> {
        self.resolver()?.get_tenants(ctx, req).await
    }

    async fn get_ancestors(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        self.resolver()?.get_ancestors(ctx, id, options).await
    }

    async fn get_descendants(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        self.resolver()?.get_descendants(ctx, id, options).await
    }

    async fn is_ancestor(
        &self,
        ctx: PlatformSecurityContext,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        options: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError> {
        self.resolver()?
            .is_ancestor(ctx, ancestor_id, descendant_id, options)
            .await
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "hub_tests.rs"]
mod hub_tests;
