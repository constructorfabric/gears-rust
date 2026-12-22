//! `RgResourceOwnershipChecker` — the built-in
//! [`crate::domain::tenant::resource_checker::ResourceOwnershipChecker`],
//! answering from the tenant's resource groups in `resource-group`.
//!
//! The gear always wires it, followed by every registered tenant-lifecycle
//! hook; any of them refuses the delete. The placeholder
//! [`crate::domain::tenant::resource_checker::InertResourceOwnershipChecker`]
//! is reserved for unit tests.
//!
//! ## What counts
//!
//! A tenant owns something while it owns a group whose type blocks tenant
//! deletion, as Resource Group answers through
//! [`ResourceGroupTenantOwnership::has_blocking_groups`]. Every group type
//! blocks unless its publisher sets the `blocks_tenant_deletion` type trait to
//! `false`, declaring that it removes those groups itself when the tenant is
//! hard-deleted. Such groups are bookkeeping the hard delete cleans up, so they
//! cannot hold back the soft delete that has to come first.
//!
//! The checker reports "a resource group remains" when one blocks. The group is
//! not identified: the deleting caller may not be allowed to read it.
//!
//! ## Caller-independent read
//!
//! The read goes through RG's in-process, un-gated tenant-ownership surface,
//! not through the PEP-gated `ResourceGroupClient`. Through the gated client
//! the answer depended on the deleting caller's PDP scope: a group the caller
//! could not see read as "no groups", so a tenant still owning groups (and the
//! resources inside them) was deleted, while the same tenant was refused for a
//! caller who could see them. The answer names no group, and the tenant-level
//! `DELETE` authorization has already run, so nothing is disclosed.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use resource_group_sdk::ResourceGroupTenantOwnership;
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::metrics::{AM_DEPENDENCY_HEALTH, MetricKind, emit_metric};
use crate::domain::tenant::resource_checker::ResourceOwnershipChecker;

/// Default RG probe timeout (ms). Tight enough that a hung RG never
/// stalls a tenant soft-delete past the 503 boundary, loose enough that
/// healthy RG round trips never spuriously time out.
const DEFAULT_PROBE_TIMEOUT_MS: u64 = 2_000;

/// What the deleting caller is told blocks the delete: the kind only.
const BLOCKER: &str = "a resource group remains";

/// Built-in resource-ownership checker backed by RG's un-gated
/// tenant-ownership read.
pub struct RgResourceOwnershipChecker {
    client: Arc<dyn ResourceGroupTenantOwnership + Send + Sync>,
    probe_timeout: Duration,
}

impl RgResourceOwnershipChecker {
    /// Construct a new checker around RG's tenant-ownership client resolved
    /// from `ClientHub`, using the default timeout.
    #[must_use]
    pub fn new(client: Arc<dyn ResourceGroupTenantOwnership + Send + Sync>) -> Self {
        Self::with_timeout(client, DEFAULT_PROBE_TIMEOUT_MS)
    }

    /// Construct a checker with an explicit probe timeout.
    #[must_use]
    pub fn with_timeout(
        client: Arc<dyn ResourceGroupTenantOwnership + Send + Sync>,
        probe_timeout_ms: u64,
    ) -> Self {
        Self {
            client,
            probe_timeout: Duration::from_millis(probe_timeout_ms.max(1)),
        }
    }
}

/// Emit one outcome of the probe on the shared dependency-health counter, so an
/// RG outage shows up on the unified dashboard alongside `IdP` and GTS, not
/// only as a tracing line.
fn record(outcome: &'static str) {
    emit_metric(
        AM_DEPENDENCY_HEALTH,
        MetricKind::Counter,
        &[
            ("target", "resource_group"),
            ("op", "has_blocking_groups"),
            ("outcome", outcome),
        ],
    );
}

#[async_trait]
impl ResourceOwnershipChecker for RgResourceOwnershipChecker {
    // @cpt-begin:cpt-cf-account-management-algo-tenant-hierarchy-management-soft-delete-preconditions:p1:inst-algo-sdelpc-rg-probe
    async fn find_blocker(&self, tenant_id: Uuid) -> Result<Option<String>, DomainError> {
        // Platform plane: the answer must not depend on a caller. The marker
        // only selects the plane; RG never consults it.
        let ctx = PlatformSecurityContext::outbound_marker();
        let probe = self.client.has_blocking_groups(&ctx, tenant_id);
        match tokio::time::timeout(self.probe_timeout, probe).await {
            Err(_elapsed) => {
                record("timeout");
                Err(DomainError::service_unavailable(
                    "resource-group: timeout exceeded",
                ))
            }
            Ok(Err(err)) => {
                record("error");
                // `ResourceGroupError` Display is forwarded into the
                // detail unredacted (no `redact_provider_detail` here).
                // This is intentional: RG is a CF-internal sibling
                // gear whose error surface is curated and safe to
                // expose to the caller, in contrast to the `IdP`
                // plugin path (`account_management_sdk::idp`) where the
                // error text comes from third-party vendor SDKs and
                // must be redacted before crossing the AM boundary.
                Err(DomainError::service_unavailable(format!(
                    "resource-group: {err}"
                )))
            }
            Ok(Ok(blocking)) => {
                record("success");
                Ok(blocking.then(|| BLOCKER.to_owned()))
            }
        }
    }
    // @cpt-end:cpt-cf-account-management-algo-tenant-hierarchy-management-soft-delete-preconditions:p1:inst-algo-sdelpc-rg-probe
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[allow(clippy::expect_used, clippy::unwrap_used, reason = "test helpers")]
#[path = "checker_tests.rs"]
mod checker_tests;
