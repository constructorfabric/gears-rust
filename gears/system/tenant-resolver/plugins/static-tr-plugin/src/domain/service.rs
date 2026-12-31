// Updated: 2026-12-15 by Constructor Tech
//! Domain service for the static tenant resolver plugin.

use std::collections::{HashMap, HashSet};

use tenant_resolver_sdk::{
    BarrierMode, GetDescendantsOptions, GetDescendantsPage, TenantId, TenantInfo, TenantRef,
    paginate, tenant_not_found,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_macros::domain_model;

use crate::config::StaticTrPluginConfig;

/// Static tenant resolver service.
///
/// Stores tenant data in memory, loaded from configuration.
/// Supports hierarchical tenant model with parent-child relationships.
#[domain_model]
pub struct Service {
    /// Tenant info by ID.
    pub(super) tenants: HashMap<TenantId, TenantInfo>,

    /// Children index: `parent_id` -> child tenant IDs, ordered by id.
    pub(super) children: HashMap<TenantId, Vec<TenantId>>,

    /// Cached root tenant (the unique tenant with `parent_id == None`).
    pub(super) root: TenantInfo,
}

impl Service {
    /// Creates a new service from configuration.
    ///
    /// Validates the single-root tree invariant up front and fails fast on
    /// invalid configurations (zero or multiple roots, dangling `parent_id`
    /// references).
    ///
    /// # Errors
    ///
    /// Propagates [`StaticTrPluginConfig::validate`] errors.
    pub fn from_config(cfg: &StaticTrPluginConfig) -> anyhow::Result<Self> {
        cfg.validate()?;

        let tenants: HashMap<TenantId, TenantInfo> = cfg
            .tenants
            .iter()
            .map(|t| {
                let mut info = TenantInfo::new(TenantId(t.id), t.name.clone(), t.status)
                    .with_self_managed(t.self_managed);
                if let Some(tenant_type) = &t.tenant_type {
                    info = info.with_tenant_type(tenant_type.clone());
                }
                if let Some(parent_id) = t.parent_id {
                    info = info.with_parent_id(TenantId(parent_id));
                }
                (info.id, info)
            })
            .collect();

        // Children index, siblings ordered by id.
        let mut children: HashMap<TenantId, Vec<TenantId>> = HashMap::new();
        for tenant in tenants.values() {
            if let Some(parent_id) = tenant.parent_id {
                children.entry(parent_id).or_default().push(tenant.id);
            }
        }
        for siblings in children.values_mut() {
            siblings.sort_unstable();
        }

        // validate() has already guaranteed that exactly one tenant has
        // parent_id == None, so this search always finds it.
        let root = tenants
            .values()
            .find(|t| t.parent_id.is_none())
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "static-tr-plugin: internal error -- validate() succeeded but no root found"
                )
            })?;

        Ok(Self {
            tenants,
            children,
            root,
        })
    }

    /// The tenant `id`.
    ///
    /// # Errors
    ///
    /// A tenant `NotFound` when `id` is not configured.
    pub(super) fn tenant(&self, id: TenantId) -> Result<&TenantInfo, CanonicalError> {
        self.tenants.get(&id).ok_or_else(|| tenant_not_found(id))
    }

    /// Collect ancestors from a tenant to root.
    ///
    /// Returns ancestors ordered from direct parent to root.
    /// Stops at barriers unless `barrier_mode` is `Ignore`.
    /// If the starting tenant itself is a barrier, returns empty (consistent
    /// with `is_ancestor` returning `false` for barrier descendants).
    ///
    /// Note: The starting tenant is NOT included in the result.
    pub(super) fn collect_ancestors(
        &self,
        id: TenantId,
        barrier_mode: BarrierMode,
    ) -> Vec<TenantRef> {
        let respect = respects_barriers(barrier_mode);
        let mut ancestors = Vec::new();
        let mut visited = HashSet::new();
        visited.insert(id);

        // Start from the tenant's parent
        let Some(tenant) = self.tenants.get(&id) else {
            return ancestors;
        };

        // If the starting tenant is a barrier, it cannot see its parent chain
        if respect && tenant.self_managed {
            return ancestors;
        }

        let mut current_parent_id = tenant.parent_id;

        while let Some(parent_id) = current_parent_id {
            if !visited.insert(parent_id) {
                break; // Cycle detected
            }

            let Some(parent) = self.tenants.get(&parent_id) else {
                break;
            };

            // Barrier semantics: include the barrier tenant, but stop traversal
            // at it (don't continue to its parent).
            ancestors.push(parent.into());

            if respect && parent.self_managed {
                break;
            }

            current_parent_id = parent.parent_id;
        }

        ancestors
    }

    /// Keep parents regardless of status so `paginate` can reach matching children.
    fn subtree(&self, id: TenantId, options: &GetDescendantsOptions) -> Vec<TenantRef> {
        let max_depth = options.max_depth().unwrap_or(u32::MAX);
        if max_depth == 0 {
            return Vec::new();
        }
        let respect = respects_barriers(options.barrier_mode());
        let mut result = Vec::new();
        let mut visited = HashSet::from([id]);
        let mut stack: Vec<_> = self.children_of(id).rev().map(|child| (child, 1)).collect();
        while let Some((child_id, depth)) = stack.pop() {
            if !visited.insert(child_id) {
                continue;
            }
            let Some(child) = self.tenants.get(&child_id) else {
                continue;
            };
            if respect && child.self_managed {
                continue;
            }
            result.push(TenantRef::from(child));
            if depth < max_depth {
                stack.extend(self.children_of(child_id).rev().map(|id| (id, depth + 1)));
            }
        }
        result
    }

    fn children_of(&self, id: TenantId) -> impl DoubleEndedIterator<Item = TenantId> + '_ {
        self.children.get(&id).into_iter().flatten().copied()
    }

    /// Page [`Self::subtree`] with [`paginate`]. Barriers and `max_depth` prune branches.
    /// Status filters hide individual tenants but preserve their descendants.
    ///
    /// # Errors
    ///
    /// A tenant `NotFound` when `id` is not configured; `InvalidArgument` for a
    /// bad `limit` or cursor.
    pub(super) fn descendants_page(
        &self,
        id: TenantId,
        options: &GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        let tenant = self.tenant(id)?;
        paginate(tenant.into(), self.subtree(id, options), options)
    }

    /// Check strict ancestry under the requested barrier mode. A tenant cannot be its own
    /// ancestor.
    ///
    /// # Errors
    ///
    /// A tenant `NotFound` if either tenant does not exist; the ancestor is
    /// reported when both are missing.
    pub(super) fn is_ancestor_of(
        &self,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        barrier_mode: BarrierMode,
    ) -> Result<bool, CanonicalError> {
        // The ancestor first: it is the one reported when both are missing.
        self.tenant(ancestor_id)?;
        let descendant = self.tenant(descendant_id)?;

        // Self is NOT an ancestor of self
        if ancestor_id == descendant_id {
            return Ok(false);
        }

        let respect = respects_barriers(barrier_mode);

        // If the descendant itself is a barrier, the ancestor cannot claim
        // parentage — consistent with get_descendants excluding barriers.
        if respect && descendant.self_managed {
            return Ok(false);
        }

        // Walk up the chain from descendant
        let mut visited = HashSet::new();
        visited.insert(descendant_id);
        let mut current_parent_id = descendant.parent_id;

        while let Some(parent_id) = current_parent_id {
            if !visited.insert(parent_id) {
                break; // Cycle detected
            }

            let Some(parent) = self.tenants.get(&parent_id) else {
                break;
            };

            // Found the ancestor
            if parent_id == ancestor_id {
                return Ok(true);
            }

            // Barrier semantics: if the parent is self_managed and not the target
            // ancestor, traversal is blocked beyond this point.
            if respect && parent.self_managed {
                return Ok(false);
            }

            current_parent_id = parent.parent_id;
        }

        // Reached root without finding ancestor
        Ok(false)
    }
}

/// Whether `mode` stops at self-managed tenants. Fail closed: a mode this
/// plugin does not know respects barriers.
fn respects_barriers(mode: BarrierMode) -> bool {
    !matches!(mode, BarrierMode::Ignore)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "service_tests.rs"]
mod service_tests;
