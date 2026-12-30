//! The schema, the stores and the publishing of task events on `PostgreSQL`
//! and `MySQL`, through `testcontainers`.
//!
//! ```text
//! cargo test -p cf-gears-task-engine --features integration --test db_backends_test
//! ```
//!
//! Docker is required. Without it a test skips, unless
//! `TASK_ENGINE_REQUIRE_DOCKER=1` turns the skip into a failure.
#![cfg(feature = "integration")]
#![allow(clippy::expect_used, clippy::unwrap_used, reason = "test code")]

mod common;

use sea_orm::Database;
use testcontainers::ImageExt;
use testcontainers::runners::AsyncRunner;
use toolkit_db::{ConnectOpts, connect_db};

fn skip(backend: &str, why: &str) {
    let required =
        std::env::var_os("TASK_ENGINE_REQUIRE_DOCKER").is_some_and(|v| v != "0" && !v.is_empty());
    assert!(!required, "{backend}: {why}");
    eprintln!("skipping -- {backend}: {why}");
}

async fn check(url: &str) {
    let opts = ConnectOpts {
        max_conns: Some(5),
        min_conns: Some(1),
        ..Default::default()
    };
    let db = connect_db(url, opts).await.expect("the toolkit connects");
    let conn = Database::connect(url).await.expect("a plain connection");
    common::check_schema(&db, &conn).await;
    common::check_task_store(&db).await;
    common::publishing::check_publishing(&db, &conn).await;
}

#[tokio::test]
async fn the_schema_works_on_postgresql() {
    let request = test_containers::postgres()
        .with_env_var("POSTGRES_PASSWORD", "pass")
        .with_env_var("POSTGRES_USER", "user")
        .with_env_var("POSTGRES_DB", "tasks");
    let container = match request.start().await {
        Ok(container) => container,
        Err(e) => return skip("PostgreSQL", &format!("the container did not start ({e})")),
    };
    let port = container.get_host_port_ipv4(5432).await.expect("the port");
    check(&format!("postgres://user:pass@127.0.0.1:{port}/tasks")).await;
}

#[tokio::test]
async fn the_schema_works_on_mysql() {
    let container = match test_containers::mysql().start().await {
        Ok(container) => container,
        Err(e) => return skip("MySQL", &format!("the container did not start ({e})")),
    };
    let port = container.get_host_port_ipv4(3306).await.expect("the port");
    check(&format!("mysql://root@127.0.0.1:{port}/test")).await;
}
