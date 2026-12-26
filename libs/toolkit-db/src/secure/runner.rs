//! Hidden database runner capability.
//!
//! This gear intentionally does **not** expose any raw `SeaORM` connection/transaction types
//! to downstream crates. It exists solely to allow secure query wrappers to execute queries
//! against either a normal connection (`DbConn`) or an in-flight transaction (`DbTx`).
//!
//! # Security Model
//!
//! The `DBRunner` trait is **sealed** - it cannot be implemented outside this crate.
//! This ensures that only `DbConn` and `DbTx` can be used as database runners,
//! preventing user code from creating custom runners that could bypass transaction isolation.

use super::TxAccessMode;
use super::db::{DbConn, DbTx};
use super::secure_conn::{SecureConn, SecureTx};

mod sealed {
    pub trait Sealed {}
}

/// Internal-only bridge to `SeaORM`'s executor trait.
///
/// Downstream crates must never see or name `ConnectionTrait`, `DatabaseConnection`, or
/// `DatabaseTransaction`. This bridge is crate-only.
pub enum SeaOrmRunner<'a> {
    /// Executor backed by a database connection.
    Conn(&'a sea_orm::DatabaseConnection),
    /// Executor backed by an open transaction.
    Tx(&'a sea_orm::DatabaseTransaction),
}

impl SeaOrmRunner<'_> {
    /// Which SQL dialect to render for.
    ///
    /// `DBRunner` is deliberately method-free, so callers that must build a
    /// statement themselves (rather than letting `SeaORM` do it) have no other
    /// way to learn the backend. Kept `pub(crate)` so no `SeaORM` type leaks.
    pub(crate) fn backend(&self) -> sea_orm::DbBackend {
        use sea_orm::ConnectionTrait;
        match *self {
            Self::Conn(c) => c.get_database_backend(),
            Self::Tx(t) => t.get_database_backend(),
        }
    }
}

/// A runner checked for write access before entering a mutation helper.
/// The private field keeps construction inside this module.
pub struct WriteRunner<'a>(SeaOrmRunner<'a>);

impl<'a> WriteRunner<'a> {
    /// Return a checked runner only when the handle allows mutations.
    pub(crate) fn new(db: &'a (impl DBRunner + ?Sized)) -> Option<Self> {
        (db.access_mode() == TxAccessMode::ReadWrite).then(|| Self(db.as_seaorm()))
    }

    /// Provide a `SeaORM` executor only after the runner passed the access check.
    pub(crate) fn executor(&self) -> sea_orm::DatabaseExecutor<'a> {
        match self.0 {
            SeaOrmRunner::Conn(c) => sea_orm::DatabaseExecutor::Connection(c),
            SeaOrmRunner::Tx(t) => sea_orm::DatabaseExecutor::Transaction(t),
        }
    }

    /// Borrow the underlying executor after the write access check.
    pub(crate) fn as_runner(&self) -> &SeaOrmRunner<'a> {
        &self.0
    }
}

/// Internal-only bridge to `SeaORM`'s executor types.
pub trait DBRunnerInternal: sealed::Sealed + Send + Sync {
    /// Returns the underlying `SeaORM` executor for this runner.
    fn as_seaorm(&self) -> SeaOrmRunner<'_>;

    /// Ordinary connections use the database defaults. Both transaction
    /// handles carry the mode requested by the caller, even on SQLite.
    fn access_mode(&self) -> TxAccessMode {
        TxAccessMode::ReadWrite
    }

    /// How a top-level transaction this runner begins starts on `SQLite`.
    ///
    /// Only a [`DbConn`] knows its database's `transaction_mode`. A transaction's `begin` is a
    /// savepoint, where the mode does not apply, and a `SecureConn` begins deferred.
    fn sqlite_begin_mode(&self) -> crate::tx_begin::SqliteBeginMode {
        crate::tx_begin::SqliteBeginMode::Deferred
    }
}

/// Hidden capability marker used by repositories and services.
///
/// This trait intentionally has **no methods** and cannot be implemented outside `toolkit-db`.
///
/// Note: while `DBRunner` extends an internal trait, downstream crates cannot name that
/// internal trait, and therefore cannot obtain any raw SeaORM executor from a `DBRunner`.
#[doc(hidden)]
pub trait DBRunner: DBRunnerInternal {}

// --- New secure types (DbConn, DbTx) ---

impl sealed::Sealed for DbConn<'_> {}
impl DBRunnerInternal for DbConn<'_> {
    fn as_seaorm(&self) -> SeaOrmRunner<'_> {
        SeaOrmRunner::Conn(self.conn)
    }

    fn sqlite_begin_mode(&self) -> crate::tx_begin::SqliteBeginMode {
        self.sqlite_begin
    }
}
impl DBRunner for DbConn<'_> {}

impl sealed::Sealed for DbTx<'_> {}
impl DBRunnerInternal for DbTx<'_> {
    fn as_seaorm(&self) -> SeaOrmRunner<'_> {
        SeaOrmRunner::Tx(self.tx)
    }

    fn access_mode(&self) -> TxAccessMode {
        self.access_mode
    }
}
impl DBRunner for DbTx<'_> {}

// --- Legacy types (SecureConn, SecureTx) - kept for migration period ---

impl sealed::Sealed for SecureConn {}
impl DBRunnerInternal for SecureConn {
    fn as_seaorm(&self) -> SeaOrmRunner<'_> {
        SeaOrmRunner::Conn(&self.conn)
    }
}
impl DBRunner for SecureConn {}

impl sealed::Sealed for super::OwnedTransactions {}
impl DBRunnerInternal for super::OwnedTransactions {
    fn as_seaorm(&self) -> SeaOrmRunner<'_> {
        self.0.as_seaorm()
    }
}
impl DBRunner for super::OwnedTransactions {}

impl sealed::Sealed for SecureTx<'_> {}
impl DBRunnerInternal for SecureTx<'_> {
    fn as_seaorm(&self) -> SeaOrmRunner<'_> {
        SeaOrmRunner::Tx(self.tx)
    }

    fn access_mode(&self) -> TxAccessMode {
        self.access_mode
    }
}
impl DBRunner for SecureTx<'_> {}
