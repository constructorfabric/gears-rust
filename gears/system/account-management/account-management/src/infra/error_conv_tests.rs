//! Tests for the infra-layer DB-error classification predicates.
//!
//! Exercises [`is_serialization_failure`], [`is_check_violation`], and
//! [`is_db_availability_error`] directly — these are the typed signals
//! that [`From<DomainError> for CanonicalError`] consumes at the boundary.
//! Boundary-mapping coverage (`DbErr` → `CanonicalError` category + HTTP
//! status) lives in `domain/error_tests.rs` and is intentionally kept
//! there alongside the mapping itself.

use super::{
    DbFailure, is_check_violation, is_db_availability_error, is_outage, is_serialization_failure,
};
use crate::test_support::driver_error::{connection_lost, failed, refused};
use sea_orm::{ConnAcquireErr, DbErr, RuntimeErr, SqlxError};
use toolkit_db::DbError;

#[test]
fn unclassified_db_err_is_not_serialization_failure() {
    let db_err = DbErr::Custom("nothing transient".into());
    assert!(!is_serialization_failure(&db_err));
}

#[test]
fn connection_acquire_timeout_is_db_availability_error() {
    let wrapped = DbError::Sea(DbErr::ConnectionAcquire(ConnAcquireErr::Timeout));
    assert!(is_db_availability_error(&wrapped));
}

#[test]
fn io_error_is_db_availability_error() {
    let io_err = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset by peer");
    let wrapped = DbError::Io(io_err);
    assert!(is_db_availability_error(&wrapped));
}

#[test]
fn custom_db_err_is_not_db_availability_error() {
    let wrapped = DbError::Sea(DbErr::Custom("query failed".into()));
    assert!(!is_db_availability_error(&wrapped));
}

// ---- is_outage ----------------------------------------------------

/// The server went away, or it ended the statement for a reason of its own. The
/// same statement can succeed later.
#[test]
fn a_statement_that_the_server_could_not_carry_out_is_an_outage() {
    for code in [
        // Connection, resources, operator intervention with `statement_timeout`.
        "08006", "08P01", "53100", "53200", "53300", "57014", "57P01", "57P03",
        // The limits for an idle and for a whole transaction, and an I/O error.
        "25P03", "25P04", "58030",
        // SQLite: "cannot open", "I/O error" and "full", also with a detail in
        // the higher bytes.
        "14", "526", "10", "522", "6410", "13",
    ] {
        assert!(is_outage(&refused(code, "ended")), "{code}");
    }
}

/// It is there again next time, so somebody has to look at it.
#[test]
fn a_statement_that_the_server_refuses_is_no_outage() {
    for code in [
        // A missing table, column and right, and other errors of the statement.
        "42P01", "42703", "42501", "22P02", "22001", "0A000", "25001", "25006", "25P02",
        // Constraints, contention and the wait for a lock.
        "23505", "23503", "23514", "40001", "40P01", "55P03",
        // Defects of the server and other classes.
        "XX000", "58000", "58P01", "3D000", "28P01",
        // SQLite: an error of the statement, busy, read-only and corrupt.
        "1", "5", "517", "8", "11", "2067", "275", // No code at all.
        "", "none",
    ] {
        assert!(!is_outage(&refused(code, "refused")), "{code}");
    }
}

#[test]
fn an_error_of_the_connection_is_an_outage() {
    let tls = SqlxError::Tls("handshake".into());
    for err in [
        connection_lost(),
        failed(tls),
        failed(SqlxError::Protocol("unexpected message".to_owned())),
        failed(SqlxError::PoolTimedOut),
        failed(SqlxError::PoolClosed),
        failed(SqlxError::WorkerCrashed),
        DbErr::Conn(RuntimeErr::Internal("Disconnected".to_owned())),
        DbErr::ConnectionAcquire(ConnAcquireErr::ConnectionClosed),
    ] {
        assert!(is_outage(&err), "{err:?}");
        assert!(is_db_availability_error(&DbError::Sea(err)));
    }
}

/// The bytes in the row stay as they are, and so does the mistake in the code.
#[test]
fn what_the_driver_cannot_read_or_write_is_no_outage() {
    for err in [
        failed(SqlxError::Decode("no UUID".into())),
        failed(SqlxError::ColumnNotFound("mode".to_owned())),
        failed(SqlxError::RowNotFound),
        DbErr::Type("no such state".to_owned()),
        DbErr::Query(RuntimeErr::Internal("connection closed by peer".to_owned())),
    ] {
        assert!(!is_outage(&err), "{err:?}");
        assert!(!is_db_availability_error(&DbError::Sea(err)));
    }
}

/// The text of the driver can name a host or repeat a value.
#[test]
fn a_failure_names_its_kind_and_its_code_and_not_the_text_of_the_driver() {
    for (err, expected) in [
        (
            refused("42501", "permission denied for table secret"),
            "database (code 42501)",
        ),
        (connection_lost(), "io"),
        (failed(SqlxError::Decode("secret".into())), "decode"),
        (
            DbErr::ConnectionAcquire(ConnAcquireErr::Timeout),
            "pool_timeout",
        ),
        (DbErr::Custom("secret".to_owned()), "other"),
    ] {
        assert_eq!(DbFailure::of(&err).to_string(), expected);
    }
}

