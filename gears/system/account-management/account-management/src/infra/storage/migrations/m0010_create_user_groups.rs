//! Migration `m0010`: the tables of tenant-owned user groups.
//!
//! `user_groups` holds the groups:
//!
//! * The key is `(tenant_id, id)`, and `id` alone is unique as well.
//! * `tenant_id` references `tenants(id)` without a cascade: a tenant that
//!   still has a group cannot lose its row.
//! * `(tenant_id, name_key)` is unique. AM computes `name_key` from the name,
//!   so that names which differ only in case collide on both databases.
//! * The index on `(tenant_id, name, id)` serves the list ordered by name.
//!
//! `user_group_write_state` holds one row per tenant. A transaction that
//! changes the groups of a tenant updates this row first, which makes the
//! writers of the tenant take turns. It references `tenants(id)` with
//! `ON DELETE CASCADE` on Postgres only, like `pending_user_deprovisions`, so
//! the tenant hard-delete also removes the row explicitly.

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

        let statements: Vec<&str> = match backend {
            sea_orm::DatabaseBackend::Postgres => vec![
                r"
CREATE TABLE IF NOT EXISTS user_groups (
    tenant_id UUID NOT NULL,
    id UUID NOT NULL,
    name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 255),
    name_key TEXT NOT NULL,
    state SMALLINT NOT NULL CHECK (state IN (0, 1)),
    version BIGINT NOT NULL CHECK (version >= 1),
    membership_revision BIGINT NOT NULL CHECK (membership_revision >= 0),
    created_at TIMESTAMP WITH TIME ZONE NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TIMESTAMP WITH TIME ZONE NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (tenant_id, id),
    CONSTRAINT ux_user_groups_id UNIQUE (id),
    CONSTRAINT fk_user_groups_tenant
        FOREIGN KEY (tenant_id) REFERENCES tenants(id)
);
                ",
                "CREATE UNIQUE INDEX IF NOT EXISTS ux_user_groups_name_key ON user_groups (tenant_id, name_key);",
                "CREATE INDEX IF NOT EXISTS idx_user_groups_name ON user_groups (tenant_id, name, id);",
                r"
CREATE TABLE IF NOT EXISTS user_group_write_state (
    tenant_id UUID PRIMARY KEY,
    revision BIGINT NOT NULL,
    CONSTRAINT fk_user_group_write_state_tenant
        FOREIGN KEY (tenant_id) REFERENCES tenants(id)
        ON UPDATE CASCADE ON DELETE CASCADE
);
                ",
            ],
            sea_orm::DatabaseBackend::Sqlite => vec![
                // SQLite has no native UUID or TIMESTAMPTZ types; sea_orm
                // serialises both to TEXT.
                r"
CREATE TABLE IF NOT EXISTS user_groups (
    tenant_id TEXT NOT NULL,
    id TEXT NOT NULL,
    name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 255),
    name_key TEXT NOT NULL,
    state SMALLINT NOT NULL CHECK (state IN (0, 1)),
    version BIGINT NOT NULL CHECK (version >= 1),
    membership_revision BIGINT NOT NULL CHECK (membership_revision >= 0),
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (tenant_id, id),
    CONSTRAINT ux_user_groups_id UNIQUE (id),
    FOREIGN KEY (tenant_id) REFERENCES tenants(id)
);
                ",
                "CREATE UNIQUE INDEX IF NOT EXISTS ux_user_groups_name_key ON user_groups (tenant_id, name_key);",
                "CREATE INDEX IF NOT EXISTS idx_user_groups_name ON user_groups (tenant_id, name, id);",
                r"
CREATE TABLE IF NOT EXISTS user_group_write_state (
    tenant_id TEXT PRIMARY KEY NOT NULL,
    revision BIGINT NOT NULL
);
                ",
            ],
            _ => {
                return Err(DbErr::Custom(MYSQL_NOT_SUPPORTED.to_owned()));
            }
        };

        for sql in statements {
            conn.execute_unprepared(sql).await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let backend = manager.get_database_backend();
        if matches!(backend, sea_orm::DatabaseBackend::MySql) {
            return Err(DbErr::Custom(MYSQL_NOT_SUPPORTED.to_owned()));
        }
        let conn = manager.get_connection();
        conn.execute_unprepared("DROP TABLE IF EXISTS user_group_write_state;")
            .await?;
        conn.execute_unprepared("DROP TABLE IF EXISTS user_groups;")
            .await?;
        Ok(())
    }
}
