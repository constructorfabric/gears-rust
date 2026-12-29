// Created: 2026-04-23 by Constructor Tech
// Updated: 2026-12-15 by Constructor Tech

//! Domain service for the RG tenant resolver plugin.
//!
//! Maps Resource Group hierarchy data to tenant resolver models.
//! Groups whose type code is one of the configured tenant types (default:
//! `TENANT_GROUP_TYPE_ID`) are treated as tenants; all other groups are
//! invisible to this plugin.
//!
//! Errors are canonical: a missing tenant is `tenant_not_found`, an
//! unavailable resource-group is `ServiceUnavailable`, anything else is
//! `Internal` with a neutral detail (the cause is logged).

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

/// RG-based tenant resolver service.
///
/// Resolves tenant data from Resource Group hierarchy. Only groups whose
/// type code is one of the configured tenant types are treated as tenants
/// (default: `resource_group_sdk::TENANT_GROUP_TYPE_ID`).
///
/// It reads resource-group on the platform plane
/// (`PlatformResourceGroupReadApi`) as the platform workload, and takes
/// nothing from its caller's context.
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

    /// Get a single tenant by ID.
    ///
    /// Reads the tenant-typed ancestor chain, so the parent is the nearest
    /// tenant above the group even across non-tenant groups; only the
    /// tenant's own metadata is decoded. A tenant `NotFound` if the group
    /// doesn't exist or isn't a tenant type.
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

    /// The root tenant: the only tenant-typed group without a parent.
    ///
    /// The platform holds exactly one root (ADR-0004,
    /// `docs/arch/authorization/ADR/0004-single-root-tenant-model-topology.md`);
    /// none or several is `Internal` naming the count. Resource-group cannot
    /// filter on a missing parent, so this reads every tenant-typed group.
    pub(super) async fn resolve_root(&self) -> Result<TenantInfo, CanonicalError> {
        let query = ODataQuery::default().with_filter(tenant_type_filter(
            GroupFilterField::Type.name(),
            &self.tenant_types,
        ));
        let roots: Vec<ResourceGroup> = self
            .drain_list_groups_pages(query)
            .await?
            .into_iter()
            .filter(|g| self.is_tenant_type(&g.code) && g.hierarchy.parent_id.is_none())
            .collect();

        if let [root] = roots.as_slice() {
            return tenant_info(
                root.id,
                &root.name,
                &root.code,
                root.hierarchy.parent_id,
                root.metadata.as_ref(),
            );
        }
        let count = roots.len();
        tracing::error!(
            count,
            "rg-tr-plugin: resource-group holds {count} parentless tenant groups; \
             exactly one root tenant is expected (ADR-0004)"
        );
        Err(
            CanonicalError::internal(format!("{count} root tenants found, exactly one expected"))
                .create(),
        )
    }

    /// Get multiple tenants by IDs in as few RG round-trips as the filter
    /// budget allows.
    ///
    /// Issues `list_groups` with an `OData` filter
    /// `type in (<tenant types>) and id in (id1, id2, …)` per chunk of
    /// [`ids_per_list_request`] ids, and drains each chunk's pagination. The
    /// chunking keeps every `$filter`, tenant types included, within the REST
    /// server's limit, so a large `get_tenants` call works over REST as it
    /// does in process.
    ///
    /// - IDs not present in RG are silently skipped — `list_groups` simply
    ///   does not include them in the response.
    /// - Duplicate IDs in `ids` are de-duplicated (first occurrence kept); each
    ///   tenant appears once.
    /// - Chunks are requested in input order and their results concatenated;
    ///   the order within a chunk is RG's (the SDK trait leaves ordering
    ///   unspecified).
    /// - Status filtering is the caller's responsibility — applied in
    ///   `client.rs::get_tenants` against the returned `TenantInfo` list.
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

    /// Resolve ancestors of a tenant.
    ///
    /// Returns the tenant itself (depth=0) and ancestors (depth < 0) ordered
    /// from direct parent to root, filtered by `barrier_mode`.
    pub(super) async fn resolve_ancestors(
        &self,
        id: TenantId,
        barrier_mode: BarrierMode,
    ) -> Result<(TenantRef, Vec<TenantRef>), CanonicalError> {
        let (tenant, chain) = self.ancestor_chain(id).await?;
        let filtered = filter_ancestors_by_barrier(&tenant, chain, barrier_mode);
        Ok((tenant, filtered))
    }

    /// One page of the descendants of a tenant.
    ///
    /// Loads the whole subtree from RG, all group types, and pages its tenant
    /// groups with [`paginate`]: pre-order, siblings by id, barriers and
    /// `max_depth` prune, the status filter only selects what is emitted. A
    /// tenant under a non-tenant group hangs off its nearest tenant ancestor,
    /// as `is_ancestor` and `get_ancestors` see it (their chains skip
    /// non-tenant groups); a non-tenant group is never a barrier.
    pub(super) async fn resolve_descendants(
        &self,
        id: TenantId,
        options: &GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        validate_descendants_options(id, options)?;

        let items = self
            .drain_hierarchy_pages(id.0, &ODataQuery::default(), Direction::Descendants)
            .await?;

        let tenant_group = items
            .iter()
            .find(|g| g.hierarchy.depth == 0 && self.is_tenant_type(&g.code))
            .ok_or_else(|| tenant_not_found(id))?;
        let pivot_parent = self
            .nearest_tenant_parents([(tenant_group.id, tenant_group.hierarchy.parent_id)])
            .await?
            .get(&tenant_group.id)
            .copied()
            .flatten();
        let tenant = tenant_ref(tenant_group, pivot_parent)?;

        let parents: HashMap<Uuid, Option<Uuid>> = items
            .iter()
            .map(|g| (g.id, g.hierarchy.parent_id))
            .collect();
        let tenants: HashSet<Uuid> = items
            .iter()
            .filter(|g| self.is_tenant_type(&g.code))
            .map(|g| g.id)
            .collect();
        let subtree = items
            .iter()
            .filter(|g| g.hierarchy.depth > 0 && tenants.contains(&g.id))
            .map(|g| tenant_ref(g, nearest_tenant_ancestor(g.id, &parents, &tenants)))
            .collect::<Result<Vec<_>, _>>()?;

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

        let (tenant, chain) = match self.ancestor_chain(descendant_id).await {
            Ok(found) => found,
            Err(err) if tenant_resolver_sdk::is_tenant_not_found(&err) => {
                // Both missing: report the ancestor.
                self.resolve_tenant(ancestor_id).await?;
                return Err(err);
            }
            Err(err) => return Err(err),
        };

        if !chain.iter().any(|a| a.id == ancestor_id) {
            // Not in the chain: `false` only when the ancestor exists.
            self.resolve_tenant(ancestor_id).await?;
            return Ok(false);
        }

        // `filter_ancestors_by_barrier` returns an empty chain for a
        // self-managed descendant and stops at (inclusive of) the first
        // self-managed ancestor otherwise, so the filtered chain answers for
        // the barrier mode.
        let visible = filter_ancestors_by_barrier(&tenant, chain, barrier_mode);
        Ok(visible.iter().any(|a| a.id == ancestor_id))
    }

    // -- Internal helpers --

    /// The tenant `id` and its whole ancestor chain (barriers ignored),
    /// ordered from the direct parent to the root. Non-tenant groups are not in
    /// the chain, and each tenant's parent is the next tenant up, as
    /// `get_descendants` links them.
    async fn ancestor_chain(
        &self,
        id: TenantId,
    ) -> Result<(TenantRef, Vec<TenantRef>), CanonicalError> {
        let items = self
            .drain_hierarchy_pages(id.0, &self.tenant_type_query, Direction::Ancestors)
            .await?;
        let items: Vec<_> = items
            .into_iter()
            .filter(|g| self.is_tenant_type(&g.code))
            .collect();

        let tenant_group = items
            .iter()
            .find(|g| g.hierarchy.depth == 0)
            .ok_or_else(|| tenant_not_found(id))?;

        // Ancestors ordered by depth descending: direct parent (-1) first.
        let mut ancestors: Vec<&ResourceGroupWithDepth> =
            items.iter().filter(|g| g.hierarchy.depth < 0).collect();
        ancestors.sort_by_key(|g| std::cmp::Reverse(g.hierarchy.depth));

        let tenant = tenant_ref(tenant_group, ancestors.first().map(|g| g.id))?;
        let chain = ancestors
            .iter()
            .enumerate()
            .map(|(n, g)| tenant_ref(g, ancestors.get(n + 1).map(|up| up.id)))
            .collect::<Result<Vec<_>, _>>()?;
        Ok((tenant, chain))
    }

    /// Drain all pages from a hierarchy query anchored at `group_id`. Every
    /// group RG returns is kept: callers pick the tenant groups.
    ///
    /// RG's hierarchy reads are platform-plane (`PlatformResourceGroupReadApi`),
    /// so the plugin calls them as the platform workload. Over REST the
    /// generated client discards the outbound marker and attaches the
    /// process's internal credential instead.
    async fn drain_hierarchy_pages(
        &self,
        group_id: Uuid,
        base_query: &ODataQuery,
        direction: Direction,
    ) -> Result<Vec<ResourceGroupWithDepth>, CanonicalError> {
        let platform = PlatformSecurityContext::outbound_marker();
        let mut all_items = Vec::new();
        let mut query = base_query.clone();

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

    /// For each `(group, parent group)`, the nearest tenant group above it:
    /// parent groups are read together by id, without a type filter, and
    /// followed level by level until a tenant group or the top is reached.
    /// One RG listing per level, never one per id.
    async fn nearest_tenant_parents(
        &self,
        groups: impl IntoIterator<Item = (Uuid, Option<Uuid>)>,
    ) -> Result<HashMap<Uuid, Option<Uuid>>, CanonicalError> {
        // What is known of each group read so far: tenant or not, and its parent.
        let mut known: HashMap<Uuid, (bool, Option<Uuid>)> = HashMap::new();
        let mut cursors: HashMap<Uuid, Option<Uuid>> = groups.into_iter().collect();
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
        let mut query = base_query;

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
        .with_self_managed(parse_self_managed(metadata));
    Ok(match parent_id {
        Some(parent) => tenant.with_parent_id(TenantId(parent)),
        None => tenant,
    })
}

/// The nearest tenant group above `id` in the loaded subtree, skipping
/// non-tenant groups; `None` when the walk leaves the subtree.
fn nearest_tenant_ancestor(
    id: Uuid,
    parents: &HashMap<Uuid, Option<Uuid>>,
    tenants: &HashSet<Uuid>,
) -> Option<Uuid> {
    let mut seen = HashSet::from([id]);
    let mut current = parents.get(&id).copied().flatten();
    while let Some(group) = current {
        if tenants.contains(&group) {
            return Some(group);
        }
        if !seen.insert(group) {
            return None;
        }
        current = parents.get(&group).copied().flatten();
    }
    None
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
    .with_self_managed(parse_self_managed(group.metadata.as_ref()));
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

fn parse_self_managed(metadata: Option<&serde_json::Value>) -> bool {
    metadata
        .and_then(|m| m.get("self_managed"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

// -- Barrier filtering --

/// Filter ancestors by barrier semantics.
///
/// If the starting tenant is `self_managed`, return empty ancestors (cannot see parent chain).
/// Otherwise, walk the parent chain; include each ancestor, stop after a `self_managed` one.
fn filter_ancestors_by_barrier(
    tenant: &TenantRef,
    mut ancestors: Vec<TenantRef>,
    barrier_mode: BarrierMode,
) -> Vec<TenantRef> {
    // Fail closed: any mode other than `Ignore` respects barriers.
    if barrier_mode == BarrierMode::Ignore {
        return ancestors;
    }

    // If the starting tenant is self_managed, it cannot see its parent chain
    if tenant.self_managed {
        return Vec::new();
    }

    // Walk the parent chain; include each ancestor, stop after (inclusive) the
    // first self_managed one. Reuse the caller's Vec — truncate in place to
    // avoid allocating a parallel result buffer.
    if let Some(idx) = ancestors.iter().position(|a| a.self_managed) {
        ancestors.truncate(idx + 1);
    }
    ancestors
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "service_tests.rs"]
mod service_tests;
