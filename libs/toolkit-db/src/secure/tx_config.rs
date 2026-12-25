//! Transaction configuration for `Db` and `DBProvider`.
//!
//! These types abstract `SeaORM`'s transaction configuration, allowing domain
//! and application services to specify transaction settings without importing
//! `SeaORM` types directly.
//!
//! # Design Philosophy
//!
//! - **Isolation**: These types are exposed from `toolkit_db` but do NOT expose
//!   any `SeaORM` types. The conversion to `SeaORM` types happens internally.
//! - **REST handlers** should never use these types directly. Transaction
//!   boundaries belong in application/domain services.
//! - **Domain services** may use `TxConfig` to specify transaction requirements.
//!
//! # Example
//!
//! ```ignore
//! use toolkit_db::secure::{Db, TxConfig};
//!
//! // In a domain service:
//! pub async fn transfer_funds(
//!     db: &Db,
//!     from: Uuid,
//!     to: Uuid,
//!     amount: Decimal,
//! ) -> anyhow::Result<()> {
//!     let cfg = TxConfig::read_write().serializable();
//!
//!     db.transaction(cfg, async |tx| {
//!         accounts_repo.debit(from, amount, tx).await?;
//!         accounts_repo.credit(to, amount, tx).await?;
//!         Ok(())
//!     }).await
//! }
//! ```

/// Transaction isolation level.
///
/// Controls how transaction integrity is maintained when multiple transactions
/// access the same data concurrently.
///
/// # Variants
///
/// - `ReadUncommitted`: Lowest isolation. Allows dirty reads.
/// - `ReadCommitted`: Prevents dirty reads. Default for most databases.
/// - `RepeatableRead`: Prevents dirty reads and non-repeatable reads.
/// - `Serializable`: Highest isolation. Transactions are fully serialized.
///
/// # Backend Notes
///
/// - **`PostgreSQL`**: Supports all levels. `RepeatableRead` actually uses
///   snapshot isolation.
/// - **MySQL/InnoDB**: Supports all levels.
/// - **`SQLite`**: Only supports `Serializable` (the default). Other levels
///   are mapped to `Serializable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TxIsolationLevel {
    /// Allows dirty reads. Not recommended for most use cases.
    ReadUncommitted,
    /// Prevents dirty reads. This is the default for most databases.
    #[default]
    ReadCommitted,
    /// Prevents dirty reads and non-repeatable reads.
    RepeatableRead,
    /// Full serialization of transactions. Highest isolation level.
    Serializable,
}

/// Transaction access mode.
///
/// Specifies whether the transaction will modify data or only read it.
///
/// # Variants
///
/// - `ReadOnly`: Transaction will not modify data. May enable optimizations.
/// - `ReadWrite`: Transaction may modify data (default).
///
/// # Backend Notes
///
/// - **`PostgreSQL`**: The server also enforces `READ ONLY` for persistent tables.
/// - **`MySQL`**: Supports `READ ONLY` mode for `InnoDB`.
/// - **`SQLite`**: The runner rejects mutations and uses a deferred begin for reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TxAccessMode {
    /// Transaction will only read data.
    ReadOnly,
    /// Transaction may read and write data (default).
    #[default]
    ReadWrite,
}

/// Execute the transaction once. The closure may consume its captures.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoRetry;

/// Retry recognized contention failures up to a total attempt budget.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub(super) max_attempts: u32,
}

/// Configuration for database transactions.
///
/// Use this struct to specify transaction isolation level and access mode
/// without importing `SeaORM` types.
///
/// Start with [`TxConfig::read_only`] or [`TxConfig::read_write`].
/// Isolation defaults to the database setting. Retries are opt-in.
///
/// ```
/// use toolkit_db::secure::TxConfig;
///
/// let write = TxConfig::read_write().serializable().with_retry();
/// let snapshot = TxConfig::read_only().repeatable_read();
/// ```
///
/// Isolation requires an access mode.
///
/// ```compile_fail,E0061
/// use toolkit_db::secure::TxConfig;
/// let config = TxConfig::serializable();
/// ```
///
/// `TxConfig` deliberately has no public default.
///
/// ```compile_fail,E0277
/// use toolkit_db::secure::TxConfig;
/// let config: TxConfig = Default::default();
/// ```
#[derive(Debug, Clone, Copy)]
pub struct TxConfig<R = NoRetry> {
    /// Transaction isolation level. If `None`, uses database default.
    pub(crate) isolation: Option<TxIsolationLevel>,
    /// Transaction access mode. If `None`, uses database default (usually `ReadWrite`).
    pub(crate) access_mode: Option<TxAccessMode>,
    /// Use [`TxConfig::with_retry`] or [`TxConfig::with_max_attempts`] to enable retries.
    pub(crate) retry: R,
}

