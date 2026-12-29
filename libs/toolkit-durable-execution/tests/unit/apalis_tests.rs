use super::*;
#[tokio::test]
async fn rejects_unsupported_and_in_memory_dsns() {
    let memory = "durable SQLite queue requires a database file";
    for (url, reason) in [
        (
            "mysql://fixture/durable",
            "durable queue requires PostgreSQL or SQLite",
        ),
        ("sqlite::memory:", memory),
        ("sqlite://:memory:", memory),
        ("sqlite://%3Amemory%3A", memory),
        ("sqlite://queue.db?mode=memory&cache=shared", memory),
        ("sqlite://queue.db?mode=mem%6Fry&cache=shared", memory),
    ] {
        let error = Queue::connect(url, "test", 1).await.err().unwrap();
        assert_eq!(error.to_string(), reason, "{url}");
    }
}

#[tokio::test]
async fn accepts_file_names_that_only_look_like_in_memory_markers() {
    let dir = tempfile::tempdir().unwrap();
    for file in ["mode=memory-backup.db", "queue:memory:archive.db"] {
        let url = toolkit_db::sqlite_file_dsn(&dir.path().join(file)).unwrap();
        Queue::connect(&url, "test", 1).await.unwrap();
        assert!(dir.path().join(file).is_file(), "{file}");
    }
}

#[tokio::test]
async fn sqlite_connection_failure_does_not_echo_the_dsn() {
    let error = Queue::connect("sqlite:file://user:queue-secret@host/queue.db", "test", 1)
        .await
        .err()
        .unwrap();
    let rendered = format!("{error} {error:?} {error:#}");
    assert!(
        error
            .to_string()
            .starts_with("SQLite queue database is unavailable")
            || error.to_string() == "invalid SQLite queue DSN",
        "{error}"
    );
    assert!(error.source().is_none());
    assert!(!rendered.contains("queue-secret"), "{rendered}");
}

#[tokio::test]
async fn rejected_journal_file_keeps_its_journal_mode() {
    use sqlx::{ConnectOptions as _, sqlite::SqliteConnectOptions};
    let dir = tempfile::tempdir().unwrap();
    let url = toolkit_db::sqlite_file_dsn(&dir.path().join("journal.db")).unwrap();
    let options = url
        .parse::<SqliteConnectOptions>()
        .unwrap()
        .create_if_missing(true);
    let mut journal = options.connect().await.unwrap();
    sqlx::query("CREATE TABLE durable_execution__runs (id TEXT PRIMARY KEY)")
        .execute(&mut journal)
        .await
        .unwrap();
    let error = Queue::connect(&url, "test", 1).await.err().unwrap();
    assert_eq!(
        error.to_string(),
        "durable SQLite queue requires its own database file"
    );
    let (mode,): (String,) = sqlx::query_as("PRAGMA journal_mode")
        .fetch_one(&mut journal)
        .await
        .unwrap();
    assert_eq!(mode, "delete");
}

