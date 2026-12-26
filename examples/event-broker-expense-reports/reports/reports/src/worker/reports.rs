//! The `reports` rows the worker writes: one per report, inserted once.

use sea_orm::entity::prelude::{ChronoUtc, DateTimeUtc};
use sea_orm::sea_query::OnConflict;
use sea_orm::{ColumnTrait, Condition, DbErr, EntityTrait, Order, Set};
use toolkit_db::secure::{AccessScope, DBRunner, ScopeError, SecureEntityExt, SecureInsertExt};
use uuid::Uuid;

use reports_sdk::ReportRequestedV1;

use super::ReplicaId;
use crate::domain::ReportPage;

/// One row of `reports`, as the `reports` migration defines it.
pub mod report_row {
    use sea_orm::entity::prelude::*;
    use toolkit_db::secure::Scopable;

    /// One stored report.
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Scopable)]
    #[sea_orm(table_name = "reports")]
    #[secure(
        tenant_col = "tenant_id",
        resource_col = "report_id",
        owner_col = "owner_id",
        no_type
    )]
    pub struct Model {
        /// The report's id, the request's subject; unique in its tenant.
        #[sea_orm(primary_key, auto_increment = false)]
        pub report_id: Uuid,
        /// The tenant the request was published in.
        #[sea_orm(primary_key, auto_increment = false)]
        pub tenant_id: Uuid,
        /// The user who owns the request.
        pub owner_id: Uuid,
        /// The travel amount, in cents.
        pub travel_cents: i64,
        /// The meal amount, in cents.
        pub meals_cents: i64,
        /// The sum of the two amounts, in cents.
        pub total_cents: i64,
        /// The replica id of the worker pod that stored the row.
        pub handled_by: String,
        /// When the worker stored the row.
        pub completed_at: DateTimeUtc,
    }

    /// `reports` relates to no other table.
    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

impl report_row::Entity {
    /// The row of `tenant` with `report_id`, when `scope` admits it. An id is
    /// unique only in its tenant, so the read is bounded to `tenant` whatever
    /// `scope` names: a scope without a tenant does not return another
    /// tenant's row.
    ///
    /// # Errors
    ///
    /// [`ScopeError`] with the database's error.
    pub async fn get_in_scope(
        conn: &(impl DBRunner + Sync),
        scope: &AccessScope,
        tenant: Uuid,
        report_id: Uuid,
    ) -> Result<Option<report_row::Model>, ScopeError> {
        Self::find()
            .secure()
            .scope_with(scope)
            .filter(
                Condition::all()
                    .add(report_row::Column::TenantId.eq(tenant))
                    .add(report_row::Column::ReportId.eq(report_id)),
            )
            .one(conn)
            .await
    }

    /// The rows of `page` that `scope` admits, newest first: ordered by
    /// `completed_at`, then `report_id`, both descending, below the page's
    /// position when it has one, at most `page.rows_to_read()` of them. When
    /// `scope` fixes the tenant and the owner, as the policy's list answer
    /// does, the `reports_owner_recent` index serves the order.
    ///
    /// # Errors
    ///
    /// [`ScopeError`] with the database's error.
    pub(crate) async fn list_in_scope(
        conn: &(impl DBRunner + Sync),
        scope: &AccessScope,
        page: ReportPage,
    ) -> Result<Vec<report_row::Model>, ScopeError> {
        let mut query = Self::find().secure().scope_with(scope);
        if let Some(position) = page.position() {
            let completed_at = DateTimeUtc::from(position.completed_at());
            let report_id = Uuid::from(position.report_id());
            query = query.filter(
                Condition::any()
                    .add(report_row::Column::CompletedAt.lt(completed_at))
                    .add(
                        Condition::all()
                            .add(report_row::Column::CompletedAt.eq(completed_at))
                            .add(report_row::Column::ReportId.lt(report_id)),
                    ),
            );
        }
        query
            .order_by(report_row::Column::CompletedAt, Order::Desc)
            .order_by(report_row::Column::ReportId, Order::Desc)
            .limit(page.rows_to_read())
            .all(conn)
            .await
    }

