//! Full delivery runtime on a `SQLite` journal and a `SQLite` queue. No container is
//! needed, so these run in the default suite.
use super::repository::tests::{definition, journal, store_at};
use crate::runtime::{ActivityInput, ErasedActivity};
use crate::state::persisted::*;
use crate::*;
use async_trait::async_trait;
use std::{path::Path, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;
use toolkit_security::AccessScope;

/// Provider-requested delay. Longer than the queue's five-second poll interval and
/// than the policy backoff, so a retry that lost its delay is delivered too early.
const RETRY_AFTER: Duration = Duration::from_secs(7);
const POLICY_DELAY: Duration = Duration::from_secs(1);

fn dsn(dir: &Path, file: &str) -> String {
    // `mode=rwc`: the journal connection does not create a missing file by default.
    format!(
        "{}?mode=rwc",
        toolkit_db::sqlite_file_dsn(&dir.join(file)).unwrap()
    )
}

fn config(queue: &str) -> crate::config::Config {
    crate::config::Config {
        execute_activities: true,
        default_queue: queue.into(),
        queues: [(queue.into(), 2)].into(),
        lease_secs: 4,
        heartbeat_secs: 1,
        dispatch_interval_secs: 1,
        ..Default::default()
    }
}

/// Fails the first invocation of activity `one` with a provider-requested delay
/// and records when each invocation of that activity started.
#[derive(Default)]
struct FailsOnce(parking_lot::Mutex<Vec<std::time::Instant>>);
#[async_trait]
impl ErasedActivity for FailsOnce {
    async fn execute(
        &self,
        context: ActivityContext,
        _: ActivityInput,
    ) -> Result<serde_json::Value, ActivityError> {
        if context.activity_id().0 == "one" {
            let mut calls = self.0.lock();
            calls.push(std::time::Instant::now());
            if calls.len() == 1 {
                return Err(ActivityError::retryable_after("busy", RETRY_AFTER));
            }
        }
        Ok(serde_json::Value::Null)
    }
}

async fn retried_run_completes(journal_url: &str, queue_url: &str) {
    let store = store_at(journal_url).await;
    let handler = Arc::new(FailsOnce::default());
    let d = crate::test_support::edit(definition(), |d| {
        for a in &mut d.activities {
            a.handler = handler.clone();
            a.retry = RetryPolicy::exponential(3, POLICY_DELAY, POLICY_DELAY);
        }
    });
    // The run must carry the contract of the edited definition, or it is blocked.
    let j = crate::state::journal::Journal::new(
        RunId(uuid::Uuid::new_v4()),
        ExecutionOwner {
            tenant_id: uuid::Uuid::new_v4(),
            subject_id: uuid::Uuid::new_v4(),
        },
        d.contract(),
        serde_json::Value::Null,
        chrono::Utc::now(),
    )
    .unwrap();
    let registry = Arc::new(crate::catalog::registry::Registry::default());
    registry.register(d).unwrap();
    let id = j.run.id;
    let scope = AccessScope::allow_all();
    store.insert(scope.clone(), j).await.unwrap();
    let executor = Arc::new(crate::engine::executor::Executor {
        store: store.clone(),
        registry,
        config: config("sqlite-retry"),
    });
    let runtime = crate::engine::runtime::Runtime::prepare(executor, queue_url)
        .await
        .unwrap();
    let stop = CancellationToken::new();
    let worker = tokio::spawn(runtime.run(stop.clone()));
    let completed = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let current = store.get(&scope, id).await.unwrap().unwrap();
            if current.run.status == RunStatus::Succeeded {
                break current;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(40), worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let Ok(completed) = completed else {
        let stuck = store.get(&scope, id).await.unwrap().unwrap();
        panic!(
            "run did not complete: {:?} {:?}",
            stuck.run.status, stuck.run.activities
        );
    };
    // The failed attempt was redelivered through the queue, not before its delay.
    let calls = handler.0.lock().clone();
    assert_eq!(calls.len(), 2);
    assert!(calls[1].duration_since(calls[0]) >= RETRY_AFTER);
    assert_eq!(completed.run.activities[0].attempts, 2);
    assert_eq!(completed.run.activities[1].attempts, 1);
    assert!(
        completed
            .run
            .activities
            .iter()
            .all(|a| a.status == ActivityStatus::Succeeded)
    );
}

#[tokio::test]
async fn retried_and_delayed_delivery_completes() {
    let dir = tempfile::tempdir().unwrap();
    retried_run_completes(&dsn(dir.path(), "journal.db"), &dsn(dir.path(), "queue.db")).await;
}

#[tokio::test]
async fn queue_in_the_journal_file_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let url = dsn(dir.path(), "engine.db");
    let store = store_at(&url).await;
    let registry = Arc::new(crate::catalog::registry::Registry::default());
    registry.register(definition()).unwrap();
    let executor = Arc::new(crate::engine::executor::Executor {
        store,
        registry,
        config: config("sqlite-shared"),
    });
    let Err(crate::engine::runtime::RuntimeError::Queue(error)) =
        crate::engine::runtime::Runtime::prepare(executor, &url).await
    else {
        panic!("a queue in the journal file must be rejected");
    };
    assert_eq!(
        error.to_string(),
        "durable SQLite queue requires its own database file"
    );
}

struct Child(std::process::Child);
impl Drop for Child {
    fn drop(&mut self) {
        drop(self.0.kill());
        drop(self.0.wait());
    }
}
fn spawn(journal_url: &str, queue_url: &str, mode: &str) -> Child {
    Child(
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "store::sqlite_queue_tests::sqlite_worker_child",
                "--nocapture",
            ])
            .env("DURABLE_SQLITE_JOURNAL", journal_url)
            .env("DURABLE_SQLITE_QUEUE", queue_url)
            .env("DURABLE_SQLITE_MODE", mode)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    )
}

