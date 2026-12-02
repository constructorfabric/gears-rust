//! The `reports` rows the worker writes: one per report, inserted once.

use sea_orm::entity::prelude::{ChronoUtc, DateTimeUtc};
use sea_orm::sea_query::OnConflict;
use sea_orm::{DbErr, EntityTrait, Set};
use toolkit_db::secure::{AccessScope, DBRunner, ScopeError, SecureInsertExt};
use uuid::Uuid;

use event_broker_expense_reports_events::ReportRequestedV1;

use super::ReplicaId;

/// One row of `reports`, as the `reports` migration defines it.
mod report_row {
    use sea_orm::entity::prelude::*;
    use toolkit_db::secure::Scopable;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Scopable)]
    #[sea_orm(table_name = "reports")]
    #[secure(
        tenant_col = "tenant_id",
        resource_col = "report_id",
        owner_col = "owner_id",
        no_type
    )]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub report_id: Uuid,
        pub tenant_id: Uuid,
        pub owner_id: Uuid,
        pub travel_cents: i64,
        pub meals_cents: i64,
        pub total_cents: i64,
        pub handled_by: String,
        pub completed_at: DateTimeUtc,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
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

    /// Inserts the row within `tx` unless a row with its id exists
    /// (`INSERT .. ON CONFLICT (report_id) DO NOTHING`), scoped to its tenant.
    /// `true` when it inserted the row, `false` when the id was already there.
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
                OnConflict::column(report_row::Column::ReportId)
                    .do_nothing()
                    .to_owned(),
            )
            .exec(tx)
            .await;
        match inserted {
            Ok(_) => Ok(true),
            // `DO NOTHING` on an existing id inserts no row, which sea-orm
            // reports as this error.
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
