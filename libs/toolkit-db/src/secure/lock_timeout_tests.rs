//! [`DbTx::set_lock_timeout`] on each engine. The tests live in the crate because
//! they read settings of a connection in the `Db`'s own pool.
//!
//! [`DbTx::set_lock_timeout`]: super::DbTx::set_lock_timeout
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed database setup or assertion is a test failure"
)]

use std::time::Duration;

use sea_orm::{ConnectionTrait, DbErr, Statement, TryGetable};

use crate::{ConnectOpts, Db, DbError, connect_db};

const LIMIT: Duration = Duration::from_millis(300);

/// A database whose transactions get the same connection one after the other.
async fn with_one_connection(dsn: &str) -> Db {
    let opts = ConnectOpts {
        max_conns: Some(1),
        ..ConnectOpts::default()
    };
    connect_db(dsn, opts).await.unwrap()
}

/// The only column of the only row.
async fn value<T: TryGetable>(conn: &impl ConnectionTrait, sql: &str) -> T {
    let row = conn.query_one_raw(Statement::from_string(conn.get_database_backend(), sql));
    row.await.unwrap().unwrap().try_get_by_index(0).unwrap()
}

#[cfg(all(feature = "pg", feature = "integration"))]
mod postgres {
    use sea_orm::{RuntimeErr, SqlxError};
    use testcontainers::{ImageExt, runners::AsyncRunner};

    use super::*;

    const SHOW: &str = "SHOW lock_timeout";

    /// Runs `test` with the address of a new server.
    async fn with_server<T>(test: impl AsyncFnOnce(&str) -> T) -> T {
        let server = test_containers::postgres()
            .with_env_var("POSTGRES_PASSWORD", "pass")
            .with_env_var("POSTGRES_USER", "user")
            .with_env_var("POSTGRES_DB", "app")
            .start()
            .await
            .expect("start pinned PostgreSQL");
        let host = server.get_host().await.unwrap();
        let port = server.get_host_port_ipv4(5432).await.unwrap();
        test(&format!("postgres://user:pass@{host}:{port}/app")).await
    }

    /// What `sql` says in a transaction with this limit.
    async fn limited(db: &Db, limit: Duration, sql: &'static str) -> String {
        let shown = db.transaction_ref(|tx| {
            Box::pin(async move {
                tx.set_lock_timeout(limit).await?;
                Ok(value(tx.tx, sql).await)
            })
        });
        shown.await.unwrap()
    }

    fn sqlstate(err: &DbError) -> Option<String> {
        let DbError::Sea(DbErr::Exec(RuntimeErr::SqlxError(err))) = err else {
            return None;
        };
        match &**err {
            SqlxError::Database(err) => err.code().map(Into::into),
            _ => None,
        }
    }

    #[tokio::test]
    async fn a_statement_stops_waiting_for_a_lock_after_the_limit() {
        with_server(async |dsn| {
            let holder = with_one_connection(dsn).await;
            let setup = "CREATE TABLE t (x int); INSERT INTO t VALUES (1)";
            let setup = holder.sea_internal().execute_unprepared(setup).await;
            setup.unwrap();
            let waiter = with_one_connection(dsn).await;
            let update = "UPDATE t SET x = x + 1";

            let outcome = holder.transaction_ref(|tx| {
                Box::pin(async move {
                    tx.tx.execute_unprepared(update).await?;
                    let begin = std::time::Instant::now();
                    let blocked = waiter.transaction_ref(|tx| {
                        Box::pin(async move {
                            tx.set_lock_timeout(LIMIT).await?;
                            tx.tx.execute_unprepared(update).await?;
                            Ok(())
                        })
                    });
                    let blocked = tokio::time::timeout(Duration::from_secs(20), blocked).await;
                    Ok((blocked, begin.elapsed()))
                })
            });

            let (blocked, elapsed) = outcome.await.unwrap();
            let err = blocked
                .expect("the wait ends")
                .expect_err("the row is locked");
            assert_eq!(sqlstate(&err).as_deref(), Some("55P03"), "{err:?}");
            assert!(elapsed >= LIMIT, "{elapsed:?}");
        })
        .await;
    }

