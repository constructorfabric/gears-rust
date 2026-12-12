//! `CachedAuthNResolver`: the SDK cache of the out-of-process client (authn-resolver DESIGN §4.1).
//!
//! A decorator over `Arc<dyn AuthNResolverApi>` used only by the resolving REST
//! client: in process nothing caches in the SDK (the plugin decides what it
//! reuses). Reuse never outlives what the plugin allowed (`CachePolicy`), the
//! credential's `expires_at`, or the consumer's `max_ttl`. Keys are digests;
//! tokens, secrets and keys are never logged or printed.
//!
//! Every load runs as its own task (`spawn_in_caller_context`), so a
//! cancelled caller never cancels the load others wait for.

use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use time::UtcDateTime;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use tracing::Instrument as _;
use tracing::instrument::WithSubscriber as _;

use crate::contract::AuthNResolverApi;
use crate::models::{
    AuthenticationOutcome, AuthenticationRequest, ClientCredentialsOutcome,
    ClientCredentialsRequest,
};
use crate::options::{AuthNClientOptions, AuthNClientOptionsError};

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod fake;
mod inbound;
mod s2s;

use inbound::InboundCache;
use s2s::S2sCache;

/// Upper bound on a tracked lifetime, so a far-future expiry cannot overflow
/// `Instant` arithmetic.
const MAX_ENTRY_LIFETIME: Duration = Duration::from_hours(8760);

/// Controlled time for the SDK cache of a resolving client, for tests that
/// drive its refresh points and expiry without waiting (feature `test-util`).
///
/// Both clocks start at the real time of [`Self::new`] and stand still until
/// [`Self::advance`] moves them forward together, so a test waiting on the
/// network does not age the cache. Time never goes back: advancing saturates
/// at [`Self::LIMIT`] past the start. Network timers keep real time.
#[cfg(any(test, feature = "test-util"))]
#[derive(Clone)]
pub struct CacheTime(Arc<CacheTimeInner>);

#[cfg(any(test, feature = "test-util"))]
struct CacheTimeInner {
    start: Now,
    /// Nanoseconds past `start`, at most `LIMIT`.
    elapsed: std::sync::atomic::AtomicU64,
}

#[cfg(any(test, feature = "test-util"))]
impl Default for CacheTime {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(any(test, feature = "test-util"))]
impl CacheTime {
    /// How far past its start the time can go: ten years.
    pub const LIMIT: Duration = Duration::from_hours(87_600);

    /// The real time now, standing still.
    #[must_use]
    pub fn new() -> Self {
        Self(Arc::new(CacheTimeInner {
            start: Now {
                monotonic: Instant::now(),
                wall: UtcDateTime::now(),
            },
            elapsed: std::sync::atomic::AtomicU64::new(0),
        }))
    }

    /// Move both clocks forward by `by`, saturating at [`Self::LIMIT`].
    pub fn advance(&self, by: Duration) {
        let limit = u64::try_from(Self::LIMIT.as_nanos()).unwrap_or(u64::MAX);
        let by = u64::try_from(by.as_nanos()).unwrap_or(u64::MAX);
        // The closure always returns `Some`: the update cannot fail.
        let _previous_elapsed = self.0.elapsed.fetch_update(
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
            |elapsed| Some(elapsed.saturating_add(by).min(limit)),
        );
    }

    fn now(&self) -> Now {
        let elapsed =
            Duration::from_nanos(self.0.elapsed.load(std::sync::atomic::Ordering::SeqCst));
        Now {
            monotonic: self.0.start.monotonic + elapsed,
            wall: self
                .0
                .start
                .wall
                .saturating_add(time::Duration::try_from(elapsed).unwrap_or(time::Duration::MAX)),
        }
    }
}

/// The wall clock and the jitter source, injectable for tests.
#[derive(Clone)]
pub(crate) struct Clock {
    wall: Arc<dyn Fn() -> UtcDateTime + Send + Sync>,
    /// A fraction in `[0, 1)`.
    jitter: Arc<dyn Fn() -> f64 + Send + Sync>,
    /// Controlled time in place of both clocks (tests).
    #[cfg(any(test, feature = "test-util"))]
    controlled: Option<CacheTime>,
}

