//! Server runtime parameters from a database's `params`, set on every `PostgreSQL` session.

use std::sync::Arc;
use std::time::Duration;

use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use tokio::sync::mpsc;

/// Server runtime parameters each new session gets before its first use.
///
/// They are set by a statement after the connect, not sent as a startup option: a
/// connection pooler such as `PgBouncer` refuses the startup options it does not know.
#[derive(Debug, Clone, Default)]
pub struct PgSessionSettings(Arc<[(String, String)]>);

impl FromIterator<(String, String)> for PgSessionSettings {
    fn from_iter<I: IntoIterator<Item = (String, String)>>(settings: I) -> Self {
        Self(settings.into_iter().collect())
    }
}

impl PgSessionSettings {
    /// Set the parameters on `conn` for the life of its session.
    ///
    /// The server has `limit` to answer: `sqlx` puts no timeout on an `after_connect` hook, and a
    /// pooler with no free server connection accepts the login and holds the first statement.
    async fn apply(
        &self,
        conn: &mut sqlx::PgConnection,
        limit: Duration,
    ) -> Result<(), sqlx::Error> {
        if self.0.is_empty() {
            return Ok(());
        }
        let (names, values): (Vec<&str>, Vec<&str>) = self
            .0
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .unzip();
        let set = sqlx::query(
            "SELECT set_config(name, value, false) \
             FROM unnest($1::text[], $2::text[]) AS setting(name, value)",
        )
        .persistent(false)
        .bind(names)
        .bind(values)
        .execute(conn);
        match tokio::time::timeout(limit, set).await {
            Ok(set) => set.map(|_| ()),
            Err(_) => Err(sqlx::Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the server did not answer the session parameters in time",
            ))),
        }
    }

    /// Open a pool whose every session has the parameters. `on_connected` runs for each new
    /// session once it has them.
    ///
    /// # Errors
    /// The server's own error when it refuses a parameter while the pool opens. The pool alone
    /// would log that error, connect again until its acquire timeout, and report only the
    /// timeout, as it does for a session it opens later.
    pub async fn connect_pool(
        &self,
        pool_opts: PgPoolOptions,
        opts: PgConnectOptions,
        on_connected: impl Fn() + Send + Sync + 'static,
    ) -> Result<PgPool, sqlx::Error> {
        let (refused_tx, mut refused_rx) = mpsc::unbounded_channel();
        let settings = self.clone();
        let on_connected = Arc::new(on_connected);
        let limit = pool_opts.get_acquire_timeout();
        let pool_opts = pool_opts.after_connect(move |conn, _meta| {
            let settings = settings.clone();
            let refused_tx = refused_tx.clone();
            let on_connected = Arc::clone(&on_connected);
            Box::pin(async move {
                let error = match settings.apply(conn, limit).await {
                    Ok(()) => {
                        on_connected();
                        return Ok(());
                    }
                    Err(error) if is_refused_parameter(&error) => error,
                    Err(error) => return Err(error),
                };
                match refused_tx.send(error) {
                    Ok(()) => Err(sqlx::Error::Configuration(
                        "a session parameter was refused".into(),
                    )),
                    // The pool is already open and nobody listens: the pool logs the error.
                    Err(unsent) => Err(unsent.0),
                }
            })
        });
        let connect = async {
            tokio::select! {
                biased;
                Some(error) = refused_rx.recv() => Err(error),
                pool = pool_opts.connect_with(opts) => pool,
            }
        };
        // The login and the statement have a limit each, and `sqlx` opens `min_connections`
        // outside its acquire timeout.
        tokio::time::timeout(limit, connect)
            .await
            .unwrap_or(Err(sqlx::Error::PoolTimedOut))
    }
}

