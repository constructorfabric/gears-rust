//! Whether this node can do its work: the answer of the gear to the
//! readiness probe, and the binding of the producer of task events that
//! decides it.
//!
//! With event publishing on, a change of a task is refused until the
//! producer is bound, and the background work does not run. A node in
//! that state must not look healthy: it says so here, and `/readyz`
//! takes it out of the traffic.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use cluster_sdk::client::ClusterClient;
use event_broker_sdk::EventBrokerError;
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::ClientHub;
use toolkit::{Healthcheck, HealthcheckResult, HealthcheckStatus};

/// Where the start of the node stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Stage {
    /// The background work has not started yet.
    #[default]
    Starting,
    /// The producer of task events is not bound yet; the bind is tried
    /// again.
    WaitingForProducer,
    /// Event publishing is on and there is no Event Broker to publish to:
    /// none in this process, or none the configuration names rightly.
    NoBroker,
    /// The broker refused the producer for a reason that does not pass.
    ProducerRefused,
    /// The node works.
    Ready,
    /// The node was asked to stop.
    Stopped,
}

/// The stage of this node, shared by the lifecycle entry of the gear and
/// its readiness check.
#[derive(Debug, Default)]
pub struct Readiness {
    stage: Mutex<Stage>,
}

impl Readiness {
    /// Notes where the start stands.
    pub fn set(&self, stage: Stage) {
        *self.stage.lock().unwrap_or_else(PoisonError::into_inner) = stage;
    }

    /// Where the start stands.
    #[must_use]
    pub fn stage(&self) -> Stage {
        *self.stage.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The longest a probe waits for the cluster gear.
const CLUSTER_CHECK_TIME: Duration = Duration::from_millis(250);

/// The readiness check of the gear. Its messages name no error text:
/// the probe is answered without authentication.
pub struct ReadinessCheck {
    readiness: Arc<Readiness>,
    cluster: Option<Arc<dyn Healthcheck>>,
}

impl ReadinessCheck {
    /// The check of a node that stands where `readiness` says.
    #[must_use]
    pub const fn new(readiness: Arc<Readiness>) -> Self {
        Self {
            readiness,
            cluster: None,
        }
    }

    /// Also tells what `cluster` says of the cluster gear.
    ///
    /// The engine works without the cluster gear: a claim finds the work of
    /// another node on its timer, and a node works on every shard. So
    /// nothing `cluster` says takes the node out of the traffic; the node
    /// is degraded.
    #[must_use]
    pub fn with_cluster(mut self, cluster: Arc<dyn Healthcheck>) -> Self {
        self.cluster = Some(cluster);
        self
    }

    /// What a node that works says of the cluster gear.
    async fn of_the_cluster(&self) -> HealthcheckResult {
        let Some(cluster) = &self.cluster else {
            return HealthcheckResult::healthy();
        };
        match tokio::time::timeout(CLUSTER_CHECK_TIME, cluster.check()).await {
            Ok(result) if result.status == HealthcheckStatus::Healthy => result,
            Ok(result) => HealthcheckResult {
                status: HealthcheckStatus::Degraded,
                ..result
            },
            Err(_) => HealthcheckResult::degraded("the cluster gear does not answer")
                .with_code("cluster_slow"),
        }
    }
}

#[async_trait]
impl Healthcheck for ReadinessCheck {
    fn name(&self) -> &'static str {
        "task-engine-readiness"
    }

    async fn check(&self) -> HealthcheckResult {
        let (message, code) = match self.readiness.stage() {
            Stage::Ready => return self.of_the_cluster().await,
            Stage::Starting => ("the background work has not started", "starting"),
            Stage::WaitingForProducer => (
                "the producer of task events is not bound yet; tasks cannot be changed",
                "event_producer_not_bound",
            ),
            Stage::NoBroker => (
                "event publishing is on and this process reaches no Event Broker",
                "event_broker_missing",
            ),
            Stage::ProducerRefused => (
                "the Event Broker refused the producer of task events; see the log",
                "event_producer_refused",
            ),
            Stage::Stopped => ("the node stops", "stopped"),
        };
        HealthcheckResult::unhealthy(message).with_code(code)
    }
}

/// What the cluster SDK says of the cluster gear, for a node that has one.
///
/// A node that runs alone needs no cluster gear, and the SDK would call its
/// absence a mistake. The client may come after this check is made, so the
/// check looks for it each time.
pub struct ClusterCheck {
    hub: Arc<ClientHub>,
    requirements: Arc<dyn Healthcheck>,
}

impl ClusterCheck {
    /// The check of the node whose clients are in `hub`.
    #[must_use]
    pub fn new(hub: Arc<ClientHub>) -> Self {
        let requirements = cluster_sdk::cluster_readiness(Arc::clone(&hub));
        Self { hub, requirements }
    }
}

#[async_trait]
impl Healthcheck for ClusterCheck {
    fn name(&self) -> &'static str {
        self.requirements.name()
    }

