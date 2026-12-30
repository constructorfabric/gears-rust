//! Tenant exit checks use the platform identity
//! (`PlatformSecurityContext::outbound_marker()`). Look up the resolver on each check so
//! Construct can start before it registers. Until then, block tenant exits.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tenant_resolver_sdk::{
    GetTenantOptions, GetTenantResponse, PlatformTenantResolverApi, TenantId, is_tenant_not_found,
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
    hub: Arc<ClientHub>,
    timeout: Duration,
    /// Whether a missing resolver was logged already: it is said once, not
    /// for every tenant on every run.
    missing_said: AtomicBool,
}

impl HubTenantStatuses {
    #[must_use]
    pub fn new(hub: &Arc<ClientHub>) -> Self {
        Self {
            hub: Arc::clone(hub),
            timeout: RESOLVER_TIMEOUT,
            missing_said: AtomicBool::new(false),
        }
    }

    /// Override the lookup timeout for tests.
    #[cfg(test)]
    pub(crate) fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

#[async_trait]
impl TenantStatuses for HubTenantStatuses {
    /// The job's identity does not affect platform reads.
    async fn status(
        &self,
        _ctx: &SecurityContext,
        tenant_id: Uuid,
    ) -> Result<TenantStatus, DomainError> {
        // @cpt-begin:cpt-cf-construct-algo-retention-tenant-exit:p2:inst-exit-status
        // Only a resolver missing from the hub is "not configured"; once one is
        // registered, its `ServiceUnavailable` is an outage like any other.
        let Some(resolver) = self.hub.try_get::<dyn PlatformTenantResolverApi>() else {
            if !self.missing_said.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    "construct: no tenant resolver is registered, so a tenant the platform \
                     deletes is not removed until one is"
                );
            }
            return Err(DomainError::NotConfigured(
                "no tenant resolver is registered".to_owned(),
            ));
        };
        // The resolver and its REST clients refuse an answer about another
        // tenant, so this one is about `tenant_id`.
        let answer = tokio::time::timeout(
            self.timeout,
            resolver.get_tenant(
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
            // Keep data for active, suspended and unrecognized statuses.
            _ => TenantStatus::Present,
        }),
        // A missing tenant may never have existed. Absence cannot confirm deletion.
        Err(error) if is_tenant_not_found(&error) => Ok(TenantStatus::Unknown),
        // The workload credential is shared by all exit checks in this run.
        Err(
            error @ (CanonicalError::ServiceUnavailable { .. }
            | CanonicalError::DeadlineExceeded { .. }
            | CanonicalError::Unauthenticated { .. }),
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
