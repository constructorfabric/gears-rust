//! `te_task_state`: mutable state of a task that has not finished.
//!
//! Mirrors `migrations/schema.rs`; a test keeps the two in step.

use sea_orm::entity::prelude::*;
use time::OffsetDateTime;
use toolkit_db_macros::Scopable;
use uuid::Uuid;

/// Mutable state of a task that has not finished.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Scopable)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "the fields are the columns of the table"
)]
#[sea_orm(table_name = "te_task_state")]
#[secure(
    tenant_col = "owner_tenant_id",
    resource_col = "task_id",
    owner_col = "owner_id",
    no_type,
    pep_prop(type_id = "type_id"),
    pep_prop(queue_id = "queue_id"),
    pep_prop(created_by = "created_by"),
    pep_prop(assignee_subject = "assignee_subject")
)]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub task_id: Uuid,
    pub owner_tenant_id: Uuid,
    pub queue_id: Uuid,
    pub type_id: Uuid,
    pub created_by: Uuid,
    pub owner_id: Option<Uuid>,
    pub urgency_code: i16,
    pub priority: i32,
    pub created_at: OffsetDateTime,
    pub state_code: i16,
    pub cancel_requested: bool,
    pub pause_root_id: Option<Uuid>,
    pub paused_at: Option<OffsetDateTime>,
    pub paused_by: Option<Uuid>,
    pub pause_reason: Option<String>,
    pub attempt: i32,
    pub retry_count: i32,
    pub liveness_requeues: i32,
    pub revision: i64,
    pub payload_bytes: i32,
    pub context: Option<Vec<u8>>,
    pub output: Option<Vec<u8>>,
    pub result_code: Option<i16>,
    pub error_json: Option<Vec<u8>>,
    pub warnings_json: Option<Vec<u8>>,
    pub assignee_subject: Option<Uuid>,
    pub assignee: Option<String>,
    pub parent_task_id: Option<Uuid>,
    pub max_active_children: Option<i32>,
    pub parent_limited: bool,
    pub held_reason: Option<i16>,
    pub claimed_at: Option<OffsetDateTime>,
    pub lease_token: Option<Uuid>,
    pub lease_epoch: i64,
    pub deleted_at: Option<OffsetDateTime>,
    pub deleted_by: Option<Uuid>,
    pub trash_root_id: Option<Uuid>,
    pub superseded_by: Option<Uuid>,
    pub dead_lettered_from: Option<Uuid>,
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub progress_json: Option<Json>,
    pub updated_at: OffsetDateTime,
    pub bg_slot: i16,
    pub run_after: Option<OffsetDateTime>,
    pub session_id: Option<Uuid>,
    pub handoff_until: Option<OffsetDateTime>,
    pub assignment_deadline: Option<OffsetDateTime>,
    pub execution_deadline: Option<OffsetDateTime>,
    pub resume_pending: bool,
    pub queue_slot_shard: Option<i16>,
    pub type_slot_shard: Option<i16>,
    pub tenant_queue_slot_shard: Option<i16>,
    pub tenant_type_slot_shard: Option<i16>,
    pub backlog_shard: Option<i16>,
    /// When the worker made the report in `progress_json`.
    pub progress_at: Option<OffsetDateTime>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
