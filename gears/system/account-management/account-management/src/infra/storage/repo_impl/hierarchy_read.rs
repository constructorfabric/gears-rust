//! `TenantHierarchyReadAdapter` — infra impl of `TenantHierarchyReadPort`.
//!
//! Sibling of `TenantRepoImpl` rather than an additional method block on
//! it: the adapter's trust elevation (`AccessScope::allow_all()`) is
//! intentionally distinct from `TenantRepo`'s scope-parameterized
//! contract. The adapter speaks domain types only (`TenantModel`,
//! `TenantStatus`); SDK-side `BarrierMode` / `SdkTenantStatus`
//! translation happens at the plugin call site.
//!
//! The platform plugin reads across tenant boundaries. The closure
//! predicate enforces the requested barrier mode for each page.

use std::collections::HashSet;

use async_trait::async_trait;
use sea_orm::sea_query::{Alias, Expr, Func};
use sea_orm::{ColumnTrait, Condition, EntityTrait, ExprTrait, Order, QuerySelect, QueryTrait};
use toolkit_db::secure::{DBRunner, SecureEntityExt, max_bind_params_for};
use toolkit_db::{Db, TxConfig};
use toolkit_security::AccessScope;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::tenant::hierarchy_read_port::{
    AncestorChain, BarrierMode, DescendantPath, DescendantQuery, DescendantWindow, StatusFilter,
    TenantHierarchyReadPort,
};
use crate::domain::tenant::model::{TenantModel, TenantStatus};
use crate::infra::storage::entity::{tenant_closure, tenants};

use super::helpers::{entity_to_model, map_scope_err};

/// `SeaORM`-backed implementation of `TenantHierarchyReadPort` used by
/// the in-crate `tr_plugin`.
pub struct TenantHierarchyReadAdapter {
    db: Db,
}

impl TenantHierarchyReadAdapter {
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Single named call site for the plugin's trust elevation. Audit
    /// and grep can point at this one function rather than every
    /// `AccessScope::allow_all()` constructed inside the trait impl.
    fn plugin_scope() -> AccessScope {
        AccessScope::allow_all()
    }

    /// Unconditional provisioning-exclusion predicate on
    /// `tenants.status`. Applied on every `tenants` read on the
    /// SDK path regardless of caller-supplied status filter.
    fn visible_status() -> Condition {
        Condition::all().add(tenants::Column::Status.ne(TenantStatus::Provisioning.as_smallint()))
    }

    /// Translate a [`StatusFilter`] into a `SeaORM` `Condition`.
    /// `StatusFilter::VisibleIn(vec![])` is caller misuse and is
    /// caught by `debug_assert!`; in release builds the empty set
    /// collapses to `VisibleAll` semantics rather than `WHERE false`.
    fn status_filter_to_condition(filter: &StatusFilter) -> Condition {
        match filter {
            StatusFilter::VisibleAll => Self::visible_status(),
            StatusFilter::VisibleIn(statuses) => {
                debug_assert!(
                    !statuses.is_empty(),
                    "StatusFilter::VisibleIn(empty) is caller misuse \u{2014} pass VisibleAll instead"
                );
                if statuses.is_empty() {
                    return Self::visible_status();
                }
                let mut any = Condition::any();
                for s in statuses {
                    any = any.add(tenants::Column::Status.eq(s.as_smallint()));
                }
                Condition::all().add(any).add(Self::visible_status())
            }
        }
    }
}

#[async_trait]
impl TenantHierarchyReadPort for TenantHierarchyReadAdapter {
    async fn get(&self, id: Uuid) -> Result<Option<TenantModel>, DomainError> {
        let scope = Self::plugin_scope();
        let conn = self.db.conn()?;
        let row = tenants::Entity::find()
            .secure()
            .scope_with(&scope)
            .filter(Condition::all().add(tenants::Column::Id.eq(id)))
            .filter(Self::visible_status())
            .one(&conn)
            .await
            .map_err(map_scope_err)?;
        match row {
            Some(r) => Ok(Some(entity_to_model(r)?)),
            None => Ok(None),
        }
    }

    async fn get_root(&self) -> Result<Vec<TenantModel>, DomainError> {
        let scope = Self::plugin_scope();
        let conn = self.db.conn()?;
        let rows = tenants::Entity::find()
            .secure()
            .scope_with(&scope)
            .filter(Self::visible_status())
            .filter(Condition::all().add(tenants::Column::ParentId.is_null()))
            .order_by(tenants::Column::Id, Order::Asc)
            .limit(2u64)
            .all(&conn)
            .await
            .map_err(map_scope_err)?;
        rows.into_iter().map(entity_to_model).collect()
    }