impl Clock {
    /// The system wall clock and random jitter.
    fn system() -> Self {
        Self {
            wall: Arc::new(UtcDateTime::now),
            jitter: Arc::new(random_fraction),
            #[cfg(any(test, feature = "test-util"))]
            controlled: None,
        }
    }

    /// Both clocks read from `time`, and random jitter.
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn controlled(time: &CacheTime) -> Self {
        Self {
            controlled: Some(time.clone()),
            ..Self::system()
        }
    }

    /// A clock for tests.
    #[cfg(test)]
    pub(crate) fn new(
        wall: impl Fn() -> UtcDateTime + Send + Sync + 'static,
        jitter: impl Fn() -> f64 + Send + Sync + 'static,
    ) -> Self {
        Self {
            wall: Arc::new(wall),
            jitter: Arc::new(jitter),
            controlled: None,
        }
    }

    /// Both clocks, read together.
    fn now(&self) -> Now {
        #[cfg(any(test, feature = "test-util"))]
        if let Some(time) = &self.controlled {
            return time.now();
        }
        Now {
            monotonic: Instant::now(),
            wall: (self.wall)(),
        }
    }

    fn jitter(&self) -> f64 {
        (self.jitter)().clamp(0.0, 1.0)
    }
}

/// A random fraction in `[0, 1)` from the platform RNG; `0.5` if it fails.
fn random_fraction() -> f64 {
    let mut bytes = [0_u8; 8];
    if toolkit_security::crypto::rng::fill(&mut bytes).is_err() {
        return 0.5;
    }
    // 53 random bits: every value is exact in an f64.
    #[allow(
        clippy::cast_precision_loss,
        reason = "53 bits fit the f64 mantissa exactly"
    )]
    let fraction = (u64::from_le_bytes(bytes) >> 11) as f64 / (1_u64 << 53) as f64;
    fraction
}

/// One reading of both clocks.
#[derive(Clone, Copy)]
pub(crate) struct Now {
    monotonic: Instant,
    wall: UtcDateTime,
}

/// When a result stops being usable, on both clocks: either ends reuse, so a
/// wall-clock jump cannot extend it and a suspended process cannot outlive it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Deadline {
    monotonic: Instant,
    wall: UtcDateTime,
}

impl Deadline {
    /// `lifetime` after `at`.
    fn after(at: Now, lifetime: Duration) -> Self {
        let lifetime = lifetime.min(MAX_ENTRY_LIFETIME);
        Self {
            monotonic: at.monotonic + lifetime,
            wall: at
                .wall
                .saturating_add(time::Duration::try_from(lifetime).unwrap_or(time::Duration::MAX)),
        }
    }

    /// The wall-clock instant `wall`, read at `now`.
    fn at_wall(wall: UtcDateTime, now: Now) -> Self {
        let remaining = Duration::try_from(wall - now.wall).unwrap_or_default();
        Self {
            monotonic: now.monotonic + remaining.min(MAX_ENTRY_LIFETIME),
            wall,
        }
    }

    /// The earlier of the two, on each clock.
    fn min(self, other: Self) -> Self {
        Self {
            monotonic: self.monotonic.min(other.monotonic),
            wall: self.wall.min(other.wall),
        }
    }

    /// Time left at `now` on the stricter clock; zero once either has passed.
    fn remaining(self, now: Now) -> Duration {
        let monotonic = self.monotonic.saturating_duration_since(now.monotonic);
        let wall = Duration::try_from(self.wall - now.wall).unwrap_or_default();
        monotonic.min(wall)
    }

    fn is_live(self, now: Now) -> bool {
        !self.remaining(now).is_zero()
    }
}

/// The credential expiry `expires_at` on both clocks, read at `now`.
fn expiry_at(expires_at: Option<UtcDateTime>, now: Now) -> Option<Deadline> {
    expires_at.map(|expires_at| Deadline::at_wall(expires_at, now))
}

