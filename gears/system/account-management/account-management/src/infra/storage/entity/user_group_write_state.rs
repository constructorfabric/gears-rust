//! `SeaORM` entity for the AM-owned `user_group_write_state` table: one row
//! per tenant that every user-group write updates first, so that the writers
//! of a tenant take turns. See `m0010_create_user_groups`.

use sea_orm::entity::prelude::*;
use toolkit_db_macros::Scopable;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Scopable)]
#[sea_orm(table_name = "user_group_write_state")]
#[secure(tenant_col = "tenant_id", no_resource, no_owner, no_type)]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub tenant_id: Uuid,
    /// Grows by one with each write transaction. The update takes the row lock,
    /// and the number tells whether a removal is newer than the snapshot of an
    /// addition.
    pub revision: i64,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
