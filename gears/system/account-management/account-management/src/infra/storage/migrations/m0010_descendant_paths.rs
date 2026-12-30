//! One absolute pre-order key per tenant, including provisioning rows.
//! The index uses a bounded expression so long paths fit PostgreSQL B-trees.
//! The full path breaks ties beyond the indexed prefix. UUIDs retain their
//! hyphens. Every segment starts with a slash, including the root.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::ConnectionTrait;

// SQLite can store UUIDs as 16-byte blobs or text. Format both the same
// way as PostgreSQL's native UUID output and Rust's UUID Display.
fn sqlite_uuid(column: &str) -> String {
    let digits =
        format!("CASE WHEN typeof({column}) = 'blob' THEN hex({column}) ELSE {column} END");
    format!(
        "CASE WHEN typeof({column}) = 'text' AND length({column}) = 36 THEN lower({column})
              ELSE lower(substr({digits}, 1, 8) || '-' || substr({digits}, 9, 4) || '-' ||
                         substr({digits}, 13, 4) || '-' || substr({digits}, 17, 4) || '-' ||
                         substr({digits}, 21)) END"
    )
}

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    // Roll back the ALTER as well as the backfill on SQLite so a repaired
    // hierarchy can be migrated again through SeaORM's direct migrator.
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        let backend = manager.get_database_backend();
        let (collation, segment) = match backend {
            sea_orm::DatabaseBackend::Postgres => (r#""C""#, "t.id::text".to_owned()),
            sea_orm::DatabaseBackend::Sqlite => ("BINARY", sqlite_uuid("t.id")),
            _ => {
                return Err(DbErr::Custom(
                    "unsupported account-management database".into(),
                ));
            }
        };
        conn.execute_unprepared(&format!(
            "ALTER TABLE tenants ADD COLUMN path TEXT COLLATE {collation} NOT NULL DEFAULT ''"
        ))
        .await?;

        // Each tenant has a single parent. Cycles and orphans cannot be
        // reached from a root. Neither depth nor closure is needed here.
        conn.execute_unprepared(&format!(
            "WITH RECURSIVE paths(id, route) AS (
                SELECT t.id, '/' || {segment} FROM tenants t WHERE t.parent_id IS NULL
                UNION ALL
                SELECT t.id, p.route || '/' || {segment}
                FROM paths p JOIN tenants t ON t.parent_id = p.id
             )
             UPDATE tenants AS t SET path = p.route FROM paths p WHERE t.id = p.id"
        ))
        .await?;
        let count = sea_orm::Statement::from_string(
            backend,
            "SELECT count(*) AS missing FROM tenants WHERE path = '' OR length(path) % 37 <> 0",
        );
        let missing: i64 = conn
            .query_one_raw(count)
            .await?
            .ok_or_else(|| DbErr::Custom("missing path backfill count".into()))?
            .try_get("", "missing")?;
        if missing != 0 {
            return Err(DbErr::Custom(format!(
                "cannot backfill {missing} tenant paths. Check for orphans, cycles or invalid UUIDs"
            )));
        }

        // Require a path ending in the tenant ID. SQLite cannot add a CHECK
        // constraint to an existing column without rebuilding the table.
        if backend == sea_orm::DatabaseBackend::Postgres {
            conn.execute_unprepared(
                "ALTER TABLE tenants ADD CONSTRAINT ck_tenants__path CHECK (
                    length(path) % 37 = 0 AND left(path, 1) = '/'
                    AND right(path, 37) = ('/' || id::text)
                 )",
            )
            .await?;
        } else {
            for (event, name) in [("INSERT", "insert"), ("UPDATE OF path, id", "update")] {
                let id = sqlite_uuid("NEW.id");
                conn.execute_unprepared(&format!(
                    "CREATE TRIGGER trg_tenants__path_{name} BEFORE {event} ON tenants
                     WHEN length(NEW.path) % 37 <> 0 OR substr(NEW.path, 1, 1) <> '/'
                       OR substr(NEW.path, -37) <> ('/' || {id})
                     BEGIN SELECT RAISE(ABORT, 'invalid tenant path'); END"
                ))
                .await?;
            }
        }
        conn.execute_unprepared(
            "CREATE INDEX idx_tenants__path ON tenants (substr(path, 1, 2368))",
        )
        .await?;
        if backend == sea_orm::DatabaseBackend::Postgres {
            // The planner needs cardinalities on both sides of the
            // membership probe, especially after loading an existing tree.
            conn.execute_unprepared("ANALYZE tenants").await?;
            conn.execute_unprepared("ANALYZE tenant_closure").await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        if manager.get_database_backend() == sea_orm::DatabaseBackend::Sqlite {
            for name in ["insert", "update"] {
                conn.execute_unprepared(&format!(
                    "DROP TRIGGER IF EXISTS trg_tenants__path_{name}"
                ))
                .await?;
            }
        }
        conn.execute_unprepared("DROP INDEX IF EXISTS idx_tenants__path")
            .await?;
        conn.execute_unprepared("ALTER TABLE tenants DROP COLUMN path")
            .await?;
        Ok(())
    }
}
