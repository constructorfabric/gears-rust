//! `te_tenant_wait_counters`: counter of one tenant's pending event conditions.
//!
//! Mirrors `migrations/schema.rs`; a test keeps the two in step.

use sea_orm::entity::prelude::*;
use time::OffsetDateTime;
use toolkit_db_macros::Scopable;
use uuid::Uuid;

/// Counter of one tenant's pending event conditions.
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Scopable)]
#[sea_orm(table_name = "te_tenant_wait_counters")]
#[secure(tenant_col = "owner_tenant_id", no_resource, no_owner, no_type)]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub owner_tenant_id: Uuid,
    #[sea_orm(primary_key, auto_increment = false)]
    pub dimension_code: i16,
    #[sea_orm(primary_key, auto_increment = false)]
    pub scope_id: Uuid,
    pub limit_value: i32,
    pub used: i32,
    pub updated_at: OffsetDateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
