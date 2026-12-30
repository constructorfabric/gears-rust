// Created: 2026-04-23 by Constructor Tech
// Updated: 2026-12-15 by Constructor Tech

//! Only groups with a configured type code (default `TENANT_GROUP_TYPE_ID`) represent
//! tenants.
//!
//! Missing tenants yield `tenant_not_found`, RG outages yield `ServiceUnavailable`, and
//! other RG failures yield a neutral `Internal`. Log only the reason and category.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use resource_group_sdk::GROUP_TYPE_ID;
use resource_group_sdk::api::PlatformResourceGroupReadApi;
use resource_group_sdk::models::{ResourceGroup, ResourceGroupWithDepth};
use resource_group_sdk::odata::{GroupFilterField, HierarchyFilterField};
use tenant_resolver_sdk::{
    BarrierMode, GetDescendantsOptions, GetDescendantsPage, TenantId, TenantInfo, TenantRef,
    TenantStatus, paginate, tenant_not_found, validate_descendants_options,
};
use toolkit::api::odata::MAX_FILTER_LEN;
use toolkit_canonical_errors::CanonicalError;
use toolkit_macros::domain_model;
use toolkit_odata::ODataQuery;
use toolkit_odata::ast::{Expr, Value};
use toolkit_odata::filter::FilterField;
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

/// Neutral detail of an `Internal` error: the cause is logged, never returned.
const SOURCE_FAILED: &str = "the tenant source could not be read";

/// `<field> in ('<type1>', '<type2>', …)` — restrict a query to
/// tenant-typed groups only.
///
/// Takes the field name so the same helper serves both
/// `HierarchyFilterField::Type` (hierarchy walks) and
/// `GroupFilterField::Type` (`list_groups`); both resolve to the public
/// name `"type"`, but each call site names the typed enum it queries.
fn tenant_type_filter(field_name: &str, tenant_types: &[String]) -> Expr {
    Expr::In(
        Box::new(Expr::Identifier(field_name.to_owned())),
        tenant_types
            .iter()
            .map(|t| Expr::Value(Value::String(t.clone())))
            .collect(),
    )
}

/// `type in (<tenant types>) and id in (<ids>)`, the batch lookup's filter.
fn tenants_by_id_filter(tenant_types: &[String], ids: &[Uuid]) -> Expr {
    tenant_type_filter(GroupFilterField::Type.name(), tenant_types).and(Expr::In(
        Box::new(Expr::Identifier(GroupFilterField::Id.name().to_owned())),
        ids.iter().map(|id| Expr::Value(Value::Uuid(*id))).collect(),
    ))
}

/// Upper bound of ids per `list_groups` request, whatever the filter budget
/// leaves: 100 ids are about 4 KiB of `$filter`.
const MAX_IDS_PER_LIST_REQUEST: usize = 100;

/// Rows per resource-group page, the most it returns. A hierarchy read loads its whole
/// subtree for every page, so small pages multiply that cost.
const RG_PAGE_SIZE: u64 = 200;

/// Encoded length of one more id in `id in (...)`: a comma and a UUID literal.
const ENCODED_ID_LEN: usize = 1 + uuid::fmt::Hyphenated::LENGTH;

/// Ids per `list_groups` request such that the encoded filter, tenant types
/// included, stays within the REST server's [`MAX_FILTER_LEN`]. `None` when
/// the tenant types leave no room for a single id; every other filter of this
/// plugin is shorter than the one-id filter, so it fits whenever this one does.
pub(crate) fn ids_per_list_request(tenant_types: &[String]) -> Option<usize> {
    let one_id = toolkit_odata::encode_filter(&tenants_by_id_filter(tenant_types, &[Uuid::nil()]))
        .ok()?
        .len();
    let spare = MAX_FILTER_LEN.checked_sub(one_id)?;
    Some((1 + spare.div_euclid(ENCODED_ID_LEN)).min(MAX_IDS_PER_LIST_REQUEST))
}

/// Read the RG hierarchy through `PlatformResourceGroupReadApi` as the platform workload,
/// independently of the caller's context.
#[domain_model]
pub struct Service {
    rg: Arc<dyn PlatformResourceGroupReadApi>,
    /// Configured tenant RG type paths, used for the `list_groups` filter.
    tenant_types: Vec<String>,
    /// Chunk size of the batch lookup, see [`ids_per_list_request`].
    ids_per_request: usize,
    /// Precomputed `type in (<tenant types>)` query used for multi-row
    /// ancestor / descendant walks.
    ///
    /// Built once via the AST constructors instead of re-parsing a filter
    /// string on every lookup. The `Box<Expr>` clone that eventually lands
    /// in `ODataQuery` happens once per `drain_hierarchy_pages` invocation,
    /// not per page.
    tenant_type_query: ODataQuery,
}

