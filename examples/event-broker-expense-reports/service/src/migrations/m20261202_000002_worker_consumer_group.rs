//! `worker_consumer_group`: the consumer group a tenant's worker pods share,
//! one per tenant.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(super) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        use WorkerConsumerGroup as T;
        manager
            .create_table(
                Table::create()
                    .table(T::Table)
                    .if_not_exists()
                    .col(ColumnDef::new(T::TenantId).uuid().not_null().primary_key())
                    .col(ColumnDef::new(T::GroupId).uuid().not_null())
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden, Clone, Copy)]
enum WorkerConsumerGroup {
    Table,
    TenantId,
    GroupId,
}
