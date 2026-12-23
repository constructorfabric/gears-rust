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
    pub async fn apply(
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

    /// Open a pool whose every session has the parameters.
    ///
    /// # Errors
    /// The server's own error when it refuses a parameter. The pool alone would log that
    /// error, connect again until its acquire timeout, and report only the timeout.
    pub async fn connect_pool(
        &self,
        pool_opts: PgPoolOptions,
        opts: PgConnectOptions,
    ) -> Result<PgPool, sqlx::Error> {
        let (refused_tx, mut refused_rx) = mpsc::unbounded_channel();
        let settings = self.clone();
        let limit = pool_opts.get_acquire_timeout();
        let pool_opts = pool_opts.after_connect(move |conn, _meta| {
            let settings = settings.clone();
            let refused_tx = refused_tx.clone();
            Box::pin(async move {
                let error = match settings.apply(conn, limit).await {
                    Err(error) if is_refused_parameter(&error) => error,
                    result => return result,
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
        tokio::select! {
            biased;
            Some(error) = refused_rx.recv() => Err(error),
            pool = pool_opts.connect_with(opts) => pool,
        }
    }
}

/// Whether the server refused a parameter, rather than failed to serve the statement: a pooler
/// reports an outage of its database as an error of the first statement.
fn is_refused_parameter(error: &sqlx::Error) -> bool {
    const DATA_EXCEPTION_CLASS: &str = "22";
    const ACCESS_RULE_VIOLATION_CLASS: &str = "42";
    const CANT_CHANGE_RUNTIME_PARAM: &str = "55P02";

    error
        .as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
        .is_some_and(|code| {
            code.starts_with(DATA_EXCEPTION_CLASS)
                || code.starts_with(ACCESS_RULE_VIOLATION_CLASS)
                || code == CANT_CHANGE_RUNTIME_PARAM
        })
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    const LOGIN_ACCEPTED: &[u8] = b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I";
    const OUTAGE: &[u8] = b"E\0\0\0\x23SFATAL\0C08P01\0Mserver is down\0\0";

    /// Connect to a server that accepts every login, as a pooler does with no database behind
    /// it, and answers each session's first statement with `answer`. Returns the error and the
    /// number of sessions that sent a statement.
    async fn connect_to_a_pooler_answering(answer: &'static [u8]) -> (sqlx::Error, usize) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let statements = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&statements);
        let server = tokio::spawn(async move {
            loop {
                let (mut client, _) = listener.accept().await.unwrap();
                let counted = Arc::clone(&counted);
                tokio::spawn(async move {
                    let mut buffer = [0; 1024];
                    assert_ne!(client.read(&mut buffer).await.unwrap(), 0);
                    client.write_all(LOGIN_ACCEPTED).await.unwrap();
                    assert_ne!(client.read(&mut buffer).await.unwrap(), 0);
                    counted.fetch_add(1, Ordering::Relaxed);
                    client.write_all(answer).await.unwrap();
                    while client.read(&mut buffer).await.is_ok_and(|read| read > 0) {}
                });
            }
        });

        let settings = PgSessionSettings::from_iter([("lock_timeout".to_owned(), "7s".to_owned())]);
        let connect = settings.connect_pool(
            PgPoolOptions::new()
                .min_connections(1)
                .acquire_timeout(Duration::from_millis(300)),
            format!("postgres://u@127.0.0.1:{port}/app?sslmode=disable")
                .parse()
                .unwrap(),
        );
        let error = tokio::time::timeout(Duration::from_secs(5), connect)
            .await
            .expect("the connect outlived the acquire timeout")
            .unwrap_err();
        server.abort();
        (error, statements.load(Ordering::Relaxed))
    }

    #[tokio::test]
    async fn an_unanswered_statement_fails_the_connect_at_the_acquire_timeout() {
        let (error, _) = connect_to_a_pooler_answering(b"").await;
        assert!(matches!(error, sqlx::Error::PoolTimedOut), "{error:?}");
    }

    #[tokio::test]
    async fn an_outage_on_the_first_statement_is_retried_until_the_acquire_timeout() {
        let (error, statements) = connect_to_a_pooler_answering(OUTAGE).await;
        assert!(matches!(error, sqlx::Error::PoolTimedOut), "{error:?}");
        assert!(statements > 1, "{statements} attempts");
    }
}
