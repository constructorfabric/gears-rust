//! Infrastructure-layer DB error classification helpers used by the
//! boundary mapping in [`crate::infra::canonical_mapping`].
//!
//! These are **just the typed predicates** the boundary mapping
//! relies on: backend-aware retryable-contention detection, outages
//! ([`is_outage`]), and what a log line may say about an error: the redacted
//! diagnostic helper that drops operator-supplied text (DSN, env-var values), and
//! [`DbFailure`] with the kind and the code of an error.

use std::borrow::Cow;
use std::fmt;

use sea_orm::{ConnAcquireErr, DbBackend, DbErr, RuntimeErr, SqlxError};
use toolkit_db::DbError;
use toolkit_db::contention::is_retryable_contention;

/// Backend-agnostic adapter for AM's two supported engines (Postgres,
/// `SQLite`). Replaces the workspace-removed
/// `toolkit_db::deadlock::is_serialization_failure`: the new
/// [`is_retryable_contention`] takes an explicit [`DbBackend`] to keep
/// `SQLSTATE` matching scoped, but the boundary classifier does not have
/// access to the live backend. AM forbids `MySQL` at the storage layer
/// (see `infra/storage/migrations/m0001_initial_schema.rs` — "`MySQL`
/// backend is not a supported AM backend"), so probing PG and `SQLite`
/// is sufficient and avoids false positives from the unsupported `MySQL`
/// branch.
pub(crate) fn is_serialization_failure(err: &DbErr) -> bool {
    is_retryable_contention(DbBackend::Postgres, err)
        || is_retryable_contention(DbBackend::Sqlite, err)
}

/// Returns `true` iff `err` represents a `CHECK` constraint violation
/// on either AM-supported backend.
// String-based classification (`SqlErr` lacks a `Check` discriminant).
// Numeric SQLSTATEs are anchored inside code-shape tokens to avoid
// mis-matching unrelated `DbErr` payloads that contain those digits in
// offsets/ports/counters.
pub(crate) fn is_check_violation(err: &DbErr) -> bool {
    let msg = err.to_string().to_lowercase();
    msg.contains("check constraint")
        || msg.contains("check_violation")
        || msg.contains("sqlite_constraint_check")
        || contains_anchored_pg_check_sqlstate(&msg)
        || (msg.contains("sqlite") && contains_anchored_sqlite_check_code(&msg))
}

/// Postgres `23514` SQLSTATE detector. Anchors the numeric token so
/// an unrelated `DbErr` (timeout in ms, byte offset, port number,
/// retry counter) whose `Display` happens to contain `"23514"`
/// cannot be misclassified.
fn contains_anchored_pg_check_sqlstate(msg: &str) -> bool {
    msg.contains("sqlstate 23514")
        || msg.contains("sqlstate: 23514")
        || msg.contains("sqlstate=23514")
        || msg.contains("code 23514")
        || msg.contains("code: 23514")
        || msg.contains("(23514)")
        || msg.contains("(23514:")
        // `"23514: new row for relation ..."` — the colon distinguishes
        // a leading SQLSTATE prefix from an arbitrary occurrence of
        // the digits inside free-form text.
        || msg.starts_with("23514:")
        || msg.contains(" 23514:")
}

/// `SQLite` extended-code `275` detector. The caller already requires
/// `"sqlite"` to appear in the message; the helper additionally
/// anchors the digits inside an extended-code shape so a `SQLite`
/// error whose body happens to contain `"275"` in another role
/// (`"line 275"`, `"connection 275 closed"`) is not classified as a
/// CHECK violation.
fn contains_anchored_sqlite_check_code(msg: &str) -> bool {
    msg.contains("code 275")
        || msg.contains("code: 275")
        || msg.contains("(275)")
        || msg.contains("(275:")
        || msg.starts_with("275:")
        || msg.contains(" 275:")
}

/// Whether `PostgreSQL` has ended a statement that waited longer for a lock than
/// `lock_timeout` lets it (SQLSTATE `55P03`). `SQLite` has no such error: its
/// `busy_timeout` ends as contention.
pub(crate) fn is_lock_timeout(err: &DbErr) -> bool {
    code(err).as_deref() == Some("55P03")
}

/// Whether `PostgreSQL` has ended a statement that took longer than
/// `statement_timeout` lets it (SQLSTATE `57014`). A statement that somebody has
/// cancelled by hand has the same code.
pub(crate) fn is_statement_timeout(err: &DbErr) -> bool {
    code(err).as_deref() == Some("57014")
}

