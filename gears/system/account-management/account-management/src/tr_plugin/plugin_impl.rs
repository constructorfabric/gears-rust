//! `TenantResolverPluginBackend` implementation backed by AM-owned
//! `tenants` + `tenant_closure` via the `TenantHierarchyReadPort` seam.
//!
//! Each trait method delegates to the matching free function in
//! [`super::queries`], threading the port handle and the
//! platform registry client used for `tenant_type` reverse-resolution.
//! Wiring to AM's `init()` is in the gear's init function.

use std::sync::Arc;

use async_trait::async_trait;
use tenant_resolver_sdk::{
    GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions, GetDescendantsPage,
    GetRootTenantOptions, GetRootTenantResponse, GetTenantOptions, GetTenantResponse,
    GetTenantsRequest, GetTenantsResponse, IsAncestorOptions, IsAncestorResponse, TenantId,
    TenantResolverPluginBackend,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use types_registry_sdk::PlatformTypesRegistryApi;

use crate::domain::tenant::hierarchy_read_port::TenantHierarchyReadPort;

/// In-process TR plugin sharing AM's hierarchy read port and platform registry
/// client for `tenant_type_uuid -> tenant_type` hydration.
///
/// # Trust boundary
///
/// The plugin contract is on the platform plane: the answer never depends on
/// the caller, so the plugin takes nothing from `ctx` and reads through the
/// port, whose adapter centrally uses `AccessScope::allow_all()`. Registry
/// hydration is a platform read too, made with
/// `PlatformSecurityContext::outbound_marker()`.
pub struct PluginImpl {
    port: Arc<dyn TenantHierarchyReadPort>,
    types_registry: Arc<dyn PlatformTypesRegistryApi>,
}

impl PluginImpl {
    /// Build the plugin from AM's already-resolved dependencies.
    ///
    /// Called from `AccountManagementGear::init` after the
    /// `TenantHierarchyReadAdapter` and platform registry client have
    /// been constructed.
    #[must_use]
    pub fn new(
        port: Arc<dyn TenantHierarchyReadPort>,
        types_registry: Arc<dyn PlatformTypesRegistryApi>,
    ) -> Self {
        Self {
            port,
            types_registry,
        }
    }
}

#[async_trait]
impl TenantResolverPluginBackend for PluginImpl {
    async fn get_tenant(
        &self,
        _ctx: PlatformSecurityContext,
        id: TenantId,
        _options: GetTenantOptions,
    ) -> Result<GetTenantResponse, CanonicalError> {
        super::queries::get_tenant(&self.port, &self.types_registry, id)
            .await
            .map(GetTenantResponse::new)
    }

    async fn get_root_tenant(
        &self,
        _ctx: PlatformSecurityContext,
        _options: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError> {
        super::queries::get_root_tenant(&self.port, &self.types_registry)
            .await
            .map(GetRootTenantResponse::new)
    }

    async fn get_tenants(
        &self,
        _ctx: PlatformSecurityContext,
        req: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError> {
        req.validate()?;
        super::queries::get_tenants(&self.port, &self.types_registry, &req.ids, &req.status)
            .await
            .map(GetTenantsResponse::new)
    }

    async fn get_ancestors(
        &self,
        _ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        super::queries::get_ancestors(&self.port, &self.types_registry, id, options.barrier_mode())
            .await
    }

    async fn get_descendants(
        &self,
        _ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        super::queries::get_descendants(&self.port, &self.types_registry, id, &options).await
    }

    async fn is_ancestor(
        &self,
        _ctx: PlatformSecurityContext,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        options: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError> {
        super::queries::is_ancestor(
            &self.port,
            ancestor_id,
            descendant_id,
            options.barrier_mode(),
        )
        .await
        .map(IsAncestorResponse::new)
    }
}
