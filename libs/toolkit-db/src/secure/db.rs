//! Secure database handle and runner types.
//!
//! This gear provides the primary entry point for secure database access:
//!
//! - [`Db`] is a shared database handle.
//! - [`DbConn`] borrows the handle for non-transactional operations.
//! - [`DbTx`] borrows a transaction for one invocation of its body.
//!
//! # Security model
//!
//! Services pass runners to repositories. A task-local guard prevents
//! [`Db::conn`] from opening a non-transactional runner while polling a
//! transaction body, including through another handle to the same database.
//!
//! ```ignore
//! let user_id = db.transaction(TxConfig::read_write(), async |tx| {
//!     service.create_user(tx, &scope, data).await
//! }).await?;
//! ```

use std::{
    cell::{Cell, RefCell},
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use sea_orm::{DatabaseConnection, DatabaseTransaction};

use super::runner::SeaOrmRunner;
use super::tx_config::{NoRetry, RetryPolicy, TxAccessMode, TxConfig, TxIsolationLevel};
use crate::outbox::OnCommit;
use crate::{DbError, DbHandle};

/// Default attempt budget for [`TxConfig::with_retry`].
///
/// Three attempts is the canonical "small bounded retry" used across
/// CF/Gears that wrap writes in retry-aware transactions
/// (closure-table mutations, hierarchy invariants, write paths under
/// concurrent load). It balances:
///
/// - resilience against transient lock-contention failures detected by
///   [`crate::contention::is_retryable_contention`] (`PostgreSQL`
///   serialization failures / deadlocks, `MySQL`/`InnoDB` deadlocks,
///   `SQLite` `BUSY` / `BUSY_SNAPSHOT`);
/// - bounded latency on the hot path — the success path pays no backoff at
///   all, and even a fully-exhausted retry sequence only ever waits through
///   `RETRY_BACKOFF_MAX`-capped, millisecond-scale delays (see
///   `retry_backoff_delay`), not a real exponential-backoff schedule;
/// - predictable failure semantics — after exhausting attempts the
///   original error is returned, so callers can surface e.g.
///   `503 Service Unavailable`.
pub const DEFAULT_TX_RETRY_ATTEMPTS: u32 = 3;

/// Base delay (milliseconds) for the retry backoff computed by
/// [`retry_backoff_delay`].
///
/// Deliberately tiny: the only job of this delay is to de-synchronize two
/// transactions that just collided, not to add real latency to a path that
/// is already a bounded, small-N retry loop. See [`retry_backoff_delay`]
/// for the full rationale.
const RETRY_BACKOFF_BASE_MS: u64 = 2;

/// Growth factor applied on top of [`RETRY_BACKOFF_BASE_MS`] by
/// [`retry_backoff_delay`]'s [`ExponentialBackoff`](tokio_retry::strategy::ExponentialBackoff).
///
/// With base `2` and factor `5`, pre-jitter delays are `10ms, 20ms, 40ms,
/// …` — i.e. attempt 2 waits up to ~10ms, attempt 3 up to ~20ms, doubling
/// per further attempt (workspace default `DEFAULT_TX_RETRY_ATTEMPTS = 3`
/// only ever reaches the first of these).
const RETRY_BACKOFF_FACTOR: u64 = 5;

/// Upper bound on any single retry backoff delay, in case a caller raises
/// `max_attempts` well above [`DEFAULT_TX_RETRY_ATTEMPTS`].
const RETRY_BACKOFF_MAX: Duration = Duration::from_millis(100);

/// Delay to wait before retrying transaction attempt `next_attempt`
/// (1-based, counting the attempt about to run — so `next_attempt == 2` is
/// the delay before the *second* try, right after the first collided).
///
/// # Why back off at all
///
/// Previously a failed attempt went straight back to
/// `BEGIN` on a retryable contention error, with no delay whatsoever. Two
/// transactions that collide once (e.g. both inserting a first row under
/// the same predicate lock) restart at essentially the same instant; with
/// nothing to de-synchronize them, they are liable to collide again on the
/// very next attempt and burn through the whole (small) attempt budget
/// within a few milliseconds without ever getting staggered. This is the
/// diagnosed root cause of a rare (reported ~1-in-14 runs) flake in a
/// Postgres-backed concurrency test of `cf-gears-resource-group`, where two
/// concurrent `add_membership` calls under `SERIALIZABLE` retry each other
/// into exhaustion instead of the invariant-preserving "one wins, one gets a
/// clean `TenantIncompatibility`" outcome. The failure
/// mode itself did not reproduce in extensive local testing (see the
/// commit message for numbers) -- this fix closes the one genuine gap the
/// diagnosis identified (this is the only retry loop in the workspace with
/// no backoff at all; see `git log --oneline -- libs/toolkit-db/src/advisory_locks.rs`
/// for the sibling lock-retry path, which always had one), on a mechanism
/// that is well established for this class of database contention retry.
///
/// # Why jitter is mandatory
///
/// Without jitter, two competing transactions computing the *same*
/// deterministic delay from the *same* backoff schedule would simply sleep
/// in lockstep and re-collide synchronized, defeating the point of backing
/// off at all. [`tokio_retry::strategy::jitter`] is already a dependency of
/// this crate -- see `advisory_locks::LockManager::try_lock` for its other,
/// pre-existing use in this same module tree -- so reusing it here adds no
/// new dependency; it applies `rand`-backed full jitter (multiplying the
/// delay by a fresh uniform `[0, 1)` sample), which is exactly the
/// de-synchronization primitive contention retries need.
///
/// # Why this shape, this small
///
/// [`ExponentialBackoff`](tokio_retry::strategy::ExponentialBackoff) from
/// `tokio-retry` (already used the same way for advisory-lock retries)
/// gives growth-with-attempt for free. The base/factor are tuned so the
/// *pre-jitter* delay is single-to-double-digit milliseconds even at the
/// first retry point, capped at [`RETRY_BACKOFF_MAX`] — enough to scatter
/// competing retries across a real window, not enough to meaningfully slow
/// down the already-rare contention path. This is unconditional on backend:
/// the same tiny delay is correct whether the caller is retrying a
/// `PostgreSQL` serialization failure, a `MySQL`/`InnoDB` deadlock, or a
/// `SQLite` `database is locked` -- all three benefit equally from not
/// re-colliding in lockstep, and none of them need more than milliseconds
/// of staggering to avoid it.
fn retry_backoff_delay(next_attempt: u32) -> Duration {
    use tokio_retry::strategy::{ExponentialBackoff, jitter};

    debug_assert!(
        next_attempt >= 2,
        "attempt 1 (the first try) is never delayed"
    );
    // 0-based index into the backoff sequence: the delay before attempt 2
    // is the sequence's first element, attempt 3's delay is the second, …
    let index = next_attempt.saturating_sub(2) as usize;

    let base = ExponentialBackoff::from_millis(RETRY_BACKOFF_BASE_MS)
        .factor(RETRY_BACKOFF_FACTOR)
        .max_delay(RETRY_BACKOFF_MAX)
        .nth(index)
        .unwrap_or(RETRY_BACKOFF_MAX);

    jitter(base)
}

/// Where inside a transaction attempt an error originated.
///
/// Exists only so the retry loop's give-up diagnostics
/// can answer "did this fail inside the transactional work, or at commit?"
/// -- the two are indistinguishable from the returned error type `E` alone,
/// since both surface as a plain `Err(e)` to the caller.
#[derive(Clone, Copy, Debug)]
pub(super) enum TxPhase {
    /// `BEGIN` (or `BEGIN ... ISOLATION LEVEL ...`) itself failed.
    Begin,
    /// The transaction body closure returned `Err`.
    Body,
    /// The body succeeded but `COMMIT` failed.
    Commit,
}

/// Keep driver failures intact until the retry decision. Conversion to E can lose
/// the database cause, for example when a service formats it as a string.
pub(super) enum AttemptError<E> {
    Begin(sea_orm::DbErr),
    Body(E),
    Commit(sea_orm::DbErr),
}

impl<E: From<DbError>> AttemptError<E> {
    pub(super) fn phase(&self) -> TxPhase {
        match self {
            Self::Begin(_) => TxPhase::Begin,
            Self::Body(_) => TxPhase::Body,
            Self::Commit(_) => TxPhase::Commit,
        }
    }

    pub(super) fn into_error(self) -> E {
        match self {
            Self::Begin(e) | Self::Commit(e) => E::from(DbError::from(e)),
            Self::Body(e) => e,
        }
    }
}

impl std::fmt::Display for TxPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Begin => "begin",
            Self::Body => "body",
            Self::Commit => "commit",
        })
    }
}

