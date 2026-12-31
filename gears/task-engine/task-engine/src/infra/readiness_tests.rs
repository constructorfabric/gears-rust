use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use event_broker_sdk::EventBrokerError;
use tokio_util::sync::CancellationToken;
use toolkit::{Healthcheck, HealthcheckResult, HealthcheckStatus};

use super::{
    BindPace, ClusterCheck, Readiness, ReadinessCheck, Stage, bind_may_pass, bind_with_retry,
};

fn quick() -> BindPace {
    BindPace {
        first: Duration::from_millis(1),
        longest: Duration::from_millis(2),
        loud_after: Duration::from_millis(5),
    }
}

fn not_known_yet() -> anyhow::Error {
    EventBrokerError::EventTypeUnknown {
        event_type: "gts.cf.core.events.event.v1~x".to_owned(),
        detail: "not registered yet".to_owned(),
    }
    .into()
}

fn wrong_options() -> anyhow::Error {
    EventBrokerError::InvalidProducerOptions {
        detail: "the queue name is empty".to_owned(),
    }
    .into()
}

#[test]
fn a_failure_of_the_configuration_does_not_pass_and_one_of_the_moment_does() {
    // What a moment later may be different.
    assert!(bind_may_pass(&not_known_yet()));
    assert!(bind_may_pass(
        &EventBrokerError::TopicNotFound {
            topic: "tasks".to_owned(),
            detail: String::new(),
        }
        .into()
    ));
    assert!(bind_may_pass(
        &EventBrokerError::Transport("connection refused".to_owned()).into()
    ));
    // The policy of the platform may be loaded after the engine starts.
    assert!(bind_may_pass(
        &EventBrokerError::Unauthorized {
            detail: String::new(),
        }
        .into()
    ));
    // What only another configuration or other code changes.
    assert!(!bind_may_pass(&wrong_options()));
    assert!(!bind_may_pass(
        &EventBrokerError::OutboxQueueMismatch {
            queue: "task-events".to_owned(),
        }
        .into()
    ));
    assert!(!bind_may_pass(
        &EventBrokerError::Unimplemented("named groups".to_owned()).into()
    ));
    // An error of the binding itself, which is not the broker's.
    assert!(!bind_may_pass(&anyhow::anyhow!(
        "task-engine: the event producer is bound already"
    )));
    // A broker error keeps its kind under words that were added to it.
    assert!(bind_may_pass(&not_known_yet().context("binding")));
    assert!(!bind_may_pass(&wrong_options().context("binding")));
}

#[tokio::test]
async fn a_bind_that_cannot_work_is_given_up_at_once_and_the_node_is_not_ready() {
    let readiness = Readiness::default();
    let tries = AtomicU32::new(0);
    let cancel = CancellationToken::new();
    let binding = bind_with_retry(
        || {
            tries.fetch_add(1, Ordering::SeqCst);
            async { Err::<(), _>(wrong_options()) }
        },
        &readiness,
        &cancel,
        quick(),
    );
    // A bind that is tried for ever would never come back.
    let bound = tokio::time::timeout(Duration::from_secs(5), binding)
        .await
        .expect("the bind is given up");

    let error = bound.expect_err("a failure that does not pass is returned");
    // One try: the same answer would come every time.
    assert_eq!(tries.load(Ordering::SeqCst), 1);
    assert_eq!(readiness.stage(), Stage::ProducerRefused);
    // The whole chain is there for the log, the cause included.
    let text = format!("{error:#}");
    assert!(text.contains("cannot be bound"), "{text}");
    assert!(text.contains("the queue name is empty"), "{text}");
    assert!(!bind_may_pass(&error), "the kind of the cause is kept");
}

#[tokio::test]
async fn a_bind_that_fails_for_a_moment_is_tried_until_it_works() {
    let readiness = Readiness::default();
    let tries = AtomicU32::new(0);
    let seen = std::sync::Mutex::new(Vec::new());
    let bound = bind_with_retry(
        || {
            let try_number = tries.fetch_add(1, Ordering::SeqCst) + 1;
            seen.lock().expect("the stages").push(readiness.stage());
            async move {
                // More tries than fit before `loud_after`: the bind goes
                // on after the log turns to errors.
                if try_number < 8 {
                    Err(not_known_yet())
                } else {
                    Ok("the producer")
                }
            }
        },
        &readiness,
        &CancellationToken::new(),
        quick(),
    )
    .await
    .expect("the bind worked in the end");

    assert_eq!(bound, Some("the producer"));
    assert_eq!(tries.load(Ordering::SeqCst), 8);
    // Between the tries the node said that it waits for the producer.
    let seen = seen.lock().expect("the stages");
    assert_eq!(seen[0], Stage::Starting);
    assert!(seen[1..].iter().all(|s| *s == Stage::WaitingForProducer));
}