    async fn get_bulk(
        &self,
        ids: &[Uuid],
        filter: &StatusFilter,
    ) -> Result<Vec<TenantModel>, DomainError> {
        Self::load_tenants(&self.db.conn()?, ids, filter).await
    }

    async fn get_ancestors(
        &self,
        id: Uuid,
        barrier_mode: BarrierMode,
    ) -> Result<Option<AncestorChain>, DomainError> {
        if let Some(chain) = Self::read_chain(&self.db.conn()?, id, barrier_mode).await? {
            return Ok(Some(chain));
        }
        // The tenant is absent or provisioning, or its closure is broken. One
        // snapshot tells these apart, also while the tenant is being activated.
        self.db
            .transaction(TxConfig::read_only().repeatable_read(), async |tx| {
                if let Some(chain) = Self::read_chain(tx, id, barrier_mode).await? {
                    return Ok(Some(chain));
                }
                let visible = Self::load_tenants(tx, &[id], &StatusFilter::VisibleAll).await?;
                if visible.is_empty() {
                    return Ok(None);
                }
                tracing::warn!(target: "tr_plugin", reason = "missing_self_row", pivot = %id,
                    "visible tenant has no closure self-row; AM hierarchy invariant violated");
                Err(DomainError::internal("inconsistent tenant closure"))
            })
            .await
    }

    async fn descendant_window(
        &self,
        query: DescendantQuery,
    ) -> Result<DescendantWindow, DomainError> {
        // A conversion, deletion or status update between the index seek
        // and hydration must not result in a torn page.
        let sqlite = self.db.backend() == sea_orm::DbBackend::Sqlite;
        self.db
            .transaction(TxConfig::read_only().repeatable_read(), async |tx| {
                Self::read_window(tx, &query, sqlite).await
            })
            .await
    }

    async fn is_ancestor(
        &self,
        ancestor_id: Uuid,
        descendant_id: Uuid,
        barrier_mode: BarrierMode,
    ) -> Result<bool, DomainError> {
        let scope = Self::plugin_scope();
        let conn = self.db.conn()?;
        let mut filter_cond = Condition::all()
            .add(tenant_closure::Column::AncestorId.eq(ancestor_id))
            .add(tenant_closure::Column::DescendantId.eq(descendant_id));
        if matches!(barrier_mode, BarrierMode::Respect) {
            filter_cond = filter_cond.add(tenant_closure::Column::Barrier.eq(0_i16));
        }
        let count = tenant_closure::Entity::find()
            .secure()
            .scope_with(&scope)
            .filter(filter_cond)
            .count(&conn)
            .await
            .map_err(map_scope_err)?;
        Ok(count > 0)
    }
}

/// Must match the expression index on `tenants.path`. Both arguments are SQL
/// constants so prepared statements keep using the expression index.
fn path_prefix() -> Expr {
    Expr::expr(
        Func::cust(Alias::new("substr"))
            .arg(Expr::col((tenants::Entity, tenants::Column::Path)))
            .arg(Expr::Constant(1.into()))
            .arg(Expr::Constant(INDEX_BYTES.into())),
    )
}

// Each additional level is a slash followed by a 36-byte UUID.
// The first 64 segments occupy 2,368 bytes including the leading slash.
const LEVEL_BYTES: i32 = 37;
const INDEX_BYTES: i32 = 64 * LEVEL_BYTES;

/// Descendants start with `pivot/`. In byte order `0` immediately follows
/// `/`, making `pivot0` an exclusive upper bound for the subtree.
fn path_range(pivot: &str, after: &[Uuid]) -> Condition {
    use tenants::Column as T;
    let mut lower = pivot.to_owned();
    for id in after {
        lower.push('/');
        lower.push_str(&id.to_string());
    }
    let upper = format!("{pivot}0");
    let width = INDEX_BYTES as usize;
    let mut range = Condition::all();
    if lower.len() < width {
        range = range.add(path_prefix().gt(lower));
    } else {
        range = range
            .add(path_prefix().gte(lower[..width].to_owned()))
            .add(T::Path.gt(lower));
    }
    if pivot.len() < width {
        range.add(path_prefix().lt(upper))
    } else {
        range
            .add(path_prefix().lte(pivot[..width].to_owned()))
            .add(T::Path.lt(upper))
    }
}