// Task-local guard to detect transaction bypass attempts.
//
// When set to `true`, any call to `Db::conn()` will fail with
// `DbError::ConnRequestedInsideTx`. This prevents code from creating
// non-transactional runners while inside a transaction closure.
tokio::task_local! {
    static IN_TX: Cell<bool>;
    static TX_ID: Cell<u64>;
    static TX_ISOLATION: Cell<Option<TxIsolationLevel>>;
    /// The wakes this transaction's enqueues deferred to its commit. Scoped
    /// fresh by [`with_tx_guard`] per transaction attempt; `defer_to_commit`
    /// adds to it, the transaction exits fire or discard it.
    static TX_ON_COMMIT: RefCell<OnCommit>;
}

/// The identity of a transaction: the address of its `DatabaseTransaction`,
/// stable for as long as the transaction lives. An enqueue defers to a
/// transaction's collector only when both sides name the same address.
fn tx_addr(tx: &DatabaseTransaction) -> usize {
    std::ptr::from_ref(tx) as usize
}

/// Hand `wake` over to the enclosing toolkit transaction's commit collector
/// when `runner` is that transaction, and leave it unchanged otherwise.
///
/// A deferred wake stops being the caller's to fire: the transaction fires it
/// after its own commit and discards it on every other exit, and the handle
/// keeps only the reporting fields plus a cancel flag (`discard()` cancels that
/// wake's fire at commit). A wake from any other runner - a connection, a
/// legacy `SecureTx`, a transaction other than the collector's - stays live:
/// its rows are not this transaction's to announce.
pub fn defer_to_commit(
    runner: &SeaOrmRunner<'_>,
    wake: crate::outbox::Wake,
) -> crate::outbox::Wake {
    let SeaOrmRunner::Tx(tx) = runner else {
        return wake;
    };
    let mut wake = wake;
    // `defer` takes the wake, or leaves it live because the enqueue ran on
    // another transaction. With no collector in scope the wake also stays
    // live. `wake` carries the right handle in every case.
    if TX_ON_COMMIT
        .try_with(|collector| collector.borrow_mut().defer(tx_addr(tx), &mut wake))
        .is_err()
    {
        // No collector scopes this task: the enqueue is not in a toolkit
        // transaction.
    }
    wake
}

/// Source of the ids `with_tx_guard` hands each transaction. Process-wide and
/// monotonic, not persisted or reset -- it only has to be unique for the
/// process's lifetime, to tell two transactions apart within one recorded
/// trace.
static NEXT_TX_ID: AtomicU64 = AtomicU64::new(1);

