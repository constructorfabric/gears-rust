use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend};

#[derive(DeriveMigrationName)]
pub struct Migration;

const SESSIONS: &str = "gm_sync_sessions";
const RUN_STATUS: &str = "gm_repo_sync_status";
const PENDING: &str = "credential_key_pending";
const CANDIDATE: &str = "credential_key_candidate";

fn session_columns(backend: DatabaseBackend) -> Result<[(&'static str, &'static str); 3], DbErr> {
    match backend {
        DatabaseBackend::Postgres | DatabaseBackend::MySql => Ok([
            ("scope_json", "TEXT"),
            ("since", "VARCHAR(64)"),
            (CANDIDATE, "VARCHAR(255)"),
        ]),
        DatabaseBackend::Sqlite => Ok([
            ("scope_json", "TEXT"),
            ("since", "TEXT"),
            (CANDIDATE, "TEXT"),
        ]),
        other => Err(DbErr::Custom(format!(
            "migration has no DDL for database backend {other:?}"
        ))),
    }
}

async fn add_column(
    manager: &SchemaManager<'_>,
    table: &str,
    column: &str,
    column_type: &str,
) -> Result<(), DbErr> {
    if !manager.has_column(table, column).await? {
        manager
            .get_connection()
            .execute_unprepared(&format!(
                "ALTER TABLE {table} ADD COLUMN {column} {column_type}"
            ))
            .await?;
    }
    Ok(())
}

async fn drop_column(
    manager: &SchemaManager<'_>,
    table: &str,
    column: &str,
) -> Result<(), DbErr> {
    if manager.has_column(table, column).await? {
        manager
            .get_connection()
            .execute_unprepared(&format!("ALTER TABLE {table} DROP COLUMN {column}"))
            .await?;
    }
    Ok(())
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for (column, column_type) in session_columns(manager.get_database_backend())? {
            add_column(manager, SESSIONS, column, column_type).await?;
        }
        if manager.has_column(RUN_STATUS, PENDING).await? {
            manager
                .get_connection()
                .execute_unprepared(&format!(
                    "UPDATE {SESSIONS} SET {CANDIDATE} = (\
                         SELECT r.{PENDING} FROM {RUN_STATUS} r \
                         WHERE r.tenant_id = {SESSIONS}.tenant_id \
                         AND r.last_session_id = {SESSIONS}.id) \
                     WHERE EXISTS (\
                         SELECT 1 FROM {RUN_STATUS} r \
                         WHERE r.tenant_id = {SESSIONS}.tenant_id \
                         AND r.last_session_id = {SESSIONS}.id \
                         AND r.{PENDING} IS NOT NULL)"
                ))
                .await?;
        }
        drop_column(manager, RUN_STATUS, PENDING).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let columns = session_columns(manager.get_database_backend())?;
        let [_, _, (_, candidate_type)] = columns;
        add_column(manager, RUN_STATUS, PENDING, candidate_type).await?;
        if manager.has_column(SESSIONS, CANDIDATE).await? {
            manager
                .get_connection()
                .execute_unprepared(&format!(
                    "UPDATE {RUN_STATUS} SET {PENDING} = (\
                         SELECT s.{CANDIDATE} FROM {SESSIONS} s \
                         WHERE s.tenant_id = {RUN_STATUS}.tenant_id \
                         AND s.id = {RUN_STATUS}.last_session_id)"
                ))
                .await?;
        }
        for (column, _) in columns {
            drop_column(manager, SESSIONS, column).await?;
        }
        Ok(())
    }
}
