//! `SeaORM` entity for the `blob_cleanup_queue` table.
//!
//! Rows are written in the transaction that deletes the version row they describe, so they have no
//! foreign key to `files` or `file_versions`.

use sea_orm::entity::prelude::*;
use time::OffsetDateTime;
use toolkit_db_macros::Scopable;
use uuid::Uuid;

/// A backend blob that still has to be deleted.
#[allow(unknown_lints, de0309_must_have_domain_model)]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Scopable)]
#[sea_orm(table_name = "blob_cleanup_queue")]
#[secure(no_tenant, resource_col = "task_id", no_owner, no_type)]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub task_id: Uuid,
    pub file_id: Uuid,
    pub version_id: Uuid,
    pub backend_id: String,
    pub backend_path: String,
    pub attempts: i32,
    pub next_attempt_at: OffsetDateTime,
    pub created_at: OffsetDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
