use std::marker::PhantomData;

use crate::secure::{DbConn, DbTx, ScopeError, TransactionConfig};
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
/// let out = self.db.transaction(async |tx| { /* ... */ }).await?;
/// ```
pub struct DBProvider<E> {
    db: Db,
    _error: PhantomData<fn() -> E>,
}

impl<E> Clone for DBProvider<E> {
    fn clone(&self) -> Self {
        Self {
            db: self.db.clone(),
            _error: PhantomData,
        }
    }
}

impl<E> DBProvider<E>
where
    E: From<DbError> + Send + 'static,
{
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self {
            db,
            _error: PhantomData,
        }
    }

    /// Returns a clone of the inner [`Db`] handle.
    ///
    /// Cheap (clones an inner `Arc`). Useful when the caller needs the raw
    /// `Db` — e.g. to pass to [`Outbox::builder`](crate::outbox::Outbox::builder).
    #[must_use]
    pub fn db(&self) -> Db {
        self.db.clone()
    }

    /// Create a non-transactional database runner.
    ///
    /// # Errors
    ///
    /// Returns `E` if `Db::conn()` fails (including the transaction-bypass guard).
    pub fn conn(&self) -> Result<DbConn<'_>, E> {
        self.db.conn().map_err(E::from)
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
        F: for<'a, 'b> AsyncFnOnce(&'a DbTx<'b>) -> Result<T, E> + Send,
    {
        self.db.transaction(f).await
    }

    /// Set isolation, access mode and optional retries via [`crate::secure::TxConfig`].
    /// [`crate::secure::TxConfig::with_retry`] requires a `Copy` closure and [`HasRetrySource`].
    /// Borrow shared inputs and keep external effects outside a replayable body.
    ///
    /// # Cancellation
    ///
    /// This operation is not cancel-safe. See [`Db::transaction_with_config`].
    ///
    /// # Errors
    ///
    /// Returns the last domain or database error.
    pub fn transaction_with_config<T, F>(
        &self,
        config: impl TransactionConfig<F, T, E>,
        body: F,
    ) -> impl Future<Output = Result<T, E>>
    where
        T: Send + 'static,
        F: for<'a, 'b> AsyncFnOnce(&'a DbTx<'b>) -> Result<T, E> + Send,
    {
        self.db.transaction_with_config(config, body)
    }
}

/// An original database error that can be inspected for lock contention.
/// The retry policy decides whether this error warrants another attempt.
pub struct RetrySource<'a>(pub(crate) &'a sea_orm::DbErr);

impl std::fmt::Debug for RetrySource<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RetrySource").finish_non_exhaustive()
    }
}

impl<'a> From<&'a sea_orm::DbErr> for RetrySource<'a> {
    fn from(error: &'a sea_orm::DbErr) -> Self {
        Self(error)
    }
}

/// Identify database errors for [`crate::secure::TxConfig::with_retry`].
pub trait HasRetrySource: From<DbError> {
    /// Return `Some` to let the backend classify contention, or `None` to stop retries.
    /// Begin and commit errors arrive via `From<DbError>`. Delegate to the wrapped
    /// [`DbError`]'s `retry_source()` to include these failures in contention checks.
    fn retry_source(&self) -> Option<RetrySource<'_>>;
}

impl HasRetrySource for DbError {
    fn retry_source(&self) -> Option<RetrySource<'_>> {
        match self {
            Self::Sea(error) => Some(error.into()),
            // From<ScopeError> retains the typed secure-query failure in Other.
            Self::Other(error) => {
                if let Some(ScopeError::Db(source)) = error.downcast_ref::<ScopeError>() {
                    Some(source.into())
                } else {
                    error.downcast_ref::<sea_orm::DbErr>().map(Into::into)
                }
            }
            // The contention classifier accepts only SeaORM transaction errors.
            #[cfg(any(feature = "pg", feature = "mysql", feature = "sqlite"))]
            Self::Sqlx(_) => None,
            Self::UnknownDsn(_)
            | Self::FeatureDisabled(_)
            | Self::InvalidConfig(_)
            | Self::ConfigConflict(_)
            | Self::InvalidSqlitePragma { .. }
            | Self::UnknownSqlitePragma(_)
            | Self::InvalidParameter(_)
            | Self::SqlitePragma(_)
            | Self::EnvVar { .. }
            | Self::UrlParse(_)
            | Self::Io(_)
            | Self::Lock(_)
            | Self::ConnRequestedInsideTx => None,
        }
    }
}