/// Whether the server refused a parameter, rather than failed to serve the statement: a pooler
/// reports an outage of its database as an error of the first statement.
fn is_refused_parameter(error: &sqlx::Error) -> bool {
    const DATA_EXCEPTION_CLASS: &str = "22";
    const ACCESS_RULE_VIOLATION_CLASS: &str = "42";
    const CANT_CHANGE_RUNTIME_PARAM: &str = "55P02";
    /// A parameter of a transaction, such as `transaction_isolation`.
    const ACTIVE_SQL_TRANSACTION: &str = "25001";
    const FEATURE_NOT_SUPPORTED: &str = "0A000";

    error
        .as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
        .is_some_and(|code| {
            code.starts_with(DATA_EXCEPTION_CLASS)
                || code.starts_with(ACCESS_RULE_VIOLATION_CLASS)
                || code == CANT_CHANGE_RUNTIME_PARAM
                || code == ACTIVE_SQL_TRANSACTION
                || code == FEATURE_NOT_SUPPORTED
        })
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::advisory_locks::{DbLockError, LockManager};

    const LOGIN_ACCEPTED: &[u8] = b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I";
    const NO_ANSWER: &[u8] = b"";
    const OUTAGE: &[u8] = b"E\0\0\0\x23SFATAL\0C08P01\0Mserver is down\0\0";
    const REFUSAL: &[u8] = b"E\0\0\0\x26SERROR\0C42501\0Mpermission denied\0\0";

    /// A server that accepts every login after `login_delay`, as a pooler does with no database
    /// behind it, and answers each session's first statement with `answer`. Returns how to
    /// connect to it and the number of sessions that sent a statement.
    async fn start_pooler(
        login_delay: Duration,
        answer: &'static [u8],
    ) -> (PgConnectOptions, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let statements = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&statements);
        tokio::spawn(async move {
            loop {
                let (mut client, _) = listener.accept().await.unwrap();
                let counted = Arc::clone(&counted);
                tokio::spawn(async move {
                    let mut buffer = [0; 1024];
                    assert_ne!(client.read(&mut buffer).await.unwrap(), 0);
                    tokio::time::sleep(login_delay).await;
                    client.write_all(LOGIN_ACCEPTED).await.unwrap();
                    assert_ne!(client.read(&mut buffer).await.unwrap(), 0);
                    counted.fetch_add(1, Ordering::Relaxed);
                    client.write_all(answer).await.unwrap();
                    while client.read(&mut buffer).await.is_ok_and(|read| read > 0) {}
                });
            }
        });
        let opts = format!("postgres://u@127.0.0.1:{port}/app?sslmode=disable")
            .parse()
            .unwrap();
        (opts, statements)
    }

    fn lock_timeout() -> PgSessionSettings {
        PgSessionSettings::from_iter([("lock_timeout".to_owned(), "7s".to_owned())])
    }

    async fn connect(opts: PgConnectOptions, acquire_timeout: Duration) -> sqlx::Error {
        let pool_opts = PgPoolOptions::new()
            .min_connections(1)
            .acquire_timeout(acquire_timeout);
        lock_timeout()
            .connect_pool(pool_opts, opts, || {})
            .await
            .unwrap_err()
    }

    #[tokio::test]
    async fn a_slow_login_and_an_unanswered_statement_share_the_acquire_timeout() {
        let (opts, _) = start_pooler(Duration::from_millis(800), NO_ANSWER).await;
        let start = Instant::now();
        let error = connect(opts, Duration::from_secs(1)).await;
        assert!(matches!(error, sqlx::Error::PoolTimedOut), "{error:?}");
        assert!(start.elapsed() < Duration::from_millis(1500));
    }

    #[tokio::test]
    async fn an_outage_on_the_first_statement_is_retried_until_the_acquire_timeout() {
        let (opts, statements) = start_pooler(Duration::ZERO, OUTAGE).await;
        let error = connect(opts, Duration::from_millis(300)).await;
        assert!(matches!(error, sqlx::Error::PoolTimedOut), "{error:?}");
        assert!(statements.load(Ordering::Relaxed) > 1);
    }

    #[tokio::test]
    async fn a_lock_session_refused_a_parameter_fails_with_the_servers_reason() {
        let (opts, _) = start_pooler(Duration::ZERO, REFUSAL).await;
        let locks =
            LockManager::postgres_lazy(opts, lock_timeout(), 0, Duration::from_mins(1)).unwrap();
        let error = locks.lock("gear", "key").await.unwrap_err();
        assert!(
            matches!(&error, DbLockError::Database(sqlx::Error::Database(_))),
            "{error:?}"
        );
    }
}