/// Check if we're currently inside a transaction context.
///
/// Returns `true` if a transaction is active in the current task.
fn is_in_transaction() -> bool {
    IN_TX.try_with(Cell::get).unwrap_or(false)
}

/// Whether the caller is inside a transaction, for query recorders that tag
/// captured SQL as in-tx or out-of-tx.
///
/// Reads the same task-local the guard enforces, so the answer is the one
/// `Db::conn()` acts on rather than a guess from the SQL text.
///
/// Gated behind the `test-support` feature; never used by production code.
#[cfg(feature = "test-support")]
#[must_use]
pub fn in_transaction_for_testing() -> bool {
    is_in_transaction()
}

/// The identity of the transaction the caller is currently inside, or `None`
/// outside any transaction.
///
/// [`in_transaction_for_testing`] alone cannot tell "these two queries ran in
/// the same transaction" from "each ran in a transaction, but not the same
/// one" -- a regression that split one transactional operation into two
/// sequential transactions would still answer `true` for every query either
/// way. This id is fresh every time [`with_tx_guard`] wraps a new attempt, so
/// query recorders can tell those two cases apart.
///
/// Gated behind the `test-support` feature; never used by production code.
#[cfg(feature = "test-support")]
#[must_use]
pub fn transaction_id_for_testing() -> Option<u64> {
    TX_ID.try_with(Cell::get).ok()
}

/// The isolation level the caller *asked for* when opening the transaction the
/// caller is currently inside.
///
/// Two nested `Option`s, and both carry meaning:
///
/// - the outer `None` means "not inside a transaction at all";
/// - `Some(None)` means "inside a transaction opened at the backend default",
///   as requested by `TxConfig::read_write()` without an isolation override;
/// - `Some(Some(level))` means the transaction was opened at `level`.
///
/// This records the *request*, not what the backend did with it. That is the
/// point: `SQLite` is serializable whatever it is told, so a test that asked
/// the engine would pass on `SQLite` no matter which level the service picked,
/// and the thing worth pinning is the service's own choice. An invariant that
/// several code paths must all open `SERIALIZABLE` -- so `PostgreSQL`'s SSI can
/// see them as conflicting -- is otherwise guarded by review alone: downgrading
/// one of them changes no statement, no count, and no result on `SQLite`.
///
/// Gated behind the `test-support` feature; never used by production code.
#[cfg(feature = "test-support")]
#[must_use]
pub fn transaction_isolation_for_testing() -> Option<Option<TxIsolationLevel>> {
    TX_ISOLATION.try_with(Cell::get).ok()
}

/// Name the class of a `SqlErr` without echoing its payload.
///
/// `SqlErr`'s variants carry the driver's message, which on `PostgreSQL` and
/// `MySQL` includes the conflicting column values; the discriminant alone is
/// what a log line can safely say.
fn sql_err_kind(err: Option<&sea_orm::SqlErr>) -> &'static str {
    match err {
        Some(sea_orm::SqlErr::UniqueConstraintViolation(_)) => "unique_constraint_violation",
        Some(sea_orm::SqlErr::ForeignKeyConstraintViolation(_)) => {
            "foreign_key_constraint_violation"
        }
        Some(_) => "other_sql_error",
        None => "not_a_sql_error",
    }
}

/// Execute a closure with the transaction guard set.
///
/// Sets `IN_TX = true` for the duration of the closure, so that any call to
/// `Db::conn()` within it fails rather than silently opening a second
/// connection outside the transaction.
///
/// It also assigns the transaction a process-unique id, records the isolation
/// level it was asked to open at, and scopes a fresh commit collector that
/// carries the transaction's own identity - those three are scoped to the same
/// closure. The id and isolation are read only by the query recorder under
/// `test-support`, though the counter and the task-locals are compiled into
/// every transaction. The collector comes back with the closure's output so the
/// caller can fire it after the commit.
pub(super) fn with_tx_guard<F, T>(
    tx: &DatabaseTransaction,
    isolation: Option<TxIsolationLevel>,
    f: F,
) -> impl Future<Output = (T, OnCommit)>
where
    F: Future<Output = T>,
{
    let id = NEXT_TX_ID.fetch_add(1, Ordering::Relaxed);
    IN_TX.scope(
        Cell::new(true),
        TX_ID.scope(
            Cell::new(id),
            TX_ISOLATION.scope(
                Cell::new(isolation),
                TX_ON_COMMIT.scope(RefCell::new(OnCommit::new(tx_addr(tx))), async move {
                    let output = f.await;
                    let on_commit = TX_ON_COMMIT.try_with(RefCell::take).unwrap_or_default();
                    (output, on_commit)
                }),
            ),
        ),
    )
}

/// Database handle for secure operations.
///
/// # Security
///
/// This type is `Clone` to support ergonomic sharing in runtimes and service containers.
/// Transaction-bypass is still prevented by the task-local guard: any attempt to call
/// `conn()` inside a transaction closure fails with `DbError::ConnRequestedInsideTx`.
///
/// Store the handle at the transaction boundary. Pass `&impl DBRunner` to
/// repository operations so that they use the caller’s transaction.
///
/// # Usage
///
/// ```ignore
/// // At the entrypoint (handler/command)
/// let db: toolkit_db::Db = ctx.db_required()?.into();
///
/// // Pass runner to service methods
/// let conn = db.conn()?;
/// let result = service.do_something(&conn, &scope).await?;
///
/// // Or use a transaction
/// let result = db.transaction(TxConfig::read_write(), async |tx| service.do_something(tx, &scope).await).await?;
/// ```
#[derive(Clone)]
pub struct Db {
    handle: Arc<DbHandle>,
}

impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Db")
            .field("engine", &self.handle.engine())
            .finish_non_exhaustive()
    }
}

