//! `te_queue_holds`: the hold of a queue.
//!
//! Mirrors `migrations/schema.rs`; a test keeps the two in step.

use sea_orm::entity::prelude::*;
use time::OffsetDateTime;
use toolkit_db_macros::Scopable;
use uuid::Uuid;

/// The hold of a queue.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Scopable)]
#[sea_orm(table_name = "te_queue_holds")]
#[secure(unrestricted)]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub queue_id: Uuid,
    pub reason: Option<String>,
    pub held_by: Option<String>,
    pub held_by_tenant_id: Option<Uuid>,
    pub held_at: Option<OffsetDateTime>,
    pub until: Option<OffsetDateTime>,
    pub held_total_ms: i64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
