use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::ConnectionTrait;

use super::run_schema;

#[derive(DeriveMigrationName)]
pub struct Migration;

const SESSIONS: &str = "gm_sync_sessions";
const RUN_STATUS: &str = "gm_repo_sync_status";
const SESSIONS_BY_REPO: &str = "idx_gm_sync_sessions_tenant_repo_created";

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
    PRIMARY KEY (tenant_id, repo_full_name)
);
CREATE INDEX IF NOT EXISTS idx_gm_repo_sync_status_tenant_status
    ON gm_repo_sync_status (tenant_id, status);
";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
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
        manager
            .get_connection()
            .execute_unprepared(&format!("DROP TABLE IF EXISTS {RUN_STATUS}"))
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        run_schema(manager, POSTGRES, MYSQL, SQLITE).await?;
        let same_repo = "s.tenant_id = r.tenant_id AND s.repo_full_name = r.repo_full_name";
        let accepted = "(s.status <> 'failed' OR s.started_at IS NOT NULL)";
        let newest = "ORDER BY s.created_at DESC, s.id DESC LIMIT 1";
        manager
            .get_connection()
            .execute_unprepared(&format!(
                "INSERT INTO {RUN_STATUS} (tenant_id, repo_full_name, repo_id, status, \
                     last_session_id, last_synced_at, credential_key, credential_key_pending) \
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
                         FROM {SESSIONS} s WHERE {same_repo} AND {accepted} {newest}) \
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
        Ok(())
    }
}
