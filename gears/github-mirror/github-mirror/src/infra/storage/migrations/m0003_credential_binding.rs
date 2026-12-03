//! The nullable `credential_key` column on `gm_repo_sync_status` and
//! `gm_active_syncs` (gears-rust#5970).
//!
//! Each column is added (or dropped) only when it is missing (or present).
//! SQLite and MySQL run the two `ALTER TABLE`s outside one transaction, so a
//! run that stops between them leaves one column behind and the migration
//! unrecorded; the check lets the retry carry on instead of failing on the
//! column it already added.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend};

#[derive(DeriveMigrationName)]
pub struct Migration;

const TABLES: [&str; 2] = ["gm_repo_sync_status", "gm_active_syncs"];
const COLUMN: &str = "credential_key";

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
        let conn = manager.get_connection();
        for table in TABLES {
            if !manager.has_column(table, COLUMN).await? {
                conn.execute_unprepared(&format!(
                    "ALTER TABLE {table} ADD COLUMN {COLUMN} {column_type}"
                ))
                .await?;
            }
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        column_type(manager.get_database_backend())?;
        let conn = manager.get_connection();
        for table in TABLES.into_iter().rev() {
            if manager.has_column(table, COLUMN).await? {
                conn.execute_unprepared(&format!("ALTER TABLE {table} DROP COLUMN {COLUMN}"))
                    .await?;
            }
        }
        Ok(())
    }
}
