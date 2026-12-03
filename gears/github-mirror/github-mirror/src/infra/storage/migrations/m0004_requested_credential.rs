//! The nullable `requested_credential_key` column on `gm_repo_sync_status`
//! (gears-rust#6210).

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend};

#[derive(DeriveMigrationName)]
pub struct Migration;

const TABLE: &str = "gm_repo_sync_status";
const COLUMN: &str = "requested_credential_key";

fn column_type(backend: DatabaseBackend) -> Result<&'static str, DbErr> {
    match backend {
        DatabaseBackend::Postgres | DatabaseBackend::MySql => Ok("VARCHAR(255)"),
        DatabaseBackend::Sqlite => Ok("TEXT"),
        other => Err(DbErr::Custom(format!(
            "migration has no DDL for database backend {other:?}"
        ))),
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let column_type = column_type(manager.get_database_backend())?;
        if !manager.has_column(TABLE, COLUMN).await? {
            manager
                .get_connection()
                .execute_unprepared(&format!(
                    "ALTER TABLE {TABLE} ADD COLUMN {COLUMN} {column_type}"
                ))
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        column_type(manager.get_database_backend())?;
        if manager.has_column(TABLE, COLUMN).await? {
            manager
                .get_connection()
                .execute_unprepared(&format!("ALTER TABLE {TABLE} DROP COLUMN {COLUMN}"))
                .await?;
        }
        Ok(())
    }
}