impl TxConfig {
    /// Preserve the backend's isolation and access mode for unconfigured transactions.
    pub(crate) const DATABASE_DEFAULTS: Self = Self {
        isolation: None,
        access_mode: None,
        retry: NoRetry,
    };

    /// Retry recognized contention failures with [`crate::DEFAULT_TX_RETRY_ATTEMPTS`].
    /// The closure must be safe to replay. Keep external effects outside it.
    /// Only a retrying transaction requires a `Copy` closure and [`crate::HasRetrySource`].
    ///
    /// A closure that owns inputs can be passed by shared reference when
    /// each attempt only borrows them. The reference implements `Copy`.
    ///
    /// ```
    /// # use toolkit_db::{DBProvider, DbError, secure::{DbTx, TxConfig}};
    /// # async fn run(db: DBProvider<DbError>, value: String) {
    /// let body = async move |_tx: &DbTx<'_>| Ok(value.len());
    /// db.transaction(TxConfig::read_write().with_retry(), &body).await.unwrap();
    /// # }
    /// ```
    ///
    /// A retry cannot consume a captured string on the first attempt.
    ///
    /// ```compile_fail,E0277
    /// # use toolkit_db::{DBProvider, DbError, secure::TxConfig};
    /// # async fn run(db: DBProvider<DbError>, value: String) {
    /// let config = TxConfig::read_write().with_retry();
    /// db.transaction(config, async move |_| Ok(value)).await.unwrap();
    /// # }
    /// ```
    ///
    /// An error without a retry classifier can only be used with a one-shot configuration.
    ///
    /// ```compile_fail,E0277
    /// # use toolkit_db::{DBProvider, DbError, secure::TxConfig};
    /// # #[derive(Debug)] struct Unclassified(DbError);
    /// # impl From<DbError> for Unclassified { fn from(e: DbError) -> Self { Self(e) } }
    /// # async fn run(db: DBProvider<Unclassified>) {
    /// let config = TxConfig::read_write().serializable().with_max_attempts(5);
    /// db.transaction(config, async |_| Ok(())).await.unwrap();
    /// # }
    /// ```
    #[must_use]
    pub fn with_retry(self) -> TxConfig<RetryPolicy> {
        self.with_max_attempts(crate::DEFAULT_TX_RETRY_ATTEMPTS)
    }

    /// Enable retries with a total attempt budget, including the first attempt.
    /// Zero is treated as one attempt.
    #[must_use]
    pub fn with_max_attempts(self, max_attempts: u32) -> TxConfig<RetryPolicy> {
        TxConfig {
            isolation: self.isolation,
            access_mode: self.access_mode,
            retry: RetryPolicy {
                max_attempts: max_attempts.max(1),
            },
        }
    }

    /// Reject `SecureORM` and outbox writes through the transaction handle.
    /// PostgreSQL and MySQL also receive `READ ONLY`. SQLite begins deferred.
    #[must_use]
    pub fn read_only() -> Self {
        Self {
            isolation: None,
            access_mode: Some(TxAccessMode::ReadOnly),
            retry: NoRetry,
        }
    }

    /// Permit writes through this handle, subject to database permissions and
    /// the session's default access mode. Does not issue `SET TRANSACTION READ WRITE`.
    #[must_use]
    pub fn read_write() -> Self {
        Self {
            isolation: None,
            access_mode: Some(TxAccessMode::ReadWrite),
            retry: NoRetry,
        }
    }
}

impl<R> TxConfig<R> {
    /// Set the isolation level without changing the access mode or retry policy.
    #[must_use]
    pub fn with_isolation(mut self, isolation: TxIsolationLevel) -> Self {
        self.isolation = Some(isolation);
        self
    }

    /// Request read-uncommitted isolation.
    #[must_use]
    pub fn read_uncommitted(self) -> Self {
        self.with_isolation(TxIsolationLevel::ReadUncommitted)
    }

    /// Request read-committed isolation.
    #[must_use]
    pub fn read_committed(self) -> Self {
        self.with_isolation(TxIsolationLevel::ReadCommitted)
    }

