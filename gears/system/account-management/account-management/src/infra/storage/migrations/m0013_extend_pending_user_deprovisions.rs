//! Migration `m0013`: how far the deletion of a user has come.
//!
//! `pending_user_deprovisions` of `m0009` only says that a deletion has
//! started. The new columns are:
//!
//! * `state`: 0 the outcome at the `IdP` is not known, 1 the user is gone and
//!   the cleanup is not finished, 2 completed.
//! * `attempt_id`: the last attempt to delete the user.
//! * `actor_id`, `actor_type`, `actor_tenant_id` and `correlation_id`: who has made
//!   that attempt, and in which request. The audit names them when the sweep comes to
//!   the end of the deletion.
//! * `updated_at`: the last progress. A deletion that stands still is found by
//!   it.
//! * `confirmed_at`: when it was first known that the user is gone. The record
//!   of a completed deletion is removed some time after that.
//!
//! Every column has a default or is nullable. So a replica of the previous
//! release goes on to insert and to delete rows, and all its rows are in state
//! 0. The rows from before the migration count as changed at its time, because
//! one of them can belong to a request in progress.
//!
//! On `SQLite` a column that is added later cannot have the current time as its
//! default, so the table is built again. The migration runner puts the
//! statements of a migration into one transaction.
//!
//! The way back drops the rows of completed deletions. The previous release
//! would take them for unfinished ones.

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
        let statements: &[&str] = match manager.get_database_backend() {
            sea_orm::DatabaseBackend::Postgres => &[r"
ALTER TABLE pending_user_deprovisions
    ADD COLUMN IF NOT EXISTS state SMALLINT NOT NULL DEFAULT 0
        CONSTRAINT ck_pending_user_deprovisions_state CHECK (state IN (0, 1, 2)),
    ADD COLUMN IF NOT EXISTS attempt_id UUID NULL,
    ADD COLUMN IF NOT EXISTS actor_id UUID NULL,
    ADD COLUMN IF NOT EXISTS actor_type TEXT NULL,
    ADD COLUMN IF NOT EXISTS actor_tenant_id UUID NULL
        CONSTRAINT ck_pending_user_deprovisions_actor
            CHECK ((actor_id IS NULL) = (actor_tenant_id IS NULL)),
    ADD COLUMN IF NOT EXISTS correlation_id TEXT NULL,
    ADD COLUMN IF NOT EXISTS updated_at TIMESTAMP WITH TIME ZONE NOT NULL
        DEFAULT CURRENT_TIMESTAMP,
    ADD COLUMN IF NOT EXISTS confirmed_at TIMESTAMP WITH TIME ZONE NULL
        CONSTRAINT ck_pending_user_deprovisions_confirmed_at
            CHECK (state = 0 OR confirmed_at IS NOT NULL);
            "],
            sea_orm::DatabaseBackend::Sqlite => &[
                r"
CREATE TABLE pending_user_deprovisions_new (
    tenant_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    state SMALLINT NOT NULL DEFAULT 0 CHECK (state IN (0, 1, 2)),
    attempt_id TEXT NULL,
    actor_id TEXT NULL,
    actor_type TEXT NULL,
    actor_tenant_id TEXT NULL,
    correlation_id TEXT NULL,
    updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    confirmed_at TEXT NULL,
    PRIMARY KEY (tenant_id, user_id),
    CHECK (state = 0 OR confirmed_at IS NOT NULL),
    CHECK ((actor_id IS NULL) = (actor_tenant_id IS NULL))
);
                ",
                "INSERT INTO pending_user_deprovisions_new (tenant_id, user_id, created_at) \
                 SELECT tenant_id, user_id, created_at FROM pending_user_deprovisions;",
                "DROP TABLE pending_user_deprovisions;",
                "ALTER TABLE pending_user_deprovisions_new RENAME TO pending_user_deprovisions;",
            ],
            _ => return Err(DbErr::Custom(MYSQL_NOT_SUPPORTED.to_owned())),
        };
        run(manager, statements).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let statements: &[&str] = match manager.get_database_backend() {
            sea_orm::DatabaseBackend::Postgres => &[
                "DELETE FROM pending_user_deprovisions WHERE state = 2;",
                // The checks go with their columns.
                "ALTER TABLE pending_user_deprovisions \
                 DROP COLUMN IF EXISTS confirmed_at, \
                 DROP COLUMN IF EXISTS updated_at, \
                 DROP COLUMN IF EXISTS correlation_id, \
                 DROP COLUMN IF EXISTS actor_tenant_id, \
                 DROP COLUMN IF EXISTS actor_type, \
                 DROP COLUMN IF EXISTS actor_id, \
                 DROP COLUMN IF EXISTS attempt_id, \
                 DROP COLUMN IF EXISTS state;",
            ],
            sea_orm::DatabaseBackend::Sqlite => &[
                r"
CREATE TABLE pending_user_deprovisions_old (
    tenant_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (tenant_id, user_id)
);
                ",
                "INSERT INTO pending_user_deprovisions_old (tenant_id, user_id, created_at) \
                 SELECT tenant_id, user_id, created_at FROM pending_user_deprovisions \
                 WHERE state <> 2;",
                "DROP TABLE pending_user_deprovisions;",
                "ALTER TABLE pending_user_deprovisions_old RENAME TO pending_user_deprovisions;",
            ],
            _ => return Err(DbErr::Custom(MYSQL_NOT_SUPPORTED.to_owned())),
        };
        run(manager, statements).await
    }
}

async fn run(manager: &SchemaManager<'_>, statements: &[&str]) -> Result<(), DbErr> {
    for statement in statements {
        manager
            .get_connection()
            .execute_unprepared(statement)
            .await?;
    }
    Ok(())
}
