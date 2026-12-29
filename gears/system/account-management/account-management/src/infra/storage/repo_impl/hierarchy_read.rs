//! `TenantHierarchyReadAdapter` — infra impl of `TenantHierarchyReadPort`.
//!
//! Sibling of `TenantRepoImpl` rather than an additional method block on
//! it: the adapter's trust elevation (`AccessScope::allow_all()`) is
//! intentionally distinct from `TenantRepo`'s scope-parameterized
//! contract. The adapter speaks domain types only (`TenantModel`,
//! `TenantStatus`); SDK-side `BarrierMode` / `SdkTenantStatus`
//! translation happens at the plugin call site.
//!
//! Trust rationale: AM's `tenants` and `tenant_closure` entities are
//! declared `no_tenant, no_resource, no_owner, no_type`, so
//! `AccessScope::allow_all()` adds no implicit WHERE. The plugin's
//! caller-scope check happens at the gateway (DESIGN §4.2 — gateway is
//! trusted); the plugin reads unconditionally.

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use sea_orm::{
    ColumnTrait, Condition, EntityTrait, FromQueryResult, JoinType, Order, QuerySelect, QueryTrait,
    RelationTrait,
};
use toolkit_db::secure::SecureEntityExt;
use toolkit_security::AccessScope;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::tenant::hierarchy_read_port::{
    BarrierMode, DescendantRow, DescendantTenant, StatusFilter, TenantHierarchyReadPort,
};
use crate::domain::tenant::model::{TenantModel, TenantStatus};
use crate::infra::storage::entity::{tenant_closure, tenants};

use super::AmDbProvider;
use super::helpers::{depth_from_db, entity_to_model, map_scope_err, status_from_db};

/// A closure row and its descendant's `tenants` columns, `None` when the
/// `LEFT JOIN` finds no tenant.
#[derive(FromQueryResult)]
struct DescendantRecord {
    descendant_id: Uuid,
    #[sea_orm(nested)]
    tenant: Option<TenantColumns>,
}

#[derive(FromQueryResult)]
struct TenantColumns {
    parent_id: Option<Uuid>,
    status: i16,
    self_managed: bool,
    tenant_type_uuid: Uuid,
    depth: i32,
}

/// Whether `rows` contain each tenant once and the parent of every row, up
/// to `ancestor_id`.
fn is_whole(ancestor_id: Uuid, rows: &[DescendantRow]) -> bool {
    let ids: HashSet<Uuid> = rows.iter().map(|row| row.id).collect();
    ids.len() == rows.len()
        && rows
            .iter()
            .filter_map(|row| row.tenant.as_ref()?.parent_id)
            .all(|parent_id| parent_id == ancestor_id || ids.contains(&parent_id))
}

/// `SeaORM`-backed implementation of `TenantHierarchyReadPort` used by
/// the in-crate `tr_plugin`.
pub struct TenantHierarchyReadAdapter {
    db: Arc<AmDbProvider>,
}