impl Db {
    /// **INTERNAL**: Create a new `Db` from an owned `DbHandle`.
    ///
    /// This is typically called by the runtime/context layer, not by service code.
    #[must_use]
    pub(crate) fn new(handle: DbHandle) -> Self {
        Self {
            handle: Arc::new(handle),
        }
    }

    /// **INTERNAL**: Get a privileged `SeaORM` connection clone.
    ///
    /// This must not be exposed to gear code. It exists for infrastructure
    /// (migrations) inside `toolkit-db`.
    pub(crate) fn sea_internal(&self) -> DatabaseConnection {
        self.handle.sea_internal()
    }

    /// Get a reference to the underlying `DbHandle`.
    ///
    /// # Security
    ///
    /// This is `pub(crate)` to allow internal infrastructure access (migrations, etc.)
    /// but prevents service code from extracting the handle.
    /// Create a non-transactional database runner.
    ///
    /// The returned `DbConn` borrows from `self`, ensuring that while a `DbConn`
    /// exists, the `Db` cannot be used for other purposes (like starting a transaction).
    ///
    /// # Errors
    ///
    /// Returns `DbError::ConnRequestedInsideTx` if called from within a transaction
    /// closure. This prevents the transaction bypass vulnerability where code could
    /// create a non-transactional runner that persists writes outside the transaction.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let db: toolkit_db::Db = ctx.db_required()?.into();
    /// let conn = db.conn()?;
    ///
    /// // Use conn for queries
    /// let users = Entity::find()
    ///     .secure()
    ///     .scope_with(&scope)
    ///     .all(&conn)
    ///     .await?;
    /// ```
    ///
    /// The `Result` itself is `#[must_use]`; this method does not add an extra must-use
    /// marker to avoid clippy `double_must_use`.
    pub fn conn(&self) -> Result<DbConn<'_>, DbError> {
        if is_in_transaction() {
            return Err(DbError::ConnRequestedInsideTx);
        }
        Ok(DbConn {
            conn: self.handle.sea_internal_ref(),
            sqlite_begin: self.handle.sqlite_begin_mode(),
        })
    }

    /// Database backend in use (`Postgres` / `MySql` / `Sqlite`).
    ///
    /// Required by [`crate::contention::is_retryable_contention`] to scope
    /// retryable-error detection to the correct engine.
    #[must_use]
    pub fn backend(&self) -> sea_orm::DbBackend {
        self.handle.sea_internal_ref().get_database_backend()
    }

    /// Begin a transaction with the database's default isolation and access mode.
    pub(crate) async fn begin_tx(&self) -> Result<DatabaseTransaction, sea_orm::DbErr> {
        self.begin_tx_with_config(TxConfig::DATABASE_DEFAULTS).await
    }

    /// Begin a transaction with `config`'s isolation and access mode. On a `SQLite`
    /// database with `transaction_mode=immediate`, one that may write begins
    /// `IMMEDIATE` (see `tx_begin`). The outbox workers begin theirs here too.
    pub(crate) async fn begin_tx_with_config(
        &self,
        config: TxConfig,
    ) -> Result<DatabaseTransaction, sea_orm::DbErr> {
        crate::tx_begin::begin(
            self.handle.sea_internal_ref(),
            config.isolation.map(Into::into),
            config.access_mode.map(Into::into),
            self.handle.sqlite_begin_mode(),
        )
        .await
    }

    /// **Test support**: close the pool and wait until each of its connections has closed.
    ///
    /// Dropping the last `Db` closes the pool too, but in the background: a
    /// `SQLite` connection can still hold the file (finishing its WAL checkpoint)
    /// when the next connection opens it, and that open fails with `database is
    /// locked`. A test that reopens a file database calls this first.
    ///
    /// It closes the pool every clone of this `Db` shares (a manager-cached `Db`
    /// included), so it is not for service code; and it waits for checked-out
    /// connections, so calling it while this task holds a transaction or
    /// `DbConn` on the pool never returns. It does not close the dedicated
    /// advisory-lock session that `PostgreSQL` and `MySQL` keep beside the pool.
    ///
    /// # Errors
    ///
    /// Returns an error if the driver fails to close the pool.
    #[cfg(feature = "test-support")]
    pub async fn close(&self) -> Result<(), DbError> {
        self.handle
            .sea_internal_ref()
            .close_by_ref()
            .await
            .map_err(DbError::from)
    }

    // --- Advisory locks (forwarded, no `DbHandle` exposure) ---

    /// Acquire an advisory lock with the given key and gear namespace.
    ///
    /// # Errors
    /// Returns an error if the lock cannot be acquired.
    pub async fn lock(&self, gear: &str, key: &str) -> crate::Result<crate::DbLockGuard> {
        self.handle.lock(gear, key).await
    }

    /// Remove a lock marker left by a process that died holding `key`, so the
    /// key can be acquired again. Only meaningful for the file backend behind
    /// `SQLite`; a no-op elsewhere. Returns whether a marker was removed.
    ///
    /// Start-up only: nothing checks whether the holder is still alive, so a
    /// call from a request path would break a lock a live process holds.
    ///
    /// # Errors
    /// Returns an error if a marker exists but cannot be removed.
    pub async fn remove_lock_marker_at_startup(
        &self,
        gear: &str,
        key: &str,
    ) -> crate::Result<bool> {
        self.handle.remove_lock_marker_at_startup(gear, key).await
    }

    /// Try to acquire an advisory lock with configurable retry/backoff policy.
    ///
    /// # Errors
    /// Returns an error if an unrecoverable lock error occurs.
    pub async fn try_lock(
        &self,
        gear: &str,
        key: &str,
        config: crate::LockConfig,
    ) -> crate::Result<Option<crate::DbLockGuard>> {
        self.handle.try_lock(gear, key, config).await
    }

    /// Give the retry loop the original error and the phase that failed.
    async fn run_transaction<F, T, E>(
        &self,
        tx_config: TxConfig,
        f: F,
    ) -> Result<T, AttemptError<E>>
    where
        E: Send + 'static,
        F: for<'a, 'b> AsyncFnOnce(&'a DbTx<'b>) -> Result<T, E> + Send,
        T: Send + 'static,
    {
        let txn = self
            .begin_tx_with_config(tx_config)
            .await
            .map_err(AttemptError::Begin)?;
        let tx = DbTx {
            tx: &txn,
            access_mode: tx_config.access_mode.unwrap_or_default(),
        };

        // Run the closure with the transaction guard set
        let (res, on_commit) =
            with_tx_guard(&txn, tx_config.isolation, async { f(&tx).await }).await;

        Self::finish_attempt(txn, res, on_commit).await
    }

    /// Finalize one guarded attempt from either callback interface.
    pub(super) async fn finish_attempt<T, E>(
        txn: DatabaseTransaction,
        res: Result<T, E>,
        on_commit: OnCommit,
    ) -> Result<T, AttemptError<E>> {
        match res {
            Ok(v) => match txn.commit().await {
                Ok(()) => {
                    on_commit.fire();
                    Ok(v)
                }
                Err(commit_err) => {
                    on_commit.discard();
                    Err(AttemptError::Commit(commit_err))
                }
            },
            Err(e) => {
                _ = txn.rollback().await;
                on_commit.discard();
                Err(AttemptError::Body(e))
            }
        }
    }

    /// Retry with a fresh transaction and commit collector on each attempt.
    ///
    /// # Give-up diagnostics
    ///
    /// Both ways this can give up and return `Err` -- exhausting the attempt
    /// budget on a recognized contention error, and receiving a database
    /// error that [`crate::contention::is_retryable_contention`] does *not*
    /// recognize as retryable -- look identical to a caller (a plain `Err`),
    /// but have different fixes (raise the budget / investigate contention
    /// vs. extend the contention classifier). To make them distinguishable
    /// without changing the returned value, both emit a structured
    /// [`tracing`] event (`ERROR` for budget exhaustion, `WARN` for an
    /// unrecognized error) carrying the attempt number, the budget, the
    /// backend, the `retryable` flag, which phase of the transaction failed
    /// (begin/body/commit), and the *class* of `SeaORM`'s best-effort
    /// `sql_err()` classification. Deliberately not the driver's message:
    /// on `PostgreSQL` and `MySQL` a constraint violation embeds the
    /// conflicting column values, and this is shared infrastructure whose
    /// logs every gear inherits. Emitted for driver errors during begin or commit
    /// and for body errors with a retry source -- a plain non-database domain error was never a retry
    /// candidate, so logging it here on every occurrence would drown both
    /// outcomes above in noise.
    ///
    /// # Errors
    ///
    /// Returns `E` if the transaction fails (after retries) or if any
    /// infrastructure error mapped from `DbError` occurs.
    async fn retry_transaction<T, E, F>(&self, config: TxConfig, max: u32, body: F) -> Result<T, E>
    where
        E: crate::HasRetrySource + Send + 'static,
        T: Send + 'static,
        F: for<'a, 'b> AsyncFnOnce(&'a DbTx<'b>) -> Result<T, E> + Copy + Send,
    {
        let mut attempt = 1;
        loop {
            match self.run_transaction(config, body).await {
                Ok(value) => return Ok(value),
                Err(error) => {
                    let source = match &error {
                        AttemptError::Begin(raw) | AttemptError::Commit(raw) => Some(raw),
                        AttemptError::Body(e) => e.retry_source().map(|source| source.0),
                    };
                    let Some(delay) = self.retry_delay(attempt, max, error.phase(), source) else {
                        return Err(error.into_error());
                    };
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
            }
        }
    }

    /// The two callback contracts share classification, budget, telemetry and backoff.
    pub(super) fn retry_delay(
        &self,
        attempt: u32,
        max: u32,
        phase: TxPhase,
        db_err: Option<&sea_orm::DbErr>,
    ) -> Option<Duration> {
        let backend = self.backend();
        let retryable = db_err
            .is_some_and(|db_err| crate::contention::is_retryable_contention(backend, db_err));
        if retryable && attempt < max {
            let next_attempt = attempt + 1;
            let delay = retry_backoff_delay(next_attempt);
            tracing::warn!(
                attempt,
                max_attempts = max,
                delay = ?delay,
                "retrying transaction after retryable failure"
            );
            // Small jittered backoff so two transactions that
            // just collided don't restart in lockstep and
            // collide again -- see `retry_backoff_delay`.
            return Some(delay);
        }

        // Only a recognized database error is worth a give-up
        // event: a plain domain error unrelated to the database
        // (validation failure, not-found, ...) was never a retry
        // candidate in the first place -- logging every such
        // exit here would drown the two outcomes this exists to
        // make visible in routine noise.
        if let Some(db_err) = db_err {
            if retryable {
                // attempt >= max here: this *was* a recognized
                // contention error, but the budget ran out
                // before another attempt was possible -- the
                // scenario `retry_backoff_delay`'s doc comment
                // diagnosed (and this backoff was meant to
                // prevent) for
                // `membership_first_write_race_exactly_one_tenant_wins`.
                tracing::error!(
                    attempt,
                    max_attempts = max,
                    backend = ?backend,
                    phase = %phase,
                    retryable,
                    // Same reasoning as the WARN arm below, and
                    // the same two fields: neither `DbErr`'s
                    // `Display` nor `SqlErr`'s payload may reach
                    // a log line from shared infrastructure. This
                    // arm runs at ERROR, so it is the more likely
                    // of the two to be shipped and retained.
                    sql_err = sql_err_kind(db_err.sql_err().as_ref()),
                    "transaction retry budget exhausted"
                );
            } else {
                // `is_retryable_contention` looked at this exact
                // error and said no. Distinct from budget
                // exhaustion above: the fix here, if any, is in
                // that classifier, not in the attempt budget or
                // backoff.
                tracing::warn!(
                    attempt,
                    max_attempts = max,
                    backend = ?backend,
                    phase = %phase,
                    retryable,
                    // Only the classification, never the driver's
                    // message. Both `DbErr`'s `Display` and
                    // `SqlErr`'s payload embed the offending
                    // values on PostgreSQL and MySQL -- a unique
                    // violation renders as
                    // `Key (email)=(user@example.com) already
                    // exists`. This is shared infrastructure, so
                    // that would put user data in the logs of
                    // every gear that opens a transaction. The
                    // error itself is returned to the caller,
                    // which is where the detail belongs.
                    sql_err = sql_err_kind(db_err.sql_err().as_ref()),
                    "transaction failed with a database error not recognized as retryable"
                );
            }
        }

        None
    }

    /// How full the connection pool is now, for a gauge or a log line: open
    /// connections, how many of them are idle, and the configured ceiling.
    ///
    /// Cheap enough to call on every metrics collection: it reads the pool's
    /// counters, takes no connection and runs no query. `None` when the
    /// handle holds no `sqlx` pool (a disconnected or mock connection, or a
    /// backend whose feature is off).
    #[must_use]
    pub fn pool_stats(&self) -> Option<PoolStats> {
        use sea_orm::DatabaseConnectionType as Inner;

        let sea = self.handle.sea_internal_ref();
        // The variant is matched first so the accessor below, which panics on
        // any other kind of connection, is only reached for its own.
        match &sea.inner {
            #[cfg(feature = "pg")]
            Inner::SqlxPostgresPoolConnection(_) => {
                Some(PoolStats::of(sea.get_postgres_connection_pool()))
            }
            #[cfg(feature = "mysql")]
            Inner::SqlxMySqlPoolConnection(_) => {
                Some(PoolStats::of(sea.get_mysql_connection_pool()))
            }
            #[cfg(feature = "sqlite")]
            Inner::SqlxSqlitePoolConnection(_) => {
                Some(PoolStats::of(sea.get_sqlite_connection_pool()))
            }
            #[allow(
                unreachable_patterns,
                reason = "reachable or not by which backend features are enabled"
            )]
            _ => None,
        }
    }

    /// Return database engine identifier for logging/tracing.
    #[must_use]
    pub fn db_engine(&self) -> &'static str {
        use sea_orm::DbBackend;

        match self.handle.sea_internal_ref().get_database_backend() {
            DbBackend::Postgres => "postgres",
            DbBackend::MySql => "mysql",
            DbBackend::Sqlite => "sqlite",
            _ => "unknown",
        }
    }
}

