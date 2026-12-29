//! Keeps the gear's background tasks running until they are told to stop
//! (DESIGN section 3.2, "Background task supervision").

use std::any::Any;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::domain::error::DomainError;
use crate::domain::ports::metrics::{BackgroundTask, QeMetrics, TaskFailure};

const LOG_TARGET: &str = "qe.lifecycle";
const RESTART_PAUSE_MIN: Duration = Duration::from_secs(1);
const RESTART_PAUSE_MAX: Duration = Duration::from_secs(30);

/// Runs `run` until `stop` fires; when it ends before that, runs it again after a pause.
///
/// The run is polled in the caller's task, so aborting the caller drops it too.
pub async fn keep_running<F, Fut>(
    task: BackgroundTask,
    metrics: Arc<dyn QeMetrics>,
    stop: CancellationToken,
    run: F,
) where
    F: Fn(CancellationToken) -> Fut + Send + Sync,
    Fut: Future<Output = Result<(), DomainError>> + Send,
{
    let mut pause = RESTART_PAUSE_MIN;
    while !stop.is_cancelled() {
        let started = Instant::now();
        // `run` itself may panic before it returns a future.
        let outcome = AssertUnwindSafe(async { run(stop.clone()).await })
            .catch_unwind()
            .await;
        let stopping = stop.is_cancelled();
        let (failure, error) = match outcome {
            Ok(Ok(())) if stopping => return,
            Ok(Ok(())) => (TaskFailure::Returned, "returned early".to_owned()),
            Ok(Err(err)) => (TaskFailure::ElectionFailed, err.to_string()),
            Err(panic) => (TaskFailure::Panicked, panic_message(panic)),
        };
        if stopping {
            tracing::warn!(
                target: LOG_TARGET,
                task = task.as_label(),
                reason = failure.as_label(),
                %error,
                "a background task failed while it was stopping"
            );
            return;
        }
        if started.elapsed() >= RESTART_PAUSE_MAX {
            pause = RESTART_PAUSE_MIN;
        }
        metrics.record_background_task_failure(task, failure);
        tracing::warn!(
            target: LOG_TARGET,
            task = task.as_label(),
            reason = failure.as_label(),
            %error,
            retry_in_ms = u64::try_from(pause.as_millis()).unwrap_or(u64::MAX),
            "a background task ended early"
        );
        tokio::select! {
            biased;
            () = stop.cancelled() => return,
            () = tokio::time::sleep(pause) => {}
        }
        pause = (pause * 2).min(RESTART_PAUSE_MAX);
    }
}

fn panic_message(panic: Box<dyn Any + Send>) -> String {
    let message = panic
        .downcast_ref::<&str>()
        .map(|message| (*message).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-string panic payload".to_owned());
    // The payload's destructor may panic, and so may the payload of that panic.
    if let Err(secondary) = catch_unwind(AssertUnwindSafe(|| drop(panic))) {
        std::mem::forget(secondary);
    }
    message
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "supervisor_tests.rs"]
mod supervisor_tests;
