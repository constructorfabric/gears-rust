//! Whether this node can do its work: the answer of the gear to the
//! readiness probe, and the binding of the producer of task events that
//! decides it.
//!
//! With event publishing on, a change of a task is refused until the
//! producer is bound, and the background work does not run. A node in
//! that state must not look healthy: it says so here, and `/readyz`
//! takes it out of the traffic.

use std::future::Future;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use event_broker_sdk::EventBrokerError;
use tokio_util::sync::CancellationToken;
use toolkit::{Healthcheck, HealthcheckResult};

/// Where the start of the node stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Stage {
    /// The background work has not started yet.
    #[default]
    Starting,
    /// The producer of task events is not bound yet; the bind is tried
    /// again.
    WaitingForProducer,
    /// Event publishing is on and this process has no Event Broker.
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

/// The readiness check of the gear. Its messages name no error text:
/// the probe is answered without authentication.
pub struct ReadinessCheck(pub std::sync::Arc<Readiness>);

#[async_trait]
impl Healthcheck for ReadinessCheck {
    fn name(&self) -> &'static str {
        "task-engine-readiness"
    }

    async fn check(&self) -> HealthcheckResult {
        let (message, code) = match self.0.stage() {
            Stage::Ready => return HealthcheckResult::healthy(),
            Stage::Starting => ("the background work has not started", "starting"),
            Stage::WaitingForProducer => (
                "the producer of task events is not bound yet; tasks cannot be changed",
                "event_producer_not_bound",
            ),
            Stage::NoBroker => (
                "event publishing is on and this process has no Event Broker",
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
