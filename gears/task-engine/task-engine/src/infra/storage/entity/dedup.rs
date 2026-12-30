//! `te_dedup`: a creation identity and the task that holds it.
//!
//! Mirrors `migrations/schema.rs`; a test keeps the two in step.

use sea_orm::entity::prelude::*;
use time::OffsetDateTime;
use toolkit_db_macros::Scopable;
use uuid::Uuid;

/// A creation identity and the task that holds it.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Scopable)]
#[sea_orm(table_name = "te_dedup")]
#[secure(
    tenant_col = "owner_tenant_id",
    resource_col = "task_id",
    no_owner,
    no_type
)]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub owner_tenant_id: Uuid,
    #[sea_orm(primary_key, auto_increment = false)]
    pub dedup_key: Vec<u8>,
    pub task_id: Uuid,
    pub request_hash: Option<Vec<u8>>,
    pub window: i16,
    pub created_at: OffsetDateTime,
    pub expires_at: Option<OffsetDateTime>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
