//! `PostgreSQL` and `SQLite` delivery transport. The authoritative execution state remains in
//! the secure journal; queue payloads contain only run ID, activity ID and delivery generation.

use std::sync::Arc;

use anyhow::Context as _;
use apalis::prelude::*;
use apalis_core::{backend::TaskSink, error::WorkerError};
use apalis_postgres::PostgresStorage;
use apalis_sqlite::SqliteStorage;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

/// Queue payload that identifies one activity delivery for a run.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Delivery {
    /// Structured activity instance being delivered.
    pub instance: crate::ActivityInstanceId,
    /// Run UUID in string form; unparsable values are dropped as poison messages.
    pub run_id: String,
    /// Journal delivery generation; stale generations are ignored.
    pub generation: i64,
    /// Canonical key; must agree with the structured instance.
    pub activity_id: String,
}

/// Executes deliveries taken from a queue.
#[async_trait]
pub trait DeliveryHandler: Send + Sync {
    /// Business failures must be persisted in the journal and return `Ok`.
    /// An error here is a transport failure; journal reconciliation retries it.
    async fn execute(&self, delivery: Delivery, shutdown: CancellationToken) -> anyhow::Result<()>;
}

// ADR 0001 permits SQLx only for the official adapters' private queue tables.
// Journal and catalog queries must remain scoped toolkit-db operations.
/// Named Apalis queue backed by `PostgreSQL` or `SQLite` storage.
///
/// The `SQLite` queue serves one process: `SQLite` has neither `SKIP LOCKED`
/// nor `LISTEN/NOTIFY`, so several engines on one journal need `PostgreSQL`.
#[derive(Clone)]
pub struct Queue {
    backend: Backend,
}

#[allow(
    unknown_lints,
    de0706_no_direct_sqlx,
    reason = "ADR 0001 permits the official Apalis SQLx adapters for their private schema; the custom lint is absent on native toolchains."
)]
#[derive(Clone)]
enum Backend {
    Postgres {
        pool: sqlx::PgPool,
        storage: PostgresStorage<Delivery>,
    },
    Sqlite {
        pool: sqlx::SqlitePool,
        storage: SqliteStorage<Delivery>,
    },
}

/// How long a `SQLite` queue connection waits for the file's write lock.
const SQLITE_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Bound idle wakeups: a persisted delivery must be discovered even when its
/// enqueue happened before this worker existed.
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Enqueues `$delivery` as a single-attempt task runnable at `$at`. The task
/// type differs per adapter, so the shared steps are a macro, not a function.
macro_rules! enqueue {
    ($storage:expr, $delivery:expr, $at:expr) => {{
        let task = apalis_core::task::builder::TaskBuilder::new($delivery)
            .run_at_timestamp($at)
            .max_attempts(1)
            .build();
        $storage
            .push_task(task)
            .await
            .context("queue enqueue failed")
            .map(|_| ())
    }};
}

/// Runs one worker over `$storage` until `$signal` resolves.
macro_rules! consume {
    ($storage:expr, $data:expr, $signal:expr, $concurrency:expr) => {
        WorkerBuilder::new(format!("durable-{}", uuid::Uuid::new_v4()))
            .backend($storage.poll_with_interval(POLL_INTERVAL))
            .concurrency($concurrency)
            .data($data)
            .build(deliver)
            .run_until($signal)
            .await
            .map_err(anyhow::Error::from)
    };
}

#[allow(
    unknown_lints,
    de0706_no_direct_sqlx,
    reason = "ADR 0001 permits the official Apalis SQLx adapters for their private schema; the custom lint is absent on native toolchains."
)]
impl Queue {
    /// Connects to the queue database, applies the Apalis schema and opens
    /// `queue`. The DSN scheme selects the backend: `postgres:`/`postgresql:`
    /// or `sqlite:`. A `SQLite` queue needs a file of its own: in-memory
    /// databases and the journal's file are rejected.
    /// `concurrency` must be in `1..=128`.
    pub async fn connect(url: &str, queue: &str, concurrency: usize) -> anyhow::Result<Self> {
        anyhow::ensure!(concurrency > 0 && concurrency <= 128, "invalid concurrency");
        if url.starts_with("postgres:") || url.starts_with("postgresql:") {
            let pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(4)
                .connect(url)
                .await?;
            PostgresStorage::setup(&pool).await?;
            Ok(Self::from_pool(pool, queue, concurrency))
        } else if url.starts_with("sqlite:") {
            let pool = Self::sqlite_pool(url, SQLITE_BUSY_TIMEOUT).await?;
            Ok(Self::from_sqlite_pool(pool, queue, concurrency))
        } else {
            anyhow::bail!("durable queue requires PostgreSQL or SQLite")
        }
    }

