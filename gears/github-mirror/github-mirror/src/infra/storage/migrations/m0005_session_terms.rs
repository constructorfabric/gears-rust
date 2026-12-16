use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend};

use super::{add_column, drop_column};

#[derive(DeriveMigrationName)]
pub struct Migration;

const SESSIONS: &str = "gm_sync_sessions";
const RUN_STATUS: &str = "gm_repo_sync_status";

fn session_columns(backend: DatabaseBackend) -> Result<[(&'static str, &'static str); 4], DbErr> {
    match backend {
        DatabaseBackend::Postgres | DatabaseBackend::MySql => Ok([
            ("scope_json", "TEXT"),
            ("since", "VARCHAR(64)"),
            ("credential_key", "VARCHAR(255)"),
            (
                "credential_key_is_candidate",
                "BOOLEAN NOT NULL DEFAULT FALSE",
            ),
        ]),
        DatabaseBackend::Sqlite => Ok([
            ("scope_json", "TEXT"),
            ("since", "TEXT"),
            ("credential_key", "TEXT"),
            (
                "credential_key_is_candidate",
                "BOOLEAN NOT NULL DEFAULT FALSE",
            ),
        ]),
        other => Err(DbErr::Custom(format!(
            "migration has no DDL for database backend {other:?}"
        ))),
    }
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for (column, column_type) in session_columns(manager.get_database_backend())? {
            add_column(manager, SESSIONS, column, column_type).await?;
        }
        if manager.has_column(RUN_STATUS, "credential_key").await? {
            manager
                .get_connection()
                .execute_unprepared(&format!(
                    "UPDATE {SESSIONS} SET credential_key = (\
                         SELECT r.credential_key FROM {RUN_STATUS} r \
                         WHERE r.tenant_id = {SESSIONS}.tenant_id \
                         AND r.repo_full_name = {SESSIONS}.repo_full_name)"
                ))
                .await?;
        }
        if manager
            .has_column(RUN_STATUS, "credential_key_pending")
            .await?
        {
            manager
                .get_connection()
                .execute_unprepared(&format!(
                    "UPDATE {SESSIONS} SET credential_key = (\
                         SELECT r.credential_key_pending FROM {RUN_STATUS} r \
                         WHERE r.tenant_id = {SESSIONS}.tenant_id \
                         AND r.last_session_id = {SESSIONS}.id), \
                     credential_key_is_candidate = TRUE \
                     WHERE EXISTS (\
                         SELECT 1 FROM {RUN_STATUS} r \
                         WHERE r.tenant_id = {SESSIONS}.tenant_id \
                         AND r.last_session_id = {SESSIONS}.id \
                         AND r.credential_key_pending IS NOT NULL)"
                ))
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for (column, _) in session_columns(manager.get_database_backend())? {
            drop_column(manager, SESSIONS, column).await?;
        }
        Ok(())
    }
}
