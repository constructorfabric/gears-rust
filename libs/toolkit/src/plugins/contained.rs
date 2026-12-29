//! Contained calls into plugin code.
//!
//! A plugin is code the host does not control: it may never answer, or it
//! may panic. [`call_contained`] runs one plugin future inline under a time
//! budget and reports either outcome as a value, so the host maps it to its
//! own error type instead of hanging or unwinding.

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::time::Duration;

use futures_util::FutureExt;

/// Why a contained call produced no result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainedFailure {
    /// The budget ran out. The future was dropped, so it is no longer running.
    Elapsed,
    /// The future panicked. The panic payload is discarded.
    Panicked,
}

/// Await `call` for at most `budget`, containing a panic.
///
/// The future is polled in the caller's task, never spawned, so it cannot
/// outlive the call: on timeout, or when the caller itself is dropped, it is
/// dropped and stops at its current await point. A spawned task would keep
/// running detached, and every retry could start another copy beside it.
/// Plugin contracts therefore have to be cancellation-safe.
///
/// A panic is caught and reported as [`ContainedFailure::Panicked`] rather
/// than unwinding through the host. `AssertUnwindSafe` is sound for the
/// intended use: after a panic the host touches nothing the plugin may have
/// left half-updated, it only reports the failure.
///
/// # Errors
///
/// [`ContainedFailure::Elapsed`] if `call` did not finish within `budget`;
/// [`ContainedFailure::Panicked`] if it panicked.
pub async fn call_contained<F: Future>(
    budget: Duration,
    call: F,
) -> Result<F::Output, ContainedFailure> {
    match tokio::time::timeout(budget, AssertUnwindSafe(call).catch_unwind()).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(_panic)) => Err(ContainedFailure::Panicked),
        Err(_elapsed) => Err(ContainedFailure::Elapsed),
    }
}
