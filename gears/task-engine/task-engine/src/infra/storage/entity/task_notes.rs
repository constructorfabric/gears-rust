//! `te_task_notes`: the notes of a task.
//!
//! Mirrors `migrations/schema.rs`; a test keeps the two in step.

use sea_orm::entity::prelude::*;
use time::OffsetDateTime;
use toolkit_db_macros::Scopable;
use uuid::Uuid;

/// The notes of a task.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Scopable)]
#[sea_orm(table_name = "te_task_notes")]
#[secure(
    tenant_col = "owner_tenant_id",
    resource_col = "task_id",
    no_owner,
    no_type
)]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub task_id: Uuid,
    #[sea_orm(primary_key, auto_increment = false)]
    pub ring_slot: i16,
    pub owner_tenant_id: Uuid,
    #[sea_orm(column_type = "Text")]
    pub text: String,
    pub notes_owner: Uuid,
    pub notes_owner_type: Option<String>,
    pub updated_at: OffsetDateTime,
    pub version: i32,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
