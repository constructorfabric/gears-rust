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
    TxConfig, connect_db,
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
    #[derive(Debug)]
    struct Unclassified;
    impl From<DbError> for Unclassified {
        fn from(_: DbError) -> Self {
            Self
        }
    }

    let db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .unwrap();
    let provider = DBProvider::<Unclassified>::new(db);
    let value = String::from("moved once");
    let tx = provider.transaction(TxConfig::read_write(), async move |_| Ok(value));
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
    let transaction = provider.transaction(TxConfig::read_write(), async |tx| {
        tokio::task::yield_now().await;
        assert_send(&tx);
        input.push_str("borrowed");
        assert!(matches!(other.conn(), Err(DbError::ConnRequestedInsideTx)));
        Ok(())
    });
    assert_send(&transaction);
    transaction.await.unwrap();
    assert_eq!(input, "borrowed");

    let transaction = provider.transaction(TxConfig::read_write(), async move |_tx| Ok(input));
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
        .transaction(TxConfig::read_write().serializable(), async |_tx| {
            assert_eq!(
                toolkit_db::secure::transaction_isolation_for_testing(),
                Some(Some(toolkit_db::secure::TxIsolationLevel::Serializable))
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
    let transaction = provider.transaction(
        TxConfig::read_write().serializable().with_retry(),
        async |tx| {
            #[cfg(feature = "test-support")]
            assert_eq!(
                toolkit_db::secure::transaction_isolation_for_testing(),
                Some(Some(toolkit_db::secure::TxIsolationLevel::Serializable))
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
        },
    );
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
        .transaction(TxConfig::read_write().with_retry(), async |_tx| {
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
        .transaction(TxConfig::read_write().with_retry(), async |_tx| {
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
    for wrapped in [false, true] {
        let attempts = AtomicU32::new(0);
        provider
            .transaction(TxConfig::read_write().with_retry(), async |_tx| {
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    let busy = ScopeError::Db(sqlite_busy_err());
                    if wrapped {
                        return Err(DbError::Other(anyhow::Error::new(busy)));
                    }
                    let error = DbError::from(busy);
                    assert!(matches!(error, DbError::Sea(DbErr::Exec(_))));
                    return Err(error);
                }
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }
    for refusal in [
        ScopeError::Denied("access denied"),
        ScopeError::ReadOnlyTransaction,
    ] {
        let error = DbError::from(refusal);
        assert!(matches!(&error, DbError::Other(e) if e.is::<ScopeError>()));
        assert!(error.retry_source().is_none());
    }
}

#[tokio::test]
async fn retry_accepts_a_typed_driver_error_inside_anyhow() {
    let db: toolkit_db::Db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .unwrap();
    let attempts = AtomicU32::new(0);
    db.transaction(TxConfig::read_write().with_retry(), async |_tx| {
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
        .transaction(TxConfig::read_write().with_retry(), async |_tx| {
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
    let db: toolkit_db::Db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .expect("connect sqlite memory");
    let counter = AtomicU32::new(0);

    let result: Result<u32, TestError> = db
        .transaction(TxConfig::read_write().with_retry(), async |_tx| {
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
    let db: toolkit_db::Db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .expect("connect sqlite memory");
    let counter = AtomicU32::new(0);

    let result: Result<(), TestError> = db
        .transaction(TxConfig::read_write().with_max_attempts(3), async |_tx| {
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
    let db: toolkit_db::Db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .expect("connect sqlite memory");
    let counter = AtomicU32::new(0);

    let result: Result<(), TestError> = db
        .transaction(TxConfig::read_write().with_max_attempts(3), async |_tx| {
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
    let db: toolkit_db::Db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .expect("connect sqlite memory");
    let counter = AtomicU32::new(0);

    let result: Result<(), TestError> = db
        .transaction(TxConfig::read_write().with_max_attempts(3), async |_tx| {
            counter.fetch_add(1, Ordering::SeqCst);
            Err(TestError::Db(DbError::InvalidConfig("boom".to_owned())))
        })
        .await;

    assert!(matches!(result, Err(TestError::Db(_))), "got {result:?}");
    assert_eq!(counter.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn zero_max_attempts_treated_as_one() {
    let db: toolkit_db::Db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .expect("connect sqlite memory");
    let counter = AtomicU32::new(0);

    let result: Result<(), TestError> = db
        .transaction(TxConfig::read_write().with_max_attempts(0), async |_tx| {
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

#[tokio::test]
async fn borrowed_owned_body_retries_typed_anyhow_errors_only() {
    let db: toolkit_db::Db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .unwrap();
    let value = String::from("retained");
    let attempts = AtomicU32::new(0);
    let body = async move |tx: &toolkit_db::DbTx<'_>| {
        tokio::task::yield_now().await;
        assert_send(tx);
        let attempt = attempts.fetch_add(1, Ordering::SeqCst);
        if attempt == 0 {
            return Err(anyhow::Error::new(sqlite_busy_err()).context("saving"));
        }
        Ok((value.len(), attempt))
    };
    let operation = db.transaction(TxConfig::read_write().with_retry(), &body);
    assert_send(&operation);
    assert_eq!(operation.await.unwrap(), (8, 1));
    assert!(
        anyhow::anyhow!("{}", sqlite_busy_err())
            .retry_source()
            .is_none()
    );
    assert!(
        anyhow::Error::new(DbError::Sea(sqlite_busy_err()))
            .retry_source()
            .is_some()
    );
}

#[test]
fn anyhow_preserves_typed_write_errors_but_never_retries_access_denials() {
    use toolkit_db::{outbox::OutboxError, secure::ScopeError};

    let secure = anyhow::Error::new(ScopeError::Db(sqlite_busy_err())).context("insert");
    let outbox = anyhow::Error::new(OutboxError::Database(sqlite_busy_err())).context("enqueue");
    assert!(secure.retry_source().is_some());
    assert!(outbox.retry_source().is_some());
    for denied in [
        anyhow::Error::new(ScopeError::Denied("access denied")),
        anyhow::Error::new(ScopeError::ReadOnlyTransaction),
        anyhow::Error::new(OutboxError::ReadOnlyTransaction),
    ] {
        assert!(denied.retry_source().is_none());
    }
}

#[tokio::test]
async fn legacy_and_async_share_guard_and_retry_engine() {
    use toolkit_db::legacy::DbExt;

    let db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .unwrap();
    let legacy = toolkit_db::legacy::DBProvider::<DbError>::new(db.clone());
    let current = DBProvider::<DbError>::new(legacy.clone());
    current
        .transaction(TxConfig::read_only(), async |_| {
            assert!(matches!(legacy.conn(), Err(DbError::ConnRequestedInsideTx)));
            Ok(())
        })
        .await
        .unwrap();
    legacy
        .transaction(move |_| {
            assert!(matches!(
                current.conn(),
                Err(DbError::ConnRequestedInsideTx)
            ));
            Box::pin(async move {
                assert!(matches!(
                    current.conn(),
                    Err(DbError::ConnRequestedInsideTx)
                ));
                Ok(())
            })
        })
        .await
        .unwrap();

    let mut count = 0;
    let retry = db.transaction_with_retry_max(
        toolkit_db::legacy::TxConfig::serializable(),
        2,
        |e: &TestError| match e {
            TestError::Retryable(inner) => Some(inner),
            _ => None,
        },
        |_| {
            count += 1;
            let n = count;
            Box::pin(async move {
                if n == 1 {
                    Err(TestError::Retryable(sqlite_busy_err()))
                } else {
                    Ok(n)
                }
            })
        },
    );
    assert_send(&retry);
    assert_eq!(retry.await.unwrap(), 2);
    assert_eq!(count, 2);
    assert!(db.conn().is_ok());
}

#[tokio::test]
async fn context_provider_moves_into_service_or_raw_handle() {
    let original = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .unwrap();
    let context = toolkit_db::legacy::DBProvider::<DbError>::new(original);
    let provider: DBProvider<DbError> = context.clone().into();
    let raw: toolkit_db::Db = context.into();
    provider
        .transaction(TxConfig::read_only(), async |_| {
            assert!(matches!(raw.conn(), Err(DbError::ConnRequestedInsideTx)));
            Ok(())
        })
        .await
        .unwrap();
    raw.transaction(TxConfig::read_write(), async |_| Ok::<_, DbError>(()))
        .await
        .unwrap();
    let next = DBProvider::<DbError>::new(provider);
    assert!(next.conn().is_ok());
}

#[tokio::test]
async fn legacy_owned_and_current_borrowed_transactions_share_one_db() {
    let db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .unwrap();
    let (db, result) = {
        use toolkit_db::legacy::OwnedDbExt;
        db.transaction(|_| Box::pin(async { Ok(7_u32) })).await
    };
    assert_eq!(result.unwrap(), 7);
    db.transaction(TxConfig::read_only(), async |_| Ok::<_, DbError>(()))
        .await
        .unwrap();
}
