//! Offboarding reads as the platform. Resolve the client on each call so the gear can
//! start before registration. Until then, offboarding fails as unavailable.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tenant_resolver_sdk::{
    GetTenantOptions, PlatformTenantResolverApi, TenantId, TenantStatus, is_tenant_not_found,
};
use toolkit::client_hub::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::offboarding::{TenantDirectory, TenantState};

pub struct HubTenantDirectory {
    resolver: Arc<dyn PlatformTenantResolverApi>,
}

impl HubTenantDirectory {
    #[must_use]
    pub fn new(hub: &Arc<ClientHub>) -> Self {
        Self {
            resolver: tenant_resolver_sdk::from_hub(hub),
        }
    }
}

#[async_trait]
impl TenantDirectory for HubTenantDirectory {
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
            // No resolver registered, the one registered is down, or it rejected this
            // gear's own credential: the read carries none of the caller's.
            Err(
                error @ (CanonicalError::ServiceUnavailable { .. }
                | CanonicalError::Unauthenticated { .. }),
            ) => Err(DomainError::Unavailable {
                detail: format!("the tenant resolver is unavailable: {error}"),
            }),
            Err(error) => Err(DomainError::internal(format!(
                "the tenant resolver failed: {error}"
            ))),
        }
    }
}