    /// Request repeatable-read isolation.
    #[must_use]
    pub fn repeatable_read(self) -> Self {
        self.with_isolation(TxIsolationLevel::RepeatableRead)
    }

    /// Request serializable isolation.
    #[must_use]
    pub fn serializable(self) -> Self {
        self.with_isolation(TxIsolationLevel::Serializable)
    }
}

// ============================================================================
// SeaORM conversions (internal to toolkit-db)
// ============================================================================

use sea_orm::{AccessMode, IsolationLevel};

impl From<TxIsolationLevel> for IsolationLevel {
    fn from(level: TxIsolationLevel) -> Self {
        match level {
            TxIsolationLevel::ReadUncommitted => IsolationLevel::ReadUncommitted,
            TxIsolationLevel::ReadCommitted => IsolationLevel::ReadCommitted,
            TxIsolationLevel::RepeatableRead => IsolationLevel::RepeatableRead,
            TxIsolationLevel::Serializable => IsolationLevel::Serializable,
        }
    }
}

impl From<TxAccessMode> for AccessMode {
    fn from(mode: TxAccessMode) -> Self {
        match mode {
            TxAccessMode::ReadOnly => AccessMode::ReadOnly,
            TxAccessMode::ReadWrite => AccessMode::ReadWrite,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unconfigured_transactions_inherit_database_settings() {
        let cfg = TxConfig::DATABASE_DEFAULTS;
        assert!(cfg.isolation.is_none());
        assert!(cfg.access_mode.is_none());
    }

    #[test]
    fn retry_state_preserves_transaction_settings() {
        let single: TxConfig<NoRetry> = TxConfig::read_write().serializable();
        let retry: TxConfig<RetryPolicy> = single.with_retry();
        assert_eq!(retry.isolation, single.isolation);
        assert_eq!(retry.access_mode, single.access_mode);
        assert_eq!(retry.retry.max_attempts, crate::DEFAULT_TX_RETRY_ATTEMPTS);
        assert_eq!(single.with_max_attempts(5).retry.max_attempts, 5);
        assert_eq!(single.with_max_attempts(0).retry.max_attempts, 1);
    }

    #[test]
    fn isolation_after_retry_preserves_mode_and_budget() {
        let cfg = TxConfig::read_only().with_max_attempts(5).repeatable_read();
        assert_eq!(cfg.isolation, Some(TxIsolationLevel::RepeatableRead));
        assert_eq!(cfg.access_mode, Some(TxAccessMode::ReadOnly));
        assert_eq!(cfg.retry.max_attempts, 5);
    }

    #[test]
    fn test_tx_config_read_only() {
        let cfg = TxConfig::read_only();
        assert!(cfg.isolation.is_none());
        assert_eq!(cfg.access_mode, Some(TxAccessMode::ReadOnly));
    }

    #[test]
    fn test_tx_config_read_write() {
        let cfg = TxConfig::read_write();
        assert!(cfg.isolation.is_none());
        assert_eq!(cfg.access_mode, Some(TxAccessMode::ReadWrite));
    }

    #[test]
    fn test_tx_config_serializable() {
        let cfg = TxConfig::read_write().serializable();
        assert_eq!(cfg.isolation, Some(TxIsolationLevel::Serializable));
        assert_eq!(cfg.access_mode, Some(TxAccessMode::ReadWrite));
    }

    #[test]
    fn test_isolation_level_conversion() {
        assert!(matches!(
            IsolationLevel::from(TxIsolationLevel::ReadUncommitted),
            IsolationLevel::ReadUncommitted
        ));
        assert!(matches!(
            IsolationLevel::from(TxIsolationLevel::ReadCommitted),
            IsolationLevel::ReadCommitted
        ));
        assert!(matches!(
            IsolationLevel::from(TxIsolationLevel::RepeatableRead),
            IsolationLevel::RepeatableRead
        ));
        assert!(matches!(
            IsolationLevel::from(TxIsolationLevel::Serializable),
            IsolationLevel::Serializable
        ));
    }

    #[test]
    fn test_access_mode_conversion() {
        assert!(matches!(
            AccessMode::from(TxAccessMode::ReadOnly),
            AccessMode::ReadOnly
        ));
        assert!(matches!(
            AccessMode::from(TxAccessMode::ReadWrite),
            AccessMode::ReadWrite
        ));
    }
}