/// Records the effect of activity `one`; in `hang` mode it then never returns.
struct EffectStep(String);
#[async_trait]
impl ErasedActivity for EffectStep {
    async fn execute(
        &self,
        context: ActivityContext,
        input: ActivityInput,
    ) -> Result<serde_json::Value, ActivityError> {
        if context.activity_id().0 == "one" {
            use std::io::Write;
            let path = input.run_input["marker"].as_str().unwrap();
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap();
            writeln!(file, "effect").unwrap();
            file.sync_all().unwrap();
            if self.0 == "hang" {
                std::future::pending::<()>().await;
            }
        }
        Ok(serde_json::Value::Null)
    }
}

#[tokio::test]
#[ignore = "subprocess entry point; only the parent test supplies its environment"]
async fn sqlite_worker_child() {
    let journal_url = std::env::var("DURABLE_SQLITE_JOURNAL").expect(
        "sqlite_worker_child is a fixture entry point; invoke only through the parent test",
    );
    let queue_url = std::env::var("DURABLE_SQLITE_QUEUE").unwrap();
    let store = store_at(&journal_url).await;
    let d = crate::test_support::edit(definition(), |d| {
        for a in &mut d.activities {
            a.handler = Arc::new(EffectStep(std::env::var("DURABLE_SQLITE_MODE").unwrap()));
        }
    });
    let registry = Arc::new(crate::catalog::registry::Registry::default());
    registry.register(d).unwrap();
    let executor = Arc::new(crate::engine::executor::Executor {
        store,
        registry,
        config: config("sqlite-restart"),
    });
    let runtime = crate::engine::runtime::Runtime::prepare(executor, &queue_url)
        .await
        .unwrap();
    runtime.run(CancellationToken::new()).await.unwrap();
}

#[tokio::test]
async fn run_started_before_a_process_restart_completes_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let journal_url = dsn(dir.path(), "journal.db");
    let queue_url = dsn(dir.path(), "queue.db");
    let marker = dir.path().join("effect.txt");
    let store = store_at(&journal_url).await;
    let mut j = journal();
    j.input = serde_json::json!({"marker": marker});
    let id = j.run.id;
    let scope = AccessScope::allow_all();
    store.insert(scope.clone(), j).await.unwrap();

    // The first process takes the delivery from the queue and dies inside the activity.
    let mut first = spawn(&journal_url, &queue_url, "hang");
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            assert!(
                first.0.try_wait().unwrap().is_none(),
                "fixture worker exited early"
            );
            if std::fs::read_to_string(&marker).is_ok_and(|s| s.lines().count() == 1) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    first.0.kill().unwrap();
    first.0.wait().unwrap();

    // A new process on the same files finishes the run.
    let _second = spawn(&journal_url, &queue_url, "recover");
    let finished = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let j = store.get(&scope, id).await.unwrap().unwrap();
            if j.run.status == RunStatus::Succeeded {
                break j;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 2);
    assert_eq!(finished.run.activities[0].attempts, 2);
    assert_eq!(finished.run.activities[1].attempts, 1);
}
