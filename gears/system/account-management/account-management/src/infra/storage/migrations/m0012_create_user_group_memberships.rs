//! Migration `m0012`: who belongs to a user group, who was removed from one a
//! short time ago, and whether roles can be assigned to groups.
//!
//! `user_group_memberships` holds one row per link between a user and a group:
//!
//! * The key is `(tenant_id, group_id, user_id)`, so a user is in a group once.
//! * It references `user_groups(tenant_id, id)`, so a link and its group are in
//!   the same tenant. There is no cascade: whoever deletes a group deletes its
//!   links first and on purpose.
//! * The user lives in the `IdP`. The row holds the id and nothing else.
//! * The index on `(user_id, tenant_id, group_id)` serves the groups of a user.
//!
//! `user_group_removals` holds the last removal of a user from a group, also when
//! there was no link. An addition that was checked before it must not commit:
//!
//! * `revision` is the `user_group_write_state.revision` of the removal. It
//!   orders the removal and the snapshot of an addition.
//! * `removed_at` is the time of the database. No addition lives as long as the
//!   five minutes after which the row is removed, through the index on it.
//! * The row means nothing without its group, so here the reference has a
//!   cascade.
//!
//! `user_group_grant_mode` holds the mode that the deployment last accepted, in
//! the single row `id = 1`, or `closing` while a process switches grants off.
//! Every change adds one to `revision`. See
//! [`crate::domain::user_group::grants`].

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

        let statements = match backend {
            sea_orm::DatabaseBackend::Postgres => [
                r"
CREATE TABLE IF NOT EXISTS user_group_memberships (
    tenant_id UUID NOT NULL,
    group_id UUID NOT NULL,
    user_id UUID NOT NULL,
    PRIMARY KEY (tenant_id, group_id, user_id),
    CONSTRAINT fk_user_group_memberships_group
        FOREIGN KEY (tenant_id, group_id) REFERENCES user_groups(tenant_id, id)
);
                ",
                r"
CREATE TABLE IF NOT EXISTS user_group_removals (
    tenant_id UUID NOT NULL,
    group_id UUID NOT NULL,
    user_id UUID NOT NULL,
    revision BIGINT NOT NULL,
    removed_at TIMESTAMP WITH TIME ZONE NOT NULL,
    PRIMARY KEY (tenant_id, group_id, user_id),
    CONSTRAINT fk_user_group_removals_group
        FOREIGN KEY (tenant_id, group_id) REFERENCES user_groups(tenant_id, id)
        ON DELETE CASCADE
);
                ",
                "CREATE INDEX IF NOT EXISTS idx_user_group_removals_removed_at ON user_group_removals (removed_at);",
                r"
CREATE TABLE IF NOT EXISTS user_group_grant_mode (
    id SMALLINT PRIMARY KEY CHECK (id = 1),
    mode SMALLINT NOT NULL CHECK (mode IN (0, 1, 2)),
    revision BIGINT NOT NULL DEFAULT 1,
    updated_at TIMESTAMP WITH TIME ZONE NOT NULL DEFAULT CURRENT_TIMESTAMP
);
                ",
            ],
            sea_orm::DatabaseBackend::Sqlite => [
                // SQLite has no native UUID or TIMESTAMPTZ types; sea_orm
                // serialises both to TEXT.
                r"
CREATE TABLE IF NOT EXISTS user_group_memberships (
    tenant_id TEXT NOT NULL,
    group_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    PRIMARY KEY (tenant_id, group_id, user_id),
    FOREIGN KEY (tenant_id, group_id) REFERENCES user_groups(tenant_id, id)
);
                ",
                r"
CREATE TABLE IF NOT EXISTS user_group_removals (
    tenant_id TEXT NOT NULL,
    group_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    revision BIGINT NOT NULL,
    removed_at TEXT NOT NULL,
    PRIMARY KEY (tenant_id, group_id, user_id),
    FOREIGN KEY (tenant_id, group_id) REFERENCES user_groups(tenant_id, id)
        ON DELETE CASCADE
);
                ",
                // The times are compared as numbers, because their text can be
                // written in several ways.
                "CREATE INDEX IF NOT EXISTS idx_user_group_removals_removed_at ON user_group_removals (julianday(removed_at));",
                r"
CREATE TABLE IF NOT EXISTS user_group_grant_mode (
    id SMALLINT PRIMARY KEY NOT NULL CHECK (id = 1),
    mode SMALLINT NOT NULL CHECK (mode IN (0, 1, 2)),
    revision BIGINT NOT NULL DEFAULT 1,
    updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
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
        conn.execute_unprepared(
            "CREATE INDEX IF NOT EXISTS idx_user_group_memberships_user \
             ON user_group_memberships (user_id, tenant_id, group_id);",
        )
        .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let backend = manager.get_database_backend();
        if matches!(backend, sea_orm::DatabaseBackend::MySql) {
            return Err(DbErr::Custom(MYSQL_NOT_SUPPORTED.to_owned()));
        }
        let conn = manager.get_connection();
        conn.execute_unprepared("DROP TABLE IF EXISTS user_group_grant_mode;")
            .await?;
        conn.execute_unprepared("DROP TABLE IF EXISTS user_group_removals;")
            .await?;
        conn.execute_unprepared("DROP TABLE IF EXISTS user_group_memberships;")
            .await?;
        Ok(())
    }
}
