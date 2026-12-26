//! Tenant-scoped storage for `pricing_plan_revision`.
use sea_orm::entity::prelude::*;
use toolkit_db_macros::Scopable;
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Scopable)]
#[sea_orm(table_name = "pricing_plan_revision")]
#[secure(tenant_col = "tenant_id", resource_col = "id", no_owner, no_type)]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub plan_id: Uuid,
    pub rev_no: i32,
    pub book_id: Uuid,
    pub state: String,
    pub available_from: Option<TimeDate>,
    /// The unit of the free trial's length, `day` or `hour` (D-570); null without a trial.
    pub trial_unit: Option<String>,
    /// The free trial's length in `trial_unit`s (D-570); null without a trial.
    pub trial_count: Option<i32>,
    pub pending_unit_id: Option<Uuid>,
    pub approved_by_unit_id: Option<Uuid>,
    pub published_at: Option<TimeDateTimeWithTimeZone>,
    pub version: i64,
    pub created_by: Uuid,
    pub created_at: TimeDateTimeWithTimeZone,
    pub updated_at: TimeDateTimeWithTimeZone,
}
#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}
impl ActiveModelBehavior for ActiveModel {}