/// A snapshot of a [`Db`]'s connection pool, from [`Db::pool_stats`].
///
/// `size - idle` connections are checked out. A pool that sits at `size ==
/// max` with `idle == 0` is saturated: the next caller waits, up to the
/// configured acquire timeout, for one to come back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PoolStats {
    /// Connections open now, idle or checked out.
    pub size: u32,
    /// Open connections nobody holds.
    pub idle: u32,
    /// The configured ceiling (`max_conns`).
    pub max: u32,
}

impl PoolStats {
    /// Connections checked out now.
    #[must_use]
    pub fn in_use(&self) -> u32 {
        self.size.saturating_sub(self.idle)
    }

    #[cfg(any(feature = "pg", feature = "mysql", feature = "sqlite"))]
    fn of<DB: sqlx::Database>(pool: &sqlx::Pool<DB>) -> Self {
        Self {
            size: pool.size(),
            idle: u32::try_from(pool.num_idle()).unwrap_or(u32::MAX),
            max: pool.options().get_max_connections(),
        }
    }
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for super::TxConfig {}
    impl Sealed for super::TxConfig<super::RetryPolicy> {}
}

/// The supported [`TxConfig`] states for a particular transaction body and error.
/// The compiler selects the implementation from the configuration.
#[diagnostic::on_unimplemented(
    note = "Retries require a Copy closure and an error implementing HasRetrySource. Borrow captures with `async |tx| ...` or pass `&body` for a reusable closure."
)]
pub trait TransactionConfig<F, T, E>: sealed::Sealed {
    #[doc(hidden)]
    fn execute(self, db: &Db, body: F) -> impl Future<Output = Result<T, E>>;
}

