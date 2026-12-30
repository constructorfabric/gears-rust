//! `te_worker_sessions`: a worker session; its heartbeat keeps the leases of its tasks.
//!
//! Mirrors `migrations/schema.rs`; a test keeps the two in step.

use sea_orm::entity::prelude::*;
use time::OffsetDateTime;
use toolkit_db_macros::Scopable;
use uuid::Uuid;

/// A worker session; its heartbeat keeps the leases of its tasks.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Scopable)]
#[sea_orm(table_name = "te_worker_sessions")]
#[secure(unrestricted)]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub session_id: Uuid,
    pub worker_subject: Uuid,
    pub worker_id: String,
    pub lease_secs: i32,
    pub lease_until: OffsetDateTime,
    pub status_code: i16,
    /// The session of one registered task; a claim never adds tasks to it.
    pub dedicated: bool,
    pub bg_slot: i16,
    pub created_at: OffsetDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
