//! Telling a transaction the database rolled back for another writer from
//! one that failed.
//!
//! The engine keeps one lock order (DESIGN §3.7), and the database may
//! still give up a transaction: a deadlock the order does not cover, a
//! serialization failure, a `SQLite` file another connection writes to.
//! Nothing is wrong with the request then, and nothing was written. The
//! service runs the whole transaction again, a bounded number of times
//! (`domain::service::retried`); for a claim it counts as a lost race.
//!
//! A database that could not be reached is told apart here too: no
//! connection was free in time, the connection was lost, the database
//! starts, stops or takes no more connections. That is no failure of the
//! engine either, and it answers `503` and not `500`. It is not run again
//! by the engine: a connection that was lost while a transaction was
//! committed leaves open whether the write is stored, and the engine's
//! guarded writes would then answer the second run with a refusal.
//!
//! The error is told apart here, where it still has its type: the errors
//! of the domain carry no type of the database.

use sea_orm::{DbBackend, DbErr};
use toolkit_db::DbError;
use toolkit_db::contention::is_retryable_contention;
use toolkit_db::secure::ScopeError;

use crate::domain::error::DomainError;
use crate::domain::repos::StoreError;

/// Whether the database gave the transaction up for another one.
///
/// The classifier of toolkit-db wants the kind of the database, which is
/// not known where an error is converted. The signs of the three kinds do
/// not overlap in a way that matters: each of them means "run the
/// transaction again" on its own database, and a wrong "yes" costs a
/// transaction that was rolled back anyway one more try.
#[must_use]
pub fn is_contention(error: &DbErr) -> bool {
    [DbBackend::Postgres, DbBackend::MySql, DbBackend::Sqlite]
        .into_iter()
        .any(|backend| is_retryable_contention(backend, error))
}

/// What the driver says when it could not talk to the database. The text
/// is the start of the message of `sqlx`: its error type is not named
/// here, because the gear is built without a driver of its own (the
/// server that hosts it picks the database).
const NO_CONNECTION: [&str; 5] = [
    "error communicating with database",
    "error occurred while attempting to establish a TLS connection",
    "pool timed out while waiting for an open connection",
    "attempted to acquire a connection on a closed pool",
    "attempted to communicate with a crashed background worker",
];

/// How `sqlx` starts the message of an error the database answered with.
const ANSWERED: &str = "error returned from database: ";

/// What a database answers when it takes no statement now: `PostgreSQL`
/// that is stopped by its operator, ends its sessions after a crash,
/// starts, stops or has no connection left (`57P01`, `57P02`, `57P03`,
/// `53300`), and `MySQL` with no connection left, in shutdown, or set
/// read-only (`1040`, `1053`, `1290`, `1836`). Each is the start of the
/// answer, so a value a statement carried cannot be taken for one.
///
/// The `PostgreSQL` texts are the English ones. A server with another
/// `lc_messages` answers in its language, and the failure is then an
/// internal error as before: the code of the error is not within reach
/// here without the type of the driver.
const NOT_SERVING: [&str; 11] = [
    "terminating connection due to administrator command",
    "terminating connection because of crash of another server process",
    "the database system is starting up",
    "the database system is shutting down",
    "the database system is in recovery mode",
    "sorry, too many clients already",
    "remaining connection slots are reserved",
    "1040 (",
    "1053 (",
    "1290 (",
    "1836 (",
];

/// How `PostgreSQL` starts and ends the answer to a write on a server
/// that takes reads only: a replica the pool still points at after a
/// failover (`25006`).
const READ_ONLY: (&str, &str) = ("cannot execute ", " in a read-only transaction");

fn says_unreachable(message: &str) -> bool {
    NO_CONNECTION.iter().any(|sign| message.starts_with(sign))
        || message.strip_prefix(ANSWERED).is_some_and(|answer| {
            NOT_SERVING.iter().any(|sign| answer.starts_with(sign))
                || (answer.starts_with(READ_ONLY.0) && answer.contains(READ_ONLY.1))
        })
}