#[tokio::test]
async fn a_stop_ends_the_wait_for_the_producer() {
    let readiness = Readiness::default();
    let cancel = CancellationToken::new();
    let slow = BindPace {
        first: Duration::from_secs(3_600),
        ..quick()
    };
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        stop.cancel();
    });
    let bound: Option<()> =
        bind_with_retry(|| async { Err(not_known_yet()) }, &readiness, &cancel, slow)
            .await
            .expect("a stop is not an error");
    assert_eq!(bound, None);
}

#[tokio::test]
async fn a_stop_ends_a_bind_that_hangs() {
    let readiness = Readiness::default();
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        stop.cancel();
    });
    // The call of the broker never answers.
    let binding = bind_with_retry(
        std::future::pending::<anyhow::Result<()>>,
        &readiness,
        &cancel,
        quick(),
    );
    let bound = tokio::time::timeout(Duration::from_secs(5), binding)
        .await
        .expect("a stop ends the bind")
        .expect("a stop is not an error");
    assert_eq!(bound, None);
}

#[tokio::test]
async fn the_probe_says_ready_only_when_the_node_works() {
    let readiness = Arc::new(Readiness::default());
    let check = ReadinessCheck::new(Arc::clone(&readiness));
    assert_eq!(check.name(), "task-engine-readiness");

    let mut codes = Vec::new();
    for stage in [
        Stage::Starting,
        Stage::WaitingForProducer,
        Stage::NoBroker,
        Stage::ProducerRefused,
        Stage::Stopped,
    ] {
        readiness.set(stage);
        let result = check.check().await;
        assert_eq!(result.status, HealthcheckStatus::Unhealthy, "{stage:?}");
        assert!(result.message.is_some(), "{stage:?}");
        codes.push(result.code.expect("a code"));
    }
    codes.sort_unstable();
    codes.dedup();
    assert_eq!(codes.len(), 5, "each stage has a code of its own");

    readiness.set(Stage::Ready);
    assert_eq!(check.check().await.status, HealthcheckStatus::Healthy);
}

/// A cluster gear that says what the test wants, or nothing at all.
struct Cluster(Option<HealthcheckResult>);

#[async_trait::async_trait]
impl Healthcheck for Cluster {
    fn name(&self) -> &'static str {
        "cluster"
    }

    async fn check(&self) -> HealthcheckResult {
        match &self.0 {
            Some(result) => result.clone(),
            None => std::future::pending().await,
        }
    }
}

#[tokio::test]
async fn a_node_without_its_cluster_gear_is_degraded_and_stays_in_the_traffic() {
    let readiness = Arc::new(Readiness::default());
    let node = |cluster| {
        ReadinessCheck::new(Arc::clone(&readiness)).with_cluster(Arc::new(Cluster(cluster)))
    };
    // A node that has not started is not ready, whatever the cluster says.
    let starting = node(Some(HealthcheckResult::healthy())).check().await;
    assert_eq!(starting.status, HealthcheckStatus::Unhealthy);

    readiness.set(Stage::Ready);
    let works = node(Some(HealthcheckResult::healthy())).check().await;
    assert_eq!(works.status, HealthcheckStatus::Healthy);
    let failing = HealthcheckResult::unhealthy("a profile is missing").with_code("missing");
    let without = node(Some(failing)).check().await;
    assert_eq!(without.status, HealthcheckStatus::Degraded);
    assert_eq!(without.code.as_deref(), Some("missing"));
    let silent = node(None).check().await;
    assert_eq!(silent.status, HealthcheckStatus::Degraded);
    assert_eq!(silent.code.as_deref(), Some("cluster_slow"));
}

#[tokio::test]
async fn a_node_that_runs_alone_is_healthy_without_a_cluster_gear() {
    let readiness = Arc::new(Readiness::default());
    readiness.set(Stage::Ready);
    let hub = Arc::new(toolkit::client_hub::ClientHub::new());
    let node = ReadinessCheck::new(readiness).with_cluster(Arc::new(ClusterCheck::new(hub)));
    assert_eq!(node.check().await.status, HealthcheckStatus::Healthy);
}
