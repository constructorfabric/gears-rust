//! `SeaORM` entity for the AM-owned `user_group_removals` table, column for
//! column as `m0012_create_user_group_memberships` declares it.
//!
//! `Scopable(tenant_col = "tenant_id", resource_col = "group_id")`, like the
//! links.

use sea_orm::entity::prelude::*;
use time::OffsetDateTime;
use toolkit_db_macros::Scopable;
use uuid::Uuid;

/// The last removal of a user from a group, whether or not the user was a
/// member. It stays for a few minutes.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Scopable)]
#[sea_orm(table_name = "user_group_removals")]
#[secure(tenant_col = "tenant_id", resource_col = "group_id", no_owner, no_type)]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub tenant_id: Uuid,
    #[sea_orm(primary_key, auto_increment = false)]
    pub group_id: Uuid,
    /// The id that was removed. Nobody has checked that there is such a user.
    #[sea_orm(primary_key, auto_increment = false)]
    pub user_id: Uuid,
    /// The [`revision`](super::user_group_write_state::Model::revision) of the
    /// write that removed the user.
    pub revision: i64,
    /// By the clock of the database.
    pub removed_at: OffsetDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
