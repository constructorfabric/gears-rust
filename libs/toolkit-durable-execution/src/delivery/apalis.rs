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

/// How the `SQLite` worker is restarted after it lost the file's lock.
#[derive(Clone, Copy)]
pub(super) struct SqliteRestart {
    /// First pause; doubled per consecutive failure.
    pub(super) min: std::time::Duration,
    /// Longest pause. A worker that ran at least this long was healthy, and
    /// the failure count starts again.
    pub(super) max: std::time::Duration,
    /// Consecutive failures after which the worker error is returned.
    pub(super) limit: u32,
}

/// With the busy timeout this fails the runtime after about two minutes of a
/// lock that never clears.
const SQLITE_RESTART: SqliteRestart = SqliteRestart {
    min: std::time::Duration::from_secs(1),
    max: std::time::Duration::from_secs(30),
    limit: 8,
};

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

        // A pool wait must stay well below the restart limit's healthy-run
        // threshold: a worker that only waited for a connection would
        // otherwise look like a healthy one. It also bounds the first
        // connection, which opens the file and switches it to WAL, so it is
        // a fixed value and does not follow a shorter lock wait.
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(4)
            .acquire_timeout(SQLITE_BUSY_TIMEOUT)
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
        self.run_with(handler, shutdown, concurrency, SQLITE_RESTART)
            .await
    }

    pub(super) async fn run_with(
        self,
        handler: Arc<dyn DeliveryHandler>,
        shutdown: CancellationToken,
        concurrency: usize,
        restart: SqliteRestart,
    ) -> anyhow::Result<()> {
        match self.backend {
            Backend::Postgres { storage, .. } => {
                let data = HandlerData {
                    handler,
                    shutdown: shutdown.clone(),
                    detached: None,
                };
                consume!(storage, data, stop_signal(shutdown), concurrency)
                    .map_err(anyhow::Error::from)
            }
            Backend::Sqlite { storage, .. } => {
                let detached = Detached {
                    tasks: tokio_util::task::TaskTracker::new(),
                    permits: Arc::new(tokio::sync::Semaphore::new(concurrency)),
                    abort: CancellationToken::new(),
                };
                let data = HandlerData {
                    handler,
                    shutdown: shutdown.clone(),
                    detached: Some(detached.clone()),
                };
                // Dropping this future must stop the handlers too, as it did
                // when they ran inside the worker. On the normal path the guard
                // fires after every handler has finished.
                let _abort_on_drop = detached.abort.clone().drop_guard();
                let result = supervise_sqlite(storage, data, shutdown, concurrency, restart).await;
                // Handlers that outlived their worker stop with the shutdown
                // token; after a worker failure nothing would wait for them.
                if result.is_err() {
                    detached.abort.cancel();
                }
                detached.tasks.close();
                detached.tasks.wait().await;
                result
            }
        }
    }
}

async fn stop_signal(shutdown: CancellationToken) -> Result<(), WorkerError> {
    shutdown.cancelled().await;
    Ok(())
}

/// Runs `SQLite` workers one after another until shutdown or a failure that is
/// not lock contention.
///
/// Apalis ends a worker on the first backend poll error. Another connection
/// can hold the file's write lock longer than the busy timeout (a backup, a
/// checkpoint), so that error is transient: a new worker is started after a
/// pause. Handlers run as tasks of their own and are not affected. A lock that
/// does not clear within `restart.limit` consecutive workers is returned as
/// the worker's error.
async fn supervise_sqlite(
    storage: SqliteStorage<Delivery>,
    data: HandlerData,
    shutdown: CancellationToken,
    concurrency: usize,
    restart: SqliteRestart,
) -> anyhow::Result<()> {
    let mut pause = restart.min;
    let mut failures = 0_u32;
    loop {
        let started = std::time::Instant::now();
        let result = consume!(
            storage.clone(),
            data.clone(),
            stop_signal(shutdown.clone()),
            concurrency
        );
        let error = match result {
            Err(error) if sqlite_lock_contention(&error) => error,
            other => return other.map_err(anyhow::Error::from),
        };
        // A worker that closes under a held lock reports the same error;
        // during shutdown that is a clean stop.
        if shutdown.is_cancelled() {
            return Ok(());
        }
        if started.elapsed() >= restart.max {
            pause = restart.min;
            failures = 0;
        }
        failures = failures.saturating_add(1);
        if failures >= restart.limit {
            return Err(anyhow::Error::from(error)
                .context("SQLite queue database stayed locked; queue worker stopped"));
        }
        tracing::warn!(
            error = %error,
            consecutive_failures = failures,
            retry_in_ms = u64::try_from(pause.as_millis()).unwrap_or(u64::MAX),
            "durable SQLite queue worker lost the database lock; restarting"
        );
        tokio::select! {
            () = shutdown.cancelled() => return Ok(()),
            () = tokio::time::sleep(pause) => {}
        }
        pause = pause.saturating_mul(2).min(restart.max);
    }
}

