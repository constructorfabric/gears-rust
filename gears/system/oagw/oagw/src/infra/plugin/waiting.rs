//! What a running auth plugin waits on, so the proxy can name the backend
//! that did not answer when the request deadline passes in `authenticate`.
//!
//! The plugin's future is dropped at the deadline, so it cannot report the
//! error itself. The proxy runs it under [`track`]; the shared credential
//! read and the token request wrap their await in [`waiting_on`].

use std::cell::RefCell;
use std::future::Future;
use std::pin::pin;

use tokio::time::Instant;
use toolkit::plugins::{ContainedFailure, call_contained};

/// A backend an auth plugin depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Backend {
    /// The credential store, reading the secret of `auth.config.<key>`.
    CredentialStore {
        /// The auth config key holding the reference.
        key: &'static str,
    },
    /// The `OAuth2` identity provider: discovery or the token request.
    IdentityProvider,
}

tokio::task_local! {
    /// The backends awaited now, oldest first: a plugin may read several
    /// secrets at once.
    static AWAITED: RefCell<Vec<Backend>>;
}

/// Removes one entry of its backend when the await ends or is dropped.
struct Awaiting(Backend);

impl Drop for Awaiting {
    fn drop(&mut self) {
        // Outside `track` there is no list.
        let _ = AWAITED.try_with(|awaited| {
            let mut awaited = awaited.borrow_mut();
            if let Some(at) = awaited.iter().position(|b| *b == self.0) {
                awaited.remove(at);
            }
        });
    }
}

/// Await `fut`, marked as an answer from `backend`. Outside [`track`] (the
/// signing phase, unit tests) it only awaits.
pub(crate) async fn waiting_on<F: Future>(backend: Backend, fut: F) -> F::Output {
    let _ = AWAITED.try_with(|awaited| awaited.borrow_mut().push(backend));
    let _awaiting = Awaiting(backend);
    fut.await
}

/// Why a tracked plugin call produced no result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stopped {
    /// The deadline passed. Carries the backend the call has waited on
    /// longest, or `None` when it waited on none.
    Elapsed(Option<Backend>),
    /// The plugin panicked.
    Panicked,
}

/// Run `fut` until `deadline`, containing a panic.
///
/// The marks are task-local: a backend awaited in a task `fut` spawned is
/// not seen.
pub(crate) async fn track<F: Future>(deadline: Instant, fut: F) -> Result<F::Output, Stopped> {
    let mut tracked = pin!(AWAITED.scope(RefCell::default(), fut));
    // cancel-safe: the caller fails the request; see `AuthPlugin::authenticate`.
    let budget = deadline.saturating_duration_since(Instant::now());
    call_contained(budget, tracked.as_mut())
        .await
        .map_err(|failure| match failure {
            ContainedFailure::Elapsed => Stopped::Elapsed(
                tracked
                    .take_value()
                    .and_then(|awaited| awaited.into_inner().first().copied()),
            ),
            ContainedFailure::Panicked => Stopped::Panicked,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::pending;
    use std::time::Duration;

    const A: Backend = Backend::CredentialStore { key: "a" };
    const B: Backend = Backend::CredentialStore { key: "b" };

    async fn expire<F: Future>(fut: F) -> Option<Backend> {
        let deadline = Instant::now() + Duration::from_secs(30);
        let Err(Stopped::Elapsed(backend)) = track(deadline, fut).await else {
            panic!("the future must be stopped at the deadline");
        };
        assert_eq!(Instant::now(), deadline);
        backend
    }

    #[tokio::test(start_paused = true)]
    async fn expiry_names_the_backend_awaited_now() {
        let backend = expire(async {
            waiting_on(A, async {}).await;
            waiting_on(Backend::IdentityProvider, pending::<()>()).await;
        })
        .await;
        assert_eq!(backend, Some(Backend::IdentityProvider));
    }

    #[tokio::test(start_paused = true)]
    async fn expiry_names_the_concurrent_read_still_pending() {
        let backend = expire(async {
            tokio::join!(
                waiting_on(A, tokio::time::sleep(Duration::from_secs(1))),
                waiting_on(B, pending::<()>()),
            )
        })
        .await;
        assert_eq!(backend, Some(B));
    }

    #[tokio::test(start_paused = true)]
    async fn expiry_outside_a_backend_names_none() {
        let backend = expire(async {
            waiting_on(A, async {}).await;
            pending::<()>().await;
        })
        .await;
        assert_eq!(backend, None);
    }

    #[tokio::test]
    async fn a_panic_is_contained() {
        let deadline = Instant::now() + Duration::from_secs(30);
        let stopped = track(deadline, async { panic!("plugin bug") }).await;
        assert_eq!(stopped, Err::<(), _>(Stopped::Panicked));
    }

    #[tokio::test]
    async fn waiting_on_works_outside_track() {
        assert_eq!(waiting_on(A, async { 7 }).await, 7);
    }
}
