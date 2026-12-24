#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(feature = "sqlite")]

//! Tests for retry policies on `TxConfig`.
//!
//! These exercise the retry policy itself (retry source, attempt counting,
//! exhaustion, log on retry) using `sqlite::memory:`. The retryable case
//! constructs a real `SQLITE_BUSY` `DbErr` so that the helper's internal
//! call to [`toolkit_db::contention::is_retryable_contention`] flags it as
//! retryable for the `SQLite` backend.

use std::sync::atomic::{AtomicU32, Ordering};

use sea_orm::{DbErr, RuntimeErr};
use toolkit_db::{
    ConnectOpts, DBProvider, DEFAULT_TX_RETRY_ATTEMPTS, DbError, HasRetrySource, RetrySource,
    connect_db, secure::TxConfig,
};

#[derive(Debug)]
enum TestError {
    /// Wraps a real `DbErr` whose string representation is recognised by
    /// `is_retryable_contention` as a `SQLite` BUSY (code 5).
    Retryable(DbErr),
    Permanent,
    Db(DbError),
}

impl From<DbError> for TestError {
    fn from(e: DbError) -> Self {
        TestError::Db(e)
    }
}

impl HasRetrySource for TestError {
    fn retry_source(&self) -> Option<RetrySource<'_>> {
        // This fixture deliberately opts out for the Db variant.
        match self {
            Self::Retryable(error) => Some(error.into()),
            Self::Permanent | Self::Db(_) => None,
        }
    }
}

fn sqlite_busy_err() -> DbErr {
    DbErr::Exec(RuntimeErr::Internal(
        "Execution Error: error returned from database: (code: 5) database is locked".to_owned(),
    ))
}

fn assert_send<T: Send>(_: &T) {}

#[tokio::test]
async fn one_shot_config_accepts_owned_input_without_a_retry_classifier() {
    let db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .unwrap();
    let provider = DBProvider::<anyhow::Error>::new(db);
    let value = String::from("moved once");
    let tx = provider.transaction_with_config(TxConfig::read_write(), async move |_| Ok(value));
    assert_send(&tx);
    assert_eq!(tx.await.unwrap(), "moved once");
}

