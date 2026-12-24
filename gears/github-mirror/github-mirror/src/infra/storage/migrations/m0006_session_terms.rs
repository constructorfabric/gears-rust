use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend};

use super::{add_column, drop_column};

#[derive(DeriveMigrationName)]
pub struct Migration;

const SESSIONS: &str = "gm_sync_sessions";
const RUN_STATUS: &str = "gm_repo_sync_status";
const SESSIONS_BY_REPO: &str = "idx_gm_sync_sessions_tenant_repo_created";
const SESSION_TIMES: [&str; 4] = ["created_at", "started_at", "ended_at", "updated_at"];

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

/// Copy `from` of each repository's run status onto its newest accepted
/// session: not `last_session_id`, which a request the full queue refused
/// (#6526) may point at, and which a resume skips.
async fn copy_onto_newest_accepted(
    manager: &SchemaManager<'_>,
    column: &str,
    from: &str,
    candidate: bool,
) -> Result<(), DbErr> {
    if !manager.has_column(RUN_STATUS, from).await? {
        return Ok(());
    }
    let flag = if candidate {
        ", credential_key_is_candidate = TRUE"
    } else {
        ""
    };
    manager
        .get_connection()
        .execute_unprepared(&format!(
            "UPDATE {SESSIONS} SET {column} = (\
                 SELECT r.{from} FROM {RUN_STATUS} r \
                 WHERE r.tenant_id = {SESSIONS}.tenant_id \
                 AND r.repo_full_name = {SESSIONS}.repo_full_name){flag} \
             WHERE id IN (\
                 SELECT newest.id FROM (\
                     SELECT DISTINCT (\
                         SELECT s.id FROM {SESSIONS} s \
                         WHERE s.tenant_id = r.tenant_id \
                         AND s.repo_full_name = r.repo_full_name \
                         AND (s.status <> 'failed' OR s.started_at IS NOT NULL) \
                         ORDER BY s.created_at DESC, s.id DESC LIMIT 1) AS id \
                     FROM {RUN_STATUS} r \
                     WHERE r.{from} IS NOT NULL) newest)"
        ))
        .await?;
    Ok(())
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for (column, column_type) in session_columns(manager.get_database_backend())? {
            add_column(manager, SESSIONS, column, column_type).await?;
        }
        manager
            .get_connection()
            .execute_unprepared(&format!(
                "UPDATE {SESSIONS} SET repo_id = (\
                     SELECT r.repo_id FROM {RUN_STATUS} r \
                     WHERE r.tenant_id = {SESSIONS}.tenant_id \
                     AND r.repo_full_name = {SESSIONS}.repo_full_name) \
                 WHERE repo_id IS NULL"
            ))
            .await?;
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
        copy_onto_newest_accepted(manager, "credential_key", "credential_key_pending", true)
            .await?;
        copy_onto_newest_accepted(manager, "scope_json", "scope_json", false).await?;
        for column in SESSION_TIMES {
            manager
                .get_connection()
                .execute_unprepared(&format!(
                    "UPDATE {SESSIONS} SET {column} = REPLACE({column}, 'Z', '.000000Z') \
                     WHERE {column} LIKE '%Z' AND {column} NOT LIKE '%.%'"
                ))
                .await?;
        }
        if !manager.has_index(SESSIONS, SESSIONS_BY_REPO).await? {
            manager
                .create_index(
                    Index::create()
                        .name(SESSIONS_BY_REPO)
                        .table(Alias::new(SESSIONS))
                        .col(Alias::new("tenant_id"))
                        .col(Alias::new("repo_full_name"))
                        .col(Alias::new("created_at"))
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        if manager.has_index(SESSIONS, SESSIONS_BY_REPO).await? {
            manager
                .drop_index(
                    Index::drop()
                        .name(SESSIONS_BY_REPO)
                        .table(Alias::new(SESSIONS))
                        .to_owned(),
                )
                .await?;
        }
        for (column, _) in session_columns(manager.get_database_backend())? {
            drop_column(manager, SESSIONS, column).await?;
        }
        Ok(())
    }
}
