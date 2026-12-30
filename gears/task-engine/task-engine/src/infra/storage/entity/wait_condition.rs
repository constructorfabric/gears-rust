//! `te_wait_conditions`: one condition of a task's wait group.
//!
//! Mirrors `migrations/schema.rs`; a test keeps the two in step.

use sea_orm::entity::prelude::*;
use time::OffsetDateTime;
use toolkit_db_macros::Scopable;
use uuid::Uuid;

/// One condition of a task's wait group.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Scopable)]
#[sea_orm(table_name = "te_wait_conditions")]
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
    pub kind_code: i16,
    pub state_code: i16,
    pub on_timeout_code: i16,
    pub mode_code: i16,
    pub condition_key: Option<String>,
    pub timer_resume_at: Option<OffsetDateTime>,
    pub event_type: Option<String>,
    pub event_subject_id: Option<String>,
    pub event_subject_type: Option<String>,
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub event_consume_filter: Option<Json>,
    #[sea_orm(column_type = "Text", nullable)]
    pub event_match_expression: Option<String>,
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub input_schema: Option<Json>,
    #[sea_orm(column_type = "Text", nullable)]
    pub input_prompt: Option<String>,
    pub resolved_payload: Option<Vec<u8>>,
    pub timeout_at: Option<OffsetDateTime>,
    pub parked_at: Option<OffsetDateTime>,
    pub owner_tenant_id: Uuid,
    pub created_at: OffsetDateTime,
    pub resolved_at: Option<OffsetDateTime>,
    pub resolved_by: Option<String>,
    pub eval_failures: i16,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