/// Whether the database or the way to it has failed, and not the statement: the
/// same statement can succeed later, and nobody has to repair anything in AM.
///
/// Whatever else can happen to a statement is no outage. A missing table, column
/// or right, a violated constraint and a value that cannot be decoded are there
/// again next time.
///
/// Classification is deliberately conservative: only **typed** signals count.
/// Unstructured `RuntimeErr::Internal(String)` text — including driver messages
/// like `"connection closed by peer"` — is no outage; string-matching driver text
/// is fragile.
pub(crate) fn is_outage(err: &DbErr) -> bool {
    match err {
        // No connection of the pool in time, a closed pool, or sea-orm's
        // documented "problem with the database connection".
        DbErr::ConnectionAcquire(_) | DbErr::Conn(_) => true,
        // The driver reports a connection that breaks during a statement here.
        other => driver_error(other).is_some_and(is_outage_of_the_driver),
    }
}

fn is_outage_of_the_driver(err: &SqlxError) -> bool {
    use SqlxError::{Database, Io, PoolClosed, PoolTimedOut, Protocol, Tls, WorkerCrashed};
    match err {
        Io(_) | Tls(_) | Protocol(_) | PoolTimedOut | PoolClosed | WorkerCrashed => true,
        Database(err) => err.code().is_some_and(|code| is_outage_code(&code)),
        _ => false,
    }
}

/// The length of a SQLSTATE. A code of `SQLite` is a number with four digits at
/// most.
const SQLSTATE_LENGTH: usize = 5;

/// Whether the server says with this code that it could not carry out the
/// statement.
fn is_outage_code(code: &str) -> bool {
    if code.len() == SQLSTATE_LENGTH {
        // Connection exceptions, insufficient resources and operator
        // intervention, with `statement_timeout` as 57014.
        let class = ["08", "53", "57"]
            .iter()
            .any(|class| code.starts_with(class));
        // The limits for an idle and for a whole transaction, and an I/O error.
        return class || matches!(code, "25P03" | "25P04" | "58030");
    }
    // SQLITE_IOERR, SQLITE_FULL and SQLITE_CANTOPEN. The higher bytes only have
    // a detail.
    code.parse::<u32>()
        .is_ok_and(|code| matches!(code & 0xFF, 10 | 13 | 14))
}

/// The error of the driver in an error of a statement.
fn driver_error(err: &DbErr) -> Option<&SqlxError> {
    let (DbErr::Conn(err) | DbErr::Exec(err) | DbErr::Query(err)) = err else {
        return None;
    };
    match err {
        RuntimeErr::SqlxError(err) => Some(err),
        RuntimeErr::Internal(_) => None,
    }
}

/// The SQLSTATE of the answer of `PostgreSQL`, or the code of `SQLite`.
fn code(err: &DbErr) -> Option<Cow<'_, str>> {
    driver_error(err)?.as_database_error()?.code()
}

/// What a log line and a diagnostic say about an error of the database. The text
/// of the driver is not in it, because it can name a host or repeat what is stored
/// in a row.
#[derive(Debug)]
pub(crate) struct DbFailure<'a> {
    /// A stable token, for example `io` or `database` for an answer of the server.
    pub kind: &'static str,
    /// The SQLSTATE, or the code of `SQLite`.
    pub code: Option<Cow<'a, str>>,
    /// The violated constraint. Only `PostgreSQL` says it.
    pub constraint: Option<&'a str>,
}

impl<'a> DbFailure<'a> {
    /// What has happened, without the text of the driver.
    pub(crate) fn of(err: &'a DbErr) -> Self {
        let answer = driver_error(err).and_then(SqlxError::as_database_error);
        Self {
            kind: kind(err),
            code: code(err),
            constraint: answer.and_then(|answer| answer.constraint()),
        }
    }
}

impl fmt::Display for DbFailure<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.kind)?;
        if let Some(code) = &self.code {
            write!(f, " (code {code})")?;
        }
        if let Some(constraint) = self.constraint {
            write!(f, ", constraint {constraint}")?;
        }
        Ok(())
    }
}

