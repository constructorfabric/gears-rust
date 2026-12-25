//! `SeaORM` entity for the AM-owned `user_group_memberships` table, column for
//! column as `m0012_create_user_group_memberships` declares it.
//!
//! `Scopable(tenant_col = "tenant_id", resource_col = "group_id")`: a caller's
//! scope can restrict the owning tenant, the group or both.

use sea_orm::entity::prelude::*;
use toolkit_db_macros::Scopable;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Scopable)]
#[sea_orm(table_name = "user_group_memberships")]
#[secure(tenant_col = "tenant_id", resource_col = "group_id", no_owner, no_type)]
#[allow(
    clippy::struct_field_names,
    reason = "the names of the columns, and a link consists of ids only"
)]
pub struct Model {
    /// The tenant of the group and of the user.
    #[sea_orm(primary_key, auto_increment = false)]
    pub tenant_id: Uuid,
    #[sea_orm(primary_key, auto_increment = false)]
    pub group_id: Uuid,
    /// The id of the user in the `IdP`. AM stores nothing else about the user.
    #[sea_orm(primary_key, auto_increment = false)]
    pub user_id: Uuid,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
