#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed database setup or assertion is a test failure"
)]
//! A database's server runtime parameters on a live `PostgreSQL`.
//!
//! The tests live in the crate because they read the parameters on the `Db`'s own sessions.

use std::collections::HashMap;
use std::time::Duration;

use sea_orm::{ConnectionTrait, Statement};
use testcontainers::{ContainerAsync, ImageExt, runners::AsyncRunner};
use testcontainers_modules::postgres::Postgres;
use toolkit_utils::SecretString;

use crate::options::build_db_handle;
use crate::{DbConnConfig, PoolCfg};

pub async fn start_postgres() -> (ContainerAsync<Postgres>, DbConnConfig) {
    let container = test_containers::postgres()
        .with_env_var("POSTGRES_PASSWORD", "pass")
        .with_env_var("POSTGRES_USER", "user")
        .with_env_var("POSTGRES_DB", "app")
        .start()
        .await
        .expect("start pinned PostgreSQL");
    let host = container.get_host().await.unwrap();
    let port = container.get_host_port_ipv4(5432).await.unwrap();
    let config = DbConnConfig {
        dsn: Some(SecretString::new(format!(
            "postgres://user:pass@{host}:{port}/app"
        ))),
        ..Default::default()
    };
    (container, config)
}

pub fn params(params: &[(&str, &str)]) -> HashMap<String, String> {
    params
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

/// The pool replaces its one connection on every checkout, so the second read is on a session
/// other than the first.
#[tokio::test]
async fn every_pooled_session_has_the_runtime_parameters() {
    let (_container, config) = start_postgres().await;
    let handle = build_db_handle(
        DbConnConfig {
            params: Some(params(&[
                ("lock_timeout", "7s"),
                ("search_path", "public, pg_catalog"),
                ("extra_float_digits", "0"),
            ])),
            pool: Some(PoolCfg {
                max_conns: Some(1),
                max_lifetime: Some(Duration::from_nanos(1)),
                ..Default::default()
            }),
            ..config
        },
        None,
    )
    .await
    .unwrap();

    let mut sessions = Vec::new();
    for _ in 0..2 {
        let row = handle
            .sea
            .query_one_raw(Statement::from_string(
                sea_orm::DbBackend::Postgres,
                "SELECT pg_backend_pid() AS pid, current_setting('lock_timeout') AS lock_timeout, \
                 current_setting('search_path') AS search_path, \
                 current_setting('extra_float_digits') AS extra_float_digits",
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.try_get::<String>("", "lock_timeout").unwrap(), "7s");
        assert_eq!(
            row.try_get::<String>("", "search_path").unwrap(),
            "public, pg_catalog"
        );
        assert_eq!(
            row.try_get::<String>("", "extra_float_digits").unwrap(),
            "0"
        );
        sessions.push(row.try_get::<i32>("", "pid").unwrap());
    }
    assert_ne!(sessions[0], sessions[1], "the pool kept its connection");
}

/// A refused parameter fails the connect with the server's reason, not with the pool's acquire
/// timeout.
#[tokio::test]
async fn a_refused_runtime_parameter_fails_the_connect_with_the_servers_reason() {
    let (_container, config) = start_postgres().await;
    for (name, value, reason) in [
        ("lock_timeout", "ten", "invalid value"),
        (
            "lock_timeoutt",
            "7s",
            "unrecognized configuration parameter",
        ),
        ("log_disconnections", "on", "after connection start"),
        ("transaction_isolation", "serializable", "before any query"),
        ("default_with_oids", "on", "not supported"),
    ] {
        let error = build_db_handle(
            DbConnConfig {
                params: Some(params(&[(name, value)])),
                ..config.clone()
            },
            None,
        )
        .await
        .expect_err("the server refuses the parameter")
        .to_string();
        assert!(error.contains(reason), "{error}");
    }
}

/// The driver reads the server's answers by the values it sends at login, so `params` must not
/// change them.
#[tokio::test]
async fn the_drivers_own_session_parameters_are_kept() {
    let (_container, config) = start_postgres().await;
    let handle = build_db_handle(
        DbConnConfig {
            params: Some(params(&[
                ("client_encoding", "LATIN1"),
                ("DateStyle", "German"),
                ("TimeZone", "Europe/Berlin"),
            ])),
            ..config
        },
        None,
    )
    .await
    .unwrap();

    for (name, value) in [
        ("client_encoding", "UTF8"),
        ("DateStyle", "ISO, MDY"),
        ("TimeZone", "UTC"),
    ] {
        let row = handle
            .sea
            .query_one_raw(Statement::from_string(
                sea_orm::DbBackend::Postgres,
                format!("SELECT current_setting('{name}') AS value"),
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.try_get::<String>("", "value").unwrap(), value, "{name}");
    }
}