#[tokio::test]
async fn sqlite_queue_holds_a_delivery_until_it_is_due() {
    struct Record(tokio::sync::mpsc::UnboundedSender<std::time::Instant>);
    #[async_trait]
    impl DeliveryHandler for Record {
        async fn execute(&self, _: Delivery, _: CancellationToken) -> anyhow::Result<()> {
            self.0.send(std::time::Instant::now())?;
            Ok(())
        }
    }
    // Later than the first poll after the push: an immediate enqueue would be
    // delivered within one poll interval.
    let delay = POLL_INTERVAL + std::time::Duration::from_secs(3);
    let dir = tempfile::tempdir().unwrap();
    let url = toolkit_db::sqlite_file_dsn(&dir.path().join("queue.db")).unwrap();
    let mut queue = Queue::connect(&url, "due-test", 1).await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let stop = CancellationToken::new();
    let worker = tokio::spawn(queue.clone().run(Arc::new(Record(tx)), stop.clone(), 1));
    let pushed = std::time::Instant::now();
    queue
        .push_at(
            Delivery {
                instance: crate::ActivityInstanceId {
                    step: crate::ActivityId("step".into()),
                    item_index: None,
                    phase: crate::ExecutionPhase::Forward,
                },
                run_id: uuid::Uuid::new_v4().to_string(),
                generation: 1,
                activity_id: "step".into(),
            },
            chrono::Utc::now() + delay,
        )
        .await
        .unwrap();
    let delivered = tokio::time::timeout(std::time::Duration::from_secs(40), rx.recv())
        .await
        .unwrap()
        .unwrap();
    // Apalis stores whole seconds, rounded up, so the wall-clock gap is at
    // least the delay minus the sub-second part of the push time.
    assert!(
        delivered.duration_since(pushed) >= delay.saturating_sub(std::time::Duration::from_secs(1)),
        "delivered after {:?}",
        delivered.duration_since(pushed)
    );
    stop.cancel();
    tokio::time::timeout(std::time::Duration::from_secs(30), worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn sqlite_queue_delivers_a_pushed_task_after_the_pool_is_reopened() {
    struct Record(tokio::sync::mpsc::UnboundedSender<String>);
    #[async_trait]
    impl DeliveryHandler for Record {
        async fn execute(&self, delivery: Delivery, _: CancellationToken) -> anyhow::Result<()> {
            self.0.send(delivery.run_id)?;
            Ok(())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let url = toolkit_db::sqlite_file_dsn(&dir.path().join("queue.db")).unwrap();
    let run_id = uuid::Uuid::new_v4().to_string();
    let mut queue = Queue::connect(&url, "reopen-test", 1).await.unwrap();
    queue
        .push_at(
            Delivery {
                instance: crate::ActivityInstanceId {
                    step: crate::ActivityId("step".into()),
                    item_index: None,
                    phase: crate::ExecutionPhase::Forward,
                },
                run_id: run_id.clone(),
                generation: 1,
                activity_id: "step".into(),
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    drop(queue);

    let queue = Queue::connect(&url, "reopen-test", 1).await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let stop = CancellationToken::new();
    let worker = tokio::spawn(queue.run(Arc::new(Record(tx)), stop.clone(), 1));
    let delivered = tokio::time::timeout(std::time::Duration::from_secs(30), rx.recv())
        .await
        .unwrap();
    assert_eq!(delivered, Some(run_id));
    stop.cancel();
    tokio::time::timeout(std::time::Duration::from_secs(30), worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
#[test]
fn old_transport_messages_are_rejected() {
    assert!(serde_json::from_str::<Delivery>(r#"{"run_id":"old-run","generation":3}"#).is_err());
}

#[tokio::test]
async fn enqueue_preserves_closed_pool_error_with_context() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://fixture:queue-secret@127.0.0.1/durable")
        .unwrap();
    pool.close().await;
    let mut queue = Queue::from_pool(pool, "diagnostic-test", 1);
    let error = queue
        .push_at(
            Delivery {
                instance: crate::ActivityInstanceId {
                    step: crate::ActivityId("step".into()),
                    item_index: None,
                    phase: crate::ExecutionPhase::Forward,
                },
                run_id: uuid::Uuid::new_v4().to_string(),
                generation: 1,
                activity_id: "step".into(),
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "queue enqueue failed");
    assert!(error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<apalis_postgres::Error>(),
            Some(apalis_postgres::Error::Database(sqlx::Error::PoolClosed))
        ) || matches!(
            cause.downcast_ref::<sqlx::Error>(),
            Some(sqlx::Error::PoolClosed)
        )
    }));
}

struct FailedDelivery;
#[async_trait]
impl DeliveryHandler for FailedDelivery {
    async fn execute(&self, _: Delivery, _: CancellationToken) -> anyhow::Result<()> {
        Err(anyhow::Error::new(std::io::Error::other(
            "postgresql://worker:private-password@database/journal",
        ))
        .context("checkpoint write failed"))
    }
}

#[tokio::test]
async fn delivery_preserves_sources_but_redacts_persisted_display_and_debug() {
    let error = deliver(
        Delivery {
            instance: crate::ActivityInstanceId {
                step: crate::ActivityId("step".into()),
                item_index: None,
                phase: crate::ExecutionPhase::Forward,
            },
            run_id: uuid::Uuid::new_v4().to_string(),
            generation: 7,
            activity_id: "step".into(),
        },
        Data::new(HandlerData {
            handler: Arc::new(FailedDelivery),
            shutdown: CancellationToken::new(),
            detached: None,
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "durable delivery failed");
    for rendered in [
        format!("{error:?}"),
        format!("{error:#?}"),
        format!("{error:#}"),
    ] {
        assert!(!rendered.contains("private-password"));
        assert!(!rendered.contains("postgresql://"));
    }
    let mut source = error.source();
    let mut root_preserved = false;
    let mut context_preserved = false;
    while let Some(cause) = source {
        root_preserved |= cause.to_string().contains("private-password");
        context_preserved |= cause.to_string() == "checkpoint write failed";
        source = cause.source();
    }
    assert!(root_preserved);
    assert!(context_preserved);
}

#[tokio::test]
async fn sqlite_worker_survives_a_lock_that_outlasts_the_busy_timeout() {
    use sqlx::ConnectOptions as _;
    struct Record(tokio::sync::mpsc::UnboundedSender<String>);
    #[async_trait]
    impl DeliveryHandler for Record {
        async fn execute(&self, delivery: Delivery, _: CancellationToken) -> anyhow::Result<()> {
            self.0.send(delivery.run_id)?;
            Ok(())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let url = toolkit_db::sqlite_file_dsn(&dir.path().join("queue.db")).unwrap();
    let pool = Queue::sqlite_pool(&url, std::time::Duration::from_millis(100))
        .await
        .unwrap();
    let mut queue = Queue::from_sqlite_pool(pool, "lock-test", 1);
    let mut blocker = url
        .parse::<sqlx::sqlite::SqliteConnectOptions>()
        .unwrap()
        .connect()
        .await
        .unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut blocker)
        .await
        .unwrap();

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let stop = CancellationToken::new();
    let worker = tokio::spawn(queue.clone().run(Arc::new(Record(tx)), stop.clone(), 1));
    // Longer than one poll interval: the worker has written to the locked
    // file and failed at least once.
    tokio::time::sleep(POLL_INTERVAL + std::time::Duration::from_secs(2)).await;
    assert!(!worker.is_finished(), "the worker stopped on a held lock");
    sqlx::query("ROLLBACK").execute(&mut blocker).await.unwrap();

    let run_id = uuid::Uuid::new_v4().to_string();
    queue
        .push_at(
            Delivery {
                instance: crate::ActivityInstanceId {
                    step: crate::ActivityId("step".into()),
                    item_index: None,
                    phase: crate::ExecutionPhase::Forward,
                },
                run_id: run_id.clone(),
                generation: 1,
                activity_id: "step".into(),
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let delivered = tokio::time::timeout(std::time::Duration::from_secs(60), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(delivered, run_id);
    stop.cancel();
    tokio::time::timeout(std::time::Duration::from_secs(30), worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[test]
fn only_lock_contention_restarts_the_sqlite_worker() {
    type Poll =
        apalis_core::backend::finalize::DurableError<apalis_sqlite::Error, serde_json::Error>;
    assert!(sqlite_error_is_lock(&sqlx::Error::PoolTimedOut));
    assert!(!sqlite_error_is_lock(&sqlx::Error::RowNotFound));
    assert!(!sqlite_lock_contention(&WorkerError::PanicError(
        "boom".into()
    )));
    assert!(sqlite_lock_contention(&WorkerError::BackendError(
        Box::new(apalis_sqlite::Error::Database(sqlx::Error::PoolTimedOut))
    )));
    assert!(!sqlite_lock_contention(&WorkerError::BackendError(
        Box::new(apalis_sqlite::Error::Database(sqlx::Error::RowNotFound))
    )));
    assert!(sqlite_lock_contention(&WorkerError::BackendError(
        Box::new(Poll::PollNextError(apalis_sqlite::Error::Database(
            sqlx::Error::PoolTimedOut
        )))
    )));
    assert!(!sqlite_lock_contention(&WorkerError::BackendError(
        Box::new(Poll::PollNextError(apalis_sqlite::Error::Database(
            sqlx::Error::RowNotFound
        )))
    )));
}

#[tokio::test]
async fn sqlite_worker_stops_cleanly_while_the_file_is_locked() {
    use sqlx::ConnectOptions as _;
    struct Never;
    #[async_trait]
    impl DeliveryHandler for Never {
        async fn execute(&self, _: Delivery, _: CancellationToken) -> anyhow::Result<()> {
            anyhow::bail!("no delivery is expected")
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let url = toolkit_db::sqlite_file_dsn(&dir.path().join("queue.db")).unwrap();
    let pool = Queue::sqlite_pool(&url, std::time::Duration::from_secs(2))
        .await
        .unwrap();
    let queue = Queue::from_sqlite_pool(pool, "locked-stop-test", 1);
    let mut blocker = url
        .parse::<sqlx::sqlite::SqliteConnectOptions>()
        .unwrap()
        .connect()
        .await
        .unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut blocker)
        .await
        .unwrap();
    let stop = CancellationToken::new();
    let worker = tokio::spawn(queue.run(Arc::new(Never), stop.clone(), 1));
    // Cancel while the worker's first write still waits for the lock.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    stop.cancel();
    tokio::time::timeout(std::time::Duration::from_secs(30), worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    sqlx::query("ROLLBACK").execute(&mut blocker).await.unwrap();
}

#[tokio::test]
async fn sqlite_worker_restart_does_not_drop_a_running_delivery() {
    use sqlx::ConnectOptions as _;
    use std::sync::atomic::{AtomicBool, Ordering};
    #[derive(Default)]
    struct State {
        dropped: AtomicBool,
        cancelled: AtomicBool,
        release: tokio::sync::Notify,
    }
    struct DropFlag(Arc<State>, bool);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            if !self.1 {
                self.0.dropped.store(true, Ordering::SeqCst);
            }
        }
    }
    struct Slow(Arc<State>, tokio::sync::mpsc::UnboundedSender<&'static str>);
    #[async_trait]
    impl DeliveryHandler for Slow {
        async fn execute(&self, _: Delivery, stop: CancellationToken) -> anyhow::Result<()> {
            let mut flag = DropFlag(self.0.clone(), false);
            self.1.send("started")?;
            self.0.release.notified().await;
            self.0
                .cancelled
                .store(stop.is_cancelled(), Ordering::SeqCst);
            flag.1 = true;
            self.1.send("finished")?;
            Ok(())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let url = toolkit_db::sqlite_file_dsn(&dir.path().join("queue.db")).unwrap();
    let pool = Queue::sqlite_pool(&url, std::time::Duration::from_millis(100))
        .await
        .unwrap();
    // Two slots: the worker keeps polling while one delivery runs.
    let mut queue = Queue::from_sqlite_pool(pool.clone(), "in-flight-test", 2);
    let state = Arc::new(State::default());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let stop = CancellationToken::new();
    let worker = tokio::spawn(queue.clone().run(
        Arc::new(Slow(state.clone(), tx)),
        stop.clone(),
        2,
    ));
    queue
        .push_at(
            Delivery {
                instance: crate::ActivityInstanceId {
                    step: crate::ActivityId("step".into()),
                    item_index: None,
                    phase: crate::ExecutionPhase::Forward,
                },
                run_id: uuid::Uuid::new_v4().to_string(),
                generation: 1,
                activity_id: "step".into(),
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let wait = std::time::Duration::from_secs(60);
    assert_eq!(
        tokio::time::timeout(wait, rx.recv()).await.unwrap(),
        Some("started")
    );

    let mut blocker = url
        .parse::<sqlx::sqlite::SqliteConnectOptions>()
        .unwrap()
        .connect()
        .await
        .unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut blocker)
        .await
        .unwrap();
    // Longer than one poll interval: the worker that fetched the delivery
    // has failed on the locked file.
    tokio::time::sleep(POLL_INTERVAL + std::time::Duration::from_secs(2)).await;
    assert!(!worker.is_finished(), "the queue stopped on a held lock");
    assert!(
        !state.dropped.load(Ordering::SeqCst),
        "the running delivery was dropped with its worker"
    );
    sqlx::query("ROLLBACK").execute(&mut blocker).await.unwrap();

    state.release.notify_one();
    assert_eq!(
        tokio::time::timeout(wait, rx.recv()).await.unwrap(),
        Some("finished")
    );
    assert!(!state.cancelled.load(Ordering::SeqCst));
    // A second registered worker proves that the first one was replaced
    // while the delivery was running.
    let deadline = std::time::Instant::now() + wait;
    loop {
        let (workers,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM Workers")
            .fetch_one(&pool)
            .await
            .unwrap();
        if workers >= 2 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "no worker restart");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    stop.cancel();
    tokio::time::timeout(wait, worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn sqlite_worker_fails_when_the_lock_never_clears() {
    use sqlx::ConnectOptions as _;
    struct Never;
    #[async_trait]
    impl DeliveryHandler for Never {
        async fn execute(&self, _: Delivery, _: CancellationToken) -> anyhow::Result<()> {
            anyhow::bail!("no delivery is expected")
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let url = toolkit_db::sqlite_file_dsn(&dir.path().join("queue.db")).unwrap();
    let pool = Queue::sqlite_pool(&url, std::time::Duration::from_millis(100))
        .await
        .unwrap();
    let queue = Queue::from_sqlite_pool(pool, "limit-test", 1);
    let mut blocker = url
        .parse::<sqlx::sqlite::SqliteConnectOptions>()
        .unwrap()
        .connect()
        .await
        .unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut blocker)
        .await
        .unwrap();
    let restart = SqliteRestart {
        min: std::time::Duration::from_millis(300),
        max: std::time::Duration::from_secs(30),
        limit: 3,
    };
    let started = std::time::Instant::now();
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        queue.run_with(Arc::new(Never), CancellationToken::new(), 1, restart),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "SQLite queue database stayed locked; queue worker stopped"
    );
    // Three failures include two pauses: 300 ms and 600 ms.
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(900),
        "gave up after {:?}",
        started.elapsed()
    );
    sqlx::query("ROLLBACK").execute(&mut blocker).await.unwrap();
}

#[tokio::test]
async fn dropping_the_sqlite_queue_run_stops_a_running_delivery() {
    struct Stuck(
        tokio::sync::mpsc::UnboundedSender<()>,
        Arc<tokio::sync::Notify>,
    );
    struct Signal(Arc<tokio::sync::Notify>);
    impl Drop for Signal {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }
    #[async_trait]
    impl DeliveryHandler for Stuck {
        async fn execute(&self, _: Delivery, _: CancellationToken) -> anyhow::Result<()> {
            let _dropped = Signal(self.1.clone());
            self.0.send(())?;
            std::future::pending().await
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let url = toolkit_db::sqlite_file_dsn(&dir.path().join("queue.db")).unwrap();
    let mut queue = Queue::connect(&url, "drop-test", 1).await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let dropped = Arc::new(tokio::sync::Notify::new());
    let worker = tokio::spawn(queue.clone().run(
        Arc::new(Stuck(tx, dropped.clone())),
        CancellationToken::new(),
        1,
    ));
    queue
        .push_at(
            Delivery {
                instance: crate::ActivityInstanceId {
                    step: crate::ActivityId("step".into()),
                    item_index: None,
                    phase: crate::ExecutionPhase::Forward,
                },
                run_id: uuid::Uuid::new_v4().to_string(),
                generation: 1,
                activity_id: "step".into(),
            },
            chrono::Utc::now(),
        )
        .await
        .unwrap();
    let wait = std::time::Duration::from_secs(60);
    tokio::time::timeout(wait, rx.recv())
        .await
        .unwrap()
        .unwrap();
    worker.abort();
    tokio::time::timeout(wait, dropped.notified())
        .await
        .expect("the handler kept running after the queue run was dropped");
}
