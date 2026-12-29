//! Test helpers shared across crate-internal integration tests for the
//! Resource Group SDK adapter. Promoted to `pub(crate)` (compiled under
//! `#[cfg(test)]` only) so service-level tests in
//! `domain/tenant/service/service_tests.rs` can wire the production
//! [`super::RgResourceOwnershipChecker`] against a slow fake. The in-file
//! fake inside `super::checker::tests` exercises the checker in isolation.

#![cfg(test)]

use std::time::Duration;

use async_trait::async_trait;
use resource_group_sdk::ResourceGroupTenantOwnership;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

/// Minimal `ResourceGroupTenantOwnership` fake whose answer comes after
/// `delay` and reports no blocking group. Use with
/// `#[tokio::test(start_paused = true)]` to verify the production timeout
/// boundary fires deterministically.
pub struct SlowRgClient {
    pub delay: Duration,
}

impl SlowRgClient {
    pub fn new(delay: Duration) -> Self {
        Self { delay }
    }
}

#[async_trait]
impl ResourceGroupTenantOwnership for SlowRgClient {
    async fn has_blocking_groups(
        &self,
        _ctx: &PlatformSecurityContext,
        _tenant_id: Uuid,
    ) -> Result<bool, CanonicalError> {
        tokio::time::sleep(self.delay).await;
        Ok(false)
    }
}