impl<F, T, E> TransactionConfig<F, T, E> for TxConfig
where
    F: for<'a, 'b> AsyncFnOnce(&'a DbTx<'b>) -> Result<T, E> + Send,
    T: Send + 'static,
    E: From<DbError> + Send + 'static,
{
    async fn execute(self, db: &Db, body: F) -> Result<T, E> {
        db.run_transaction(self, body)
            .await
            .map_err(AttemptError::into_error)
    }
}

// Keep the diagnostic on TransactionConfig. Otherwise rustc recommends
// removing with_retry() when a capture fails the nested Copy bound.
#[diagnostic::do_not_recommend]
impl<F, T, E> TransactionConfig<F, T, E> for TxConfig<RetryPolicy>
where
    F: for<'a, 'b> AsyncFnOnce(&'a DbTx<'b>) -> Result<T, E> + Copy + Send,
    T: Send + 'static,
    E: crate::HasRetrySource + Send + 'static,
{
    fn execute(self, db: &Db, body: F) -> impl Future<Output = Result<T, E>> {
        let TxConfig {
            isolation,
            access_mode,
            retry,
        } = self;
        let config = TxConfig {
            isolation,
            access_mode,
            retry: NoRetry,
        };
        db.retry_transaction(config, retry.max_attempts, body)
    }
}

