//! `te_timers`: a durable timer of a task.
//!
//! Mirrors `migrations/schema.rs`; a test keeps the two in step.

use sea_orm::entity::prelude::*;
use time::OffsetDateTime;
use toolkit_db_macros::Scopable;
use uuid::Uuid;

/// A durable timer of a task.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Scopable)]
#[sea_orm(table_name = "te_timers")]
#[secure(
    tenant_col = "owner_tenant_id",
    resource_col = "task_id",
    no_owner,
    no_type
)]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    pub task_id: Uuid,
    pub owner_tenant_id: Uuid,
    pub timer_type_code: i16,
    pub bg_slot: i16,
    pub fires_at: OffsetDateTime,
    pub expected_state_code: Option<i16>,
    pub status_code: i16,
    pub claimed_by: Option<String>,
    pub claim_until: Option<OffsetDateTime>,
    pub held_base_ms: Option<i64>,
    pub cascade_kind: Option<i16>,
    pub cascade_generation: Option<OffsetDateTime>,
    pub cascade_after_task_id: Option<Uuid>,
    pub created_at: OffsetDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
