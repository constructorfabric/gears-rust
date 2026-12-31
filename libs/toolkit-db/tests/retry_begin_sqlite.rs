#![cfg(feature = "sqlite")]

//! Keep this probe in its own test binary. It counts tracing events at a
//! callsite whose interest cache is shared across parallel retry tests.

use std::sync::atomic::{AtomicU32, Ordering};
use toolkit_db::{ConnectOpts, DbError, HasRetrySource, RetrySource, TxConfig, connect_db};

#[derive(Debug)]
struct Unclassified(DbError);

impl From<DbError> for Unclassified {
    fn from(error: DbError) -> Self {
        Self(error)
    }
}

impl HasRetrySource for Unclassified {
    fn retry_source(&self) -> Option<RetrySource<'_>> {
        None
    }
}

#[tokio::test]
async fn busy_begin_retries_even_when_the_body_error_has_no_retry_source() {
    use std::sync::Arc;
    use toolkit_db::legacy::{self, DbExt};
    use tracing::instrument::WithSubscriber;
    use tracing_subscriber::prelude::*;

    // Count retries directly. A failed BEGIN never calls the body, and only the
    // terminal error should be converted to the service's error type.
    struct Retries(Arc<AtomicU32>);
    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Retries {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let fields = event.metadata().fields();
            if fields.field("max_attempts").is_some() && fields.field("delay").is_some() {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let dsn = format!(
        "sqlite://{}/busy.db?mode=rwc&transaction_mode=immediate&busy_timeout=0",
        dir.path().display()
    );
    let holder: toolkit_db::Db = connect_db(&dsn, ConnectOpts::default()).await.unwrap();
    let writer: toolkit_db::Db = connect_db(&dsn, ConnectOpts::default()).await.unwrap();
    let retries = Arc::new(AtomicU32::new(0));
    let subscriber = tracing_subscriber::registry().with(Retries(Arc::clone(&retries)));
    let (ready, locked) = tokio::sync::oneshot::channel();
    let (release, wait) = tokio::sync::oneshot::channel();
    let hold = holder.transaction(TxConfig::read_write(), async move |_| {
        ready.send(()).unwrap();
        wait.await.unwrap();
        Ok::<(), DbError>(())
    });
    let contend = async {
        locked.await.unwrap();
        // The legacy extractor must see the converted BEGIN failure and
        // can veto retry even though the underlying driver error is BUSY.
        let calls = AtomicU32::new(0);
        let stopped = writer
            .transaction_with_retry_max(
                legacy::TxConfig::default(),
                3,
                |_: &Unclassified| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    None
                },
                |_| Box::pin(async { Ok::<(), Unclassified>(()) }),
            )
            .await;
        assert!(matches!(stopped, Err(Unclassified(DbError::Sea(_)))));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let result = writer
            .transaction(TxConfig::read_write().with_max_attempts(3), async |_| {
                Err::<(), _>(Unclassified(DbError::InvalidConfig(
                    "unexpected body".into(),
                )))
            })
            .with_subscriber(subscriber)
            .await;
        release.send(()).unwrap();
        result
    };
    let (lock_result, result) = tokio::join!(hold, contend);
    lock_result.unwrap();
    assert!(
        matches!(&result, Err(Unclassified(DbError::Sea(e))) if toolkit_db::contention::is_retryable_contention(writer.backend(), e)),
        "{result:?}"
    );
    assert_eq!(retries.load(Ordering::SeqCst), 2, "{result:?}");
}
