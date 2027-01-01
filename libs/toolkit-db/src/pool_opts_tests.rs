use super::ApplyPoolOpts;
use crate::ConnectOpts;
use crate::config::PoolCfg;

/// Every driver, by both ways to build a pool: what `ConnectOpts` says reaches the pool, and a
/// configuration that says nothing means the same as the default of `ConnectOpts`.
macro_rules! the_choice_reaches_the_pool {
    ($name:ident, $options:ty, $from_config:ident) => {
        #[test]
        fn $name() {
            for (asked, tests_every_use) in
                [(None, false), (Some(false), false), (Some(true), true)]
            {
                let config = PoolCfg {
                    test_before_acquire: asked,
                    ..PoolCfg::default()
                };
                let pool = config.$from_config(<$options>::new());
                assert_eq!(
                    pool.get_test_before_acquire(),
                    tests_every_use,
                    "PoolCfg {asked:?}"
                );
                let opts = ConnectOpts {
                    test_before_acquire: asked
                        .unwrap_or(ConnectOpts::default().test_before_acquire),
                    ..ConnectOpts::default()
                };
                let pool = <$options>::new().apply(&opts);
                assert_eq!(
                    pool.get_test_before_acquire(),
                    tests_every_use,
                    "ConnectOpts {asked:?}"
                );
            }
        }
    };
}

#[cfg(feature = "pg")]
the_choice_reaches_the_pool!(postgres_pool, sqlx::postgres::PgPoolOptions, apply_pg);
#[cfg(feature = "mysql")]
the_choice_reaches_the_pool!(mysql_pool, sqlx::mysql::MySqlPoolOptions, apply_mysql);
#[cfg(feature = "sqlite")]
the_choice_reaches_the_pool!(sqlite_pool, sqlx::sqlite::SqlitePoolOptions, apply_sqlite);

/// The only connection of an in-memory database is never tested, whatever the configuration asks for:
/// the test waits for the connection, and a caller that is cancelled there drops it, and the database
/// with it. So the first poll after a pause already gets the connection, and the data stays.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_cancelled_use_after_a_pause_keeps_an_in_memory_database() {
    let mut pools = Vec::new();
    for test_before_acquire in [None, Some(false), Some(true)] {
        let config = PoolCfg {
            max_conns: Some(1),
            test_before_acquire,
            ..PoolCfg::default()
        };
        let options = config.apply_sqlite(sqlx::sqlite::SqlitePoolOptions::new());
        let pool = crate::sqlite::keep_memory_connections(options)
            .connect("sqlite::memory:")
            .await
            .expect("an in-memory database");
        sqlx::query("CREATE TABLE kept (id INTEGER)")
            .execute(&pool)
            .await
            .expect("a table");
        pools.push((test_before_acquire, pool));
    }
    tokio::time::sleep(super::IDLE_TEST_AFTER + std::time::Duration::from_millis(200)).await;
    for (test_before_acquire, pool) in pools {
        {
            let mut cancelled = std::pin::pin!(pool.acquire());
            let ready = std::future::poll_fn(|context| {
                std::task::Poll::Ready(cancelled.as_mut().poll(context).is_ready())
            })
            .await;
            assert!(ready, "{test_before_acquire:?} waits for the connection");
        }
        let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM kept")
            .fetch_one(&pool)
            .await
            .unwrap_or_else(|error| panic!("{test_before_acquire:?} lost the database: {error}"));
        assert_eq!(kept, 0);
    }
}

/// What a pool does with a connection that the server closed.
#[cfg(all(feature = "pg", feature = "integration"))]
mod on_postgres {
    use std::time::Duration;

    use anyhow::Result;
    use testcontainers::runners::AsyncRunner;

    use super::*;
    use crate::pool_opts::IDLE_TEST_AFTER;

    async fn backend(pool: &sqlx::PgPool) -> Result<i32, sqlx::Error> {
        sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(pool)
            .await
    }

    #[tokio::test]
    async fn a_dead_connection_is_replaced_without_an_error_after_a_pause_only() -> Result<()> {
        let server = test_containers::postgres().start().await?;
        let dsn = format!(
            "postgres://postgres:postgres@127.0.0.1:{}/postgres",
            server.get_host_port_ipv4(5432).await?
        );
        let one = |test_before_acquire| {
            sqlx::postgres::PgPoolOptions::new()
                .apply(&ConnectOpts {
                    max_conns: Some(1),
                    test_before_acquire,
                    ..ConnectOpts::default()
                })
                .connect_lazy(&dsn)
        };
        let admin = one(true)?;
        let kill = async |pid: i32| -> Result<()> {
            let killed: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1, 5000)")
                .bind(pid)
                .fetch_one(&admin)
                .await?;
            assert!(killed, "backend {pid} is still there");
            Ok(())
        };

        // In steady use nothing is tested, so the caller sees that the connection died.
        let pool = one(false)?;
        kill(backend(&pool).await?).await?;
        assert!(backend(&pool).await.is_err(), "the connection was tested");
        // The next use gets a new one.
        let second = backend(&pool).await?;

        // After a pause the pool finds out by itself.
        kill(second).await?;
        tokio::time::sleep(IDLE_TEST_AFTER + Duration::from_millis(200)).await;
        assert_ne!(backend(&pool).await?, second);

        // A pool that tests every use never shows the caller a dead connection.
        let careful = one(true)?;
        let first = backend(&careful).await?;
        kill(first).await?;
        assert_ne!(backend(&careful).await?, first);
        Ok(())
    }
}