impl Service {
    pub fn new(rg: Arc<dyn PlatformResourceGroupReadApi>, tenant_types: Vec<String>) -> Self {
        let type_filter = tenant_type_filter(HierarchyFilterField::Type.name(), &tenant_types);
        let tenant_type_query = ODataQuery::default().with_filter(type_filter);
        // `RgTrPluginConfig::validate` refuses tenant types that leave no room
        // for an id; without it the lookups go one by one and RG refuses them.
        let ids_per_request = ids_per_list_request(&tenant_types).unwrap_or(1);
        Self {
            rg,
            tenant_types,
            ids_per_request,
            tenant_type_query,
        }
    }

    // -- Public query methods (called from client.rs) --

    /// Use the nearest tenant ancestor as parent, skipping non-tenant groups. Decode only
    /// the requested group's metadata. Missing and non-tenant groups yield a tenant
    /// `NotFound`.
    pub(super) async fn resolve_tenant(&self, id: TenantId) -> Result<TenantInfo, CanonicalError> {
        let items = self
            .drain_hierarchy_pages(id.0, &self.tenant_type_query, Direction::Ancestors)
            .await?;

        let group = items
            .iter()
            .find(|g| g.hierarchy.depth == 0 && self.is_tenant_type(&g.code))
            .ok_or_else(|| tenant_not_found(id))?;
        let parent = items
            .iter()
            .filter(|g| g.hierarchy.depth < 0 && self.is_tenant_type(&g.code))
            .max_by_key(|g| g.hierarchy.depth)
            .map(|g| g.id);
        tenant_info(
            group.id,
            &group.name,
            &group.code,
            parent,
            group.metadata.as_ref(),
        )
    }

    /// ADR-0004 requires exactly one tenant without a tenant ancestor.
    /// A non-tenant group can sit above the root or between two tenants.
    pub(super) async fn resolve_root(&self) -> Result<TenantInfo, CanonicalError> {
        let query = ODataQuery::default().with_filter(tenant_type_filter(
            GroupFilterField::Type.name(),
            &self.tenant_types,
        ));
        let mut tenants = self.drain_list_groups_pages(query).await?;
        tenants.retain(|g| self.is_tenant_type(&g.code));
        let parents = self
            .nearest_tenant_parents(tenants.iter().map(|g| (g.id, g.hierarchy.parent_id)))
            .await?;
        tenants.retain(|g| matches!(parents.get(&g.id), Some(None)));

        if let [root] = tenants.as_slice() {
            return tenant_info(
                root.id,
                &root.name,
                &root.code,
                None,
                root.metadata.as_ref(),
            );
        }
        let count = tenants.len();
        tracing::error!(
            count,
            "rg-tr-plugin: resource-group holds {count} tenants without tenant ancestors; \
             exactly one root tenant is expected (ADR-0004)"
        );
        Err(
            CanonicalError::internal(format!("{count} root tenants found, exactly one expected"))
                .create(),
        )
    }

    /// Deduplicate ids in input order and drain `list_groups` for each chunk.
    /// [`ids_per_list_request`] budgets both tenant types and ids against the REST
    /// `$filter` limit.
    ///
    /// Missing ids are skipped. Each tenant appears once, in RG order within each chunk.
    /// `client.rs` filters the result by status.
    pub(super) async fn resolve_tenants_batch(
        &self,
        ids: &[TenantId],
    ) -> Result<Vec<TenantInfo>, CanonicalError> {
        let mut seen = HashSet::with_capacity(ids.len());
        let unique_ids: Vec<Uuid> = ids
            .iter()
            .map(|id| id.0)
            .filter(|id| seen.insert(*id))
            .collect();

        let mut seen_groups = HashSet::with_capacity(unique_ids.len());
        let mut items: Vec<ResourceGroup> = Vec::new();
        for chunk in unique_ids.chunks(self.ids_per_request) {
            let filter = tenants_by_id_filter(&self.tenant_types, chunk);
            items.extend(
                self.drain_list_groups_pages(ODataQuery::default().with_filter(filter))
                    .await?
                    .into_iter()
                    .filter(|g| self.is_tenant_type(&g.code) && seen_groups.insert(g.id)),
            );
        }
        let parents = self
            .nearest_tenant_parents(items.iter().map(|g| (g.id, g.hierarchy.parent_id)))
            .await?;

        items
            .iter()
            .map(|g| {
                tenant_info(
                    g.id,
                    &g.name,
                    &g.code,
                    parents.get(&g.id).copied().flatten(),
                    g.metadata.as_ref(),
                )
            })
            .collect()
    }

