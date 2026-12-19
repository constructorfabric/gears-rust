//! D-570 on `SQLite`: 000025 adds the trial's two columns and their CHECK, keeps every stored
//! revision without a trial, replays without effect, and its down restores the table's text.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use super::Migration;
use crate::infra::storage::migrations::Migrator;
use sea_orm::{ConnectionTrait, Database, DatabaseConnection, DbBackend, DbErr, Statement};
use sea_orm_migration::{MigrationTrait, MigratorTrait, SchemaManager};

async fn exec(db: &DatabaseConnection, sql: &str) -> Result<(), DbErr> {
    db.execute_raw(Statement::from_string(DbBackend::Sqlite, sql.to_owned()))
        .await
        .map(|_| ())
}
async fn texts(db: &DatabaseConnection, sql: &str) -> Vec<String> {
    db.query_all_raw(Statement::from_string(DbBackend::Sqlite, sql.to_owned()))
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get("", "v").unwrap())
        .collect()
}
async fn ddl(db: &DatabaseConnection) -> Vec<String> {
    texts(
        db,
        "SELECT sql AS v FROM sqlite_master WHERE tbl_name = 'pricing_plan_revision' \
         AND sql IS NOT NULL ORDER BY name",
    )
    .await
}
async fn trials(db: &DatabaseConnection) -> Vec<String> {
    texts(
        db,
        "SELECT id || ':' || coalesce(trial_unit, '-') || ':' || coalesce(trial_count, '-') AS v \
         FROM pricing_plan_revision ORDER BY id",
    )
    .await
}

/// The chain before 000025 with one stored revision.
async fn before() -> DatabaseConnection {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    let manager = SchemaManager::new(&db);
    for step in Migrator::migrations() {
        if step.name() == "m20261219_000025_plan_trial" {
            break;
        }
        step.up(&manager).await.unwrap();
    }
    exec(&db, "PRAGMA foreign_keys = OFF").await.unwrap();
    exec(
        &db,
        "INSERT INTO pricing_plan_revision (id, tenant_id, plan_id, rev_no, book_id, state, \
         created_by, created_at, updated_at) VALUES ('r1', 't', 'p', 1, 'b', 'published', 'a', \
         '2026-01-01', '2026-01-01')",
    )
    .await
    .unwrap();
    db
}

#[tokio::test]
async fn it_adds_the_columns_replays_and_reverses() {
    let db = before().await;
    let manager = SchemaManager::new(&db);
    let old = ddl(&db).await;
    Migration.up(&manager).await.unwrap();
    let new = ddl(&db).await;
    assert_ne!(new, old);
    assert_eq!(trials(&db).await, ["r1:-:-"], "a stored revision has none");
    Migration.up(&manager).await.unwrap();
    assert_eq!(ddl(&db).await, new, "a replay changes nothing");
    exec(
        &db,
        "UPDATE pricing_plan_revision SET trial_unit = 'day', trial_count = 14",
    )
    .await
    .unwrap();
    Migration.down(&manager).await.unwrap();
    assert_eq!(ddl(&db).await, old);
    Migration.down(&manager).await.unwrap();
    assert_eq!(ddl(&db).await, old);
    assert_eq!(
        texts(&db, "SELECT id AS v FROM pricing_plan_revision").await,
        ["r1"],
        "the revision stays"
    );
    Migration.up(&manager).await.unwrap();
    assert_eq!(ddl(&db).await, new);
}

#[tokio::test]
async fn the_check_holds_the_pair_and_its_bounds() {
    let db = before().await;
    Migration.up(&SchemaManager::new(&db)).await.unwrap();
    let set = |unit: &str, count: &str| {
        format!("UPDATE pricing_plan_revision SET trial_unit = {unit}, trial_count = {count}")
    };
    for (unit, count) in [
        ("'day'", "1"),
        ("'day'", "365"),
        ("'hour'", "1"),
        ("'hour'", "72"),
        ("NULL", "NULL"),
    ] {
        exec(&db, &set(unit, count)).await.unwrap();
    }
    for (unit, count) in [
        ("'day'", "0"),
        ("'day'", "366"),
        ("'hour'", "73"),
        ("'hour'", "-1"),
        ("'month'", "1"),
        ("'day'", "NULL"),
        ("NULL", "14"),
    ] {
        assert!(
            exec(&db, &set(unit, count)).await.is_err(),
            "{unit} {count}"
        );
    }
}
