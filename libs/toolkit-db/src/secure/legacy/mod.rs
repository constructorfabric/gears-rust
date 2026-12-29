//! Compatibility for unconverted callers. The shared core owns transaction completion and retry policy.
mod db;
mod provider;
mod secure_conn;
mod tx_error;
use super::{TxAccessMode, TxIsolationLevel};
pub use db::{DbExt, OwnedDbExt};
pub use provider::DBProvider;
pub use tx_error::{InfraError, TxError};

/// Options accepted by the boxed transaction API.
#[derive(Debug, Clone, Default)]
pub struct TxConfig {
    /// Transaction isolation level. If `None`, uses database default.
    pub isolation: Option<TxIsolationLevel>,
    /// Transaction access mode. If `None`, uses database default (usually `ReadWrite`).
    pub access_mode: Option<TxAccessMode>,
}

impl TxConfig {
    /// Create a new configuration with the specified isolation level.
    #[must_use]
    pub fn with_isolation(isolation: TxIsolationLevel) -> Self {
        Self {
            isolation: Some(isolation),
            access_mode: None,
        }
    }

    /// Create a read-only transaction configuration.
    #[must_use]
    pub fn read_only() -> Self {
        Self {
            isolation: None,
            access_mode: Some(TxAccessMode::ReadOnly),
        }
    }

    /// Create a serializable transaction configuration.
    ///
    /// This is the highest isolation level, ensuring full serialization
    /// of transactions.
    #[must_use]
    pub fn serializable() -> Self {
        Self {
            isolation: Some(TxIsolationLevel::Serializable),
            access_mode: None,
        }
    }
}

// ============================================================================
impl From<TxConfig> for crate::TxConfig {
    fn from(c: TxConfig) -> Self {
        Self {
            isolation: c.isolation,
            access_mode: c.access_mode,
            ..Self::DATABASE_DEFAULTS
        }
    }
}