/// Closure membership is mandatory even when ignoring barriers.
fn visible_edges(query: &DescendantQuery) -> Condition {
    use tenant_closure::Column as C;
    let mut edges = Condition::all().add(C::AncestorId.eq(query.ancestor_id));
    if query.barrier_mode == BarrierMode::Respect {
        edges = edges.add(C::Barrier.eq(0_i16));
    }
    edges
}

fn decode_path(pivot: &tenants::Model, row: &tenants::Model) -> Result<Vec<Uuid>, DomainError> {
    let invalid = || {
        tracing::warn!(target: "tr_plugin", reason = "invalid_tenant_path",
            pivot = %pivot.id, tenant_id = %row.id, "invalid descendant path");
        DomainError::internal("inconsistent tenant path")
    };
    if !row.valid_path() {
        return Err(invalid());
    }
    let relative = row
        .path
        .strip_prefix(&pivot.path)
        .and_then(|path| path.strip_prefix('/'))
        .ok_or_else(invalid)?;
    relative
        .split('/')
        .map(|segment| Uuid::parse_str(segment).map_err(|_| invalid()))
        .collect()
}

impl TenantHierarchyReadAdapter {
    /// The self-row brings the tenant itself, so one statement answers the
    /// whole question from one snapshot. `None` when there is no self-row.
    async fn read_chain(
        conn: &impl DBRunner,
        id: Uuid,
        barrier_mode: BarrierMode,
    ) -> Result<Option<AncestorChain>, DomainError> {
        let mut edges = Condition::all().add(tenant_closure::Column::DescendantId.eq(id));
        if matches!(barrier_mode, BarrierMode::Respect) {
            edges = edges.add(tenant_closure::Column::Barrier.eq(0_i16));
        }
        let rows = tenant_closure::Entity::find()
            .secure()
            .scope_with(&Self::plugin_scope())
            .filter(edges)
            .find_also_related(tenants::Entity)
            .all(conn)
            .await
            .map_err(map_scope_err)?;

        let mut tenant = None;
        let mut ancestors = Vec::with_capacity(rows.len().saturating_sub(1));
        let mut missing = Vec::new();
        for (edge, row) in rows {
            match row.map(entity_to_model).transpose()? {
                row if edge.ancestor_id == id => tenant = row,
                Some(row) => ancestors.push(row),
                None => missing.push(edge.ancestor_id),
            }
        }
        let Some(tenant) = tenant else {
            return Ok(None);
        };
        if !missing.is_empty() {
            tracing::warn!(target: "tr_plugin", reason = "invisible_ancestor",
                pivot = %id, missing = ?missing,
                "tenant_closure references ancestors without a visible tenants row; \
                 AM hierarchy invariant violated");
            return Err(DomainError::internal("inconsistent tenant closure"));
        }
        Ok(Some(AncestorChain { tenant, ancestors }))
    }

    async fn load_tenants(
        conn: &impl DBRunner,
        ids: &[Uuid],
        filter: &StatusFilter,
    ) -> Result<Vec<TenantModel>, DomainError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut deduped: Vec<Uuid> = ids.to_vec();
        deduped.sort_unstable();
        deduped.dedup();

        let scope = Self::plugin_scope();

