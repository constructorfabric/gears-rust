//! Database contention detection utility.
//!
//! Detects transient lock-contention errors that are safe to retry.
//! The entire transaction must be retried from `BEGIN` — not just the
//! failing statement — because the database has already rolled it back.
//!
//! # Covered engines
//!
//! * **`MySQL` / `MariaDB` / Percona `XtraDB` Cluster** — `InnoDB` deadlock
//!   (SQLSTATE `40001`) and Galera/wsrep certification conflicts that abort
//!   the transaction and require a full retry.
//!   `InnoDB` detects deadlocks instantly and rolls back one transaction.
//!
//!   > "Always be prepared to re-issue a transaction if it fails due to
//!   > deadlock. Deadlocks are not dangerous. Just try again."
//!   > — [MySQL 8.0 Reference Manual, InnoDB Deadlocks](https://dev.mysql.com/doc/refman/8.0/en/innodb-deadlocks.html)
//!
//! * **`PostgreSQL`** — serialization failure (SQLSTATE `40001`) and
//!   deadlock detected (SQLSTATE `40P01`).
//!
//!   > "Applications using this level must be prepared to retry transactions
//!   > due to serialization failures."
//!   > — [PostgreSQL docs, Transaction Isolation](https://www.postgresql.org/docs/current/transaction-iso.html#XACT-SERIALIZABLE)
//!
//! * **`SQLite`**: `SQLITE_BUSY` (code 5), `SQLITE_BUSY_SNAPSHOT` (code 517),
//!   and the two `SQLITE_LOCKED` (code 6) concurrent-writer shapes: a deadlock
//!   between connected writers and a shared-cache table lock that names its
//!   table. `SQLite` supports only one writer at a time; concurrent writers
//!   receive `SQLITE_BUSY` when the `busy_timeout` expires, or
//!   `SQLITE_BUSY_SNAPSHOT` immediately when a WAL snapshot cannot be upgraded.
//!   A bare `database table is locked` is the same connection's own lock and
//!   stays non-retryable.
//!   See [Result Codes — SQLITE_BUSY](https://www.sqlite.org/rescode.html#busy).
//!   The code-6 shapes are documented under the
//!   [SQLITE_LOCKED result code](https://www.sqlite.org/rescode.html#locked).
//!
//! # Backend dispatch
//!
//! The caller must supply the [`DbBackend`] so that pattern matching is scoped
//! to the correct engine, avoiding false positives from shared SQLSTATE codes
//! (e.g., `40001` means different things in `MySQL` vs `PostgreSQL`).
//!
//! This gear provides detection helpers for callers that manage their own
//! transaction lifecycle (e.g., the outbox sequencer).

use sea_orm::{DbBackend, DbErr};

/// `MySQL` deadlock SQLSTATE code.
const MYSQL_DEADLOCK_SQLSTATE: &str = "40001";
const MYSQL_DEADLOCK_MSG: &str = "deadlock";
const MYSQL_WSREP_DEADLOCK_MSG: &str = "wsrep detected deadlock/conflict";
const MYSQL_WSREP_CERTIFICATION_ERROR_MSG: &str = "transaction failed due to certification error";
const MYSQL_WSREP_CANNOT_CERTIFY_MSG: &str = "transaction cannot be certified";
const MYSQL_WSREP_WRITE_SET_CONFLICT_MSG: &str = "write-set conflict";
const MYSQL_WSREP_CERTIFICATION_FAILURE_MSG: &str =
    "transaction rolled back due to certification failure";
const MYSQL_RESTART_MSG: &str = "try restarting transaction";

/// `PostgreSQL` retryable SQLSTATE codes.
const PG_SERIALIZATION_FAILURE: &str = "40001";
const PG_DEADLOCK_DETECTED: &str = "40P01";

/// `PostgreSQL` retryable error MESSAGE fragments. sea-orm/sqlx surface the
/// condition through the error's *message text* on the `Display` path, not the
/// numeric SQLSTATE — so matching the code alone (`40001` / `40P01`) misses real
/// serialization failures and deadlocks (e.g. `"could not serialize access due
/// to concurrent update"` carries no `"40001"` substring). Matching the message
/// is the reliable signal here. Message text is `lc_messages`-dependent, so the
/// numeric-code checks above remain as a locale-independent belt-and-suspenders
/// -- restricted to the two literal shapes a SQLSTATE actually appears in
/// (`SQLSTATE 40001`, `(40001)`) rather than the bare digits, since `is_pg_contention`
/// also sees `DbErr::Custom` messages a caller composed itself, and a bare
/// `40001` is a run of six hex digits that a UUID can produce by chance (see
/// `contains_sqlstate`).
const PG_SERIALIZATION_MSG: &str = "could not serialize access";
const PG_DEADLOCK_MSG: &str = "deadlock detected";