    #[tokio::test]
    async fn the_next_transaction_of_the_connection_has_no_limit() {
        with_server(async |dsn| {
            let db = with_one_connection(dsn).await;
            let pid = "SELECT pg_backend_pid()::text";
            let connection: String = value(&db.sea_internal(), pid).await;

            assert_eq!(limited(&db, LIMIT, SHOW).await, "300ms");
            let after_a_commit: String = value(&db.sea_internal(), SHOW).await;
            let rolled_back = db.transaction_ref(|tx| {
                Box::pin(async move {
                    tx.set_lock_timeout(LIMIT).await?;
                    Err::<(), _>(DbError::InvalidParameter("roll back".to_owned()))
                })
            });
            rolled_back.await.unwrap_err();
            let next = db.transaction_ref(|tx| Box::pin(async { Ok(value(tx.tx, SHOW).await) }));
            let after_a_rollback: String = next.await.unwrap();

            assert_eq!([after_a_commit, after_a_rollback], ["0", "0"]);
            assert_eq!(value::<String>(&db.sea_internal(), pid).await, connection);
        })
        .await;
    }

    /// Zero would mean "no limit" to the server.
    #[tokio::test]
    async fn every_limit_is_one_the_server_takes() {
        with_server(async |dsn| {
            let db = with_one_connection(dsn).await;
            // As a number: `SHOW` picks the largest unit that fits.
            let millis = "SELECT setting FROM pg_settings WHERE name = 'lock_timeout'";
            for (limit, expected) in [
                (Duration::ZERO, "1"),
                (Duration::from_nanos(1), "1"),
                (Duration::from_micros(1_500), "2"),
                (Duration::from_secs(10), "10000"),
                (Duration::MAX, "2147483647"),
            ] {
                assert_eq!(limited(&db, limit, millis).await, expected, "{limit:?}");
            }
        })
        .await;
    }
}

/// The busy timeout applies there, and stays as it is.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn on_sqlite_nothing_happens() {
    let db = with_one_connection("sqlite::memory:").await;
    let busy_timeout = "PRAGMA busy_timeout";
    let before: i64 = value(&db.sea_internal(), busy_timeout).await;

    let inside = db.transaction_ref(|tx| {
        Box::pin(async move {
            tx.set_lock_timeout(LIMIT).await?;
            Ok(value(tx.tx, busy_timeout).await)
        })
    });

    let inside: i64 = inside.await.unwrap();
    assert_eq!(
        [inside, value(&db.sea_internal(), busy_timeout).await],
        [before; 2]
    );
}

/// The limit of the session would stay for the next user of the connection.
#[cfg(all(feature = "mysql", feature = "integration"))]
#[tokio::test]
async fn on_mysql_the_limit_is_refused_and_the_transaction_goes_on() {
    use testcontainers::{ImageExt, runners::AsyncRunner};

    let server = test_containers::mysql()
        .with_env_var("MYSQL_ROOT_PASSWORD", "root")
        .with_env_var("MYSQL_DATABASE", "app")
        .start()
        .await
        .expect("start pinned MySQL");
    let host = server.get_host().await.unwrap();
    let port = server.get_host_port_ipv4(3306).await.unwrap();
    let db = with_one_connection(&format!("mysql://root:root@{host}:{port}/app")).await;
    let limit = "SELECT CAST(@@SESSION.innodb_lock_wait_timeout AS SIGNED)";
    let before: i64 = value(&db.sea_internal(), limit).await;

    let inside = db.transaction_ref(|tx| {
        Box::pin(async move {
            let refused = tx.set_lock_timeout(LIMIT).await;
            Ok((refused, value(tx.tx, limit).await))
        })
    });

    let (refused, inside): (_, i64) = inside.await.unwrap();
    assert!(
        matches!(
            refused,
            Err(DbError::Sea(DbErr::BackendNotSupported { .. }))
        ),
        "{refused:?}"
    );
    assert_eq!(
        [inside, value(&db.sea_internal(), limit).await],
        [before; 2]
    );
}