    /// Opens the `SQLite` queue file and applies the adapter's migrations.
    ///
    /// The adapter's own `setup` is not used: it sets `synchronous = OFF`,
    /// which can corrupt the file on power loss. Parse and connection
    /// failures carry no source: both can echo parts of the DSN.
    pub(super) async fn sqlite_pool(
        url: &str,
        busy_timeout: std::time::Duration,
    ) -> anyhow::Result<sqlx::SqlitePool> {
        use sqlx::ConnectOptions as _;
        use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteSynchronous};
        let options = url
            .parse::<SqliteConnectOptions>()
            .map_err(|_| anyhow::anyhow!("invalid SQLite queue DSN"))?
            .create_if_missing(true)
            .busy_timeout(busy_timeout);

        // Inspect the database as SQLite resolved it, before any persistent
        // pragma is applied: a rejected file must stay as it was.
        let mut probe = options
            .connect()
            .await
            .map_err(|error| sqlite_unavailable(&error))?;
        let databases: Vec<(i64, String, String)> = sqlx::query_as("PRAGMA database_list")
            .fetch_all(&mut probe)
            .await
            .map_err(|error| sqlite_unavailable(&error))?;
        let (journal_tables,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM sqlite_master \
             WHERE type = 'table' AND name LIKE 'durable\\_execution\\_\\_%' ESCAPE '\\'",
        )
        .fetch_one(&mut probe)
        .await
        .map_err(|error| sqlite_unavailable(&error))?;
        drop(probe);
        // An in-memory database has no file name. Each pooled connection would
        // get its own copy, and none of them survives a restart.
        anyhow::ensure!(
            databases
                .iter()
                .any(|(_, name, file)| name == "main" && !file.is_empty()),
            "durable SQLite queue requires a database file"
        );
        // The adapter's tables (`Jobs`, `Workers`, `_sqlx_migrations`) are not
        // prefixed, and its workers contend with journal writes for the single
        // write lock until attempt leases expire. Refuse the journal's file.
        anyhow::ensure!(
            journal_tables == 0,
            "durable SQLite queue requires its own database file"
        );

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(
                options
                    .journal_mode(SqliteJournalMode::Wal)
                    .synchronous(SqliteSynchronous::Full),
            )
            .await
            .map_err(|error| sqlite_unavailable(&error))?;
        SqliteStorage::migrations()
            .run(&pool)
            .await
            .map_err(sqlx::Error::from)?;
        Ok(pool)
    }

    pub(super) fn from_pool(pool: sqlx::PgPool, queue: &str, concurrency: usize) -> Self {
        let config = apalis_postgres::Config::default()
            .queue(queue)
            .batch_size(concurrency);
        let storage = PostgresStorage::new(&pool).with_config(config);
        Self {
            backend: Backend::Postgres { pool, storage },
        }
    }

    pub(super) fn from_sqlite_pool(
        pool: sqlx::SqlitePool,
        queue: &str,
        concurrency: usize,
    ) -> Self {
        let config = apalis_sqlite::Config::default()
            .queue(queue)
            .batch_size(concurrency);
        let storage = SqliteStorage::new(&pool).with_config(config);
        Self {
            backend: Backend::Sqlite { pool, storage },
        }
    }

    /// Returns a handle to queue `name` that shares this connection pool.
    pub fn named(&self, name: &str, concurrency: usize) -> Self {
        match &self.backend {
            Backend::Postgres { pool, .. } => Self::from_pool(pool.clone(), name, concurrency),
            Backend::Sqlite { pool, .. } => Self::from_sqlite_pool(pool.clone(), name, concurrency),
        }
    }
    #[cfg(all(test, feature = "integration"))]
    #[cfg_attr(coverage_nightly, coverage(off))]
    pub async fn push(&mut self, delivery: Delivery) -> anyhow::Result<()> {
        self.push_at(delivery, chrono::Utc::now()).await
    }

    /// Enqueues a single-attempt delivery runnable at `due`, rounded up to whole seconds.
    pub async fn push_at(
        &mut self,
        delivery: Delivery,
        due: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<()> {
        // Apalis stores seconds. Round upward so Retry-After is never shortened.
        let at = u64::try_from(
            due.timestamp()
                .saturating_add(i64::from(due.timestamp_subsec_nanos() != 0))
                .max(0),
        )
        .map_err(|_| anyhow::anyhow!("queue timestamp out of range"))?;
        match &mut self.backend {
            Backend::Postgres { storage, .. } => enqueue!(storage, delivery, at),
            Backend::Sqlite { storage, .. } => enqueue!(storage, delivery, at),
        }
    }

    /// Consumes deliveries with `handler` until `shutdown` is cancelled.
    pub async fn run(
        self,
        handler: Arc<dyn DeliveryHandler>,
        shutdown: CancellationToken,
        concurrency: usize,
    ) -> anyhow::Result<()> {
        let data = HandlerData {
            handler,
            shutdown: shutdown.clone(),
        };
        let signal = async move {
            shutdown.cancelled().await;
            Ok::<(), WorkerError>(())
        };
        match self.backend {
            Backend::Postgres { storage, .. } => consume!(storage, data, signal, concurrency),
            Backend::Sqlite { storage, .. } => consume!(storage, data, signal, concurrency),
        }
    }
}

