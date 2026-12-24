//! The opt-in wait for a missing binding target.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use toolkit_canonical_errors::CanonicalError;

/// No lazy client resolved or waits: an interrupted call may have executed.
const UNKNOWN: u8 = 0;
/// A lazy client waits for its target, and nothing was handed to one before.
const WAITING: u8 = 1;
/// A lazy client got its target, so the call may have executed. Final.
const HANDED_OFF: u8 = 2;
/// The operation was not polled yet, so nothing was called.
const NOT_STARTED: u8 = 3;

/// How far the operation of one [`with_binding_deadline`] got. A nested scope
/// reports to the enclosing ones too.
#[derive(Default)]
struct Progress {
    state: AtomicU8,
    outer: Option<Arc<Progress>>,
}

impl Progress {
    fn set(&self, to: u8) {
        let mut scope = Some(self);
        while let Some(progress) = scope {
            let mut from = progress.state.load(Ordering::Acquire);
            while from != HANDED_OFF
                && let Err(now) = progress.state.compare_exchange_weak(
                    from,
                    to,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
            {
                from = now;
            }
            scope = progress.outer.as_deref();
        }
    }

    /// The operation is polled for the first time. The enclosing scopes keep
    /// their state: theirs started before.
    fn start(&self) {
        self.state.store(UNKNOWN, Ordering::Release);
    }

    /// Why the operation ended at its deadline.
    fn deadline_passed(&self) -> CanonicalError {
        match self.state.load(Ordering::Acquire) {
            NOT_STARTED => unavailable(
                "BINDING_DEADLINE_EXCEEDED",
                "The deadline passed before the call started",
            ),
            WAITING => unavailable(
                "BINDING_DEADLINE_EXCEEDED",
                "The deadline passed while waiting for the service provider",
            ),
            _ => unavailable(
                "CALL_DEADLINE_OUTCOME_UNKNOWN",
                "The deadline passed during the call; it may have been executed",
            ),
        }
    }

    /// Why the cancelled operation ended.
    fn cancelled(&self) -> CanonicalError {
        match self.state.load(Ordering::Acquire) {
            NOT_STARTED => unavailable("BINDING_CANCELLED", "Cancelled before the call started"),
            WAITING => unavailable(
                "BINDING_CANCELLED",
                "Cancelled while waiting for the service provider",
            ),
            _ => unavailable(
                "CALL_CANCELLED_OUTCOME_UNKNOWN",
                "Cancelled during the call; it may have been executed",
            ),
        }
    }
}

#[derive(Clone)]
struct Scope {
    deadline: Instant,
    progress: Arc<Progress>,
}

tokio::task_local! {
    static SCOPE: Scope;
}

/// Whether the current task runs within [`with_binding_deadline`].
pub(super) fn may_wait() -> bool {
    SCOPE.try_with(|_| ()).is_ok()
}

/// A lazy client is about to call its target.
pub(super) fn handed_off() {
    // Outside a scope there is nothing to report to.
    SCOPE
        .try_with(|scope| scope.progress.set(HANDED_OFF))
        .unwrap_or_default();
}

/// Marks the enclosing scopes as waiting for a target until dropped, or
/// `None` outside a scope.
pub(super) struct Waiting(Arc<Progress>);

impl Waiting {
    /// Marks the scopes of the current task, or `None` when it has none.
    pub(super) fn begin() -> Option<Self> {
        let progress = SCOPE.try_with(|scope| Arc::clone(&scope.progress)).ok()?;
        progress.set(WAITING);
        Some(Self(progress))
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.set(UNKNOWN);
    }
}

/// `ServiceUnavailable` with this `reason` and `detail`. Both can reach an API
/// client.
pub(super) fn unavailable(reason: &str, detail: &str) -> CanonicalError {
    CanonicalError::service_unavailable()
        .with_reason(reason)
        .with_detail(detail)
        .create()
}

/// Run one client call within an absolute deadline, waiting for a missing
/// target instead of failing with `BINDING_PENDING`.
///
/// Within the scope an `async` method of a lazy client waits, event-driven, for
/// its target to be registered. If the target is the consumer's own generated
/// remote client, that looks an absent provider up again until the directory
/// has it. The deadline covers the whole operation: the wait, the lookup and
/// the call. A nested scope can only shorten it. The client's own `timeout` does
/// not limit the wait; it still limits each directory lookup and each attempt of
/// the call.
///
/// The scope belongs to the current task: a spawned task does not inherit it. A
/// synchronous method, a stream with an immediate open and a client from
/// [`get`](crate::ClientHub::get) never wait. The wait is the only thing added:
/// the target is called once and a failed call is not repeated.
///
/// When the runtime shuts down, a waiting call ends with `BINDING_EXPIRED`. A
/// call that found its provider, or is in its first directory lookup, runs on.
///
/// Scope a single call. For several calls at once the reason below describes
/// only one of them.
///
/// # Errors
/// The operation's own error, or `ServiceUnavailable` converted into it:
///
/// - `BINDING_DEADLINE_EXCEEDED` / `BINDING_CANCELLED`: ended before the
///   operation was polled or while its lazy client waited for a target;
/// - `CALL_DEADLINE_OUTCOME_UNKNOWN` / `CALL_CANCELLED_OUTCOME_UNKNOWN`: ended
///   anywhere else, so the provider may have executed the call.
// NOT cancel-safe once the call was handed off: dropping it cannot undo what
// the provider did.
pub async fn with_binding_deadline<T, E: From<CanonicalError>>(
    deadline: Instant,
    cancel: CancellationToken,
    operation: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    let outer = SCOPE.try_with(Clone::clone).ok();
    let deadline = outer
        .as_ref()
        .map_or(deadline, |outer| outer.deadline.min(deadline));
    let progress = Arc::new(Progress {
        state: AtomicU8::new(NOT_STARTED),
        outer: outer.map(|outer| outer.progress),
    });
    if Instant::now() >= deadline {
        return Err(E::from(progress.deadline_passed()));
    }
    if cancel.is_cancelled() {
        return Err(E::from(progress.cancelled()));
    }
    let scope = Scope {
        deadline,
        progress: Arc::clone(&progress),
    };
    // Pinned here, so an interrupted operation is dropped only after its
    // progress was read.
    let operation = SCOPE.scope(scope, async {
        progress.start();
        operation.await
    });
    tokio::pin!(operation);
    // It can yield before it polls anything, when the task has no budget left.
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(E::from(progress.cancelled())),
        () = tokio::time::sleep_until(deadline) => Err(E::from(progress.deadline_passed())),
        result = &mut operation => result,
    }
}