    /// Return the tenant and its barrier-filtered ancestors from direct parent to root.
    pub(super) async fn resolve_ancestors(
        &self,
        id: TenantId,
        barrier_mode: BarrierMode,
    ) -> Result<(TenantRef, Vec<TenantRef>), CanonicalError> {
        let (tenant, ancestors) = self.ancestor_groups(id).await?;
        visible_ancestors(&tenant, &ancestors, barrier_mode)
    }

    /// Load the tenant groups of the subtree and link each to its nearest tenant ancestor
    /// across non-tenant groups, which never act as barriers. [`paginate`] walks in
    /// pre-order by sibling id. Barriers and `max_depth` prune branches, while status
    /// filters only affect output.
    pub(super) async fn resolve_descendants(
        &self,
        id: TenantId,
        options: &GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        validate_descendants_options(id, options)?;

        let groups = self.tenant_hierarchy(id.0, Direction::Descendants).await?;
        let pivot = groups
            .iter()
            .find(|g| g.hierarchy.depth == 0)
            .ok_or_else(|| tenant_not_found(id))?;
        let parents = self
            .nearest_tenant_parents(groups.iter().map(|g| (g.id, g.hierarchy.parent_id)))
            .await?;

        let tenant = tenant_ref(pivot, parents.get(&pivot.id).copied().flatten())?;
        let subtree = reachable_tenants(pivot.id, &groups, &parents, options)?;
        paginate(tenant, subtree, options)
    }

    /// Check if `ancestor_id` is an ancestor of `descendant_id`.
    ///
    /// A missing tenant is a tenant `NotFound`; when both are missing, the
    /// ancestor is reported.
    pub(super) async fn check_is_ancestor(
        &self,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        barrier_mode: BarrierMode,
    ) -> Result<bool, CanonicalError> {
        // Non-reflexive, but a bogus ID is still `NotFound`.
        if ancestor_id == descendant_id {
            self.resolve_tenant(ancestor_id).await?;
            return Ok(false);
        }

        let (tenant, ancestors) = match self.ancestor_groups(descendant_id).await {
            Ok(found) => found,
            Err(err) if tenant_resolver_sdk::is_tenant_not_found(&err) => {
                // Both missing: report the ancestor.
                self.resolve_tenant(ancestor_id).await?;
                return Err(err);
            }
            Err(err) => return Err(err),
        };

        // With barriers respected, a self-managed descendant sees no ancestor, and any
        // other sees up to the first self-managed one.
        let (_, visible) = visible_ancestors(&tenant, &ancestors, barrier_mode)?;
        if visible.iter().any(|a| a.id == ancestor_id) {
            return Ok(true);
        }
        if !ancestors.iter().any(|g| g.id == ancestor_id.0) {
            // Not in the chain: `false` only when the ancestor exists.
            self.resolve_tenant(ancestor_id).await?;
        }
        Ok(false)
    }

    // -- Internal helpers --

    /// The group of tenant `id` and those of all its tenant ancestors, hidden ones
    /// included, from the direct parent to the root. Metadata is not decoded:
    /// [`visible_ancestors`] does that for what the caller sees.
    async fn ancestor_groups(
        &self,
        id: TenantId,
    ) -> Result<(ResourceGroupWithDepth, Vec<ResourceGroupWithDepth>), CanonicalError> {
        let (mut anchor, mut ancestors): (Vec<_>, Vec<_>) = self
            .tenant_hierarchy(id.0, Direction::Ancestors)
            .await?
            .into_iter()
            .filter(|g| g.hierarchy.depth <= 0)
            .partition(|g| g.hierarchy.depth == 0);
        let tenant = anchor.pop().ok_or_else(|| tenant_not_found(id))?;
        // The direct parent has the greatest depth, -1.
        ancestors.sort_by_key(|g| std::cmp::Reverse(g.hierarchy.depth));
        Ok((tenant, ancestors))
    }

