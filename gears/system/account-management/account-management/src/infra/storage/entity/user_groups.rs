//! `SeaORM` entity for the AM-owned `user_groups` table, column for column
//! as `m0010_create_user_groups` declares it.
//!
//! `Scopable(tenant_col = "tenant_id", resource_col = "id")`: a caller's scope
//! can restrict the owning tenant, the group itself or both. Inserts use
//! `scope_unchecked`, like every AM insert.

use sea_orm::entity::prelude::*;
use time::OffsetDateTime;
use toolkit_db_macros::Scopable;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Scopable)]
#[sea_orm(table_name = "user_groups")]
#[secure(tenant_col = "tenant_id", resource_col = "id", no_owner, no_type)]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub tenant_id: Uuid,
    /// Unique across tenants.
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Uuid,
    pub name: String,
    /// [`crate::domain::user_group::model::group_name_key`] of `name`, unique
    /// in the tenant. It stays in the storage layer.
    pub name_key: String,
    /// `0=active, 1=deleting`, see
    /// [`crate::domain::user_group::model::UserGroupState`].
    pub state: i16,
    pub version: i64,
    pub membership_revision: i64,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