/// `SQLite` error codes for write contention.
///
/// sqlx surfaces these as `"error returned from database: (code: N) database is locked"`.
const SQLITE_BUSY_CODE: &str = "(code: 5)";
const SQLITE_BUSY_SNAPSHOT_CODE: &str = "(code: 517)";
const SQLITE_LOCKED_MSG: &str = "database is locked";

/// `SQLite` `SQLITE_LOCKED` (code 6) shapes that clear on retry.
///
/// A shared-cache table lock names the table it could not lock; a deadlock
/// between connected writers names itself. A bare `database table is locked`
/// carries neither and stays non-retryable.
const SQLITE_LOCKED_CODE: &str = "(code: 6)";
const SQLITE_DEADLOCK_MSG: &str = "database is deadlocked";
const SQLITE_TABLE_LOCKED_PREFIX: &str = "database table is locked: ";

/// Returns `true` if the error is a transient lock-contention error that is
/// safe to retry.
///
/// Covers:
/// * `MySQL` / `MariaDB`: an `InnoDB` deadlock (SQLSTATE `40001` or a
///   message holding `deadlock`), the Galera/wsrep conflicts (`wsrep detected
///   deadlock/conflict`, `transaction failed due to certification error`,
///   `transaction cannot be certified`, `write-set conflict`, `transaction
///   rolled back due to certification failure`), and `try restarting
///   transaction`
/// * `PostgreSQL` serialization failure (`40001`) / deadlock (`40P01`)
/// * `SQLite` `SQLITE_BUSY` (code 5) — `busy_timeout` expired
/// * `SQLite` `SQLITE_BUSY_SNAPSHOT` (code 517) — WAL snapshot conflict
/// * `SQLite` `SQLITE_LOCKED` (code 6) deadlock, and a shared-cache table lock
///   that names its table
///
/// Detection is based on the error's string representation, which avoids a
/// direct dependency on `sqlx` types.
///
/// # Why `DbErr::Custom` is also checked
///
/// A caller may re-wrap a `DbErr` before it reaches `transaction_with_retry`,
/// producing `DbErr::Custom(<message>)` and losing the `Exec`/`Query` shape
/// but keeping the message text this function matches on.
///
/// Without this arm, retry detection silently returns `false` for a
/// genuinely retryable error, so `transaction_with_retry` never fires (RG-15).
///
/// The flip side of accepting `DbErr::Custom` here is that its message can be
/// anything calling code chose to put there, including an interpolated id --
/// see `contains_sqlstate` for why the numeric `40001`/`40P01` checks are
/// narrowed to their actual SQLSTATE renderings rather than a bare digit
/// match.
#[must_use]
pub fn is_retryable_contention(backend: DbBackend, err: &DbErr) -> bool {
    match err {
        DbErr::Exec(runtime_err) | DbErr::Query(runtime_err) => {
            let msg = runtime_err.to_string();
            is_contention_message(backend, &msg)
        }
        DbErr::Custom(msg) => is_contention_message(backend, msg),
        _ => false,
    }
}

/// Match an error message against the contention signatures of `backend`.
///
/// The single point where backend dispatch happens. A backend with no known
/// signatures returns `false` -- non-retryable rather than retried blindly.
fn is_contention_message(backend: DbBackend, msg: &str) -> bool {
    match backend {
        DbBackend::MySql => is_mysql_deadlock(msg),
        DbBackend::Postgres => is_pg_contention(msg),
        DbBackend::Sqlite => is_sqlite_busy(msg),
        // `DbBackend` is `#[non_exhaustive]` as of SeaORM 2.0. We have no
        // contention signatures for a backend we don't know, so treat it
        // as non-retryable rather than retrying blindly.
        _ => false,
    }
}