        // ToolKit leaves room for the status predicates below each backend's bind limit.
        let chunk_size = max_bind_params_for(conn);
        let status = Self::status_filter_to_condition(filter);
        let mut models = Vec::with_capacity(deduped.len().min(chunk_size));
        for chunk in deduped.chunks(chunk_size) {
            let rows = tenants::Entity::find()
                .secure()
                .scope_with(&scope)
                .filter(Condition::all().add(tenants::Column::Id.is_in(chunk.iter().copied())))
                .filter(status.clone())
                .all(conn)
                .await
                .map_err(map_scope_err)?;
            for row in rows {
                models.push(entity_to_model(row)?);
            }
        }
        Ok(models)
    }

    async fn read_window(
        conn: &impl DBRunner,
        query: &DescendantQuery,
        sqlite: bool,
    ) -> Result<DescendantWindow, DomainError> {
        use tenant_closure::Column as C;
        use tenants::Column as T;

        // Re-read the position with the page snapshot, after the plugin's
        // visibility probe and audit. Absolute paths stay inside storage.
        let scope = Self::plugin_scope();
        let pivot = tenants::Entity::find_by_id(query.ancestor_id)
            .secure()
            .scope_with(&scope)
            .filter(Self::visible_status())
            .one(conn)
            .await
            .map_err(map_scope_err)?
            .ok_or_else(|| DomainError::NotFound {
                detail: "descendant pivot disappeared".into(),
                resource: query.ancestor_id.to_string(),
            })?;
        if !pivot.valid_path() {
            return Err(DomainError::internal("invalid descendant pivot path"));
        }
        let edges = tenant_closure::Entity::find()
            .secure()
            .scope_with(&scope)
            .filter(
                visible_edges(query).add(
                    Expr::col((tenant_closure::Entity, C::DescendantId))
                        .equals((tenants::Entity, T::Id)),
                ),
            )
            .into_inner()
            .select_only()
            .column(C::DescendantId)
            .into_query();
        // The composite PK makes this a scalar lookup. PostgreSQL can
        // flatten EXISTS into a join starting from every closure edge,
        // visiting the entire subtree again on each continuation.
        let membership = Expr::SubQuery(None, Box::new(edges.into()));
        // This is a fixed schema value. With a parameter here PostgreSQL's
        // generic plan can estimate one visible row on an all-active tree
        // and sort the entire remaining range before applying LIMIT.
        let provisioning = Expr::Constant(TenantStatus::Provisioning.as_smallint().into());
        let mut filter = path_range(&pivot.path, &query.after)
            .add(Expr::col(T::Status).ne(provisioning))
            .add(membership.is_not_null());
        if let StatusFilter::VisibleIn(statuses) = &query.status {
            // SQLite prefers the global status index over a path range
            // for equality. Keep that predicate residual on SQLite only.
            // PostgreSQL needs the bare column for selectivity statistics.
            let status = Expr::col(T::Status);
            let status = if sqlite { status.add(0_i16) } else { status };
            filter = filter.add(status.is_in(statuses.iter().map(|s| s.as_smallint())));
        }
        if let Some(depth) = query.max_depth {
            let max_chars = i64::try_from(pivot.path.len())
                .unwrap_or(i64::MAX)
                .saturating_add(i64::from(depth) * i64::from(LEVEL_BYTES));
            filter = filter.add(Expr::expr(Func::char_length(Expr::col(T::Path))).lte(max_chars));
        }
        let rows = tenants::Entity::find()
            .secure()
            .scope_with(&scope)
            .filter(filter)
            .order_by(path_prefix(), Order::Asc)
            .order_by(T::Path, Order::Asc)
            .limit(u64::from(query.limit) + 1)
            .all(conn)
            .await
            .map_err(map_scope_err)?;
        let has_more = rows.len() > query.limit as usize;
        let mut paths = Vec::with_capacity(rows.len());
        let mut tenants = Vec::with_capacity(rows.len());
        let mut parents = HashSet::new();
        let mut selected = HashSet::new();
        for row in rows.into_iter().take(query.limit as usize) {
            let path = decode_path(&pivot, &row)?;
            parents.extend(path.iter().copied());
            selected.insert(row.id);
            let tenant = entity_to_model(row)?;
            paths.push(DescendantPath {
                path,
                status: tenant.status,
            });
            tenants.push(tenant);
        }
        // Every intermediate parent must also have a visible closure edge.
        // Parents skipped by status or cursor were not probed in the page.
        let parents: Vec<_> = parents.difference(&selected).copied().collect();
        for chunk in parents.chunks(max_bind_params_for(conn)) {
            let required = visible_edges(query).add(C::DescendantId.is_in(chunk.iter().copied()));
            let count = tenant_closure::Entity::find()
                .secure()
                .scope_with(&Self::plugin_scope())
                .filter(required)
                .count(conn)
                .await
                .map_err(map_scope_err)?;
            if count != chunk.len() as u64 {
                tracing::warn!(target: "tr_plugin", reason = "missing_or_barred_parent",
                    pivot = %query.ancestor_id, expected = chunk.len(), found = count,
                    "invalid descendant path ancestry");
                return Err(DomainError::internal(
                    "missing or barred tenant path parent",
                ));
            }
        }
        tenants.extend(Self::load_tenants(conn, &parents, &StatusFilter::VisibleAll).await?);
        Ok(DescendantWindow {
            pivot: entity_to_model(pivot)?,
            paths,
            tenants,
            has_more,
        })
    }
}
