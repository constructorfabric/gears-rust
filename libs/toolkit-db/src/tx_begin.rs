//! Opening a top-level transaction on a pool: safe to cancel, and in the `SQLite` lock mode
//! the caller asks for ([`crate::Db`] asks for its database's `transaction_mode`).
//!
//! # Cancelling a `BEGIN`
//!
//! The sqlx driver counts a transaction only once the server has answered its `BEGIN`. A caller
//! dropped while it waits for that answer (a request cancelled by a timeout or a client
//! disconnect, an aborted worker) therefore leaves its connection inside a transaction that
//! nothing rolls back. The pool takes the connection back as it is, and what runs on it next
//! runs inside that transaction: an autocommit write is not committed (a later `ROLLBACK` on the
//! connection discards it), and a transaction at a non-default isolation level fails to begin.
//!
//! [`begin`] runs the `BEGIN` in a task of its own, so it always finishes. The task runs in the
//! caller's span and under the caller's subscriber, so the begin's events (sqlx's statement
//! events among them) reach whatever subscriber the caller runs under. When the caller has
//! gone, that task drops the finished transaction, which queues its `ROLLBACK` before the
//! connection goes back to the pool. It logs at debug level that it rolled back, or the error
//! when the `BEGIN` failed. Nested transactions are savepoints and need none of this.
//!
//! The task also waits for the pooled connection: `SeaORM` begins a transaction only on a
//! connection it takes from the pool itself, and has no public way to begin on one the caller
//! already holds. So a caller cancelled while it waits for a connection still takes one when its
//! turn comes, for a `BEGIN` and a `ROLLBACK`. The pool's acquire timeout bounds that wait.
//!
//! # `SQLite` lock mode
//!
//! `SQLite` starts a plain `BEGIN` as a *deferred* transaction: it takes no lock
//! until its first statement, and a read first makes it a read transaction.
//! When that transaction later writes while another connection holds the write
//! lock, `SQLite` returns `SQLITE_BUSY` at once without calling the busy
//! handler, so the connection's `busy_timeout` never applies. Under write
//! contention (a request beside an outbox worker, two requests on one row) the
//! writer then fails on every retry for as long as the other one holds the
//! lock, and its caller reports a conflict that never happened.
//!
//! A database configured with `transaction_mode=immediate` (a gear's `params`,
//! or a DSN query parameter given to `connect_db`) avoids that: with
//! [`SqliteBeginMode::Immediate`], [`begin`] starts each transaction that may write as
//! `BEGIN IMMEDIATE`, which takes the write lock
//! up front and so waits for it under `busy_timeout`. A transaction declared
//! read-only keeps the deferred `BEGIN`: the runner rejects writes, and an immediate one
//! would queue it behind writers it does not conflict with. Nested
//! transactions are savepoints, where `SeaORM` ignores the mode.
//!
//! The default stays deferred: with immediate transactions only one that may
//! write is open at a time, so code that holds one open while another
//! connection writes (to interleave two transactions on purpose) waits until
//! `busy_timeout` and fails instead.
//!
//! See [Transactions — deferred, immediate, and exclusive](https://www.sqlite.org/lang_transaction.html#deferred_immediate_and_exclusive_transactions).

use sea_orm::{
    AccessMode, DatabaseConnection, DatabaseTransaction, DbBackend, DbErr, IsolationLevel,
    RuntimeErr, SqliteTransactionMode, TransactionOptions, TransactionTrait,
};
use tokio::sync::oneshot;
use tracing::Instrument;
use tracing::instrument::WithSubscriber;

/// How a top-level transaction begins on `SQLite`. Other backends ignore it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SqliteBeginMode {
    /// A plain `BEGIN`, which `SQLite` starts deferred.
    Deferred,
    /// `BEGIN IMMEDIATE` for a transaction that may write; a read-only one stays deferred. A
    /// database configured with `transaction_mode=immediate` asks for this.
    Immediate,
}

