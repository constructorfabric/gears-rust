//! `te_tasks`: immutable data of a task, written once at creation.
//!
//! Mirrors `migrations/schema.rs`; a test keeps the two in step.

use sea_orm::entity::prelude::*;
use time::OffsetDateTime;
use toolkit_db_macros::Scopable;
use uuid::Uuid;

/// Immutable data of a task, written once at creation.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Scopable)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "the fields are the columns of the table"
)]
#[sea_orm(table_name = "te_tasks")]
#[secure(tenant_col = "owner_tenant_id", resource_col = "id", no_owner, no_type)]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    #[sea_orm(primary_key, auto_increment = false)]
    pub ring_slot: i16,
    pub type_id: Uuid,
    pub type_revision: String,
    pub queue_id: Uuid,
    pub owner_tenant_id: Uuid,
    pub owner_id: Option<Uuid>,
    pub created_by: Uuid,
    pub created_by_type: Option<String>,
    pub name: Option<String>,
    pub name_set_by: Option<Uuid>,
    pub name_set_at: Option<OffsetDateTime>,
    pub idempotency_key: Option<String>,
    pub cancellable: bool,
    pub parent_task_id: Option<Uuid>,
    pub wait_for_children: bool,
    pub propagate_cancel: bool,
    pub input: Vec<u8>,
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub retry_policy_json: Option<Json>,
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub timeouts_json: Option<Json>,
    pub sla_deadline: Option<OffsetDateTime>,
    #[sea_orm(column_type = "JsonBinary")]
    pub authority_json: Json,
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub license_json: Option<Json>,
    pub created_at: OffsetDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