/// Non-transactional database runner.
///
/// This type borrows from a [`Db`] and can be used to execute queries outside
/// of a transaction context.
///
/// # Security
///
/// - NOT `Clone`: Cannot be duplicated
/// - Borrows the database handle for non-transactional work
/// - Cannot be constructed by user code: Only `Db::conn()` creates it
///
/// # Example
///
/// ```ignore
/// let conn = db.conn()?;
///
/// let users = Entity::find()
///     .secure()
///     .scope_with(&scope)
///     .all(&conn)
///     .await?;
/// ```
pub struct DbConn<'a> {
    /// Underlying connection borrowed for the lifetime of this handle.
    pub(crate) conn: &'a DatabaseConnection,
    /// How a top-level transaction on `conn` begins on `SQLite`: the database's
    /// `transaction_mode`.
    pub(crate) sqlite_begin: crate::tx_begin::SqliteBeginMode,
}

impl std::fmt::Debug for DbConn<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbConn").finish_non_exhaustive()
    }
}

/// Transactional database runner.
///
/// This type is only available inside a transaction closure and represents
/// an active database transaction.
///
/// # Security
///
/// - NOT `Clone`: Cannot be duplicated
/// - Lifetime-bound: Cannot escape the transaction closure
/// - Cannot be constructed by user code: Only `Db::transaction()` creates it
///
/// # Example
///
/// ```ignore
/// db.transaction(TxConfig::read_write(), async |tx| {
///     secure_insert::<Entity>(model, &scope, tx).await?;
///     Ok::<_, DbError>(())
/// }).await?;
/// ```
pub struct DbTx<'a> {
    /// Underlying transaction borrowed for the lifetime of this handle.
    pub(crate) tx: &'a DatabaseTransaction,
    /// Mode enforced by the runner before issuing a write on this handle.
    pub(crate) access_mode: TxAccessMode,
}

impl std::fmt::Debug for DbTx<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbTx").finish_non_exhaustive()
    }
}

impl Db {
    /// Run an async closure with an explicit read-only or read-write configuration.
    ///
    /// The closure can borrow its inputs. Calls to [`Db::conn`] from inside the
    /// transaction body fail with [`DbError::ConnRequestedInsideTx`].
    /// The returned future is `Send` when the concrete closure future is `Send`.
    /// A generic wrapper cannot infer this from `F: Send` alone.
    ///
    /// A [`TxConfig::read_only`] handle rejects mutations through `SecureORM`
    /// and the outbox. [`TxConfig::read_write`] respects session defaults.
    /// Execute once by default, or retry on contention with [`TxConfig::with_retry`].
    /// Only retryable configurations require a `Copy` closure and [`crate::HasRetrySource`].
    /// Each attempt has a fresh transaction. Keep external effects outside the closure.
    ///
    /// # Cancellation
    ///
    /// This operation is not cancel-safe. Dropping the future during commit can
    /// leave the outcome unknown. Dropping it during backoff stops further attempts.
    ///
    /// # Errors
    ///
    /// Returns the last closure, begin or commit error.
    pub fn transaction<F, T, E>(
        &self,
        config: impl TransactionConfig<F, T, E>,
        body: F,
    ) -> impl Future<Output = Result<T, E>>
    where
        F: for<'a, 'b> AsyncFnOnce(&'a DbTx<'b>) -> Result<T, E> + Send,
        T: Send + 'static,
        E: From<DbError> + Send + 'static,
    {
        config.execute(self, body)
    }
}

// NOTE: tests for `Db` live under `libs/toolkit-db/tests/` so they can be gated per-backend
// without creating feature-specific unused-import warnings in this gear.
//
// `retry_backoff_delay` is the exception: it's pure `Duration` arithmetic
// with no backend dependency (no `pg`/`sqlite`/`mysql` feature needed, no
// I/O, no actual sleeping), so it's tested in-place instead -- same pattern
// `contention.rs` uses for its own backend-agnostic pure logic in this
// crate. These tests never call `tokio::time::sleep`, so they're
// synchronous, deterministic, and effectively instantaneous.
#[cfg(test)]
mod tests {
    use super::{
        PoolStats, RETRY_BACKOFF_BASE_MS, RETRY_BACKOFF_FACTOR, RETRY_BACKOFF_MAX, TxPhase,
        retry_backoff_delay, sql_err_kind,
    };
    use std::collections::HashSet;
    use std::time::Duration;

    /// The two counters are read one after the other, so for a moment they can
    /// disagree; the difference stops at zero instead of wrapping.
    #[test]
    fn in_use_is_open_less_idle_and_never_below_zero() {
        let of = |size, idle| PoolStats { size, idle, max: 8 }.in_use();
        assert_eq!(of(5, 2), 3);
        assert_eq!(of(1, 2), 0);
    }

    /// The deterministic pre-jitter ceiling for a given `next_attempt`,
    /// computed independently of `retry_backoff_delay` from the same
    /// constants, so this test doesn't just re-execute the production
    /// formula and trivially agree with itself.
    fn pre_jitter_ceiling(next_attempt: u32) -> Duration {
        let power = next_attempt.saturating_sub(2);
        let millis = RETRY_BACKOFF_BASE_MS
            .saturating_pow(power + 1)
            .saturating_mul(RETRY_BACKOFF_FACTOR);
        Duration::from_millis(millis).min(RETRY_BACKOFF_MAX)
    }