    async fn check(&self) -> HealthcheckResult {
        if self.hub.try_get::<dyn ClusterClient>().is_none() {
            return HealthcheckResult::healthy();
        }
        self.requirements.check().await
    }
}

/// Whether a failure to bind the producer may pass by itself.
///
/// The broker learns the topic and the event types of the engine from
/// the Types Registry a moment after they are published, and it or the
/// database may be away for a while: such a failure is tried again. A
/// failure that only a change of the configuration or of the code ends
/// is not: options the broker does not take, an event type outside the
/// declared patterns or topic, an outbox queue that does not fit. An
/// error that is not the broker's comes from the binding itself (the
/// identity of the producer, a producer that is bound already) and does
/// not pass either.
#[must_use]
pub fn bind_may_pass(error: &anyhow::Error) -> bool {
    let Some(of_the_broker) = error.downcast_ref::<EventBrokerError>() else {
        return false;
    };
    !matches!(
        of_the_broker,
        EventBrokerError::InvalidProducerOptions { .. }
            | EventBrokerError::EventTypeNotDeclared { .. }
            | EventBrokerError::TypeNotInDeclaredTopic { .. }
            | EventBrokerError::OutboxQueueMismatch { .. }
            | EventBrokerError::Unimplemented(_)
    )
}

/// How the bind is tried again.
#[derive(Debug, Clone, Copy)]
pub struct BindPace {
    /// The first pause between two tries; it doubles up to `longest`.
    pub first: Duration,
    /// The longest pause between two tries.
    pub longest: Duration,
    /// From this long after the first try on, a failed try is logged as
    /// an error and no longer as a warning.
    pub loud_after: Duration,
}

impl Default for BindPace {
    fn default() -> Self {
        Self {
            first: Duration::from_millis(250),
            longest: Duration::from_secs(5),
            loud_after: Duration::from_secs(60),
        }
    }
}

/// Logs a bind that failed and is tried again: as a warning at first,
/// as an error once it has gone on for `loud_after`.
fn say_not_bound(error: &anyhow::Error, wait: Duration, waited: Duration, loud_after: Duration) {
    // `{:#}`: the whole chain of the error, not only its last link.
    let why = format!("{error:#}");
    let retry_in_ms = wait.as_millis();
    if waited >= loud_after {
        tracing::error!(
            error = %why,
            retry_in_ms,
            waited_secs = waited.as_secs(),
            "the producer of task events is still not bound; tasks cannot be changed"
        );
    } else {
        tracing::warn!(
            error = %why,
            retry_in_ms,
            "the producer of task events is not bound yet; tasks cannot be changed"
        );
    }
}

/// Binds the producer, and tries again while the failure may pass.
///
/// `Ok(None)` when the node was stopped first. A failure that does not
/// pass is returned at once, with [`Stage::ProducerRefused`] noted: to
/// try it again for ever would only hide it in the log.
///
/// # Errors
///
/// The failure that does not pass.
pub async fn bind_with_retry<T, F, Fut>(
    mut bind: F,
    readiness: &Readiness,
    cancel: &CancellationToken,
    pace: BindPace,
) -> anyhow::Result<Option<T>>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    let started = Instant::now();
    let mut wait = pace.first;
    loop {
        // A bind that hangs in a call of the broker or of the database
        // must not hold up the stop of the node.
        let tried = tokio::select! {
            tried = bind() => tried,
            () = cancel.cancelled() => return Ok(None),
        };
        let error = match tried {
            Ok(bound) => return Ok(Some(bound)),
            Err(error) => error,
        };
        if !bind_may_pass(&error) {
            readiness.set(Stage::ProducerRefused);
            return Err(error.context(
                "task-engine: the producer of task events cannot be bound, and trying again \
                 will not help; tasks cannot be changed and no background work runs",
            ));
        }
        readiness.set(Stage::WaitingForProducer);
        say_not_bound(&error, wait, started.elapsed(), pace.loud_after);
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = cancel.cancelled() => return Ok(None),
        }
        wait = (wait * 2).min(pace.longest);
    }
}

#[cfg(test)]
#[path = "readiness_tests.rs"]
mod readiness_tests;