fn is_mysql_deadlock(msg: &str) -> bool {
    let msg = msg.to_ascii_lowercase();
    msg.contains(MYSQL_DEADLOCK_SQLSTATE)
        || msg.contains(MYSQL_DEADLOCK_MSG)
        || msg.contains(MYSQL_WSREP_DEADLOCK_MSG)
        || msg.contains(MYSQL_WSREP_CERTIFICATION_ERROR_MSG)
        || msg.contains(MYSQL_WSREP_CANNOT_CERTIFY_MSG)
        || msg.contains(MYSQL_WSREP_WRITE_SET_CONFLICT_MSG)
        || msg.contains(MYSQL_WSREP_CERTIFICATION_FAILURE_MSG)
        || msg.contains(MYSQL_RESTART_MSG)
}

fn is_pg_contention(msg: &str) -> bool {
    contains_sqlstate(msg, PG_SERIALIZATION_FAILURE)
        || contains_sqlstate(msg, PG_DEADLOCK_DETECTED)
        || msg.contains(PG_SERIALIZATION_MSG)
        || msg.contains(PG_DEADLOCK_MSG)
}

/// Match `sqlstate` in `msg` as an actual SQLSTATE occurrence, not a bare
/// digit run.
///
/// `is_retryable_contention` also classifies `DbErr::Custom` messages that
/// calling code assembled itself (see its doc comment), and those routinely
/// interpolate identifiers -- a group id, a parent id -- into the text. A
/// UUID is 32 hex characters, and `40001`/`40P01` are common enough digit
/// sequences that one turns up in an unrelated UUID by chance; a bare
/// `msg.contains("40001")` would then misclassify a "group <uuid> not found"
/// message as a serialization failure. Restricting the numeric match to the
/// two shapes a driver/log actually renders a SQLSTATE in -- `SQLSTATE
/// 40001` (verbose driver or log output) and `(40001)` (a parenthesized
/// code, e.g. `error 1213 (40001)`) -- keeps the numeric check a
/// belt-and-suspenders on top of the message-text match above without that
/// false-positive risk.
fn contains_sqlstate(msg: &str, sqlstate: &str) -> bool {
    msg.contains(&format!("SQLSTATE {sqlstate}")) || msg.contains(&format!("({sqlstate})"))
}

fn is_sqlite_busy(msg: &str) -> bool {
    if msg.contains(SQLITE_BUSY_CODE) || msg.contains(SQLITE_BUSY_SNAPSHOT_CODE) {
        return msg.contains(SQLITE_LOCKED_MSG);
    }
    msg.contains(SQLITE_LOCKED_CODE)
        && (msg.contains(SQLITE_DEADLOCK_MSG) || names_a_locked_table(msg))
}

