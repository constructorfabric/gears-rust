//! One pass of work, and what the worker does after it.
//!
//! A [`WorkerAction`] runs a single unit of work; the [`Directive`] it returns
//! tells the worker loop whether to run again at once, wait for a wakeup, wait
//! up to a deadline, or wait out a backoff.

use std::time::Duration;

use tokio_util::sync::CancellationToken;

/// Scheduling directive returned by worker actions, carrying an optional
/// typed payload `P`.
///
/// All workers use the same directive enum regardless of notification mode.
/// The default `P = ()` preserves backward compatibility.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Directive<P = ()> {
    /// More work is ready now: run again after the pacing delay. Not a retry
    /// after a failure; return the error instead.
    Proceed(P),
    /// Nothing to do: wait for a notifier (or cancellation if none).
    Idle(P),
    /// Work falls due after the duration (a deadline, a cooldown): wait up to
    /// it, or less if a notifier fires first.
    Sleep(Duration, P),
    /// The pass ran, but its work must not be tried again before the duration
    /// has passed: wait all of it, at least 1 ms. No notifier ends the wait
    /// early, only cancellation does. The pass counts as completed; one that
    /// itself failed returns the error. A pass that wants a wakeup to cut the
    /// wait short returns `Sleep`.
    Backoff(Duration, P),
}

impl<P> Directive<P> {
    /// Borrow the payload.
    pub fn payload(&self) -> &P {
        match self {
            Self::Proceed(p) | Self::Idle(p) | Self::Sleep(_, p) | Self::Backoff(_, p) => p,
        }
    }

    /// Transform the payload.
    pub fn map<Q>(self, f: impl FnOnce(P) -> Q) -> Directive<Q> {
        match self {
            Self::Proceed(p) => Directive::Proceed(f(p)),
            Self::Idle(p) => Directive::Idle(f(p)),
            Self::Sleep(d, p) => Directive::Sleep(d, f(p)),
            Self::Backoff(d, p) => Directive::Backoff(d, f(p)),
        }
    }

    /// Strip the payload, keeping only the scheduling signal.
    pub fn strip(&self) -> Directive<()> {
        match self {
            Self::Proceed(_) => Directive::Proceed(()),
            Self::Idle(_) => Directive::Idle(()),
            Self::Sleep(d, _) => Directive::Sleep(*d, ()),
            Self::Backoff(d, _) => Directive::Backoff(*d, ()),
        }
    }
}

/// Convenience constructors for the no-payload case.
impl Directive<()> {
    /// `Proceed` with no payload.
    #[must_use]
    pub fn proceed() -> Self {
        Self::Proceed(())
    }

    /// `Idle` with no payload.
    #[must_use]
    pub fn idle() -> Self {
        Self::Idle(())
    }

    /// `Sleep` with no payload.
    #[must_use]
    pub fn sleep(d: Duration) -> Self {
        Self::Sleep(d, ())
    }

    /// `Backoff` with no payload.
    #[must_use]
    pub fn backoff(d: Duration) -> Self {
        Self::Backoff(d, ())
    }
}

// Directive<()> is Copy since () is Copy.
impl Copy for Directive<()> {}

/// Trait for worker action logic. The worker loop calls `execute()` repeatedly,
/// using the returned directive to decide when to call again.
///
/// # Associated Types
///
/// - `Payload`: typed data attached to the directive on success. Use `()`
///   for workers with no meaningful report data.
/// - `Error`: must be `Display + Send`. Errors back off through the bulkhead
///   and never end the worker. Under [`ErrorPolicy::Retry`] the failed pass
///   then runs again; under [`ErrorPolicy::Idle`] (the default) the worker
///   waits for a notification.
///
/// [`ErrorPolicy::Retry`]: crate::ErrorPolicy::Retry
/// [`ErrorPolicy::Idle`]: crate::ErrorPolicy::Idle
pub trait WorkerAction: Send {
    type Payload: Send + Sync + 'static;
    type Error: std::fmt::Display + Send;

    /// Execute one unit of work.
    ///
    /// An implementation may be `async fn` or `fn -> impl Future`. In the
    /// second form, code before the returned future runs when `execute` is
    /// called, not on first poll. [`PanicPolicy::CatchAndRetry`] catches a
    /// panic in either part; under [`PanicPolicy::Propagate`] either ends the
    /// task.
    ///
    /// [`PanicPolicy::CatchAndRetry`]: super::PanicPolicy::CatchAndRetry
    /// [`PanicPolicy::Propagate`]: super::PanicPolicy::Propagate
    fn execute(
        &mut self,
        cancel: &CancellationToken,
    ) -> impl std::future::Future<Output = Result<Directive<Self::Payload>, Self::Error>> + Send;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directive_convenience_constructors() {
        assert_eq!(Directive::proceed(), Directive::Proceed(()));
        assert_eq!(Directive::idle(), Directive::Idle(()));
        assert_eq!(
            Directive::sleep(Duration::from_secs(1)),
            Directive::Sleep(Duration::from_secs(1), ()),
        );
        assert_eq!(
            Directive::backoff(Duration::from_secs(1)),
            Directive::Backoff(Duration::from_secs(1), ()),
        );
    }

    #[test]
    fn directive_strip() {
        let d = Directive::Proceed(42);
        assert_eq!(d.strip(), Directive::proceed());

        let d = Directive::Idle("hello");
        assert_eq!(d.strip(), Directive::idle());

        let d = Directive::Sleep(Duration::from_secs(5), vec![1, 2]);
        assert_eq!(d.strip(), Directive::sleep(Duration::from_secs(5)));

        let d = Directive::Backoff(Duration::from_secs(5), vec![1, 2]);
        assert_eq!(d.strip(), Directive::backoff(Duration::from_secs(5)));
    }

    #[test]
    fn directive_payload() {
        let d = Directive::Proceed(42);
        assert_eq!(*d.payload(), 42);

        let d = Directive::Idle("hi");
        assert_eq!(*d.payload(), "hi");

        let d = Directive::Backoff(Duration::from_secs(5), "later");
        assert_eq!(*d.payload(), "later");
    }

    #[test]
    fn directive_map() {
        let d = Directive::Proceed(42);
        let mapped = d.map(|n| n.to_string());
        assert_eq!(mapped, Directive::Proceed("42".to_owned()));

        let d = Directive::Backoff(Duration::from_secs(5), 42);
        let mapped = d.map(|n| n.to_string());
        assert_eq!(
            mapped,
            Directive::Backoff(Duration::from_secs(5), "42".to_owned())
        );
    }

    #[test]
    fn directive_unit_is_copy() {
        let d = Directive::idle();
        let d2 = d;
        assert_eq!(d, d2);
    }

    #[test]
    fn directive_variants_are_distinct() {
        assert_ne!(Directive::proceed(), Directive::idle());
        assert_ne!(Directive::proceed(), Directive::sleep(Duration::ZERO));
        assert_ne!(Directive::idle(), Directive::sleep(Duration::from_secs(1)));
        let d = Duration::from_secs(1);
        assert_ne!(Directive::backoff(d), Directive::sleep(d));
    }

    #[test]
    fn directive_sleep_equality() {
        let d = Duration::from_millis(500);
        assert_eq!(Directive::sleep(d), Directive::sleep(d));
    }
}