#[tokio::test]
async fn async_provider_borrows_and_moves_inputs_in_send_futures() {
    let db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .unwrap();
    let other = DBProvider::<DbError>::new(db.clone());
    let provider = DBProvider::<TestError>::new(db);
    let mut input = String::new();
    let transaction = provider.transaction(async |tx| {
        tokio::task::yield_now().await;
        assert_send(&tx);
        input.push_str("borrowed");
        assert!(matches!(other.conn(), Err(DbError::ConnRequestedInsideTx)));
        Ok(())
    });
    assert_send(&transaction);
    transaction.await.unwrap();
    assert_eq!(input, "borrowed");

    let transaction =
        provider.transaction_with_config(TxConfig::read_write(), async move |_tx| Ok(input));
    assert_send(&transaction);
    assert_eq!(transaction.await.unwrap(), "borrowed");
    assert!(provider.conn().is_ok());
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn async_provider_applies_requested_isolation() {
    let db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .unwrap();
    let provider = DBProvider::<DbError>::new(db);
    provider
        .transaction_with_config(TxConfig::serializable(), async |_tx| {
            assert_eq!(
                toolkit_db::secure::transaction_isolation_for_testing(),
                Some(TxConfig::serializable().isolation)
            );
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn provider_retry_borrows_inputs_and_is_send() {
    let db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .expect("connect sqlite memory");
    let provider = DBProvider::<TestError>::new(db);
    let attempts = AtomicU32::new(0);
    let transaction =
        provider.transaction_with_config(TxConfig::serializable().with_retry(), async |tx| {
            #[cfg(feature = "test-support")]
            assert_eq!(
                toolkit_db::secure::transaction_isolation_for_testing(),
                Some(TxConfig::serializable().isolation)
            );
            tokio::task::yield_now().await;
            assert!(matches!(
                provider.conn(),
                Err(TestError::Db(DbError::ConnRequestedInsideTx))
            ));
            assert_send(&tx);
            if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(TestError::Retryable(sqlite_busy_err()))
            } else {
                Ok(())
            }
        });
    assert_send(&transaction);
    transaction.await.unwrap();
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert!(provider.conn().is_ok());
}

#[tokio::test]
async fn retry_respects_domain_opt_out() {
    let db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .unwrap();
    let provider = DBProvider::<TestError>::new(db);
    let attempts = AtomicU32::new(0);
    let result: Result<(), TestError> = provider
        .transaction_with_config(TxConfig::read_write().with_retry(), async |_tx| {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err(TestError::Db(DbError::Sea(sqlite_busy_err())))
        })
        .await;
    assert!(matches!(result, Err(TestError::Db(DbError::Sea(_)))));
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn provider_exhausts_default_budget_and_returns_last_error() {
    let db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .unwrap();
    let provider = DBProvider::<TestError>::new(db);
    let attempts = AtomicU32::new(0);
    let result: Result<(), TestError> = provider
        .transaction_with_config(TxConfig::read_write().with_retry(), async |_tx| {
            let n = attempts.fetch_add(1, Ordering::SeqCst) + 1;
            Err(TestError::Retryable(DbErr::Custom(format!(
                "attempt {n}: {}",
                sqlite_busy_err()
            ))))
        })
        .await;
    assert_eq!(attempts.load(Ordering::SeqCst), DEFAULT_TX_RETRY_ATTEMPTS);
    assert!(
        matches!(result, Err(TestError::Retryable(DbErr::Custom(msg)))
        if msg == format!("attempt {DEFAULT_TX_RETRY_ATTEMPTS}: {}", sqlite_busy_err()))
    );
}

#[tokio::test]
async fn provider_retries_contention_from_secure_queries() {
    use toolkit_db::secure::ScopeError;

    let db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .unwrap();
    let provider = DBProvider::<DbError>::new(db);
    let attempts = AtomicU32::new(0);
    provider
        .transaction_with_config(TxConfig::read_write().with_retry(), async |_tx| {
            if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(DbError::from(ScopeError::Db(sqlite_busy_err())));
            }
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert!(
        DbError::from(ScopeError::Denied("access denied"))
            .retry_source()
            .is_none()
    );
}

#[tokio::test]
async fn retry_accepts_a_typed_driver_error_inside_anyhow() {
    let db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .unwrap();
    let attempts = AtomicU32::new(0);
    db.transaction_with_config(TxConfig::read_write().with_retry(), async |_tx| {
        if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(DbError::Other(anyhow::Error::new(sqlite_busy_err())));
        }
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    let text = DbError::Other(anyhow::anyhow!("{}", sqlite_busy_err()));
    assert!(text.retry_source().is_none());
}

#[tokio::test]
async fn provider_does_not_retry_configuration_errors() {
    let db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .unwrap();
    let provider = DBProvider::<DbError>::new(db);
    let attempts = AtomicU32::new(0);
    let result: Result<(), DbError> = provider
        .transaction_with_config(TxConfig::read_write().with_retry(), async |_tx| {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err(DbError::InvalidConfig(sqlite_busy_err().to_string()))
        })
        .await;
    assert!(matches!(result, Err(DbError::InvalidConfig(_))));
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn retry_default_succeeds_after_transient_failures() {
    // The default budget is `DEFAULT_TX_RETRY_ATTEMPTS` (= 3), so a body
    // that fails twice and succeeds on the third attempt must succeed without
    // the caller specifying a max.
    let db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .expect("connect sqlite memory");
    let counter = AtomicU32::new(0);

    let result: Result<u32, TestError> = db
        .transaction_with_config(TxConfig::read_write().with_retry(), async |_tx| {
            let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
            if n < DEFAULT_TX_RETRY_ATTEMPTS {
                Err(TestError::Retryable(sqlite_busy_err()))
            } else {
                Ok(n)
            }
        })
        .await;

    assert!(
        matches!(result, Ok(n) if n == DEFAULT_TX_RETRY_ATTEMPTS),
        "got {result:?}"
    );
    assert_eq!(counter.load(Ordering::SeqCst), DEFAULT_TX_RETRY_ATTEMPTS);
}

#[tokio::test]
async fn retry_returns_last_error_on_exhaustion() {
    let db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .expect("connect sqlite memory");
    let counter = AtomicU32::new(0);

    let result: Result<(), TestError> = db
        .transaction_with_config(TxConfig::read_write().with_max_attempts(3), async |_tx| {
            counter.fetch_add(1, Ordering::SeqCst);
            Err(TestError::Retryable(sqlite_busy_err()))
        })
        .await;

    assert!(
        matches!(result, Err(TestError::Retryable(_))),
        "got {result:?}"
    );
    assert_eq!(counter.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn non_retryable_error_returns_immediately() {
    let db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .expect("connect sqlite memory");
    let counter = AtomicU32::new(0);

    let result: Result<(), TestError> = db
        .transaction_with_config(TxConfig::read_write().with_max_attempts(3), async |_tx| {
            counter.fetch_add(1, Ordering::SeqCst);
            Err(TestError::Permanent)
        })
        .await;

    assert!(
        matches!(result, Err(TestError::Permanent)),
        "got {result:?}"
    );
    assert_eq!(counter.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn retry_source_returning_none_skips_retry() {
    // A body whose error doesn't expose a `DbErr` must
    // not be retried even if the helper has attempts remaining.
    let db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .expect("connect sqlite memory");
    let counter = AtomicU32::new(0);

    let result: Result<(), TestError> = db
        .transaction_with_config(TxConfig::read_write().with_max_attempts(3), async |_tx| {
            counter.fetch_add(1, Ordering::SeqCst);
            Err(TestError::Db(DbError::InvalidConfig("boom".to_owned())))
        })
        .await;

    assert!(matches!(result, Err(TestError::Db(_))), "got {result:?}");
    assert_eq!(counter.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn zero_max_attempts_treated_as_one() {
    let db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .expect("connect sqlite memory");
    let counter = AtomicU32::new(0);

    let result: Result<(), TestError> = db
        .transaction_with_config(TxConfig::read_write().with_max_attempts(0), async |_tx| {
            counter.fetch_add(1, Ordering::SeqCst);
            Err(TestError::Retryable(sqlite_busy_err()))
        })
        .await;

    assert!(
        matches!(result, Err(TestError::Retryable(_))),
        "got {result:?}"
    );
    assert_eq!(counter.load(Ordering::SeqCst), 1);
}
