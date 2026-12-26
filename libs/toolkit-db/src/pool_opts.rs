//! Pool options application trait to deduplicate configuration logic.

#[cfg(any(feature = "pg", feature = "mysql", feature = "sqlite"))]
use std::time::Duration;

#[cfg(any(feature = "pg", feature = "mysql", feature = "sqlite"))]
use sqlx::{Connection, pool::PoolOptions};

use crate::ConnectOpts;

/// How long a pooled connection sits idle before it is tested when it is taken again.
///
/// A connection in steady use skips the test, so a busy service pays nothing for it. After a pause
/// of this length one more round trip does not matter, and it finds the connections that a restart
/// of the database or an idle cutoff of a proxy closed meanwhile.
#[cfg(any(feature = "pg", feature = "mysql", feature = "sqlite"))]
pub const IDLE_TEST_AFTER: Duration = Duration::from_secs(5);

/// Decide when the pool tests a connection it hands out: before every use (`always`), or only after
/// [`IDLE_TEST_AFTER`] in the idle queue.
///
/// `sqlx` tests before every use unless it is told not to, so the choice is always passed on. Its
/// test is a round trip to the server before each transaction and each single statement.
#[cfg(any(feature = "pg", feature = "mysql", feature = "sqlite"))]
pub fn connection_test<DB: sqlx::Database>(
    options: PoolOptions<DB>,
    always: bool,
) -> PoolOptions<DB> {
    if always {
        return options.test_before_acquire(true);
    }
    options
        .test_before_acquire(false)
        .before_acquire(|connection, meta| {
            Box::pin(async move {
                if meta.idle_for >= IDLE_TEST_AFTER {
                    // An error closes this connection, and the pool takes or opens another one.
                    connection.ping().await?;
                }
                Ok(true)
            })
        })
}

/// Trait for applying connection options to pool builders.
///
/// This trait eliminates code duplication across different database backends
/// by providing a common interface for applying connection pool configuration.
pub trait ApplyPoolOpts<T> {
    /// Apply connection options to the pool builder.
    fn apply(self, opts: &ConnectOpts) -> Self;
}

#[cfg(feature = "pg")]
impl ApplyPoolOpts<sqlx::postgres::PgPoolOptions> for sqlx::postgres::PgPoolOptions {
    fn apply(mut self, opts: &ConnectOpts) -> Self {
        if let Some(n) = opts.max_conns {
            self = self.max_connections(n);
        }
        if let Some(n) = opts.min_conns {
            self = self.min_connections(n);
        }
        if let Some(t) = opts.acquire_timeout {
            self = self.acquire_timeout(t);
        }
        if let Some(t) = opts.idle_timeout {
            self = self.idle_timeout(t);
        }
        if let Some(t) = opts.max_lifetime {
            self = self.max_lifetime(t);
        }
        connection_test(self, opts.test_before_acquire)
    }
}

#[cfg(feature = "mysql")]
impl ApplyPoolOpts<sqlx::mysql::MySqlPoolOptions> for sqlx::mysql::MySqlPoolOptions {
    fn apply(mut self, opts: &ConnectOpts) -> Self {
        if let Some(n) = opts.max_conns {
            self = self.max_connections(n);
        }
        if let Some(n) = opts.min_conns {
            self = self.min_connections(n);
        }
        if let Some(t) = opts.acquire_timeout {
            self = self.acquire_timeout(t);
        }
        if let Some(t) = opts.idle_timeout {
            self = self.idle_timeout(t);
        }
        if let Some(t) = opts.max_lifetime {
            self = self.max_lifetime(t);
        }
        connection_test(self, opts.test_before_acquire)
    }
}

#[cfg(feature = "sqlite")]
impl ApplyPoolOpts<sqlx::sqlite::SqlitePoolOptions> for sqlx::sqlite::SqlitePoolOptions {
    fn apply(mut self, opts: &ConnectOpts) -> Self {
        if let Some(n) = opts.max_conns {
            self = self.max_connections(n);
        }
        if let Some(n) = opts.min_conns {
            self = self.min_connections(n);
        }
        if let Some(t) = opts.acquire_timeout {
            self = self.acquire_timeout(t);
        }
        if let Some(t) = opts.idle_timeout {
            self = self.idle_timeout(t);
        }
        if let Some(t) = opts.max_lifetime {
            self = self.max_lifetime(t);
        }
        connection_test(self, opts.test_before_acquire)
    }
}

#[cfg(all(test, any(feature = "pg", feature = "mysql", feature = "sqlite")))]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "pool_opts_tests.rs"]
mod pool_opts_tests;
