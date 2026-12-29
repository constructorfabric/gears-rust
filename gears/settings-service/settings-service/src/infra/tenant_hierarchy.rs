//! Platform reads via [`tenant_resolver_sdk::from_hub`]. Per-call lookup avoids a startup
//! dependency and reports unavailability until the resolver registers.

use std::sync::Arc;

use async_trait::async_trait;
use tenant_resolver_sdk::{
    BarrierMode, GetAllDescendantsOptions, GetAncestorsOptions, GetTenantOptions,
    IsAncestorOptions, PlatformTenantResolverApi, PlatformTenantResolverApiExt, TenantId,
    TenantStatus, is_tenant_not_found,
};
use toolkit::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::resolution::{Subtree, TenantHierarchy};

/// The adapter.
pub struct HubTenantHierarchy {
    tenants: Arc<dyn PlatformTenantResolverApi>,
}

impl HubTenantHierarchy {
    /// Resolve the tenant resolver through this hub.
    #[must_use]
    pub fn new(hub: &Arc<ClientHub>) -> Self {
        Self {
            tenants: tenant_resolver_sdk::from_hub(hub),
        }
    }
}

/// The deepest level a descendants request asks the resolver for: well above
/// the design's ten-level anchor. A node found at this depth may have children below
/// it, so a walk that reaches it reports itself cut.
pub const SUBTREE_DEPTH_CEILING: u32 = 32;

fn map(err: CanonicalError) -> DomainError {
    if is_tenant_not_found(&err) {
        DomainError::NotFound { resource: "tenant" }
    } else {
        DomainError::dependency_unavailable("tenant resolver", "answer", err)
    }
}

#[async_trait]
impl TenantHierarchy for HubTenantHierarchy {
    async fn chain(&self, tenant: Uuid) -> Result<Vec<Uuid>, DomainError> {
        // Barriers ignored: runtime resolution walks the whole chain, because
        // a standalone tenant still needs the platform's defaults.
        let response = self
            .tenants
            .get_ancestors(
                PlatformSecurityContext::outbound_marker(),
                TenantId(tenant),
                GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Ignore),
            )
            .await
            .map_err(map)?;
        // The resolver answers parent-first; the walk wants root-first with the
        // requested tenant as the last element.
        let mut chain: Vec<Uuid> = response.ancestors.iter().rev().map(|r| r.id.0).collect();
        chain.push(tenant);
        Ok(chain)
    }

    async fn is_within_subtree(&self, caller: Uuid, target: Uuid) -> Result<bool, DomainError> {
        if caller == target {
            return Ok(true);
        }
        self.tenants
            .is_ancestor(
                PlatformSecurityContext::outbound_marker(),
                TenantId(caller),
                TenantId(target),
                IsAncestorOptions::new().with_barrier_mode(BarrierMode::Respect),
            )
            .await
            .map(|response| response.is_ancestor)
            .map_err(map)
    }

    async fn is_standalone(&self, tenant: Uuid) -> Result<bool, DomainError> {
        self.tenants
            .get_tenant(
                PlatformSecurityContext::outbound_marker(),
                TenantId(tenant),
                GetTenantOptions::new(),
            )
            .await
            .map(|response| response.tenant.self_managed)
            .map_err(map)
    }

    async fn subtree(&self, tenant: Uuid, budget: usize) -> Result<Subtree, DomainError> {
        // Read every pre-order page before applying the breadth-first budget. An SDK
        // count limit would fail the request, while callers need a truncated report of
        // distinct reachable tenants. A failed page still fails the walk.
        //
        // Suspended tenants retain their settings. Exclude tombstones so they cannot
        // exhaust the budget at platform scope. The resolver can still return live
        // children of a tombstone, but the walk cannot reach them through the missing
        // parent.
        let response = self
            .tenants
            .get_all_descendants(
                PlatformSecurityContext::outbound_marker(),
                TenantId(tenant),
                GetAllDescendantsOptions::unbounded()
                    .with_status([TenantStatus::Active, TenantStatus::Suspended])
                    .with_barrier_mode(BarrierMode::Respect)
                    .with_max_depth(SUBTREE_DEPTH_CEILING),
            )
            .await
            .map_err(map)?;
        // The resolver answers a flat set; breadth-first order is rebuilt from
        // the parent links it carries. The links are data, not a proof of a
        // tree: a child named under two parents, or a pair naming each other,
        // is walked once — the order holds distinct tenants and the budget
        // counts distinct tenants, so a cycle does not read as truncation.
        let mut children: std::collections::HashMap<Uuid, Vec<Uuid>> =
            std::collections::HashMap::new();
        for r in &response.descendants {
            if let Some(parent) = r.parent_id {
                children.entry(parent.0).or_default().push(r.id.0);
            }
        }
        // The link each descendant was reached through is kept with the
        // order: a walk over the whole subtree reads every descendant's chain
        // off it instead of asking the resolver again per node.
        let mut order = Vec::new();
        let mut parent = std::collections::HashMap::new();
        let mut seen: std::collections::HashSet<Uuid> = std::collections::HashSet::from([tenant]);
        let mut queue = std::collections::VecDeque::from([(tenant, 0_u32)]);
        let mut truncated = false;
        'walk: while let Some((next, depth)) = queue.pop_front() {
            for child in children.get(&next).into_iter().flatten() {
                if !seen.insert(*child) {
                    continue;
                }
                if order.len() >= budget {
                    truncated = true;
                    break 'walk;
                }
                order.push(*child);
                parent.insert(*child, next);
                // A node at the ceiling was answered without its children: what
                // lies below is unknown, and the walk says so.
                if depth + 1 >= SUBTREE_DEPTH_CEILING {
                    truncated = true;
                } else {
                    queue.push_back((*child, depth + 1));
                }
            }
        }
        Ok(Subtree {
            order,
            parent,
            truncated,
        })
    }
}

#[cfg(test)]
#[path = "tenant_hierarchy_tests.rs"]
mod tenant_hierarchy_tests;