/// Whether a `SQLITE_LOCKED` (code 6) message names the table it could not
/// lock.
///
/// A shared-cache table lock names its table and clears once the writer
/// releases it. A bare `database table is locked` names none: it is the same
/// connection locking its own table, so a retry re-runs the same statement
/// and livelocks.
fn names_a_locked_table(msg: &str) -> bool {
    msg.split_once(SQLITE_TABLE_LOCKED_PREFIX)
        .is_some_and(|(_, table)| !table.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use sea_orm::RuntimeErr;

    use super::*;

    fn exec_err(msg: &str) -> DbErr {
        DbErr::Exec(RuntimeErr::Internal(msg.to_owned()))
    }

    fn query_err(msg: &str) -> DbErr {
        DbErr::Query(RuntimeErr::Internal(msg.to_owned()))
    }

    // ── MySQL ────────────────────────────────────────────────────────

    #[test]
    fn mysql_deadlock_detected() {
        let err = exec_err("MySqlError { ... SQLSTATE 40001: Deadlock found ... }");
        assert!(is_retryable_contention(DbBackend::MySql, &err));
    }

    #[test]
    fn mysql_wsrep_certification_conflict_detected() {
        let err =
            exec_err("MySqlError: WSREP detected deadlock/conflict and aborted the transaction");
        assert!(is_retryable_contention(DbBackend::MySql, &err));
    }

    #[test]
    fn mysql_wsrep_write_set_conflict_detected() {
        let err = exec_err("MySqlError: WSREP: Transaction failed due to write-set conflict");
        assert!(is_retryable_contention(DbBackend::MySql, &err));
    }

    #[test]
    fn unrelated_mysql_wsrep_message_not_retryable() {
        let err = exec_err(
            "MySqlError: WSREP provider failed certification metadata validation permanently",
        );
        assert!(!is_retryable_contention(DbBackend::MySql, &err));
    }

    #[test]
    fn mysql_restart_transaction_detected() {
        let err = exec_err("MySqlError: Lock wait timeout exceeded; try restarting transaction");
        assert!(is_retryable_contention(DbBackend::MySql, &err));
    }

    // ── PostgreSQL ────────────────────────────────────────────────────

    #[test]
    fn pg_serialization_failure_detected() {
        let err = exec_err("error returned from database: error with SQLSTATE 40001");
        assert!(is_retryable_contention(DbBackend::Postgres, &err));
    }

    #[test]
    fn pg_deadlock_detected() {
        let err = exec_err("error returned from database: error with SQLSTATE 40P01");
        assert!(is_retryable_contention(DbBackend::Postgres, &err));
    }

    #[test]
    fn pg_serialization_failure_by_message_detected() {
        // Real sea-orm/sqlx Display carries the message, not the numeric
        // SQLSTATE — this is the exact text Postgres emits for 40001 and the
        // concurrent-DELETE regression that the numeric-only match missed.
        let err = exec_err(
            "error returned from database: could not serialize access due to concurrent update",
        );
        assert!(is_retryable_contention(DbBackend::Postgres, &err));
    }

    #[test]
    fn pg_deadlock_by_message_detected() {
        let err = exec_err("error returned from database: deadlock detected");
        assert!(is_retryable_contention(DbBackend::Postgres, &err));
    }

    // ── RG-15 regression: DbErr::Custom-wrapped contention errors ────
    //
    // See `is_retryable_contention`'s doc comment for why `DbErr::Custom`
    // must be detected the same as `Exec`/`Query`.

    #[test]
    fn pg_serialization_failure_detected_through_custom_wrap() {
        let err = DbErr::Custom(
            "Query Error: error returned from database: could not serialize access due to \
             read/write dependencies among transactions"
                .to_owned(),
        );
        assert!(is_retryable_contention(DbBackend::Postgres, &err));
    }

    #[test]
    fn pg_deadlock_detected_through_custom_wrap() {
        let err = DbErr::Custom(
            "Query Error: error returned from database: deadlock detected".to_owned(),
        );
        assert!(is_retryable_contention(DbBackend::Postgres, &err));
    }

    #[test]
    fn mysql_deadlock_detected_through_custom_wrap() {
        let err = DbErr::Custom("Error 1213 (40001): Deadlock found".to_owned());
        assert!(is_retryable_contention(DbBackend::MySql, &err));
    }

    #[test]
    fn sqlite_busy_detected_through_custom_wrap() {
        let err =
            DbErr::Custom("error returned from database: (code: 5) database is locked".to_owned());
        assert!(is_retryable_contention(DbBackend::Sqlite, &err));
    }

    #[test]
    fn custom_wrap_non_contention_message_not_retryable() {
        let err = DbErr::Custom("UNIQUE constraint failed: gts_type.schema_id".to_owned());
        assert!(!is_retryable_contention(DbBackend::Postgres, &err));
        assert!(!is_retryable_contention(DbBackend::Sqlite, &err));
    }

    // ── Numeric SQLSTATE precision (UUID false-positive) ──────────────
    //
    // `DbErr::Custom` messages reaching this function are frequently
    // assembled by calling code with an interpolated id, not by a driver. A
    // bare `msg.contains("40001")` would call a "group not found" message a
    // serialization failure whenever the group's UUID happens to contain
    // that digit run in its hex -- unrelated to any real contention, and a
    // false positive that costs a few wasted retries rather than a
    // correctness bug, but a false positive all the same.

    #[test]
    fn custom_wrap_uuid_containing_sqlstate_digits_not_retryable() {
        let err = DbErr::Custom("group 40001abc-1234-5678-9abc-def012345678 not found".to_owned());
        assert!(
            !is_retryable_contention(DbBackend::Postgres, &err),
            "a UUID that happens to contain the digits `40001` must not be mistaken for \
             SQLSTATE 40001"
        );
    }

    #[test]
    fn custom_wrap_uuid_containing_deadlock_sqlstate_digits_not_retryable() {
        let err = DbErr::Custom("parent 40p01234-1234-5678-9abc-def012345678 not found".to_owned());
        assert!(
            !is_retryable_contention(DbBackend::Postgres, &err),
            "a UUID that happens to contain the digits `40p01` must not be mistaken for \
             SQLSTATE 40P01"
        );
    }

    #[test]
    fn real_pg_serialization_failure_message_still_retryable() {
        // The genuine shape sqlx/sea-orm surface for a real serialization
        // failure: "SQLSTATE 40001" as a substring of a longer driver
        // message, not the bare digits alone. Pinned separately from the
        // message-text tests above so a regression in `contains_sqlstate`
        // specifically (as opposed to the `could not serialize access`
        // match) turns this red.
        let err = DbErr::Custom(
            "error returned from database: error with SQLSTATE 40001: could not serialize \
             access due to concurrent update"
                .to_owned(),
        );
        assert!(is_retryable_contention(DbBackend::Postgres, &err));
    }

    // ── SQLite BUSY (code 5) ─────────────────────────────────────────

    #[test]
    fn sqlite_busy_exec_detected() {
        let err =
            exec_err("Execution Error: error returned from database: (code: 5) database is locked");
        assert!(is_retryable_contention(DbBackend::Sqlite, &err));
    }

    #[test]
    fn sqlite_busy_query_detected() {
        let err =
            query_err("Query Error: error returned from database: (code: 5) database is locked");
        assert!(is_retryable_contention(DbBackend::Sqlite, &err));
    }

    // ── SQLite BUSY_SNAPSHOT (code 517) ──────────────────────────────

    #[test]
    fn sqlite_busy_snapshot_detected() {
        let err = exec_err(
            "Execution Error: error returned from database: (code: 517) database is locked",
        );
        assert!(is_retryable_contention(DbBackend::Sqlite, &err));
    }

    // ── SQLite LOCKED (code 6) ──────────────────────────────────────
    //
    // Code 6 covers both a deadlock between connected writers and a
    // same-connection table lock. Only the two concurrent-writer shapes are
    // retryable; a bare table lock would livelock on retry.

    #[test]
    fn sqlite_locked_deadlock_is_retryable() {
        let err = exec_err(
            "Execution Error: error returned from database: (code: 6) database is deadlocked",
        );
        assert!(is_retryable_contention(DbBackend::Sqlite, &err));
    }

    #[test]
    fn sqlite_locked_table_named_is_retryable() {
        let err = exec_err(
            "Execution Error: error returned from database: (code: 6) database table is locked: \
             outbox_messages",
        );
        assert!(is_retryable_contention(DbBackend::Sqlite, &err));
    }

    #[test]
    fn sqlite_locked_bare_table_is_not_retryable() {
        let err = exec_err(
            "Execution Error: error returned from database: (code: 6) database table is locked",
        );
        assert!(!is_retryable_contention(DbBackend::Sqlite, &err));

        let err = exec_err(
            "Execution Error: error returned from database: (code: 6) database table is locked: ",
        );
        assert!(
            !is_retryable_contention(DbBackend::Sqlite, &err),
            "the table-lock prefix with no table name names no table"
        );
    }

    // ── Cross-engine isolation ──────────────────────────────────────

    #[test]
    fn sqlstate_40001_not_retryable_on_sqlite() {
        let err = exec_err("SQLSTATE 40001");
        assert!(!is_retryable_contention(DbBackend::Sqlite, &err));
    }

    #[test]
    fn sqlite_busy_not_retryable_on_mysql() {
        let err =
            exec_err("Execution Error: error returned from database: (code: 5) database is locked");
        assert!(!is_retryable_contention(DbBackend::MySql, &err));
    }

    // ── Negative cases ───────────────────────────────────────────────

    #[test]
    fn sqlite_constraint_not_retryable() {
        let err = exec_err(
            "Execution Error: error returned from database: (code: 19) UNIQUE constraint failed",
        );
        assert!(!is_retryable_contention(DbBackend::Sqlite, &err));
    }

    #[test]
    fn unrelated_errors_not_retryable() {
        assert!(!is_retryable_contention(
            DbBackend::Sqlite,
            &DbErr::Custom("something".into()),
        ));
        assert!(!is_retryable_contention(
            DbBackend::Postgres,
            &DbErr::RecordNotFound("x".into()),
        ));
    }

    #[test]
    fn code_5_without_locked_msg_not_retryable() {
        let err = exec_err("error returned from database: (code: 5) something else");
        assert!(!is_retryable_contention(DbBackend::Sqlite, &err));
    }
}
