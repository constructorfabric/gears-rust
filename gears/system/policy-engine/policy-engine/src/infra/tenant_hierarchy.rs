//! [`HierarchyPort`] over the tenant resolver, every call bounded by
//! `hierarchy_timeout`.
//!
//! The resolver is on the platform plane: every read is made as the platform
//! (`PlatformSecurityContext::outbound_marker()`), whatever the request caller,
//! so the answer does not depend on who asks.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tenant_resolver_sdk::error::not_found_tenant_id;
use tenant_resolver_sdk::{
    BarrierMode, GetAllDescendantsOptions, GetAncestorsOptions, IsAncestorOptions, TenantId,
    TenantResolverApi, TenantResolverApiExt,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

use crate::domain::ports::{HierarchyPort, PortError, Subtree};

/// An unknown tenant is `NotFound`; any other failure (no resolver registered
/// yet, unavailable, a broken answer) is `Unavailable`.
fn map_error(err: &CanonicalError) -> PortError {
    if let Some(tenant_id) = not_found_tenant_id(err) {
        return PortError::NotFound(tenant_id.to_string());
    }
    match err {
        // The drain's own deadline (`GetAllDescendantsOptions::with_deadline`).
        CanonicalError::DeadlineExceeded { .. } => PortError::Timeout,
        _ => PortError::Unavailable(format!("tenant resolver: {err}")),
    }
}

/// Tenant-resolver backed hierarchy reads.
pub struct TenantResolverHierarchy {
    client: Arc<dyn TenantResolverApi>,
    timeout: Duration,
}

impl std::fmt::Debug for TenantResolverHierarchy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantResolverHierarchy")
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl TenantResolverHierarchy {
    /// Reads through `client`, giving up after `timeout`.
    #[must_use]
    pub fn new(client: Arc<dyn TenantResolverApi>, timeout: Duration) -> Self {
        Self { client, timeout }
    }
}

#[async_trait]
impl HierarchyPort for TenantResolverHierarchy {
    async fn ancestors(&self, tenant: TenantId) -> Result<Vec<Uuid>, PortError> {
        let options = GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Respect);
        let response = tokio::time::timeout(
            self.timeout,
            self.client
                .get_ancestors(PlatformSecurityContext::outbound_marker(), tenant, options),
        )
        .await
        .map_err(|_| PortError::Timeout)?
        .map_err(|e| map_error(&e))?;
        if response.tenant.id != tenant {
            return Err(PortError::Unavailable(
                "tenant resolver answered for a different tenant".to_owned(),
            ));
        }
        let mut chain = vec![tenant.0];
        chain.extend(response.ancestors.iter().map(|a| a.id.0));
        Ok(chain)
    }

    async fn is_reachable(
        &self,
        from_tenant: TenantId,
        target_tenant: TenantId,
        barrier: BarrierMode,
    ) -> Result<bool, PortError> {
        if from_tenant == target_tenant {
            return Ok(true);
        }
        let options = IsAncestorOptions::new().with_barrier_mode(barrier);
        let response = tokio::time::timeout(
            self.timeout,
            self.client.is_ancestor(
                PlatformSecurityContext::outbound_marker(),
                from_tenant,
                target_tenant,
                options,
            ),
        )
        .await
        .map_err(|_| PortError::Timeout)?
        .map_err(|e| map_error(&e))?;
        Ok(response.is_ancestor)
    }

    /// Every page of the descendants, within one `timeout` for the whole
    /// read: a partial subtree is never returned. The SDK's drain checks the
    /// deadline before each page and before it answers, so pages that are
    /// ready past it are not accepted either.
    async fn subtree(&self, root: TenantId) -> Result<Subtree, PortError> {
        let options = GetAllDescendantsOptions::new()
            .with_barrier_mode(BarrierMode::Ignore)
            .with_deadline(tokio::time::Instant::now() + self.timeout);
        let response = self
            .client
            .get_all_descendants(PlatformSecurityContext::outbound_marker(), root, options)
            .await
            .map_err(|e| map_error(&e))?;
        if response.tenant.id != root {
            return Err(PortError::Unavailable(
                "tenant resolver answered for a different tenant".to_owned(),
            ));
        }
        let mut descendants = Vec::with_capacity(response.descendants.len());
        for tenant in &response.descendants {
            let parent = tenant.parent_id.ok_or_else(|| {
                PortError::Unavailable(
                    "tenant resolver returned a descendant without parent".to_owned(),
                )
            })?;
            descendants.push((tenant.id.0, parent.0, tenant.self_managed));
        }
        Ok(Subtree::new(root.0, descendants))
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "tenant_hierarchy_tests.rs"]
mod tenant_hierarchy_tests;