// ---- is_check_violation -------------------------------------------
//
// Coverage pins each documented match arm in `is_check_violation`.
// The two end-to-end shapes (Postgres human-readable + SQLite default
// "CHECK constraint failed") are exercised through the full
// `classify_db_err_to_domain` chain in `canonical_mapping_tests.rs`;
// the unit tests below additionally cover the proxy-stripped SQLite
// code-token variants so a future typed-discriminant refactor that
// drops one of the fallback arms fails here loudly rather than
// silently regressing the SQLite path back to HTTP 500.

#[test]
fn is_check_violation_matches_postgres_human_readable_text() {
    let db_err = DbErr::Exec(RuntimeErr::Internal(
        "new row for relation \"tenants\" violates check constraint \"ck_tenants_root_depth\""
            .into(),
    ));
    assert!(is_check_violation(&db_err));
}

#[test]
fn is_check_violation_matches_postgres_sqlstate_token() {
    // `23514` token alone, e.g. proxy that emits only SQLSTATE.
    let db_err = DbErr::Exec(RuntimeErr::Internal(
        "error returned from database: error with SQLSTATE 23514".into(),
    ));
    assert!(is_check_violation(&db_err));
}

#[test]
fn is_check_violation_matches_postgres_symbolic_name() {
    // `check_violation` is the symbolic SQLSTATE name.
    let db_err = DbErr::Exec(RuntimeErr::Internal(
        "ERROR: check_violation: row rejected".into(),
    ));
    assert!(is_check_violation(&db_err));
}

#[test]
fn is_check_violation_matches_sqlite_default_text() {
    let db_err = DbErr::Exec(RuntimeErr::Internal(
        "CHECK constraint failed: ck_conversion_requests_actor_invariant".into(),
    ));
    assert!(is_check_violation(&db_err));
}

#[test]
fn is_check_violation_matches_sqlite_symbolic_code() {
    // Some SQLite drivers emit the symbolic extended-error name only.
    let db_err = DbErr::Exec(RuntimeErr::Internal(
        "SQLITE_CONSTRAINT_CHECK: invariant rejected".into(),
    ));
    assert!(is_check_violation(&db_err));
}

#[test]
fn is_check_violation_matches_sqlite_code_token() {
    // `"code 275"` form (proxy strips the default text but keeps the code).
    let db_err = DbErr::Exec(RuntimeErr::Internal(
        "sqlite error: code 275 (extended)".into(),
    ));
    assert!(is_check_violation(&db_err));
}

#[test]
fn is_check_violation_matches_sqlite_paren_code() {
    // `"(275)"` form (proxy emits only the parenthesised code).
    let db_err = DbErr::Exec(RuntimeErr::Internal(
        "sqlite constraint (275): row rejected".into(),
    ));
    assert!(is_check_violation(&db_err));
}

#[test]
fn is_check_violation_rejects_unrelated_error() {
    let db_err = DbErr::Custom("connection reset".into());
    assert!(
        !is_check_violation(&db_err),
        "unrelated DbErr must not be classified as CHECK violation"
    );
}

#[test]
fn is_check_violation_rejects_unrelated_23514_substring_without_pg_context() {
    // Regression guard for the false-positive risk in the PG SQLSTATE
    // numeric arm: a `DbErr` whose Display contains the substring
    // `"23514"` outside a SQLSTATE / code shape (a retry counter, a
    // millisecond timeout, a row count) MUST NOT be classified as a
    // CHECK violation just because the digits coincide. The fallback
    // requires `"sqlstate"`, `"code"`, `"23514:"`, or `"(23514)"`
    // context tokens.
    let retry = DbErr::Custom("retry attempt 23514 of unbounded".into());
    assert!(!is_check_violation(&retry));
    let timeout = DbErr::Custom("operation timed out (23514 ms)".into());
    assert!(!is_check_violation(&timeout));
    let rows = DbErr::Custom("affected 23514 rows in batch".into());
    assert!(!is_check_violation(&rows));
}

#[test]
fn is_check_violation_rejects_unrelated_275_substring_without_sqlite_context() {
    // Regression guard for the false-positive risk in the numeric-
    // code fallback: a non-SQLite error whose Display contains the
    // substring `"275"` (a byte offset, a timeout in ms, a port
    // number, etc.) MUST NOT be classified as a CHECK violation just
    // because the digits coincide. The fallback is gated on
    // `"sqlite"` so the engine context is required for the match.
    let timeout = DbErr::Custom("operation timed out (275 ms) on host db-12".into());
    assert!(!is_check_violation(&timeout));
    let offset = DbErr::Custom("read failed at byte offset 275".into());
    assert!(!is_check_violation(&offset));
    let port = DbErr::Custom("connection refused on port (275)".into());
    assert!(!is_check_violation(&port));
}

#[test]
fn is_check_violation_rejects_unique_violation() {
    // Cross-classifier safety: a unique-constraint message must NOT
    // also match as a CHECK violation. `is_check_violation` looks
    // for the substring `"check constraint"` (with a space), not
    // `"unique constraint"`, so the two predicates stay disjoint.
    let db_err = DbErr::Exec(RuntimeErr::Internal(
        "duplicate key value violates unique constraint \"ux_tenants\"".into(),
    ));
    assert!(!is_check_violation(&db_err));
}
