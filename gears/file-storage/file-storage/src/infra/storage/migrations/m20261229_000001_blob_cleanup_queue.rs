//! `blob_cleanup_queue`: backend blobs whose version rows are already deleted.
//!
//! The delete transaction writes one row per removed version, so the table deliberately has no
//! foreign key to `files` or `file_versions`. `down` drops the table with any pending rows; their
//! blobs then have to be removed by hand (see `docs/operations.md`).

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::ConnectionTrait;

#[derive(DeriveMigrationName)]
pub struct Migration;

const POSTGRES_UP: &str = r"
CREATE TABLE IF NOT EXISTS blob_cleanup_queue (
    task_id uuid PRIMARY KEY,
    file_id uuid NOT NULL,
    version_id uuid NOT NULL,
    backend_id text NOT NULL,
    backend_path text NOT NULL,
    attempts integer NOT NULL DEFAULT 0,
    next_attempt_at timestamptz NOT NULL,
    created_at timestamptz NOT NULL
);
CREATE INDEX IF NOT EXISTS blob_cleanup_queue_due_idx
    ON blob_cleanup_queue (next_attempt_at, task_id);
";

const SQLITE_UP: &str = r"
CREATE TABLE IF NOT EXISTS blob_cleanup_queue (
    task_id TEXT PRIMARY KEY NOT NULL,
    file_id TEXT NOT NULL,
    version_id TEXT NOT NULL,
    backend_id TEXT NOT NULL,
    backend_path TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_at TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS blob_cleanup_queue_due_idx
    ON blob_cleanup_queue (next_attempt_at, task_id);
";

const DOWN: &str = "DROP TABLE IF EXISTS blob_cleanup_queue;";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let sql = match manager.get_database_backend() {
            sea_orm::DatabaseBackend::Postgres => POSTGRES_UP,
            sea_orm::DatabaseBackend::Sqlite => SQLITE_UP,
            _ => return Err(unsupported_backend()),
        };
        manager.get_connection().execute_unprepared(sql).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        match manager.get_database_backend() {
            sea_orm::DatabaseBackend::Postgres | sea_orm::DatabaseBackend::Sqlite => {
                manager.get_connection().execute_unprepared(DOWN).await?;
                Ok(())
            }
            _ => Err(unsupported_backend()),
        }
    }
}

fn unsupported_backend() -> DbErr {
    DbErr::Custom("file-storage migrations support Postgres and SQLite only".to_owned())
}