/// Begin a top-level transaction on `conn`: `BEGIN IMMEDIATE` on `SQLite` when `sqlite` is
/// [`SqliteBeginMode::Immediate`] and the transaction is not read-only, otherwise the
/// backend's plain `BEGIN`.
///
/// The `BEGIN` runs in its own task, so dropping the returned future never leaves a
/// connection inside a transaction (see the module docs). A panic in that task is resumed here.
pub async fn begin(
    conn: &DatabaseConnection,
    isolation_level: Option<IsolationLevel>,
    access_mode: Option<AccessMode>,
    sqlite: SqliteBeginMode,
) -> Result<DatabaseTransaction, DbErr> {
    let options = transaction_options(
        conn.get_database_backend(),
        isolation_level,
        access_mode,
        sqlite,
    );
    let conn = conn.clone();
    let (answer, answered) = oneshot::channel();
    let task = tokio::spawn(
        async move {
            #[expect(
                clippy::disallowed_methods,
                reason = "the one top-level begin, run in this task so it always finishes"
            )]
            let begun = conn.begin_with_options(options).await;
            match answer.send(begun) {
                Ok(()) => {}
                // The caller has gone. Dropping the transaction queues its ROLLBACK.
                Err(Ok(transaction)) => {
                    tracing::debug!(
                        "transaction begun after its caller went away; rolling it back"
                    );
                    drop(transaction);
                }
                Err(Err(error)) => {
                    tracing::debug!(%error, "transaction begin failed after its caller went away");
                }
            }
        }
        .in_current_span()
        .with_current_subscriber(),
    );
    if let Ok(begun) = answered.await {
        return begun;
    }
    // The task ended without an answer: it panicked, or the runtime is shutting down.
    match task.await {
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        _ => Err(DbErr::Conn(RuntimeErr::Internal(
            "transaction begin task stopped before it answered".to_owned(),
        ))),
    }
}

// A writer inherits the session default. Explicit READ WRITE would override
// a read-only session and require a separate SET when isolation is inherited.
// SQLite only supports a begin mode. SeaORM warns and ignores the other options.
fn transaction_options(
    backend: DbBackend,
    isolation_level: Option<IsolationLevel>,
    access_mode: Option<AccessMode>,
    sqlite: SqliteBeginMode,
) -> TransactionOptions {
    let is_sqlite = backend == DbBackend::Sqlite;
    TransactionOptions {
        isolation_level: isolation_level.filter(|_| !is_sqlite),
        access_mode: access_mode.filter(|mode| !is_sqlite && *mode == AccessMode::ReadOnly),
        sqlite_transaction_mode: sqlite_mode(backend, access_mode, sqlite),
    }
}

