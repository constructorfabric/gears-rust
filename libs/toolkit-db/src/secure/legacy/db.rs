use super::{InfraError, TxConfig, TxError};
use crate::secure::db::AttemptError;
use crate::{DEFAULT_TX_RETRY_ATTEMPTS, DbError, DbTx};
use std::{future::Future, pin::Pin};

use crate::Db;

impl Db {
    // Preserve the boxed future's explicit Send bound across async_trait and spawn.
    async fn run_boxed<T, E, F>(&self, cfg: crate::TxConfig, body: F) -> Result<T, AttemptError<E>>
    where
        F: for<'a> FnOnce(&'a DbTx<'a>) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>
            + Send,
    {
        let txn = self
            .begin_tx_with_config(cfg)
            .await
            .map_err(AttemptError::Begin)?;
        let tx = DbTx {
            tx: &txn,
            access_mode: cfg.access_mode.unwrap_or_default(),
        };
        let (res, wakes) =
            crate::secure::db::with_tx_guard(&txn, cfg.isolation, async { body(&tx).await }).await;
        crate::Db::finish_attempt(txn, res, wakes).await
    }
}

/// Borrowed boxed callbacks for a shared database handle.
pub trait DbExt: Sized {
    /// Compatibility entry point for boxed callbacks.
    ///
    /// # Errors
    /// Returns transaction or callback errors.
    fn transaction_ref<F, T>(&self, f: F) -> impl Future<Output = Result<T, DbError>> + Send
    where
        F: for<'a> FnOnce(
                &'a DbTx<'a>,
            )
                -> Pin<Box<dyn Future<Output = Result<T, DbError>> + Send + 'a>>
            + Send,
        T: Send + 'static;
    /// Compatibility entry point for boxed callbacks.
    ///
    /// # Errors
    /// Returns transaction or callback errors.
    fn transaction_ref_mapped<F, T, E>(&self, f: F) -> impl Future<Output = Result<T, E>> + Send
    where
        E: From<DbError> + Send + 'static,
        F: for<'a> FnOnce(&'a DbTx<'a>) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>
            + Send,
        T: Send + 'static;
    /// Compatibility entry point for boxed callbacks.
    ///
    /// # Errors
    /// Returns transaction or callback errors.
    fn transaction_ref_mapped_with_config<F, T, E>(
        &self,
        tx_config: TxConfig,
        f: F,
    ) -> impl Future<Output = Result<T, E>> + Send
    where
        E: From<DbError> + Send + 'static,
        F: for<'a> FnOnce(&'a DbTx<'a>) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>
            + Send,
        T: Send + 'static;
    /// Retry a boxed callback using the caller's error extractor.
    /// The extractor receives converted errors from all three phases.
    /// Returning `None` also stops retries on begin and commit failures.
    ///
    /// # Errors
    /// Returns transaction or callback errors.
    fn transaction_with_retry<T, E, X, F>(
        &self,
        tx_config: TxConfig,
        extract_db_err: X,
        body: F,
    ) -> impl Future<Output = Result<T, E>> + Send
    where
        E: From<DbError> + Send + 'static,
        T: Send + 'static,
        X: Fn(&E) -> Option<&sea_orm::DbErr> + Send,
        F: for<'a> FnMut(&'a DbTx<'a>) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>
            + Send;
    /// Retry a boxed callback using the caller's error extractor.
    /// The extractor receives converted errors from all three phases.
    /// Returning `None` also stops retries on begin and commit failures.
    ///
    /// # Errors
    /// Returns transaction or callback errors.
    fn transaction_with_retry_max<T, E, X, F>(
        &self,
        tx_config: TxConfig,
        max_attempts: u32,
        extract_db_err: X,
        body: F,
    ) -> impl Future<Output = Result<T, E>> + Send
    where
        E: From<DbError> + Send + 'static,
        T: Send + 'static,
        X: Fn(&E) -> Option<&sea_orm::DbErr> + Send,
        F: for<'a> FnMut(&'a DbTx<'a>) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>
            + Send;
}