/// Whether a worker failure is `SQLITE_BUSY` or `SQLITE_LOCKED` from the
/// queue file, or a pool wait that timed out behind such a lock.
#[allow(
    unknown_lints,
    de0706_no_direct_sqlx,
    reason = "ADR 0001 permits the official Apalis SQLx adapters for their private schema; the custom lint is absent on native toolchains."
)]
fn sqlite_lock_contention(error: &WorkerError) -> bool {
    // Apalis wraps the adapter's poll error in `DurableError`, which exposes
    // no `source()`, so the wrapper is matched by its concrete type.
    type Poll =
        apalis_core::backend::finalize::DurableError<apalis_sqlite::Error, serde_json::Error>;
    let WorkerError::BackendError(source) = error else {
        return false;
    };
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(source.as_ref());
    while let Some(error) = current {
        let adapter = match error.downcast_ref::<Poll>() {
            Some(Poll::PollNextError(adapter)) => Some(adapter),
            Some(_) => return false,
            None => error.downcast_ref::<apalis_sqlite::Error>(),
        };
        let database = match adapter {
            Some(apalis_sqlite::Error::Database(database)) => Some(database),
            Some(_) => return false,
            None => error.downcast_ref::<sqlx::Error>(),
        };
        if let Some(database) = database {
            return sqlite_error_is_lock(database);
        }
        current = error.source();
    }
    false
}

#[allow(
    unknown_lints,
    de0706_no_direct_sqlx,
    reason = "ADR 0001 permits the official Apalis SQLx adapters for their private schema; the custom lint is absent on native toolchains."
)]
fn sqlite_error_is_lock(error: &sqlx::Error) -> bool {
    if matches!(error, sqlx::Error::PoolTimedOut) {
        return true;
    }
    // SQLx reports the extended result code; its low byte is the primary one:
    // 5 is SQLITE_BUSY, 6 is SQLITE_LOCKED.
    error
        .as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
        .and_then(|code| code.parse::<u32>().ok())
        .is_some_and(|code| matches!(code & 0xff, 5 | 6))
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
    /// Set for `SQLite`: handlers run outside the worker that fetched them.
    detached: Option<Detached>,
}

/// Handler tasks that outlive a restarted `SQLite` worker. Dropping a worker
/// drops its in-flight futures; an activity dropped that way would keep its
/// journal claim until the lease expired and lose an attempt to a queue lock.
#[derive(Clone)]
struct Detached {
    tasks: tokio_util::task::TaskTracker,
    /// Caps running handlers across worker restarts.
    permits: Arc<tokio::sync::Semaphore>,
    /// Cancelled when the queue stops on a worker failure.
    abort: CancellationToken,
}

async fn deliver(delivery: Delivery, data: Data<HandlerData>) -> Result<(), BoxDynError> {
    let result = match &data.detached {
        None => {
            data.handler
                .execute(delivery, data.shutdown.child_token())
                .await
        }
        Some(detached) => deliver_detached(delivery, &data, detached).await,
    };
    result
        .context("durable delivery handler failed")
        .map_err(|source| {
            Box::new(DeliveryFailure {
                source: source.into_boxed_dyn_error(),
            }) as BoxDynError
        })
}

async fn deliver_detached(
    delivery: Delivery,
    data: &HandlerData,
    detached: &Detached,
) -> anyhow::Result<()> {
    let permit = detached
        .permits
        .clone()
        .acquire_owned()
        .await
        .context("durable queue is stopping")?;
    let handler = data.handler.clone();
    let shutdown = data.shutdown.child_token();
    let abort = detached.abort.clone();
    let (done, outcome) = tokio::sync::oneshot::channel();
    detached.tasks.spawn(async move {
        let _permit = permit;
        // Abort first: a task scheduled after the queue was dropped must
        // not start its handler.
        let result = tokio::select! {
            biased;
            () = abort.cancelled() => return,
            result = handler.execute(delivery, shutdown) => result,
        };
        // The receiver is gone when the worker was restarted meanwhile. The
        // journal already holds the outcome; a transport failure is retried
        // by journal reconciliation. Backend errors can carry SQL values, so
        // only the fact is logged.
        if let Err(Err(_)) = done.send(result) {
            tracing::warn!("durable delivery failed after its queue worker was restarted");
        }
    });
    outcome
        .await
        .map_err(|_| anyhow::anyhow!("durable delivery was aborted"))?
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
