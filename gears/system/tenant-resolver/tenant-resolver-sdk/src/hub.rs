//! [`HubTenantResolver`]: the resolver a consumer gear holds.

use std::sync::Arc;

use async_trait::async_trait;
use toolkit::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

use crate::contract::TenantResolverApi;
use crate::models::{
    GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions, GetDescendantsPage,
    GetRootTenantOptions, GetRootTenantResponse, GetTenantOptions, GetTenantResponse,
    GetTenantsRequest, GetTenantsResponse, IsAncestorOptions, IsAncestorResponse, TenantId,
};

/// A [`TenantResolverApi`] that takes the resolver from `ClientHub` on every
/// call.
///
/// A consumer builds it in `init` from its gear's hub and keeps it, instead of
/// fetching the resolver in `init`: the resolver may be registered later (a
/// local provider or the client of a remote one), and a consumer has no `deps`
/// edge to it. While no resolver is registered every call fails with
/// `ServiceUnavailable`.
///
/// It keeps the gear's own view of the hub (`ctx.client_hub()`), strongly: the
/// runtime drops the context after `init`, and a remote client registered for
/// the gear is visible only through that view. Like any service that holds its
/// hub, a service registered in the same hub forms a cycle that lives as long
/// as the process.
///
/// Never register it in the hub as `dyn TenantResolverApi`: it would call itself.
#[derive(Clone)]
pub struct HubTenantResolver {
    hub: Arc<ClientHub>,
}

impl std::fmt::Debug for HubTenantResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubTenantResolver").finish_non_exhaustive()
    }
}

impl HubTenantResolver {
    /// A resolver over the gear's view of the hub.
    #[must_use]
    pub fn new(hub: &Arc<ClientHub>) -> Self {
        Self {
            hub: Arc::clone(hub),
        }
    }

    /// The resolver registered in the hub now.
    ///
    /// # Errors
    ///
    /// `ServiceUnavailable` when none is registered.
    pub fn resolver(&self) -> Result<Arc<dyn TenantResolverApi>, CanonicalError> {
        self.hub.get::<dyn TenantResolverApi>().map_err(|_| {
            tracing::debug!("no TenantResolverApi registered in ClientHub");
            CanonicalError::service_unavailable()
                .with_detail("the tenant resolver is not available")
                .create()
        })
    }
}

#[async_trait]
impl TenantResolverApi for HubTenantResolver {
    async fn get_tenant(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetTenantOptions,
    ) -> Result<GetTenantResponse, CanonicalError> {
        let response = self.resolver()?.get_tenant(ctx, id, options).await?;
        answered_for("get_tenant", id, response.tenant.id)?;
        Ok(response)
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
        let asked: std::collections::HashSet<TenantId> = req.ids.iter().copied().collect();
        let response = self.resolver()?.get_tenants(ctx, req).await?;
        if let Some(other) = response.tenants.iter().find(|t| !asked.contains(&t.id)) {
            return Err(wrong_tenant("get_tenants", other.id));
        }
        Ok(response)
    }

    async fn get_ancestors(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        let response = self.resolver()?.get_ancestors(ctx, id, options).await?;
        answered_for("get_ancestors", id, response.tenant.id)?;
        Ok(response)
    }

    async fn get_descendants(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        let page = self.resolver()?.get_descendants(ctx, id, options).await?;
        answered_for("get_descendants", id, page.tenant.id)?;
        Ok(page)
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

/// A response about another tenant than the one asked for is `Internal`: the
/// caller would mix it into the asked tenant's chain, subtree or cache.
fn answered_for(
    operation: &'static str,
    asked: TenantId,
    answered: TenantId,
) -> Result<(), CanonicalError> {
    if answered == asked {
        Ok(())
    } else {
        Err(wrong_tenant(operation, answered))
    }
}

fn wrong_tenant(operation: &'static str, answered: TenantId) -> CanonicalError {
    tracing::warn!(
        operation,
        tenant.id = %answered,
        "the tenant resolver answered for a tenant that was not asked for"
    );
    CanonicalError::internal("the tenant resolver answered for another tenant").create()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "hub_tests.rs"]
mod hub_tests;
