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
    hub: Arc<ClientHub>,
}

impl HubTenantDirectory {
    #[must_use]
    pub fn new(hub: &Arc<ClientHub>) -> Self {
        Self {
            hub: Arc::clone(hub),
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
        let resolver = self
            .hub
            .try_get::<dyn PlatformTenantResolverApi>()
            .ok_or_else(|| DomainError::Unavailable {
                detail: "no tenant resolver is registered".to_owned(),
            })?;
        // Bounded by what is left of the request's deadline: a resolver that
        // hangs must not hold the request, and its connection, with it.
        let answer = tokio::time::timeout(
            within,
            resolver.get_tenant(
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
            // A resolver outage or rejected workload credential means the
            // dependency is unavailable to this gear.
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
