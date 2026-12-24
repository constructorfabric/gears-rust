use std::{future::Future, marker::PhantomData, pin::Pin, sync::Arc};

use crate::secure::{DbConn, DbTx, ScopeError, TxConfig};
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
pub struct DBProvider<E> {
    db: Arc<Db>,
    _error: PhantomData<fn() -> E>,
}

impl<E> Clone for DBProvider<E> {
    fn clone(&self) -> Self {
        Self {
            db: Arc::clone(&self.db),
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
            db: Arc::new(db),
            _error: PhantomData,
        }
    }

    /// Returns a clone of the inner [`Db`] handle.
    ///
    /// Cheap (clones an inner `Arc`). Useful when the caller needs the raw
    /// `Db` — e.g. to pass to [`Outbox::builder`](crate::outbox::Outbox::builder).
    #[must_use]
    pub fn db(&self) -> Db {
        (*self.db).clone()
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
        F: for<'a> FnOnce(&'a DbTx<'a>) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>
            + Send,
    {
        self.db.transaction_ref_mapped(f).await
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
        self.db
            .transaction_ref_mapped_with_config(tx_config, f)
            .await
    }
}

/// An original database error that can be inspected for lock contention.
/// The retry policy decides whether this error warrants another attempt.
pub struct RetrySource<'a>(&'a sea_orm::DbErr);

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

/// Identify database errors for [`AsyncDBProvider::transaction_with_retry`].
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
                    None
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

/// A [`DBProvider`] that accepts async closures borrowing service and request data.
///
/// Convert the provider from the gear context with `into()` to reuse its pool.
/// Existing services can keep using [`DBProvider`] with boxed callbacks.
///
/// ```no_run
/// # use toolkit_db::{AsyncDBProvider, DBProvider, DbError};
/// # async fn example(db: DBProvider<DbError>) -> Result<(), DbError> {
/// let provider: AsyncDBProvider<DbError> = db.into();
/// let input = String::from("example");
/// let length = provider.transaction(async |_tx| Ok(input.len())).await?;
/// assert_eq!(length, input.len());
/// # Ok(())
/// # }
/// ```
pub struct AsyncDBProvider<E> {
    inner: DBProvider<E>,
}

impl<E> std::fmt::Debug for AsyncDBProvider<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsyncDBProvider")
            .field("db", &self.inner.db)
            .finish()
    }
}

impl<E> Clone for AsyncDBProvider<E> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<Old, E> From<DBProvider<Old>> for AsyncDBProvider<E> {
    fn from(provider: DBProvider<Old>) -> Self {
        Self {
            inner: DBProvider {
                db: provider.db,
                _error: PhantomData,
            },
        }
    }
}

impl<E> AsyncDBProvider<E>
where
    E: From<DbError> + Send + 'static,
{
    /// Wrap an owned [`Db`]. If `GearCtx` already supplied a [`DBProvider`],
    /// convert it with `into()` to reuse its handle directly.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self {
            inner: DBProvider::new(db),
        }
    }

    /// Create a non-transactional runner.
    ///
    /// # Errors
    ///
    /// Returns `E` if [`Db::conn`] fails, including inside a transaction.
    pub fn conn(&self) -> Result<DbConn<'_>, E> {
        self.inner.conn()
    }

    /// Run an async closure once with the default transaction settings.
    ///
    /// # Cancellation
    ///
    /// NOT cancel-safe.
    /// Dropping the future during the body leaves rollback to the driver.
    /// During commit the outcome is unknown. Deferred outbox wakes can be
    /// lost, so committed messages may wait for reconciliation.
    ///
    /// # Errors
    ///
    /// Returns the closure error after rollback or a begin or commit failure mapped into `E`.
    pub async fn transaction<T, F>(&self, body: F) -> Result<T, E>
    where
        T: Send + 'static,
        F: for<'a, 'b> AsyncFnOnce(&'a DbTx<'b>) -> Result<T, E> + Send,
    {
        self.transaction_with_config(TxConfig::default(), body)
            .await
    }

    /// Run [`Self::transaction`] with a specific isolation level and access mode.
    ///
    /// # Cancellation
    ///
    /// NOT cancel-safe.
    /// As in [`Self::transaction`], dropping the body relies on driver rollback.
    /// Cancelling during commit leaves its outcome unknown and can lose outbox wakes.
    ///
    /// # Errors
    ///
    /// Returns the closure error after rollback or a begin or commit failure mapped into `E`.
    pub async fn transaction_with_config<T, F>(&self, config: TxConfig, body: F) -> Result<T, E>
    where
        T: Send + 'static,
        F: for<'a, 'b> AsyncFnOnce(&'a DbTx<'b>) -> Result<T, E> + Send,
    {
        self.inner
            .db
            .run_transaction(config, (), async move |(), tx| body(tx).await)
            .await
            .map_err(|(error, _)| error)
    }

    /// Retry an async transaction on contention, using [`Db::transaction_with_retry`]'s policy.
    ///
    /// Pass an `async |tx| { ... }` closure that borrows its inputs. Each attempt
    /// copies the references and receives a fresh transaction. The domain
    /// error selects which failures to classify via [`HasRetrySource`].
    /// Keep external side effects outside the body so it is safe to replay.
    ///
    /// # Cancellation
    ///
    /// NOT cancel-safe.
    /// Each attempt has the cancellation behavior of [`Self::transaction`].
    /// Dropping the future during backoff stops retries with no attempt in flight.
    ///
    /// # Errors
    ///
    /// Returns the last domain or database error if the transaction fails.
    pub async fn transaction_with_retry<T, F>(&self, tx_config: TxConfig, body: F) -> Result<T, E>
    where
        E: HasRetrySource,
        T: Send + 'static,
        F: for<'a, 'b> AsyncFnOnce(&'a DbTx<'b>) -> Result<T, E> + Copy + Send,
    {
        self.inner
            .db
            .retry_transaction(
                tx_config,
                crate::DEFAULT_TX_RETRY_ATTEMPTS,
                |error: &E| error.retry_source().map(|source| source.0),
                (),
                async move |&mut (), tx| body(tx).await,
            )
            .await
    }
}