/// Whether the database could not be reached: the statement never got an
/// answer about itself.
#[must_use]
pub fn is_unreachable(error: &DbErr) -> bool {
    match error {
        DbErr::ConnectionAcquire(_) | DbErr::Conn(_) => true,
        DbErr::Exec(source) | DbErr::Query(source) => says_unreachable(&source.to_string()),
        _ => false,
    }
}

/// Counts and logs a database that could not be reached. The cause is
/// written here: the errors of the domain cannot carry it.
///
/// Every failure is counted. The warning is written at most once a
/// second for the node: while the database is away every call fails, and
/// a line for each of them would say the same thing many thousand times.
fn unreachable(cause: &dyn std::fmt::Display, what: &'static str) {
    crate::telemetry::database_unreachable();
    if first_in_its_second() {
        tracing::warn!(
            %cause,
            what,
            "task-engine: the database could not be reached; further failures \
             of this second are counted in te_db_unreachable and not logged"
        );
    } else {
        tracing::debug!(%cause, what, "task-engine: the database could not be reached");
    }
}

/// Whether this is the first call in the current second of the node.
fn first_in_its_second() -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    // Zero is no second of this clock: the first call always logs.
    static LOGGED: AtomicU64 = AtomicU64::new(0);
    let second = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1, |since| since.as_secs().max(1));
    LOGGED.swap(second, Ordering::Relaxed) != second
}

/// What a failed write of an event to the outbox is, when its cause is
/// the database: the outbox writes in the transaction of the task, so its
/// statement meets another writer or loses the connection like any other.
/// `None` for an event the outbox refused for a reason of its own.
pub(crate) fn of_outbox(error: &event_broker_sdk::EventBrokerError) -> Option<StoreError> {
    let event_broker_sdk::EventBrokerError::Outbox { source, .. } = error else {
        return None;
    };
    let source = source.downcast_ref::<DbErr>()?;
    if is_contention(source) {
        tracing::debug!(%source, "task-engine: the write of an event met another writer");
        Some(StoreError::Contention)
    } else if is_unreachable(source) {
        unreachable(source, "the write of an event");
        Some(StoreError::Unreachable)
    } else {
        None
    }
}

impl From<ScopeError> for StoreError {
    fn from(error: ScopeError) -> Self {
        match &error {
            ScopeError::Db(source) if is_contention(source) => {
                tracing::debug!(%source, "task-engine: a statement met another writer");
                Self::Contention
            }
            ScopeError::Db(source) if is_unreachable(source) => {
                unreachable(source, "a statement");
                Self::Unreachable
            }
            _ => Self::Scope(error),
        }
    }
}

/// Whether an error that reached the gear outside the ORM says that the
/// database could not be reached. Only its text is read; the error itself
/// is kept by the caller.
fn says_unreachable_outside_the_orm(error: &DbError) -> bool {
    says_unreachable(&error.to_string())
}

/// A `BEGIN` or a `COMMIT` that failed.
impl From<DbError> for DomainError {
    fn from(error: DbError) -> Self {
        match &error {
            DbError::Sea(source) if is_contention(source) => {
                tracing::debug!(%source, "task-engine: a transaction met another writer");
                Self::Contention
            }
            DbError::Sea(source) if is_unreachable(source) => {
                unreachable(source, "a connection or a transaction");
                Self::DatabaseUnavailable
            }
            // An error of the driver that reached the gear outside the
            // ORM has the same text.
            DbError::Sea(_) => Self::Internal(format!("database: {error}")),
            other if says_unreachable_outside_the_orm(other) => {
                unreachable(other, "a connection or a transaction");
                Self::DatabaseUnavailable
            }
            _ => Self::Internal(format!("database: {error}")),
        }
    }
}

#[cfg(test)]
#[path = "contention_tests.rs"]
mod contention_tests;
