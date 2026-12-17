use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ConnectionTrait, DatabaseBackend};

use super::{add_column, drop_column, run_schema};

#[derive(DeriveMigrationName)]
pub struct Migration;

const SESSIONS: &str = "gm_sync_sessions";
const RUN_STATUS: &str = "gm_repo_sync_status";
const SESSIONS_BY_REPO: &str = "idx_gm_sync_sessions_tenant_repo_created";
const WATERMARKS: &str = "gm_sync_watermarks";
const PAGE1_ETAG: &str = "page1_etag";

fn page1_etag_type(backend: DatabaseBackend) -> Result<&'static str, DbErr> {
    match backend {
        DatabaseBackend::Postgres | DatabaseBackend::MySql => Ok("VARCHAR(255)"),
        DatabaseBackend::Sqlite => Ok("TEXT"),
        other => Err(DbErr::Custom(format!(
            "migration has no DDL for database backend {other:?}"
        ))),
    }
}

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

const POSTGRES: &str = "
CREATE TABLE IF NOT EXISTS gm_repo_sync_status (
    tenant_id UUID NOT NULL,
    repo_full_name VARCHAR(512) NOT NULL,
    repo_id BIGINT,
    status VARCHAR(32) NOT NULL,
    last_session_id UUID,
    last_synced_at VARCHAR(64),
    credential_key VARCHAR(255),
    credential_key_pending VARCHAR(255),
    scope_json TEXT,
    PRIMARY KEY (tenant_id, repo_full_name)
);
CREATE INDEX IF NOT EXISTS idx_gm_repo_sync_status_tenant_status
    ON gm_repo_sync_status (tenant_id, status);
";

const MYSQL: &str = "
CREATE TABLE IF NOT EXISTS gm_repo_sync_status (
    tenant_id BINARY(16) NOT NULL,
    repo_full_name VARCHAR(512) NOT NULL,
    repo_id BIGINT,
    status VARCHAR(32) NOT NULL,
    last_session_id BINARY(16),
    last_synced_at VARCHAR(64),
    credential_key VARCHAR(255),
    credential_key_pending VARCHAR(255),
    scope_json TEXT,
    PRIMARY KEY (tenant_id, repo_full_name),
    KEY idx_gm_repo_sync_status_tenant_status (tenant_id, status)
);
";

const SQLITE: &str = "
CREATE TABLE IF NOT EXISTS gm_repo_sync_status (
    tenant_id TEXT NOT NULL,
    repo_full_name TEXT NOT NULL,
    repo_id INTEGER,
    status TEXT NOT NULL,
    last_session_id TEXT,
    last_synced_at TEXT,
    credential_key TEXT,
    credential_key_pending TEXT,
    scope_json TEXT,
    PRIMARY KEY (tenant_id, repo_full_name)
);
CREATE INDEX IF NOT EXISTS idx_gm_repo_sync_status_tenant_status
    ON gm_repo_sync_status (tenant_id, status);
";

async fn copy_onto_last_session(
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
                 AND r.last_session_id = {SESSIONS}.id){flag} \
             WHERE EXISTS (\
                 SELECT 1 FROM {RUN_STATUS} r \
                 WHERE r.tenant_id = {SESSIONS}.tenant_id \
                 AND r.last_session_id = {SESSIONS}.id \
                 AND r.{from} IS NOT NULL)"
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
        copy_onto_last_session(manager, "credential_key", "credential_key_pending", true).await?;
        copy_onto_last_session(manager, "scope_json", "scope_json", false).await?;
        manager
            .get_connection()
            .execute_unprepared(&format!("DROP TABLE IF EXISTS {RUN_STATUS}"))
            .await?;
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
        drop_column(manager, WATERMARKS, PAGE1_ETAG).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        add_column(
            manager,
            WATERMARKS,
            PAGE1_ETAG,
            page1_etag_type(manager.get_database_backend())?,
        )
        .await?;
        run_schema(manager, POSTGRES, MYSQL, SQLITE).await?;
        let same_repo = "s.tenant_id = r.tenant_id AND s.repo_full_name = r.repo_full_name";
        let accepted = "(s.status <> 'failed' OR s.started_at IS NOT NULL)";
        let newest = "ORDER BY s.created_at DESC, s.id DESC LIMIT 1";
        manager
            .get_connection()
            .execute_unprepared(&format!(
                "INSERT INTO {RUN_STATUS} (tenant_id, repo_full_name, repo_id, status, \
                     last_session_id, last_synced_at, credential_key, credential_key_pending, \
                     scope_json) \
                 SELECT r.tenant_id, r.repo_full_name, \
                     (SELECT s.repo_id FROM {SESSIONS} s WHERE {same_repo} \
                         AND s.repo_id IS NOT NULL {newest}), \
                     CASE WHEN (SELECT s.status FROM {SESSIONS} s WHERE {same_repo} \
                         AND {accepted} {newest}) = 'complete' \
                         THEN 'complete' ELSE 'in_progress' END, \
                     (SELECT s.id FROM {SESSIONS} s WHERE {same_repo} AND {accepted} {newest}), \
                     (SELECT s.ended_at FROM {SESSIONS} s WHERE {same_repo} \
                         AND s.status = 'complete' {newest}), \
                     (SELECT s.credential_key FROM {SESSIONS} s WHERE {same_repo} \
                         AND s.credential_key_is_candidate = FALSE {newest}), \
                     (SELECT CASE WHEN s.credential_key_is_candidate THEN s.credential_key END \
                         FROM {SESSIONS} s WHERE {same_repo} AND {accepted} {newest}), \
                     (SELECT s.scope_json FROM {SESSIONS} s WHERE {same_repo} \
                         AND {accepted} {newest}) \
                 FROM (SELECT DISTINCT s.tenant_id, s.repo_full_name FROM {SESSIONS} s \
                     WHERE {accepted}) r"
            ))
            .await?;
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
