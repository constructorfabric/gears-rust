//! `evbk_consumer_offsets`: the worker's committed consumer offsets, the
//! event broker SDK's `LocalDbOffsetManager` table, created from the SDK's
//! own DDL so the two never differ.

use event_broker_sdk::consumer::LOCAL_DB_OFFSET_STORE_MIGRATION_SQL;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, Statement};

#[derive(DeriveMigrationName)]
pub(super) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        conn.execute_raw(Statement::from_string(
            conn.get_database_backend(),
            LOCAL_DB_OFFSET_STORE_MIGRATION_SQL,
        ))
        .await?;
        Ok(())
    }
}
