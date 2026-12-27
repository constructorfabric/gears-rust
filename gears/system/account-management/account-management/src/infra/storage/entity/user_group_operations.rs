//! `SeaORM` entity for the AM-owned `user_group_operations` table, column for
//! column as `m0011_create_user_group_operations` declares it.
//!
//! `Scopable(tenant_col = "tenant_id", resource_col = "group_id")`: the scope
//! of a caller restricts operations by the group they belong to, as it
//! restricts the groups themselves. That works also when the group is gone.

use sea_orm::entity::prelude::*;
use time::OffsetDateTime;
use toolkit_db_macros::Scopable;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Scopable)]
#[sea_orm(table_name = "user_group_operations")]
#[secure(tenant_col = "tenant_id", resource_col = "group_id", no_owner, no_type)]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub operation_id: Uuid,
    pub tenant_id: Uuid,
    /// The group that the operation is about, for a creation the new one. There is
    /// no reference to `user_groups`, because the row can outlive the group.
    pub group_id: Uuid,
    /// See [`crate::domain::user_group::replay::KeyedOperation::name`].
    pub operation: String,
    /// See [`crate::domain::user_group::replay::KeyedOperation::target`].
    pub target: String,
    pub actor_id: Uuid,
    pub actor_type: Option<String>,
    pub actor_tenant_id: Uuid,
    /// The `x-request-id` of the request that asked for a deletion.
    pub correlation_id: Option<String>,
    /// `None` for the deletion of a group. Every other row is a stored answer.
    pub replay_key: Option<String>,
    pub payload_hash: Option<Vec<u8>>,
    /// `0=unfinished, 1=completed`. Only a deletion can be unfinished.
    pub state: i16,
    /// How a deletion ended, see
    /// [`crate::domain::user_group::deletion::model::DeletionOutcome`].
    pub outcome: Option<i16>,
    /// A [`crate::domain::user_group::replay::StoredAnswer`].
    #[sea_orm(column_type = "JsonBinary", nullable)]
    pub response: Option<Json>,
    /// The deletion that the stored answer is about, so that its end can find the
    /// answer.
    pub monitor_id: Option<Uuid>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
    /// `None` for an unfinished operation.
    pub expires_at: Option<OffsetDateTime>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