impl TenantHierarchyReadAdapter {
    #[must_use]
    pub fn new(db: Arc<AmDbProvider>) -> Self {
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

    /// The closure rows below `ancestor_id` under `barrier_mode`.
    fn below(ancestor_id: Uuid, barrier_mode: BarrierMode) -> Condition {
        let mut below = Condition::all()
            .add(tenant_closure::Column::AncestorId.eq(ancestor_id))
            .add(tenant_closure::Column::DescendantId.ne(ancestor_id));
        if matches!(barrier_mode, BarrierMode::Respect) {
            below = below.add(tenant_closure::Column::Barrier.eq(0_i16));
        }
        below
    }

    /// Closure rows that match `condition`, each with its visible tenant.
    async fn descendant_rows(
        &self,
        condition: Condition,
    ) -> Result<Vec<DescendantRow>, DomainError> {
        let conn = self.db.conn()?;
        let records = tenant_closure::Entity::find()
            .secure()
            .scope_with(&Self::plugin_scope())
            .filter(condition)
            .project_all(&conn, |q| {
                q.join(
                    JoinType::LeftJoin,
                    tenant_closure::Relation::VisibleDescendant.def(),
                )
                .select_only()
                .column(tenant_closure::Column::DescendantId)
                .columns([
                    tenants::Column::ParentId,
                    tenants::Column::Status,
                    tenants::Column::SelfManaged,
                    tenants::Column::TenantTypeUuid,
                    tenants::Column::Depth,
                ])
                .into_model::<DescendantRecord>()
            })
            .await
            .map_err(map_scope_err)?;
        records
            .into_iter()
            .map(|record| {
                let tenant = record.tenant.map(|tenant| {
                    Ok::<_, DomainError>(DescendantTenant {
                        parent_id: tenant.parent_id,
                        status: status_from_db(tenant.status)?,
                        self_managed: tenant.self_managed,
                        tenant_type_uuid: tenant.tenant_type_uuid,
                        depth: depth_from_db(tenant.depth)?,
                    })
                });
                Ok(DescendantRow {
                    id: record.descendant_id,
                    tenant: tenant.transpose()?,
                })
            })
            .collect()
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
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut deduped: Vec<Uuid> = ids.to_vec();
        deduped.sort_unstable();
        deduped.dedup();

        let scope = Self::plugin_scope();
        let conn = self.db.conn()?;
        let rows = tenants::Entity::find()
            .secure()
            .scope_with(&scope)
            .filter(Condition::all().add(tenants::Column::Id.is_in(deduped)))
            .filter(Self::status_filter_to_condition(filter))
            .all(&conn)
            .await
            .map_err(map_scope_err)?;
        rows.into_iter().map(entity_to_model).collect()
    }

    async fn get_ancestors(
        &self,
        descendant_id: Uuid,
        barrier_mode: BarrierMode,
    ) -> Result<Vec<Uuid>, DomainError> {
        let scope = Self::plugin_scope();
        let conn = self.db.conn()?;
        let mut filter_cond = Condition::all()
            .add(tenant_closure::Column::DescendantId.eq(descendant_id))
            .add(tenant_closure::Column::AncestorId.ne(descendant_id));
        if matches!(barrier_mode, BarrierMode::Respect) {
            filter_cond = filter_cond.add(tenant_closure::Column::Barrier.eq(0_i16));
        }
        let rows = tenant_closure::Entity::find()
            .secure()
            .scope_with(&scope)
            .filter(filter_cond)
            .all(&conn)
            .await
            .map_err(map_scope_err)?;
        Ok(rows.into_iter().map(|r| r.ancestor_id).collect())
    }

    async fn get_descendants(
        &self,
        ancestor_id: Uuid,
        barrier_mode: BarrierMode,
        filter: &StatusFilter,
    ) -> Result<Vec<DescendantRow>, DomainError> {
        let below = Self::below(ancestor_id, barrier_mode);
        let statuses: HashSet<i16> = match filter {
            StatusFilter::VisibleIn(statuses) if !statuses.is_empty() => {
                statuses.iter().map(|s| s.as_smallint()).collect()
            }
            _ => return self.descendant_rows(below).await,
        };
        // `descendant_status` is in the index that serves this read, and AM
        // writes it in the transaction that writes `tenants.status`.
        let matching = below
            .clone()
            .add(tenant_closure::Column::DescendantStatus.is_in(statuses.iter().copied()));
        let mut rows = self.descendant_rows(matching.clone()).await?;
        if is_whole(ancestor_id, &rows) {
            return Ok(rows);
        }

        // A parent fails the filter: read the ancestors that do. None of them
        // is deleted, because a tenant with a live child cannot be deleted.
        let parent_statuses = [TenantStatus::Active, TenantStatus::Suspended]
            .map(TenantStatus::as_smallint)
            .into_iter()
            .filter(|status| !statuses.contains(status));
        let ids_of = |condition: Condition, column: tenant_closure::Column| {
            tenant_closure::Entity::find()
                .secure()
                .scope_with(&Self::plugin_scope())
                .filter(condition)
                .into_inner()
                .select_only()
                .column(column)
                .into_query()
        };
        let matching_ids = ids_of(matching, tenant_closure::Column::DescendantId);
        let ancestor_ids = ids_of(
            Condition::all().add(tenant_closure::Column::DescendantId.in_subquery(matching_ids)),
            tenant_closure::Column::AncestorId,
        );
        let parents = below
            .clone()
            .add(tenant_closure::Column::DescendantStatus.is_in(parent_statuses))
            .add(tenant_closure::Column::DescendantId.in_subquery(ancestor_ids));
        rows.extend(self.descendant_rows(parents).await?);
        if is_whole(ancestor_id, &rows) {
            return Ok(rows);
        }

        // A status changed between the two reads, or the hierarchy is broken.
        // One statement reads the whole subtree in one snapshot, and the
        // plugin decides about it.
        self.descendant_rows(below).await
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

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "hierarchy_read_tests.rs"]
mod hierarchy_read_tests;