impl DbExt for Db {
    fn transaction_ref<F, T>(&self, f: F) -> impl Future<Output = Result<T, DbError>> + Send
    where
        F: for<'a> FnOnce(
                &'a DbTx<'a>,
            )
                -> Pin<Box<dyn Future<Output = Result<T, DbError>> + Send + 'a>>
            + Send,
        T: Send + 'static,
    {
        self.transaction_ref_mapped(f)
    }
    fn transaction_ref_mapped<F, T, E>(&self, f: F) -> impl Future<Output = Result<T, E>> + Send
    where
        E: From<DbError> + Send + 'static,
        F: for<'a> FnOnce(&'a DbTx<'a>) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>
            + Send,
        T: Send + 'static,
    {
        self.transaction_ref_mapped_with_config(TxConfig::default(), f)
    }
    fn transaction_ref_mapped_with_config<F, T, E>(
        &self,
        tx_config: TxConfig,
        f: F,
    ) -> impl Future<Output = Result<T, E>> + Send
    where
        E: From<DbError> + Send + 'static,
        F: for<'a> FnOnce(&'a DbTx<'a>) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>
            + Send,
        T: Send + 'static,
    {
        // Keep large owned captures and results out of the caller’s future.
        let attempt = Box::pin(self.run_boxed(tx_config.into(), f));
        async move { attempt.await.map_err(AttemptError::into_error) }
    }
    fn transaction_with_retry<T, E, X, F>(
        &self,
        tx_config: TxConfig,
        extract_db_err: X,
        body: F,
    ) -> impl Future<Output = Result<T, E>> + Send
    where
        E: From<DbError> + Send + 'static,
        T: Send + 'static,
        X: Fn(&E) -> Option<&sea_orm::DbErr> + Send,
        F: for<'a> FnMut(&'a DbTx<'a>) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>
            + Send,
    {
        self.transaction_with_retry_max(tx_config, DEFAULT_TX_RETRY_ATTEMPTS, extract_db_err, body)
    }
    fn transaction_with_retry_max<T, E, X, F>(
        &self,
        tx_config: TxConfig,
        max_attempts: u32,
        extract_db_err: X,
        mut body: F,
    ) -> impl Future<Output = Result<T, E>> + Send
    where
        E: From<DbError> + Send + 'static,
        T: Send + 'static,
        X: Fn(&E) -> Option<&sea_orm::DbErr> + Send,
        F: for<'a> FnMut(&'a DbTx<'a>) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>
            + Send,
    {
        let cfg = crate::TxConfig::from(tx_config);
        async move {
            let mut attempt = 1;
            loop {
                match self.run_boxed(cfg, &mut body).await {
                    Ok(value) => return Ok(value),
                    Err(error) => {
                        // The boxed API lets the caller opt out of retry in every phase.
                        let phase = error.phase();
                        let error = error.into_error();
                        let Some(delay) = self.retry_delay(
                            attempt,
                            max_attempts.max(1),
                            phase,
                            extract_db_err(&error),
                        ) else {
                            return Err(error);
                        };
                        tokio::time::sleep(delay).await;
                        attempt += 1;
                    }
                }
            }
        }
    }
}
/// Consuming boxed callbacks. Import only in modules using the old owned API.
pub trait OwnedDbExt: Sized {
    /// Compatibility entry point for boxed callbacks.
    ///
    /// # Errors
    /// Returns transaction or callback errors.
    fn transaction<F, T>(self, f: F) -> impl Future<Output = (Self, anyhow::Result<T>)> + Send
    where
        F: for<'a> FnOnce(
                &'a DbTx<'a>,
            )
                -> Pin<Box<dyn Future<Output = anyhow::Result<T>> + Send + 'a>>
            + Send,
        T: Send + 'static;
    /// Compatibility entry point for boxed callbacks.
    ///
    /// # Errors
    /// Returns transaction or callback errors.
    fn transaction_with_config<T, F>(
        self,
        config: TxConfig,
        f: F,
    ) -> impl Future<Output = (Self, anyhow::Result<T>)> + Send
    where
        T: Send + 'static,
        F: for<'a> FnOnce(
                &'a DbTx<'a>,
            )
                -> Pin<Box<dyn Future<Output = anyhow::Result<T>> + Send + 'a>>
            + Send;
    /// Compatibility entry point for boxed callbacks.
    ///
    /// # Errors
    /// Returns transaction or callback errors.
    fn in_transaction<T, E, F>(
        self,
        f: F,
    ) -> impl Future<Output = (Self, Result<T, TxError<E>>)> + Send
    where
        T: Send + 'static,
        E: std::fmt::Debug + std::fmt::Display + Send + 'static,
        F: for<'a> FnOnce(&'a DbTx<'a>) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>
            + Send;
}

impl OwnedDbExt for Db {
    async fn transaction<F, T>(self, f: F) -> (Self, anyhow::Result<T>)
    where
        F: for<'a> FnOnce(
                &'a DbTx<'a>,
            )
                -> Pin<Box<dyn Future<Output = anyhow::Result<T>> + Send + 'a>>
            + Send,
        T: Send + 'static,
    {
        self.transaction_with_config(TxConfig::default(), f).await
    }
    async fn transaction_with_config<T, F>(
        self,
        config: TxConfig,
        f: F,
    ) -> (Self, anyhow::Result<T>)
    where
        T: Send + 'static,
        F: for<'a> FnOnce(
                &'a DbTx<'a>,
            )
                -> Pin<Box<dyn Future<Output = anyhow::Result<T>> + Send + 'a>>
            + Send,
    {
        let result = self.run_boxed(config.into(), f).await.map_err(|e| match e {
            AttemptError::Body(e) => e,
            AttemptError::Begin(e) | AttemptError::Commit(e) => e.into(),
        });
        (self, result)
    }
    async fn in_transaction<T, E, F>(self, f: F) -> (Self, Result<T, TxError<E>>)
    where
        T: Send + 'static,
        E: std::fmt::Debug + std::fmt::Display + Send + 'static,
        F: for<'a> FnOnce(&'a DbTx<'a>) -> Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>
            + Send,
    {
        let result = self
            .run_boxed(crate::TxConfig::DATABASE_DEFAULTS, f)
            .await
            .map_err(|e| match e {
                AttemptError::Body(e) => TxError::Domain(e),
                AttemptError::Begin(e) | AttemptError::Commit(e) => {
                    TxError::Infra(InfraError::new(e.to_string()))
                }
            });
        (self, result)
    }
}