    /// How many rows `scope` admits in `tenant`. The rows are bounded to
    /// `tenant` whatever `scope` names, so a scope without a tenant does not
    /// widen the count to other tenants; the `reports_tenant` index serves
    /// the bound.
    ///
    /// # Errors
    ///
    /// [`ScopeError`] with the database's error.
    pub(crate) async fn count_in_scope(
        conn: &(impl DBRunner + Sync),
        scope: &AccessScope,
        tenant: Uuid,
    ) -> Result<u64, ScopeError> {
        Self::find()
            .secure()
            .scope_with(scope)
            .filter(Condition::all().add(report_row::Column::TenantId.eq(tenant)))
            .count(conn)
            .await
    }
}

/// A report the worker computed from one request, before it is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewReport {
    report_id: Uuid,
    tenant_id: Uuid,
    owner_id: Uuid,
    travel_cents: u32,
    meals_cents: u32,
    /// The sum of the two amounts; two `u32`s always fit a `u64`.
    total_cents: u64,
    handled_by: ReplicaId,
    completed_at: DateTimeUtc,
}

impl NewReport {
    /// The report of `amounts` for `request`, handled by `replica` and
    /// completed now.
    #[must_use]
    pub fn compute(request: ReportOf, amounts: &ReportRequestedV1, replica: &ReplicaId) -> Self {
        Self {
            report_id: request.report,
            tenant_id: request.tenant,
            owner_id: request.owner,
            travel_cents: amounts.travel_cents,
            meals_cents: amounts.meals_cents,
            total_cents: u64::from(amounts.travel_cents) + u64::from(amounts.meals_cents),
            handled_by: replica.clone(),
            completed_at: ChronoUtc::now(),
        }
    }

    /// Inserts the row within `tx` unless its tenant has a row with its id
    /// (`INSERT .. ON CONFLICT (tenant_id, report_id) DO NOTHING`), scoped to
    /// its tenant. `true` when it inserted the row, `false` when the tenant
    /// already had the id.
    ///
    /// # Errors
    ///
    /// [`ReportWriteError::TotalOutOfRange`] only on a broken invariant (two
    /// `u32` amounts always fit the column); otherwise
    /// [`ReportWriteError::Store`] with the database's error.
    pub async fn insert_if_absent(
        &self,
        tx: &(impl DBRunner + Sync),
    ) -> Result<bool, ReportWriteError> {
        let total_cents = i64::try_from(self.total_cents)
            .map_err(|_| ReportWriteError::TotalOutOfRange(self.total_cents))?;
        let row = report_row::ActiveModel {
            report_id: Set(self.report_id),
            tenant_id: Set(self.tenant_id),
            owner_id: Set(self.owner_id),
            travel_cents: Set(i64::from(self.travel_cents)),
            meals_cents: Set(i64::from(self.meals_cents)),
            total_cents: Set(total_cents),
            handled_by: Set(self.handled_by.as_str().to_owned()),
            completed_at: Set(self.completed_at),
        };
        let inserted = report_row::Entity::insert(row.clone())
            .secure()
            .scope_with_model(&AccessScope::for_tenant(self.tenant_id), &row)?
            .on_conflict_raw(
                OnConflict::columns([report_row::Column::TenantId, report_row::Column::ReportId])
                    .do_nothing()
                    .to_owned(),
            )
            .exec(tx)
            .await;
        match inserted {
            Ok(_) => Ok(true),
            // `DO NOTHING` on an existing pair of tenant and id inserts no
            // row, which sea-orm reports as this error.
            Err(ScopeError::Db(DbErr::RecordNotInserted)) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

/// Who asked for a report, in which tenant, and its id: the request's
/// envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportOf {
    pub tenant: Uuid,
    pub owner: Uuid,
    pub report: Uuid,
}

/// Why a report row was not written.
#[derive(Debug, thiserror::Error)]
pub enum ReportWriteError {
    #[error(transparent)]
    Store(#[from] ScopeError),
    #[error("a report total of {0} cents does not fit reports.total_cents")]
    TotalOutOfRange(u64),
}

#[cfg(test)]
#[path = "reports_tests.rs"]
mod reports_tests;
