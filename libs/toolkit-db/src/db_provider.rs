use std::marker::PhantomData;

use crate::outbox::OutboxError;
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
/// let out = self.db.transaction(TxConfig::read_write(), async |tx| { /* ... */ }).await?;
/// ```
pub struct DBProvider<E> {
    db: Db,
    _error: PhantomData<fn() -> E>,
}

impl From<DBProvider<DbError>> for Db {
    fn from(provider: DBProvider<DbError>) -> Self {
        provider.db
    }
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
    /// Accept a database handle or the provider returned by `GearCtx::db_required`.
    #[must_use]
    pub fn new(db: impl Into<Db>) -> Self {
        Self {
            db: db.into(),
            _error: PhantomData,
        }
    }

    /// Returns a clone of the inner [`Db`] handle.
    ///
    /// This shares the pool through an `Arc`.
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

    /// Set isolation, access mode and optional retries via [`crate::TxConfig`].
    /// [`crate::TxConfig::with_retry`] requires a `Copy` closure and [`HasRetrySource`].
    /// Borrow shared inputs and keep external effects outside a replayable body.
    ///
    /// The configuration is mandatory.
    ///
    /// ```compile_fail,E0061
    /// # use toolkit_db::{DBProvider, DbError};
    /// # async fn example(db: DBProvider<DbError>) {
    /// db.transaction(async |_| Ok(())).await.unwrap();
    /// # }
    /// ```
    ///
    /// # Cancellation
    ///
    /// This operation is not cancel-safe. See [`Db::transaction`].
    ///
    /// # Errors
    ///
    /// Returns the last domain or database error.
    pub fn transaction<T, F>(
        &self,
        config: impl TransactionConfig<F, T, E>,
        body: F,
    ) -> impl Future<Output = Result<T, E>>
    where
        T: Send + 'static,
        F: for<'a, 'b> AsyncFnOnce(&'a DbTx<'b>) -> Result<T, E> + Send,
    {
        self.db.transaction(config, body)
    }
}

/// An original database error that can be inspected for lock contention.
/// The retry policy decides whether this error warrants another attempt.
pub struct RetrySource<'a>(
    /// Original driver error inspected by the backend contention classifier.
    pub(crate) &'a sea_orm::DbErr,
);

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

/// Identify database errors for [`crate::TxConfig::with_retry`].
pub trait HasRetrySource: From<DbError> {
    /// Return `Some` to let the backend classify contention, or `None` to stop retries.
    /// Called only for errors returned by the body. The runner classifies
    /// begin and commit failures before converting the final error to `Self`.
    fn retry_source(&self) -> Option<RetrySource<'_>>;
}

// Downcast typed causes only. A domain message that mentions a database
// error must never cause a transaction to be replayed.
fn erased_source(error: &anyhow::Error) -> Option<RetrySource<'_>> {
    if let Some(OutboxError::Database(source)) = error.downcast_ref::<OutboxError>() {
        Some(source.into())
    } else if let Some(ScopeError::Db(source)) = error.downcast_ref::<ScopeError>() {
        Some(source.into())
    } else {
        error.downcast_ref::<sea_orm::DbErr>().map(Into::into)
    }
}

impl HasRetrySource for anyhow::Error {
    fn retry_source(&self) -> Option<RetrySource<'_>> {
        match self.downcast_ref::<DbError>() {
            Some(error) => error.retry_source(),
            None => erased_source(self),
        }
    }
}

impl HasRetrySource for DbError {
    fn retry_source(&self) -> Option<RetrySource<'_>> {
        match self {
            Self::Sea(error) => Some(error.into()),
            // From<ScopeError> retains the typed secure-query failure in Other.
            Self::Other(error) => erased_source(error),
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