fn sqlite_mode(
    backend: DbBackend,
    access_mode: Option<AccessMode>,
    sqlite: SqliteBeginMode,
) -> Option<SqliteTransactionMode> {
    (sqlite == SqliteBeginMode::Immediate
        && backend == DbBackend::Sqlite
        && access_mode != Some(AccessMode::ReadOnly))
    .then_some(SqliteTransactionMode::Immediate)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "sqlite")]
    use sea_orm::ConnectionTrait;

    const ACCESS_MODES: [Option<AccessMode>; 3] = [
        None,
        Some(AccessMode::ReadWrite),
        Some(AccessMode::ReadOnly),
    ];

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn legacy_transaction_handle_carries_the_access_mode() {
        use crate::TxConfig;
        use crate::secure::{SecureConn, WriteRunner};

        let db = crate::connect_db("sqlite::memory:", crate::ConnectOpts::default())
            .await
            .unwrap();
        let conn = SecureConn {
            conn: db.sea_internal(),
        };
        let conn = crate::SecureConn::from(conn);
        assert!(WriteRunner::new(&conn).is_some());
        let (conn, result) = conn
            .transaction(TxConfig::read_only(), async |tx| {
                assert!(WriteRunner::new(tx).is_none());
                Ok(())
            })
            .await;
        result.unwrap();
        let (_, result) = conn
            .transaction(TxConfig::read_write(), async |tx| {
                assert!(WriteRunner::new(tx).is_some());
                Ok(())
            })
            .await;
        result.unwrap();
    }

    #[test]
    fn only_supported_options_reach_the_driver() {
        for mode in ACCESS_MODES {
            let isolation = Some(IsolationLevel::Serializable);
            let sqlite = transaction_options(
                DbBackend::Sqlite,
                isolation,
                mode,
                SqliteBeginMode::Immediate,
            );
            assert!(sqlite.access_mode.is_none());
            assert!(sqlite.isolation_level.is_none());
            assert_eq!(
                sqlite.sqlite_transaction_mode.is_some(),
                mode != Some(AccessMode::ReadOnly)
            );

            for backend in [DbBackend::Postgres, DbBackend::MySql] {
                for level in [None, isolation] {
                    let opts =
                        transaction_options(backend, level, mode, SqliteBeginMode::Immediate);
                    assert_eq!(
                        opts.access_mode,
                        mode.filter(|m| *m == AccessMode::ReadOnly)
                    );
                    assert_eq!(opts.isolation_level, level);
                    assert!(opts.sqlite_transaction_mode.is_none());
                }
            }
        }
    }

    #[test]
    fn immediate_sqlite_writers_begin_immediate() {
        for access_mode in [None, Some(AccessMode::ReadWrite)] {
            assert_eq!(
                sqlite_mode(DbBackend::Sqlite, access_mode, SqliteBeginMode::Immediate),
                Some(SqliteTransactionMode::Immediate)
            );
        }
    }

    #[test]
    fn readers_deferred_databases_and_other_backends_keep_the_default() {
        assert_eq!(
            sqlite_mode(
                DbBackend::Sqlite,
                Some(AccessMode::ReadOnly),
                SqliteBeginMode::Immediate
            ),
            None
        );
        for access_mode in ACCESS_MODES {
            assert_eq!(
                sqlite_mode(DbBackend::Sqlite, access_mode, SqliteBeginMode::Deferred),
                None
            );
            for backend in [DbBackend::Postgres, DbBackend::MySql] {
                for mode in [SqliteBeginMode::Deferred, SqliteBeginMode::Immediate] {
                    assert_eq!(sqlite_mode(backend, access_mode, mode), None);
                }
            }
        }
    }

    /// A writer that reads and then writes while `holder` keeps the write lock: a `Db`
    /// transaction with no retries.
    #[cfg(feature = "sqlite")]
    async fn read_then_write(db: crate::Db) -> Result<(), crate::DbError> {
        crate::Db::transaction(&db, crate::TxConfig::read_write(), async |tx| {
            tx.tx
                .query_one_raw(sea_orm::Statement::from_string(
                    DbBackend::Sqlite,
                    "SELECT count(*) FROM t",
                ))
                .await?;
            tx.tx.execute_unprepared("INSERT INTO t VALUES (2)").await?;
            Ok(())
        })
        .await
    }

    /// A database at `path` opened the two ways a gear can set `transaction_mode`: a DSN query
    /// parameter (`connect_db`) and its config `params` (`build_db`).
    #[cfg(feature = "sqlite")]
    async fn open_both_ways(path: &std::path::Path, mode: &str) -> [crate::Db; 2] {
        let dsn = format!(
            "sqlite://{}?mode=rwc&transaction_mode={mode}",
            path.display()
        );
        let by_dsn = crate::connect_db(&dsn, crate::ConnectOpts::default())
            .await
            .unwrap();
        let by_params = crate::build_db(
            crate::DbConnConfig {
                engine: Some(crate::config::DbEngineCfg::Sqlite),
                path: Some(path.to_owned()),
                params: Some(std::collections::HashMap::from([(
                    "transaction_mode".to_owned(),
                    mode.to_owned(),
                )])),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        [by_dsn, by_params]
    }

    /// While another connection holds the write lock, a transaction that reads and then writes
    /// fails at once on a deferred database (`SQLITE_BUSY`, which the retry classifier calls
    /// contention), and on an immediate one waits in its `BEGIN` until the lock is released,
    /// then commits. Both ways of setting the mode.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn an_immediate_database_waits_for_the_write_lock() {
        for mode in ["deferred", "immediate"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("db.sqlite3");
            for (way, db) in ["dsn", "params"]
                .into_iter()
                .zip(open_both_ways(&path, mode).await)
            {
                let holder = crate::connect_db(
                    &format!("sqlite://{}?mode=rwc", path.display()),
                    crate::ConnectOpts::default(),
                )
                .await
                .unwrap()
                .sea_internal();
                holder
                    .execute_unprepared("CREATE TABLE IF NOT EXISTS t (x INTEGER)")
                    .await
                    .unwrap();
                let held = begin(&holder, None, None, SqliteBeginMode::Deferred)
                    .await
                    .unwrap();
                held.execute_unprepared("INSERT INTO t VALUES (1)")
                    .await
                    .unwrap();

                let writer = tokio::spawn(read_then_write(db));
                if mode == "deferred" {
                    // Fails while the lock is still held: no timing involved.
                    let written = writer.await.unwrap();
                    assert!(
                        matches!(&written, Err(crate::DbError::Sea(e))
                            if crate::contention::is_retryable_contention(DbBackend::Sqlite, e)),
                        "{mode} via {way}: {written:?}"
                    );
                    held.commit().await.unwrap();
                } else {
                    // Still waiting while the lock is held, done once it is released.
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    assert!(!writer.is_finished(), "{mode} via {way}: did not wait");
                    held.commit().await.unwrap();
                    let written = writer.await.unwrap();
                    assert!(written.is_ok(), "{mode} via {way}: {written:?}");
                }
            }
        }
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn async_provider_honors_immediate_params_for_writers_only() {
        use crate::TxConfig;
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::time::Duration;
        use tokio::time::timeout;

        let dir = tempfile::tempdir().unwrap();
        let [holder, by_params] = open_both_ways(&dir.path().join("db.sqlite3"), "immediate").await;
        let provider = crate::DBProvider::<crate::DbError>::new(by_params);
        holder
            .sea_internal()
            .execute_unprepared("CREATE TABLE t (x INTEGER)")
            .await
            .unwrap();
        let held = holder.begin_tx().await.unwrap();
        held.execute_unprepared("INSERT INTO t VALUES (1)")
            .await
            .unwrap();

        let read = async |tx: &crate::DbTx<'_>| {
            tx.tx
                .query_one_raw(sea_orm::Statement::from_string(
                    DbBackend::Sqlite,
                    "SELECT count(*) FROM t",
                ))
                .await?;
            Ok::<_, crate::DbError>(())
        };
        timeout(
            Duration::from_secs(2),
            provider.transaction(TxConfig::read_only(), read),
        )
        .await
        .expect("read-only transaction queued behind writer")
        .unwrap();

        timeout(
            Duration::from_secs(2),
            provider.transaction(TxConfig::read_only().with_retry(), read),
        )
        .await
        .expect("retry policy lost read-only access mode")
        .unwrap();

        // Poll the same writer before and after releasing the lock. Even a failed
        // attempt must wait at BEGIN, before entering the body.
        let attempts = AtomicU32::new(0);
        let writer = provider.transaction(
            TxConfig::read_write().serializable().with_retry(),
            async |tx| {
                attempts.fetch_add(1, Ordering::SeqCst);
                tx.tx.execute_unprepared("INSERT INTO t VALUES (2)").await?;
                Ok(())
            },
        );
        tokio::pin!(writer);
        let waiting = timeout(Duration::from_millis(200), &mut writer).await;
        let early_attempts = attempts.load(Ordering::SeqCst);
        held.commit().await.unwrap();
        assert!(
            waiting.is_err(),
            "writer finished before lock release: {waiting:?}"
        );
        assert_eq!(early_attempts, 0);
        timeout(Duration::from_secs(5), writer)
            .await
            .expect("writer stayed blocked after lock release")
            .unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    /// With a rollback journal, `COMMIT` needs the exclusive lock, and a reader's shared lock
    /// refuses it: the first attempt's body succeeds and its `COMMIT` fails with `SQLITE_BUSY`.
    /// The service cannot recover a driver error from its domain error, so the retry is
    /// decided on the driver error, before the conversion. The second attempt ends the reader
    /// and commits.
    ///
    /// No timing is involved: `busy_timeout=0` makes the refusal immediate, and the writer's
    /// one-connection pool puts the first attempt's rollback ahead of the second `BEGIN`.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite_retries_commit_before_converting_to_domain_error() {
        use crate::TxConfig;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicU32, Ordering};

        #[derive(Debug)]
        struct DomainError;
        impl From<crate::DbError> for DomainError {
            fn from(_: crate::DbError) -> Self {
                Self
            }
        }
        impl crate::HasRetrySource for DomainError {
            fn retry_source(&self) -> Option<crate::RetrySource<'_>> {
                None
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let dsn = format!(
            "sqlite://{}?mode=rwc&journal_mode=delete&busy_timeout=0",
            dir.path().join("db.sqlite3").display()
        );
        let holder = crate::connect_db(&dsn, crate::ConnectOpts::default())
            .await
            .unwrap();
        let writer = crate::connect_db(
            &dsn,
            crate::ConnectOpts {
                max_conns: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        holder
            .sea_internal()
            .execute_unprepared("CREATE TABLE t (x INTEGER)")
            .await
            .unwrap();
        let count = sea_orm::Statement::from_string(DbBackend::Sqlite, "SELECT count(*) FROM t");

        // A read inside a transaction keeps the shared lock until the transaction ends.
        let reader = holder.begin_tx().await.unwrap();
        reader.query_one_raw(count.clone()).await.unwrap();
        let reader = Mutex::new(Some(reader));

        let attempts = AtomicU32::new(0);
        crate::Db::transaction(
            &writer,
            TxConfig::read_write().with_max_attempts(2),
            async |tx| {
                if attempts.fetch_add(1, Ordering::SeqCst) == 1 {
                    let reader = reader.lock().unwrap().take().unwrap();
                    reader.rollback().await.unwrap();
                }
                tx.tx
                    .execute_unprepared("INSERT INTO t VALUES (1)")
                    .await
                    .unwrap();
                Ok::<(), DomainError>(())
            },
        )
        .await
        .unwrap();

        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        // The first attempt's insert was rolled back with its failed commit.
        let rows: i64 = holder
            .sea_internal()
            .query_one_raw(count)
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index(0)
            .unwrap();
        assert_eq!(rows, 1);
    }

    /// A DSN's `transaction_mode` is strict, as a gear's `params` is: a typo fails the connect
    /// instead of leaving the database's writers deferred.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn an_invalid_transaction_mode_in_a_dsn_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let dsn = format!(
            "sqlite://{}?mode=rwc&transaction_mode=immedate",
            dir.path().join("db.sqlite3").display()
        );
        let error = crate::connect_db(&dsn, crate::ConnectOpts::default())
            .await
            .unwrap_err();
        assert!(
            matches!(&error, crate::DbError::InvalidSqlitePragma { key, .. } if key == "transaction_mode"),
            "{error}"
        );
    }

    /// A `Db`'s runner carries its database's `transaction_mode`, both ways of setting it.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_db_conn_carries_the_database_begin_mode() {
        use crate::secure::DBRunnerInternal;
        for (mode, expected) in [
            ("deferred", SqliteBeginMode::Deferred),
            ("immediate", SqliteBeginMode::Immediate),
        ] {
            let dir = tempfile::tempdir().unwrap();
            for db in open_both_ways(&dir.path().join("db.sqlite3"), mode).await {
                assert_eq!(db.conn().unwrap().sqlite_begin_mode(), expected, "{mode}");
            }
        }
    }
}