    /// The tenant groups above or below `group_id`, itself included. Resource-group pages
    /// by offset, so a concurrent change can repeat a row: the first copy counts, as in
    /// [`paginate`], and a later one cannot lift a barrier.
    async fn tenant_hierarchy(
        &self,
        group_id: Uuid,
        direction: Direction,
    ) -> Result<Vec<ResourceGroupWithDepth>, CanonicalError> {
        let mut groups = self
            .drain_hierarchy_pages(group_id, &self.tenant_type_query, direction)
            .await?;
        let mut seen = HashSet::with_capacity(groups.len());
        groups.retain(|g| self.is_tenant_type(&g.code) && seen.insert(g.id));
        Ok(groups)
    }

    /// Drain what `base_query` selects around `group_id`. Over REST the client replaces
    /// the platform marker with this workload's internal credential.
    async fn drain_hierarchy_pages(
        &self,
        group_id: Uuid,
        base_query: &ODataQuery,
        direction: Direction,
    ) -> Result<Vec<ResourceGroupWithDepth>, CanonicalError> {
        let platform = PlatformSecurityContext::outbound_marker();
        let mut all_items = Vec::new();
        let mut query = base_query.clone().with_limit(RG_PAGE_SIZE);

        loop {
            let page = match direction {
                Direction::Ancestors => {
                    self.rg
                        .get_group_ancestors(&platform, group_id, &query)
                        .await
                }
                Direction::Descendants => {
                    self.rg
                        .get_group_descendants(&platform, group_id, &query)
                        .await
                }
            }
            .map_err(|e| rg_error(&e, Some(group_id)))?;

            all_items.extend(page.items);

            match page.page_info.next_cursor {
                Some(cursor) => query = query.with_cursor(decode_cursor(&cursor)?),
                None => break,
            }
        }

        Ok(all_items)
    }

    /// Whether `code` is one of the configured tenant types.
    ///
    /// Applied to every row RG returns, on top of the `type in (...)`
    /// filter: an RG build whose hierarchy reads ignore that predicate would
    /// otherwise leak non-tenant groups into tenant results.
    fn is_tenant_type(&self, code: &str) -> bool {
        self.tenant_types.iter().any(|t| t == code)
    }

    /// Find the nearest tenant ancestor for each of `tenants`, given with their parent
    /// groups. Only parents that are not among `tenants` are read, by level and without
    /// filtering by type, so the walk can cross non-tenant groups.
    async fn nearest_tenant_parents(
        &self,
        tenants: impl IntoIterator<Item = (Uuid, Option<Uuid>)>,
    ) -> Result<HashMap<Uuid, Option<Uuid>>, CanonicalError> {
        let mut cursors: HashMap<Uuid, Option<Uuid>> = tenants.into_iter().collect();
        // What is known of each group read so far: tenant or not, and its parent.
        let mut known: HashMap<Uuid, (bool, Option<Uuid>)> = cursors
            .iter()
            .map(|(&tenant, &parent)| (tenant, (true, parent)))
            .collect();
        let mut resolved = HashMap::with_capacity(cursors.len());
        loop {
            let mut unknown = HashSet::new();
            cursors.retain(|&group, cursor| {
                let mut steps = 0;
                while let Some(at) = *cursor {
                    match known.get(&at) {
                        Some(&(true, _)) => break,
                        Some(&(false, parent)) if steps <= known.len() => {
                            *cursor = parent;
                            steps += 1;
                        }
                        // A cycle of non-tenant groups ends the walk.
                        Some(_) => {
                            *cursor = None;
                        }
                        None => {
                            unknown.insert(at);
                            return true;
                        }
                    }
                }
                resolved.insert(group, *cursor);
                false
            });
            if unknown.is_empty() {
                return Ok(resolved);
            }
            // Chunked like `resolve_tenants_batch`: without the type list this
            // filter is shorter than the batch lookup's, so it fits too.
            let unknown_ids: Vec<Uuid> = unknown.iter().copied().collect();
            for chunk in unknown_ids.chunks(self.ids_per_request) {
                let id_in = Expr::In(
                    Box::new(Expr::Identifier(GroupFilterField::Id.name().to_owned())),
                    chunk
                        .iter()
                        .map(|id| Expr::Value(Value::Uuid(*id)))
                        .collect(),
                );
                for group in self
                    .drain_list_groups_pages(ODataQuery::default().with_filter(id_in))
                    .await?
                {
                    known.insert(
                        group.id,
                        (self.is_tenant_type(&group.code), group.hierarchy.parent_id),
                    );
                }
            }
            // A parent RG does not return ends the walk: no tenant above it.
            for id in unknown {
                known.entry(id).or_insert((false, None));
            }
        }
    }