/// A stable token for the log.
fn kind(err: &DbErr) -> &'static str {
    use SqlxError::{
        ColumnDecode, ColumnIndexOutOfBounds, ColumnNotFound, Database, Decode, Io, PoolClosed,
        PoolTimedOut, Protocol, Tls, TypeNotFound, WorkerCrashed,
    };
    if let Some(err) = driver_error(err) {
        return match err {
            // The server has answered, and the code says what.
            Database(_) => "database",
            Io(_) => "io",
            Tls(_) => "tls",
            Protocol(_) => "protocol",
            PoolTimedOut => "pool_timeout",
            PoolClosed => "pool_closed",
            WorkerCrashed => "worker_crashed",
            Decode(_)
            | ColumnDecode { .. }
            | ColumnNotFound(_)
            | ColumnIndexOutOfBounds { .. }
            | TypeNotFound { .. } => "decode",
            _ => "driver",
        };
    }
    match err {
        DbErr::ConnectionAcquire(ConnAcquireErr::Timeout) => "pool_timeout",
        DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed) => "pool_closed",
        DbErr::Conn(_) => "connection",
        DbErr::Type(_) | DbErr::Json(_) | DbErr::TryIntoErr { .. } => "decode",
        _ => "other",
    }
}

/// Returns `true` iff `err` is a typed database outage: [`is_outage`], or a raw
/// `std::io::Error` surfaced through [`DbError::Io`]. Used to route those
/// failures to
/// [`toolkit_canonical_errors::CanonicalError::ServiceUnavailable`]
/// (HTTP 503) rather than `Internal` (HTTP 500), so clients see a
/// "retry later, transient infra outage" status that matches reality.
pub(crate) fn is_db_availability_error(err: &DbError) -> bool {
    match err {
        DbError::Io(_) => true,
        DbError::Sea(err) => is_outage(err),
        DbError::Sqlx(err) => is_outage_of_the_driver(err),
        _ => false,
    }
}

/// Returns a non-secret string description of `err` suitable for the
/// `am.db` `warn!` log and for the `Internal::diagnostic` audit field.
///
/// Config-bearing variants (`UnknownDsn`, `InvalidConfig`,
/// `ConfigConflict`, `InvalidSqlitePragma`, `UnknownSqlitePragma`,
/// `InvalidParameter`, `SqlitePragma`, `EnvVar`, `UrlParse`) can carry
/// DSN strings, env-var names/values, or other operator-supplied text
/// that may include passwords / hostnames / tokens — their bodies are
/// dropped, only the variant kind survives. Pass-through wrappers
/// (`Sqlx`, `Sea`, `Io`, `Lock`, `Other`) are also reduced to a kind
/// label because their `Display` impls forward arbitrary driver text.
/// Variants whose `Display` payload is statically defined and known-safe
/// (`FeatureDisabled`, `ConnRequestedInsideTx`) round-trip verbatim.
///
/// Operators correlate by trace-id between the `am.db` log and the
/// Problem envelope; they read the *kind* from the redacted diagnostic
/// and the surrounding request context for the *what*.
pub(crate) fn redacted_db_diagnostic(err: &DbError) -> &'static str {
    match err {
        DbError::UnknownDsn(_) => "db error: unknown DSN (text redacted)",
        DbError::FeatureDisabled(_) => "db error: feature not enabled",
        DbError::InvalidConfig(_) => "db error: invalid configuration (text redacted)",
        DbError::ConfigConflict(_) => "db error: configuration conflict (text redacted)",
        DbError::InvalidSqlitePragma { .. } => {
            "db error: invalid SQLite pragma parameter (text redacted)"
        }
        DbError::UnknownSqlitePragma(_) => "db error: unknown SQLite pragma (text redacted)",
        DbError::InvalidParameter(_) => "db error: invalid connection parameter (text redacted)",
        DbError::SqlitePragma(_) => "db error: SQLite pragma error (text redacted)",
        DbError::EnvVar { .. } => "db error: environment variable error (text redacted)",
        DbError::UrlParse(_) => "db error: URL parse error (text redacted)",
        DbError::Sqlx(_) => "db error: sqlx (text redacted)",
        DbError::Sea(_) => "db error: sea-orm (text redacted)",
        DbError::Io(_) => "db error: io (text redacted)",
        DbError::Lock(_) => "db error: lock (text redacted)",
        DbError::Other(_) => "db error: other (text redacted)",
        DbError::ConnRequestedInsideTx => {
            "db error: connection requested inside active transaction"
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "error_conv_tests.rs"]
mod error_conv_tests;