    #[test]
    fn delay_is_bounded_by_the_pre_jitter_ceiling() {
        // Full jitter (`tokio_retry::strategy::jitter`) multiplies by a
        // uniform `[0, 1)` sample, so every observed delay must fall in
        // `[0, ceiling]` -- never above it, never negative (Duration can't
        // be negative, but this also guards against an accidental >1.0
        // multiplier creeping in).
        for next_attempt in 2..=6 {
            let ceiling = pre_jitter_ceiling(next_attempt);
            for _ in 0..200 {
                let delay = retry_backoff_delay(next_attempt);
                assert!(
                    delay <= ceiling,
                    "attempt {next_attempt}: delay {delay:?} exceeded ceiling {ceiling:?}"
                );
            }
        }
    }

    #[test]
    fn delay_grows_with_attempt_number() {
        // Exercises `retry_backoff_delay` itself, not `pre_jitter_ceiling` --
        // that helper is deterministic by construction and would just prove
        // this crate can multiply and cap, telling us nothing about the
        // production function. A single sample from each attempt isn't
        // enough either: full jitter draws uniformly from `[0, ceiling]`, so
        // one attempt-5 sample can easily land below one attempt-2 sample.
        // The max of many samples converges to the ceiling instead, so
        // comparing maxima is a randomized stand-in for comparing ceilings.
        // Attempt 2's pre-jitter ceiling is 10ms, attempt 5's is 80ms (see
        // `pre_jitter_ceiling`); with 200 samples each, the chance that
        // max(attempt 5) fails to exceed max(attempt 2) is bounded by
        // `(10/80)^200`, indistinguishable from zero.
        const SAMPLES: usize = 200;
        let max_2 = (0..SAMPLES)
            .map(|_| retry_backoff_delay(2))
            .max()
            .expect("SAMPLES > 0");
        let max_5 = (0..SAMPLES)
            .map(|_| retry_backoff_delay(5))
            .max()
            .expect("SAMPLES > 0");
        assert!(
            max_5 > max_2,
            "expected attempt 5's backoff to exceed attempt 2's over {SAMPLES} samples: \
             max_2={max_2:?}, max_5={max_5:?}"
        );
    }

    #[test]
    fn delay_stays_small() {
        // Order-of-magnitude guard: the whole point of this backoff is to
        // desynchronize retries without adding real latency, so even the
        // worst case (attempt exhaustion with a caller-raised max_attempts)
        // must stay well under a second.
        for next_attempt in 2..=10 {
            assert!(
                retry_backoff_delay(next_attempt) <= RETRY_BACKOFF_MAX,
                "attempt {next_attempt} exceeded RETRY_BACKOFF_MAX"
            );
        }
        assert!(RETRY_BACKOFF_MAX <= Duration::from_millis(500));
    }

    #[test]
    fn jitter_is_actually_applied() {
        // If jitter were accidentally dropped (e.g. a refactor that calls
        // the base strategy directly), every sample for a fixed
        // `next_attempt` would come back identical. Full jitter over a
        // continuous `[0, 1)` sample makes repeated exact ties
        // astronomically unlikely, so requiring >1 distinct value across
        // 100 samples is a robust, non-flaky way to prove randomization is
        // wired in without asserting on any specific duration.
        let samples: HashSet<Duration> = (0..100).map(|_| retry_backoff_delay(2)).collect();
        assert!(
            samples.len() > 1,
            "expected jittered delays to vary, got {} identical samples",
            100 - samples.len() + 1
        );
    }

    #[test]
    #[should_panic(expected = "attempt 1 (the first try) is never delayed")]
    fn debug_assert_catches_delaying_the_first_attempt() {
        // `next_attempt` is 1-based counting the attempt about to run;
        // attempt 1 is the first try and must never be delayed (that would
        // put latency on the success path). This only fires in debug
        // builds (`debug_assert!`), which is how `cargo test` runs.
        let _ = retry_backoff_delay(1);
    }

    // `TxPhase` and `sql_err_kind` exist only to label a give-up log line.
    // Nothing asserts on them, so nothing would notice a label going wrong --
    // and a mislabelled phase or an error class that reads
    // "not_a_sql_error" for a constraint violation is exactly the kind of
    // thing that misleads whoever is reading the log during an incident.

    #[test]
    fn tx_phase_labels_are_distinct_and_lowercase() {
        let labels: Vec<String> = [TxPhase::Begin, TxPhase::Body, TxPhase::Commit]
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(labels, vec!["begin", "body", "commit"]);
    }

    #[test]
    fn sql_err_kind_names_the_class_and_never_the_values() {
        // The payload of each variant carries the offending values on
        // PostgreSQL and MySQL; the point of this function is that none of it
        // reaches the log line.
        let unique = sea_orm::SqlErr::UniqueConstraintViolation(
            "Key (email)=(user@example.com) already exists".to_owned(),
        );
        let fk = sea_orm::SqlErr::ForeignKeyConstraintViolation(
            "Key (gts_type_id)=(7) is still referenced".to_owned(),
        );

        assert_eq!(sql_err_kind(Some(&unique)), "unique_constraint_violation");
        assert_eq!(sql_err_kind(Some(&fk)), "foreign_key_constraint_violation");
        assert_eq!(sql_err_kind(None), "not_a_sql_error");

        for kind in [
            sql_err_kind(Some(&unique)),
            sql_err_kind(Some(&fk)),
            sql_err_kind(None),
        ] {
            assert!(
                !kind.contains('@') && !kind.contains('='),
                "the class name must not carry a value: {kind}"
            );
        }
    }
}