/// Connection failure of the `SQLite` queue without its source: the message of
/// a `SQLite` open error can quote the URI, including its authority.
#[allow(
    unknown_lints,
    de0706_no_direct_sqlx,
    reason = "ADR 0001 permits the official Apalis SQLx adapters for their private schema; the custom lint is absent on native toolchains."
)]
fn sqlite_unavailable(error: &sqlx::Error) -> anyhow::Error {
    match error
        .as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
    {
        Some(code) => anyhow::anyhow!("SQLite queue database is unavailable (code {code})"),
        None => anyhow::anyhow!("SQLite queue database is unavailable"),
    }
}

#[derive(Clone)]
struct HandlerData {
    handler: Arc<dyn DeliveryHandler>,
    shutdown: CancellationToken,
}

async fn deliver(delivery: Delivery, data: Data<HandlerData>) -> Result<(), BoxDynError> {
    data.handler
        .execute(delivery, data.shutdown.child_token())
        .await
        .context("durable delivery handler failed")
        .map_err(|source| {
            Box::new(DeliveryFailure {
                source: source.into_boxed_dyn_error(),
            }) as BoxDynError
        })
}

// Apalis may persist either Display or Debug. Keep both redacted while retaining
// the backend chain for trusted internal inspection through Error::source().
struct DeliveryFailure {
    source: BoxDynError,
}
impl std::fmt::Display for DeliveryFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("durable delivery failed")
    }
}
impl std::fmt::Debug for DeliveryFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeliveryFailure").finish_non_exhaustive()
    }
}
impl std::error::Error for DeliveryFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "../../tests/unit/apalis_tests.rs"]
mod tests;

#[cfg(all(test, feature = "integration"))]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "../../tests/integration/apalis_tests.rs"]
mod integration_tests;

#[cfg(all(test, feature = "integration"))]
#[cfg_attr(coverage_nightly, coverage(off))]
impl Queue {
    #[expect(
        clippy::panic,
        reason = "Fixture misuse must fail the test immediately."
    )]
    pub(crate) fn test_pool(&self) -> sqlx::PgPool {
        match &self.backend {
            Backend::Postgres { pool, .. } => pool.clone(),
            Backend::Sqlite { .. } => panic!("test_pool is a PostgreSQL fixture"),
        }
    }
}