    /// Drain all pages from `list_groups` for the given query. Mirrors
    /// `drain_hierarchy_pages` but for the flat listing endpoint — no
    /// per-anchor `NotFound` mapping, since `list_groups` returns an empty
    /// page (not `NotFound`) when the filter matches no rows. Platform-plane,
    /// like `drain_hierarchy_pages`.
    async fn drain_list_groups_pages(
        &self,
        base_query: ODataQuery,
    ) -> Result<Vec<ResourceGroup>, CanonicalError> {
        let platform = PlatformSecurityContext::outbound_marker();
        let mut all_items = Vec::new();
        let mut query = base_query.with_limit(RG_PAGE_SIZE);

        loop {
            let page = self
                .rg
                .list_groups(&platform, &query)
                .await
                .map_err(|e| rg_error(&e, None))?;

            all_items.extend(page.items);

            match page.page_info.next_cursor {
                Some(cursor) => query = query.with_cursor(decode_cursor(&cursor)?),
                None => break,
            }
        }

        Ok(all_items)
    }
}

#[derive(Clone, Copy)]
#[allow(unknown_lints, de0309_must_have_domain_model)]
enum Direction {
    Ancestors,
    Descendants,
}

// -- Errors --

/// Map a resource-group error to the plugin's canonical error.
///
/// - `NotFound` of the anchor group (`anchor`) → tenant `NotFound`;
/// - `ServiceUnavailable` → `ServiceUnavailable` (keeps `retry_after`);
/// - anything else → `Internal` with a neutral detail.
///
/// Logs carry a fixed reason and resource-group's category, never its text.
fn rg_error(err: &CanonicalError, anchor: Option<Uuid>) -> CanonicalError {
    match err {
        CanonicalError::NotFound { .. } => {
            let missing = anchor.filter(|id| {
                err.resource_type() == Some(GROUP_TYPE_ID)
                    && err
                        .resource_name()
                        .and_then(|name| Uuid::parse_str(name).ok())
                        == Some(*id)
            });
            match missing {
                Some(id) => tenant_not_found(TenantId(id)),
                None => internal("rg_not_found_other", err.title()),
            }
        }
        CanonicalError::ServiceUnavailable { .. } => {
            tracing::warn!(
                reason = "rg_unavailable",
                category = err.title(),
                "rg-tr-plugin: resource-group is unavailable"
            );
            let unavailable = CanonicalError::service_unavailable();
            match err.retry_after_seconds() {
                Some(seconds) => unavailable.with_retry_after_seconds(seconds),
                None => unavailable,
            }
            .create()
        }
        _ => internal("rg_error", err.title()),
    }
}

/// `Internal` with a neutral detail, logged by a fixed `reason` and the
/// category of what failed; never resource-group's text.
fn internal(reason: &'static str, category: &str) -> CanonicalError {
    tracing::error!(reason, category, "rg-tr-plugin: resource-group read failed");
    CanonicalError::internal(SOURCE_FAILED).create()
}

fn decode_cursor(cursor: &str) -> Result<toolkit_odata::CursorV1, CanonicalError> {
    toolkit_odata::CursorV1::decode(cursor)
        .map_err(|_| internal("rg_cursor_undecodable", "Internal"))
}

// -- Mapping helpers --

fn tenant_info(
    id: Uuid,
    name: &str,
    code: &str,
    parent_id: Option<Uuid>,
    metadata: Option<&serde_json::Value>,
) -> Result<TenantInfo, CanonicalError> {
    let tenant = TenantInfo::new(TenantId(id), name, parse_status(id, metadata)?)
        .with_tenant_type(code)
        .with_self_managed(parse_self_managed(id, metadata)?);
    Ok(match parent_id {
        Some(parent) => tenant.with_parent_id(TenantId(parent)),
        None => tenant,
    })
}

