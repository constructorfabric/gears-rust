//! The consumer group a tenant's worker pods share: read from
//! `worker_consumer_group`, checked at the broker, and created once.

use event_broker_sdk::{ConsumerGroupId, CreateConsumerGroupRequest, EventBrokerError};
use sea_orm::sea_query::OnConflict;
use sea_orm::{ColumnTrait, Condition, DbErr, EntityTrait, Set};
use toolkit_db::secure::{
    AccessScope, ScopeError, SecureDeleteExt, SecureEntityExt, SecureInsertExt,
};
use toolkit_db::{Db, DbError};

use super::WorkerIdentity;
use super::start::WORKER_AGENT;

/// One row of `worker_consumer_group`, as its migration defines it.
mod group_row {
    use sea_orm::entity::prelude::*;
    use toolkit_db::secure::Scopable;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Scopable)]
    #[sea_orm(table_name = "worker_consumer_group")]
    #[secure(tenant_col = "tenant_id", no_resource, no_owner, no_type)]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub tenant_id: Uuid,
        pub group_id: Uuid,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// The most rounds of [`WorkerGroup::get_or_create`]. A round runs again only
/// after another pod stored its group first, or the group it read was gone.
const ROUNDS: u32 = 3;

/// The consumer group of one tenant's worker identity, as every worker pod of
/// that tenant finds it.
pub struct WorkerGroup<'a> {
    db: &'a Db,
    identity: &'a WorkerIdentity,
}

impl<'a> WorkerGroup<'a> {
    /// The group of `identity`'s tenant, stored in `db`.
    #[must_use]
    pub fn of(identity: &'a WorkerIdentity, db: &'a Db) -> Self {
        Self { db, identity }
    }

    /// The tenant's stored group when the broker still has it; else a new
    /// group, stored unless another pod stored one first, in which case this
    /// pod deletes its own and takes the stored one on the next round. No
    /// transaction is held across a broker call.
    ///
    /// # Errors
    ///
    /// [`WorkerGroupError::Contended`] after [`ROUNDS`] rounds without a
    /// group; [`WorkerGroupError::Store`] or [`WorkerGroupError::Db`] when the
    /// table cannot be read or written; [`WorkerGroupError::Broker`] when the
    /// broker refuses a check or a create.
    pub async fn get_or_create(&self) -> Result<ConsumerGroupId, WorkerGroupError> {
        for _ in 0..ROUNDS {
            if let Some(stored) = self.stored().await? {
                match self
                    .identity
                    .broker
                    .get_consumer_group(&self.identity.context, &stored)
                    .await
                {
                    Ok(_) => return Ok(stored),
                    Err(EventBrokerError::ConsumerGroupNotFound { .. }) => {
                        tracing::info!(
                            tenant = %self.identity.tenant_id,
                            group = %stored,
                            "stored consumer group is gone from the broker; creating a new one"
                        );
                        self.forget(stored).await?;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            let created = self
                .identity
                .broker
                .create_consumer_group(
                    &self.identity.context,
                    CreateConsumerGroupRequest {
                        client_agent: WORKER_AGENT.to_owned(),
                        description: None,
                    },
                )
                .await?
                .id;
            if self.store_if_absent(created).await? {
                return Ok(created);
            }
            // Another pod stored its group first. Deleting ours is best
            // effort: a group left behind has no member and receives nothing.
            self.identity
                .broker
                .delete_consumer_group(&self.identity.context, &created)
                .await
                .ok();
        }
        Err(WorkerGroupError::Contended { rounds: ROUNDS })
    }

    /// The stored group id, read in no transaction.
    async fn stored(&self) -> Result<Option<ConsumerGroupId>, WorkerGroupError> {
        let conn = self.db.conn()?;
        let row = group_row::Entity::find()
            .secure()
            .scope_with(&self.scope())
            .one(&conn)
            .await?;
        Ok(row.map(|row| ConsumerGroupId::new(row.group_id)))
    }

    /// Deletes the row only while it still names `group`, the id read: a row
    /// another pod replaced meanwhile stays.
    async fn forget(&self, group: ConsumerGroupId) -> Result<(), WorkerGroupError> {
        let conn = self.db.conn()?;
        group_row::Entity::delete_many()
            .secure()
            .scope_with(&self.scope())
            .filter(Condition::all().add(group_row::Column::GroupId.eq(group.0)))
            .exec(&conn)
            .await?;
        Ok(())
    }

    /// Inserts the row for `group` unless the tenant has one
    /// (`ON CONFLICT (tenant_id) DO NOTHING`): `true` when it inserted it.
    async fn store_if_absent(&self, group: ConsumerGroupId) -> Result<bool, WorkerGroupError> {
        let conn = self.db.conn()?;
        let row = group_row::ActiveModel {
            tenant_id: Set(self.identity.tenant_id),
            group_id: Set(group.0),
        };
        let inserted = group_row::Entity::insert(row.clone())
            .secure()
            .scope_with_model(&self.scope(), &row)?
            .on_conflict_raw(
                OnConflict::column(group_row::Column::TenantId)
                    .do_nothing()
                    .to_owned(),
            )
            .exec(&conn)
            .await;
        match inserted {
            Ok(_) => Ok(true),
            // `DO NOTHING` on an existing tenant inserts no row, which
            // sea-orm reports as this error.
            Err(ScopeError::Db(DbErr::RecordNotInserted)) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn scope(&self) -> AccessScope {
        AccessScope::for_tenant(self.identity.tenant_id)
    }
}

/// Why a tenant's consumer group was not found or created.
#[derive(Debug, thiserror::Error)]
pub enum WorkerGroupError {
    #[error("worker_consumer_group: {0}")]
    Store(#[from] ScopeError),
    #[error("worker_consumer_group: {0}")]
    Db(#[from] DbError),
    #[error(transparent)]
    Broker(#[from] EventBrokerError),
    #[error("no consumer group was stored for the tenant in {rounds} rounds")]
    Contended { rounds: u32 },
}
