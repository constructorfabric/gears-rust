use std::{future::Future, pin::Pin};

use super::{DbExt, TxConfig};
use crate::secure::{DbConn, DbTx};
use crate::{Db, DbError};

/// Thin, reusable DB entrypoint for application services.
///
/// This wraps a gear-scoped `Db` and provides:
/// - `conn()` for non-transactional operations
/// - `transaction(...)` for transactional operations without exposing `DbHandle`
///
/// Services can store this behind an `Arc` and use:
///
/// ```ignore
/// let conn = self.db.conn()?;
/// let out = self.db.transaction(|tx| Box::pin(async move { /* ... */ })).await?;
/// ```
pub struct DBProvider<E>(Db, std::marker::PhantomData<fn() -> E>);

impl<E> Clone for DBProvider<E> {
    fn clone(&self) -> Self {
        Self(self.0.clone(), std::marker::PhantomData)
    }
}

impl<E> DBProvider<E>
where
    E: From<DbError> + Send + 'static,
{
    /// Wrap the same database used by the async API.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self(db, std::marker::PhantomData)
    }

    /// Clone the shared handle.
    #[must_use]
    pub fn db(&self) -> Db {
        self.0.clone()
    }

    /// Borrow a connection.
    ///
    /// # Errors
    /// Returns the active transaction guard error when called inside a transaction.
    pub fn conn(&self) -> Result<DbConn<'_>, E> {
        self.0.conn().map_err(E::from)
    }

    /// Execute a closure inside a database transaction.
    ///
    /// # Errors
    ///
    /// Returns `E` if:
    /// - starting the transaction fails (mapped from `DbError`)
    /// - the closure returns an error
    /// - commit fails (mapped from `DbError`)
    pub async fn transaction<T, F>(&self, f: F) -> Result<T, E>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a DbTx<'a>) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>
            + Send,
    {
        self.0.transaction_ref_mapped(f).await
    }

    /// Execute a closure inside a database transaction with custom configuration.
    ///
    /// This variant allows specifying isolation level and access mode via [`TxConfig`].
    /// Use this for operations requiring stronger isolation guarantees (e.g.,
    /// `SERIALIZABLE` for hierarchy mutations).
    ///
    /// # Errors
    ///
    /// Returns `E` if:
    /// - starting the transaction fails (mapped from `DbError`)
    /// - the closure returns an error
    /// - commit fails (mapped from `DbError`)
    pub async fn transaction_with_config<T, F>(&self, tx_config: TxConfig, f: F) -> Result<T, E>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a DbTx<'a>) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>
            + Send,
    {
        self.0
            .transaction_ref_mapped_with_config(tx_config, f)
            .await
    }
}

impl<E: From<DbError> + Send + 'static> From<DBProvider<E>> for crate::DBProvider<E> {
    fn from(provider: DBProvider<E>) -> Self {
        Self::new(provider.0)
    }
}

impl From<DBProvider<DbError>> for crate::Db {
    fn from(provider: DBProvider<DbError>) -> Self {
        provider.0
    }
}
