//! The platform's tenant resolver, as the offboarding port asks it.
//!
//! Looked up in the client hub on every question rather than at boot: the
//! gear does not depend on the resolver for anything else, so it neither
//! waits for it nor fails to start without it, and a resolver that comes up
//! later is found. Without one, every offboarding is refused as unavailable.
//! It is asked on the platform plane, not as the caller.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tenant_resolver_sdk::{
    GetTenantOptions, HubTenantResolver, TenantId, TenantResolverApi, TenantStatus,
    is_tenant_not_found,
};
use toolkit::client_hub::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::offboarding::{TenantDirectory, TenantState};

pub struct HubTenantDirectory {
    /// The hub's resolver, looked up on each question (`ServiceUnavailable`
    /// while none is registered); the hub is not kept alive by it.
    resolver: HubTenantResolver,
}

impl HubTenantDirectory {
    #[must_use]
    pub fn new(hub: &Arc<ClientHub>) -> Self {
        Self {
            resolver: HubTenantResolver::new(hub),
        }
    }
}

#[async_trait]
impl TenantDirectory for HubTenantDirectory {
    /// The resolver is on the platform plane: it is asked as the platform,
    /// whatever `_ctx` is.
    async fn state(
        &self,
        _ctx: &SecurityContext,
        tenant: Uuid,
        within: Duration,
    ) -> Result<TenantState, DomainError> {
        // Bounded by what is left of the request's deadline: a resolver that
        // hangs must not hold the request, and its connection, with it.
        let answer = tokio::time::timeout(
            within,
            self.resolver.get_tenant(
                PlatformSecurityContext::outbound_marker(),
                TenantId(tenant),
                GetTenantOptions::new(),
            ),
        )
        .await
        .map_err(|_| DomainError::Deadline)?;
        match answer {
            Ok(found) if found.tenant.status == TenantStatus::Deleted => Ok(TenantState::Deleted),
            Ok(_) => Ok(TenantState::Live),
            // Never existed or already removed for good: the resolver does
            // not say which, so neither may we.
            Err(error) if is_tenant_not_found(&error) => Ok(TenantState::Unknown),
            Err(CanonicalError::PermissionDenied { .. }) => Err(DomainError::AccessDenied),
            Err(CanonicalError::DeadlineExceeded { .. }) => Err(DomainError::Deadline),
            // No resolver registered, or the one registered is down.
            Err(error @ CanonicalError::ServiceUnavailable { .. }) => {
                Err(DomainError::Unavailable {
                    detail: format!("the tenant resolver is unavailable: {error}"),
                })
            }
            Err(error) => Err(DomainError::internal(format!(
                "the tenant resolver failed: {error}"
            ))),
        }
    }
}
