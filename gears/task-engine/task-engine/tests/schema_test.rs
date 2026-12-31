//! The schema on `SQLite`. The same checks run on `PostgreSQL` and `MySQL` in
//! `db_backends_test.rs` (feature `integration`, Docker required).
#![allow(clippy::expect_used, clippy::unwrap_used, reason = "test code")]

mod common;

use sea_orm::Database;
use toolkit_db::{ConnectOpts, connect_db};

#[tokio::test]
async fn the_schema_works_on_sqlite() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("te.db").display());
    let db = connect_db(&url, ConnectOpts::default())
        .await
        .expect("the toolkit connects");
    let conn = Database::connect(&url).await.expect("a plain connection");
    common::check_schema(&db, &conn).await;
    common::check_task_store(&db).await;
}