/// The credential expiry `expires_at` of a result received at `now` from a
/// call started at `started`: projected from both readings, the earlier on
/// each clock, so a wall clock set back during the call cannot extend it.
fn expiry_since(
    expires_at: Option<UtcDateTime>,
    started: Option<Now>,
    now: Now,
) -> Option<Deadline> {
    let at_now = expiry_at(expires_at, now)?;
    Some(match started {
        Some(started) => at_now.min(Deadline::at_wall(at_now.wall, started)),
        None => at_now,
    })
}

/// Whether a credential with `expiry` has expired at `now`, on either clock.
fn expired(expiry: Option<Deadline>, now: Now) -> bool {
    expiry.is_some_and(|expiry| !expiry.is_live(now))
}

/// Lock `mutex`; if a panic poisoned it, reset the state with `reset` first:
/// partially updated state is discarded, never trusted.
///
/// The poison is cleared while the guard is still held, so exactly one caller
/// resets and reports the recovery; `reset` must fence the loads that started
/// before it (they settle without touching the new state).
fn lock_or_reset<T>(mutex: &Mutex<T>, reset: impl FnOnce(&mut T)) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            reset(&mut guard);
            mutex.clear_poison();
            tracing::error!(
                "the AuthN client cache recovered from a panic: its entries were dropped and \
                 running loads no longer count against its limits"
            );
            guard
        }
    }
}

/// Spawn a load on behalf of the calling request, keeping the caller's span
/// and subscriber.
fn spawn_in_caller_context<F>(work: F) -> JoinHandle<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let work = work.in_current_span();
    let dispatcher = tracing::dispatcher::get_default(Clone::clone);
    if dispatcher.is::<tracing::subscriber::NoSubscriber>() {
        tokio::spawn(work)
    } else {
        tokio::spawn(work.with_subscriber(dispatcher))
    }
}

/// The error of a load that ended without an outcome (a panic).
fn load_ended() -> CanonicalError {
    CanonicalError::internal("the AuthN client load ended unexpectedly").create()
}

/// The refusal when no load can start.
fn overloaded() -> CanonicalError {
    CanonicalError::service_unavailable()
        .with_detail("the AuthN client is at its load limit")
        .create()
}

/// [`AuthNResolverApi`] with the SDK cache in front of `inner`.
pub(crate) struct CachedAuthNResolver {
    inbound: InboundCache,
    s2s: S2sCache,
}

impl CachedAuthNResolver {
    /// Cache in front of `inner` with `options`.
    ///
    /// # Errors
    ///
    /// When `options` do not pass [`AuthNClientOptions::validate`].
    pub(crate) fn new(
        inner: Arc<dyn AuthNResolverApi>,
        options: &AuthNClientOptions,
    ) -> Result<Self, AuthNClientOptionsError> {
        Self::with_clock(inner, options, Clock::system())
    }

    /// Cache in front of `inner` with [`AuthNClientOptions::default`], which
    /// are valid (checked by the options tests).
    pub(crate) fn with_defaults(inner: Arc<dyn AuthNResolverApi>) -> Self {
        let options = AuthNClientOptions::default();
        Self::parts(inner, &options, Clock::system())
    }

    pub(crate) fn with_clock(
        inner: Arc<dyn AuthNResolverApi>,
        options: &AuthNClientOptions,
        clock: Clock,
    ) -> Result<Self, AuthNClientOptionsError> {
        options.validate()?;
        Ok(Self::parts(inner, options, clock))
    }

    fn parts(inner: Arc<dyn AuthNResolverApi>, options: &AuthNClientOptions, clock: Clock) -> Self {
        Self {
            inbound: InboundCache::new(
                Arc::clone(&inner),
                options.cache.inbound.clone(),
                clock.clone(),
            ),
            s2s: S2sCache::new(inner, options.cache.s2s.clone(), clock),
        }
    }
}

#[async_trait]
impl AuthNResolverApi for CachedAuthNResolver {
    async fn authenticate(
        &self,
        _ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError> {
        self.inbound.authenticate(req).await
    }

    async fn exchange_client_credentials(
        &self,
        _ctx: PlatformSecurityContext,
        req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError> {
        self.s2s.exchange(req).await
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "time_tests.rs"]
mod time_tests;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "tracing_tests.rs"]
mod tracing_tests;