/// Decode the tenants that a walk from `start` reaches under `options`. What a barrier or
/// `max_depth` prunes, the barrier itself included, is not decoded beyond the flag that
/// prunes it, so its metadata cannot fail the query.
fn reachable_tenants(
    start: Uuid,
    groups: &[ResourceGroupWithDepth],
    parents: &HashMap<Uuid, Option<Uuid>>,
    options: &GetDescendantsOptions,
) -> Result<Vec<TenantRef>, CanonicalError> {
    let mut children: HashMap<Uuid, Vec<&ResourceGroupWithDepth>> = HashMap::new();
    for group in groups.iter().filter(|g| g.id != start) {
        if let Some(parent) = parents.get(&group.id).copied().flatten() {
            children.entry(parent).or_default().push(group);
        }
    }

    let respect = respects_barriers(options.barrier_mode());
    let mut reached = Vec::new();
    let mut pending = vec![(start, 1)];
    while let Some((parent, depth)) = pending.pop() {
        if options.max_depth().is_some_and(|max| depth > max) {
            continue;
        }
        // Taken out of the map, so a cycle of parents ends.
        for group in children.remove(&parent).into_iter().flatten() {
            if respect && parse_self_managed(group.id, group.metadata.as_ref())? {
                continue;
            }
            reached.push(tenant_ref(group, Some(parent))?);
            pending.push((group.id, depth + 1));
        }
    }
    Ok(reached)
}

/// `group` as a tenant whose parent is `parent_id`.
fn tenant_ref(
    group: &ResourceGroupWithDepth,
    parent_id: Option<Uuid>,
) -> Result<TenantRef, CanonicalError> {
    let tenant = TenantRef::new(
        TenantId(group.id),
        parse_status(group.id, group.metadata.as_ref())?,
    )
    .with_tenant_type(group.code.clone())
    .with_self_managed(parse_self_managed(group.id, group.metadata.as_ref())?);
    Ok(match parent_id {
        Some(parent) => tenant.with_parent_id(TenantId(parent)),
        None => tenant,
    })
}

// -- Metadata parsing helpers --

/// The `status` of group metadata: `Active` when absent; an unknown value
/// fails closed with `Internal`.
fn parse_status(
    id: Uuid,
    metadata: Option<&serde_json::Value>,
) -> Result<TenantStatus, CanonicalError> {
    let Some(status) = metadata.and_then(|m| m.get("status")) else {
        return Ok(TenantStatus::Active);
    };
    match status.as_str() {
        Some("active") => Ok(TenantStatus::Active),
        Some("suspended") => Ok(TenantStatus::Suspended),
        Some("deleted") => Ok(TenantStatus::Deleted),
        _ => {
            tracing::error!(
                group_id = %id,
                reason = "unknown_status",
                "rg-tr-plugin: unknown tenant status in group metadata"
            );
            Err(CanonicalError::internal(SOURCE_FAILED).create())
        }
    }
}

/// The `self_managed` of group metadata: `false` when absent. A value that is no boolean
/// fails closed with `Internal`: `false` would open the tenant to its ancestors, and
/// `true` would drop what they assigned to it.
fn parse_self_managed(
    id: Uuid,
    metadata: Option<&serde_json::Value>,
) -> Result<bool, CanonicalError> {
    let Some(flag) = metadata.and_then(|m| m.get("self_managed")) else {
        return Ok(false);
    };
    flag.as_bool().ok_or_else(|| {
        tracing::error!(
            group_id = %id,
            reason = "malformed_self_managed",
            "rg-tr-plugin: `self_managed` in group metadata is not a boolean"
        );
        CanonicalError::internal(SOURCE_FAILED).create()
    })
}

// -- Barriers --

/// Fail closed: any mode other than `Ignore` respects barriers.
fn respects_barriers(mode: BarrierMode) -> bool {
    mode != BarrierMode::Ignore
}

/// Decode `tenant` and those of its `ancestors`, ordered from the direct parent up, that it
/// sees: all of them when barriers are ignored. Otherwise a self-managed tenant sees none,
/// and any other sees up to the first self-managed ancestor, that one included. Hidden
/// ancestors are not decoded, so their metadata cannot fail the query.
fn visible_ancestors(
    tenant: &ResourceGroupWithDepth,
    ancestors: &[ResourceGroupWithDepth],
    barrier_mode: BarrierMode,
) -> Result<(TenantRef, Vec<TenantRef>), CanonicalError> {
    let respect = respects_barriers(barrier_mode);
    let tenant = tenant_ref(tenant, ancestors.first().map(|g| g.id))?;
    let mut visible: Vec<TenantRef> = Vec::new();
    for (n, group) in ancestors.iter().enumerate() {
        if respect && visible.last().unwrap_or(&tenant).self_managed {
            break;
        }
        visible.push(tenant_ref(group, ancestors.get(n + 1).map(|up| up.id))?);
    }
    Ok((tenant, visible))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "service_tests.rs"]
mod service_tests;
