//! `SeaORM` entity for the AM-owned `user_group_grant_mode` table: one row with
//! the grant mode that the deployment last accepted, or `closing` while a
//! process switches grants off. See `m0012_create_user_group_memberships`.
//!
//! `Scopable(no_tenant, no_resource, no_owner, no_type)`: the mode belongs to
//! the deployment and to no tenant. No caller can read or write it.

use sea_orm::entity::prelude::*;
use time::OffsetDateTime;
use toolkit_db_macros::Scopable;

/// The only `id` that the table accepts.
pub const ROW_ID: i16 = 1;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Scopable)]
#[sea_orm(table_name = "user_group_grant_mode")]
#[secure(no_tenant, no_resource, no_owner, no_type)]
pub struct Model {
    /// Always [`ROW_ID`].
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: i16,
    /// `0=disabled, 1=required, 2=closing`, see
    /// [`crate::domain::user_group::grants::StoredGrantMode`].
    pub mode: i16,
    /// Goes up with every change.
    pub revision: i64,
    /// The last change.
    pub updated_at: OffsetDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
