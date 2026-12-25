//! Migration `m0011`: `user_group_operations`, the requests that AM must
//! remember after it has answered them.
//!
//! * A row with a `replay_key` holds the answer to a request with an
//!   `Idempotency-Key`. One caller can use a key once per tenant, method and
//!   path, which the partial unique index enforces. A caller is a subject and
//!   its home tenant. `payload_hash` tells a repeated request from a reused
//!   key.
//! * `group_id` is the group that the operation is about. The scope of a
//!   caller can be checked against it after the group is gone, so it does not
//!   reference `user_groups`.
//! * `state`, `outcome` and `monitor_id` belong to the deletion of a group,
//!   which can outlast its request. Until then every row is completed.
//! * `expires_at` is the time from which a row no longer counts. An
//!   unfinished row has none, so the sweep can never remove it.
//!
//! The table references `tenants(id)` with `ON DELETE CASCADE` on Postgres
//! only, like `user_group_write_state`, so the tenant hard-delete also removes
//! the rows explicitly.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::ConnectionTrait;

const MYSQL_NOT_SUPPORTED: &str = "account-management migrations: MySQL is not supported \
    (this migration set targets PostgreSQL/SQLite); add a dedicated MySQL migration set \
    before running against MySQL";

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let backend = manager.get_database_backend();
        let conn = manager.get_connection();

        let table = match backend {
            sea_orm::DatabaseBackend::Postgres => {
                r"
CREATE TABLE IF NOT EXISTS user_group_operations (
    operation_id UUID PRIMARY KEY,
    tenant_id UUID NOT NULL,
    group_id UUID,
    target_path TEXT NOT NULL,
    actor_id UUID NOT NULL,
    actor_type TEXT,
    actor_tenant_id UUID NOT NULL,
    method TEXT NOT NULL,
    replay_key TEXT CHECK (length(replay_key) BETWEEN 1 AND 255),
    payload_hash BYTEA CHECK (length(payload_hash) = 32),
    state SMALLINT NOT NULL CHECK (state IN (0, 1)),
    outcome SMALLINT,
    response JSONB,
    monitor_id UUID,
    created_at TIMESTAMP WITH TIME ZONE NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TIMESTAMP WITH TIME ZONE NOT NULL DEFAULT CURRENT_TIMESTAMP,
    expires_at TIMESTAMP WITH TIME ZONE,
    CONSTRAINT ck_user_group_operations_key_hash
        CHECK ((replay_key IS NULL) = (payload_hash IS NULL)),
    CONSTRAINT ck_user_group_operations_unfinished
        CHECK (state = 1 OR expires_at IS NULL),
    CONSTRAINT fk_user_group_operations_tenant
        FOREIGN KEY (tenant_id) REFERENCES tenants(id)
        ON UPDATE CASCADE ON DELETE CASCADE
);
                "
            }
            sea_orm::DatabaseBackend::Sqlite => {
                // SQLite has no native UUID or TIMESTAMPTZ types; sea_orm
                // serialises both to TEXT.
                r"
CREATE TABLE IF NOT EXISTS user_group_operations (
    operation_id TEXT PRIMARY KEY NOT NULL,
    tenant_id TEXT NOT NULL,
    group_id TEXT,
    target_path TEXT NOT NULL,
    actor_id TEXT NOT NULL,
    actor_type TEXT,
    actor_tenant_id TEXT NOT NULL,
    method TEXT NOT NULL,
    replay_key TEXT CHECK (length(replay_key) BETWEEN 1 AND 255),
    payload_hash BLOB CHECK (length(payload_hash) = 32),
    state SMALLINT NOT NULL CHECK (state IN (0, 1)),
    outcome SMALLINT,
    response TEXT,
    monitor_id TEXT,
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    expires_at TEXT,
    CHECK ((replay_key IS NULL) = (payload_hash IS NULL)),
    CHECK (state = 1 OR expires_at IS NULL)
);
                "
            }
            _ => {
                return Err(DbErr::Custom(MYSQL_NOT_SUPPORTED.to_owned()));
            }
        };

        for sql in [
            table,
            "CREATE UNIQUE INDEX IF NOT EXISTS ux_user_group_operations_replay \
             ON user_group_operations \
             (tenant_id, actor_id, actor_tenant_id, method, target_path, replay_key) \
             WHERE replay_key IS NOT NULL;",
            "CREATE INDEX IF NOT EXISTS idx_user_group_operations_expires_at \
             ON user_group_operations (expires_at);",
        ] {
            conn.execute_unprepared(sql).await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let backend = manager.get_database_backend();
        if matches!(backend, sea_orm::DatabaseBackend::MySql) {
            return Err(DbErr::Custom(MYSQL_NOT_SUPPORTED.to_owned()));
        }
        manager
            .get_connection()
            .execute_unprepared("DROP TABLE IF EXISTS user_group_operations;")
            .await?;
        Ok(())
    }
}
