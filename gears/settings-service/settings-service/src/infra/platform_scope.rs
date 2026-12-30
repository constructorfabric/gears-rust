//! The root tenant, learned from the Tenant Resolver at first use.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use tenant_resolver_sdk::{GetRootTenantOptions, PlatformTenantResolverApi};
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::platform_scope::PlatformScope;

/// [`PlatformScope`] resolves the root on the first platform-scoped mutation. Deferring
/// the lookup avoids a dependency cycle with gears that read settings during init (DESIGN
/// §4.9).
///
/// The install-time root cannot be deleted (§4.7). Concurrent lookups agree, so cache the
/// first successful result for the process lifetime.
pub struct HubPlatformScope {
    tenants: Arc<dyn PlatformTenantResolverApi>,
    root: OnceLock<Uuid>,
}

impl HubPlatformScope {
    /// Use the resolver bound during gear initialization.
    #[must_use]
    pub fn new(tenants: Arc<dyn PlatformTenantResolverApi>) -> Self {
        Self {
            tenants,
            root: OnceLock::new(),
        }
    }
}

#[async_trait]
impl PlatformScope for HubPlatformScope {
    async fn root_tenant(&self) -> Result<Uuid, DomainError> {
        if let Some(id) = self.root.get() {
            return Ok(*id);
        }
        let root = self
            .tenants
            .get_root_tenant(
                PlatformSecurityContext::outbound_marker(),
                GetRootTenantOptions::new(),
            )
            .await
            .map_err(|e| {
                DomainError::dependency_unavailable("tenant resolver", "name the root tenant", e)
            })?;
        // Two first callers racing here both learned the same id, so whichever
        // stored it first is as right as the other; nothing to reconcile.
        Ok(*self.root.get_or_init(|| root.tenant.id.0))
    }
}

#[cfg(test)]
#[path = "platform_scope_tests.rs"]
mod platform_scope_tests;
