//! The platform's tenant resolver, as tenant exit asks it.
//!
//! Looked up in the client hub on every question rather than at boot:
//! Construct asks it for nothing else, so the gear neither waits for it nor
//! fails to start without it, and a resolver that comes up later is found.
//! Without one, no tenant exits. It is asked on the platform plane
//! (`PlatformSecurityContext::outbound_marker()`), not as the job's context.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tenant_resolver_sdk::{
    GetTenantOptions, GetTenantResponse, HubTenantResolver, TenantId, TenantResolverApi,
    is_tenant_not_found,
};
use toolkit::client_hub::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::tenant_exit::{TenantStatus, TenantStatuses};

/// How long the resolver may take to answer one question.
const RESOLVER_TIMEOUT: Duration = Duration::from_secs(10);

/// [`TenantStatuses`] over the tenant resolver in the client hub.
///
/// @cpt-dod:cpt-cf-construct-dod-retention-tenant-exit:p2
pub struct HubTenantStatuses {
    /// The hub's resolver, looked up on each question; the hub is not kept
    /// alive by it.
    resolver: HubTenantResolver,
    timeout: Duration,
    /// Whether a missing resolver was logged already: it is said once, not
    /// for every tenant on every run.
    missing_said: AtomicBool,
}

impl HubTenantStatuses {
    #[must_use]
    pub fn new(hub: &Arc<ClientHub>) -> Self {
        Self {
            resolver: HubTenantResolver::new(hub),
            timeout: RESOLVER_TIMEOUT,
            missing_said: AtomicBool::new(false),
        }
    }

    /// The same, answering within `timeout`; the seam a test uses.
    #[cfg(test)]
    pub(crate) fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

#[async_trait]
impl TenantStatuses for HubTenantStatuses {
    /// The resolver is on the platform plane: it is asked as the platform,
    /// whatever `_ctx` is.
    async fn status(
        &self,
        _ctx: &SecurityContext,
        tenant_id: Uuid,
    ) -> Result<TenantStatus, DomainError> {
        // @cpt-begin:cpt-cf-construct-algo-retention-tenant-exit:p2:inst-exit-status
        // Only a resolver missing from the hub is "not configured"; once one is
        // registered, its `ServiceUnavailable` is an outage like any other.
        if self.resolver.resolver().is_err() {
            if !self.missing_said.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    "construct: no tenant resolver is registered, so a tenant the platform \
                     deletes is not removed until one is"
                );
            }
            return Err(DomainError::NotConfigured(
                "no tenant resolver is registered".to_owned(),
            ));
        }
        // Through the checked adapter: an answer about another tenant is
        // refused, never read as this tenant's status.
        let answer = tokio::time::timeout(
            self.timeout,
            self.resolver.get_tenant(
                PlatformSecurityContext::outbound_marker(),
                TenantId(tenant_id),
                GetTenantOptions::new(),
            ),
        )
        .await
        .map_err(|_| {
            DomainError::Unavailable(format!(
                "the tenant resolver did not answer within {:?}",
                self.timeout
            ))
        })?;
        status_of(answer)
        // @cpt-end:cpt-cf-construct-algo-retention-tenant-exit:p2:inst-exit-status
    }
}

/// The resolver's answer as a status, or as a domain error.
fn status_of(
    answer: Result<GetTenantResponse, CanonicalError>,
) -> Result<TenantStatus, DomainError> {
    match answer {
        Ok(found) => Ok(match found.tenant.status {
            tenant_resolver_sdk::TenantStatus::Deleted => TenantStatus::Deleted,
            // Active or suspended. A status this build does not know never
            // starts an exit either: the tenant's data stays until a build
            // that knows it decides.
            _ => TenantStatus::Present,
        }),
        // Never existed or removed for good: the resolver does not say which,
        // so nothing says it was deleted.
        Err(error) if is_tenant_not_found(&error) => Ok(TenantStatus::Unknown),
        Err(
            error @ (CanonicalError::ServiceUnavailable { .. }
            | CanonicalError::DeadlineExceeded { .. }),
        ) => Err(DomainError::Unavailable(format!(
            "the tenant resolver is unavailable: {error}"
        ))),
        Err(error) => Err(DomainError::internal(format!(
            "the tenant resolver failed: {error}"
        ))),
    }
}

#[cfg(test)]
#[path = "tenant_statuses_test.rs"]
mod tests;
