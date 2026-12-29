//! The root tenant, learned from the Tenant Resolver at first use.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use tenant_resolver_sdk::{GetRootTenantOptions, PlatformTenantResolverApi};
use toolkit::ClientHub;
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::platform_scope::PlatformScope;

/// [`PlatformScope`] over the `ClientHub`.
///
/// The Tenant Resolver is a consumed client: DESIGN.md §4.9 keeps it off this
/// gear's `deps` and has it fetched when first needed rather than during init,
/// so a gear that reads settings during *its* init can never close a dependency
/// cycle through this one. The lookup therefore happens on the first
/// platform-scoped mutation, not at startup: the client of
/// [`tenant_resolver_sdk::from_hub`] takes the resolver from the hub on each
/// call and is unavailable while none is registered.
///
/// The answer is kept for the life of the process. The root tenant is the
/// install-time, undeletable ancestor of every tenant (DESIGN.md §4.7), so a
/// second lookup could only return the same id. Two first callers racing to
/// learn it both get the same answer, and whichever stores it first wins.
pub struct HubPlatformScope {
    tenants: Arc<dyn PlatformTenantResolverApi>,
    root: OnceLock<Uuid>,
}

impl HubPlatformScope {
    /// Wrap the hub the client will be fetched from.
    #[must_use]
    pub fn new(hub: &Arc<ClientHub>) -> Self {
        Self {
            tenants: tenant_resolver_sdk::from_hub(hub),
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
