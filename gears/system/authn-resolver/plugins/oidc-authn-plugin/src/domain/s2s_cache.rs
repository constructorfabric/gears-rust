//! The plugin's S2S token cache.
//!
//! Stores tokens the plugin issued **and validated**, per credential key, and
//! shares one issuance per key between concurrent callers. It is the only S2S
//! cache in-process and is shared by every remote consumer (SPEC §5).
//!
//! A call is one of three kinds, read from the request:
//!
//! - **plain** (`fresh = false`, no `rejected_access_token`): served from the
//!   entry before its refresh point (70–80% of its stored lifetime, jittered per
//!   entry). Past it the call joins or starts an issuance and the result
//!   replaces the entry. If that issuance fails (an issued token that is
//!   unusable or already expired counts as failed), a plain caller gets the
//!   live entry, which stays stored, and further plain calls are served from
//!   it without a new issuance for [`REFRESH_RETRY_BACKOFF`];
//! - **conditional** (`rejected_access_token` set): served from the live entry
//!   when its token differs from the rejected one; otherwise as forced;
//! - **forced** (`fresh = true`): never served from the entry.
//!
//! One issuance per key runs at a time, in its own task, so a cancelled caller
//! does not cancel it for the others. A rejection, or the error of an issuance
//! a forced or conditional caller waits on, removes exactly the entry that
//! issuance replaces, never a newer one.
//!
//! At most `max_entries` tokens are stored: storing a validated token evicts
//! the least recently used other entry. An issuance in flight takes no space,
//! so a miss for other credentials never displaces a stored token.

use std::collections::HashMap;
use std::future::Future;
use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use authn_resolver_sdk::{
    CachePolicy, ClientCredentialsOutcome, ClientCredentialsRequest, ClientCredentialsResult,
    Rejection, RejectionReason, ScopeSet, WireSecret,
};
use time::UtcDateTime;
use tokio::sync::watch;
use tokio::time::Instant;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::crypto::hash::Sha256;
use tracing::Instrument as _;

/// A token issued and validated by the plugin, ready to answer with.
pub struct Issued {
    /// The result; its `cache` is set by the cache on every answer.
    pub result: ClientCredentialsResult,
    /// How long the token stays valid from now: the earliest of the OAuth
    /// `expires_in` and the JWT `exp`.
    pub valid_for: Duration,
}

/// What one issuance produced.
pub enum Loaded {
    Issued(Issued),
    Rejected(RejectionReason),
}

/// Where the refresh point of an entry lies, as fractions of its lifetime.
#[derive(Debug, Clone, Copy)]
pub struct RefreshWindow {
    pub from: f64,
    pub to: f64,
}

impl RefreshWindow {
    /// The production window, 70–80% of the stored lifetime.
    pub const DEFAULT: Self = Self {
        from: 0.70,
        to: 0.80,
    };

    fn point(self, lifetime: Duration, seq: u64) -> Duration {
        // A per-entry draw from std's random hasher keys; no crate needed.
        let draw = RandomState::new().hash_one(seq) % 1_001;
        #[allow(clippy::cast_precision_loss)]
        let fraction = self.from + (self.to - self.from) * (draw as f64 / 1_000.0);
        lifetime.mul_f64(fraction.clamp(0.0, 1.0))
    }
}

/// The cache key: client id, scopes and a SHA-256 of the secret. Never printed.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct CacheKey {
    client_id: String,
    scopes: Option<ScopeSet>,
    secret: [u8; 32],
}

impl CacheKey {
    pub fn of(request: &ClientCredentialsRequest) -> Self {
        Self {
            client_id: request.client_id.clone(),
            scopes: request.scopes.clone(),
            secret: Sha256::digest(request.client_secret.expose_secret().as_bytes()),
        }
    }
}

/// The kind of a call (see the module docs).
pub enum CallKind<'a> {
    Plain,
    Conditional(&'a WireSecret),
    Forced,
}

impl<'a> CallKind<'a> {
    pub fn of(request: &'a ClientCredentialsRequest) -> Self {
        match (&request.rejected_access_token, request.fresh) {
            (Some(rejected), _) => Self::Conditional(rejected),
            (None, true) => Self::Forced,
            (None, false) => Self::Plain,
        }
    }
}

/// An issued token: stored, or delivered to the waiters of one issuance only.
struct StoredToken {
    seq: u64,
    result: ClientCredentialsResult,
    /// Whether the cache keeps it (`token_cache.ttl` above zero).
    stored: bool,
    /// The end of its reuse, by the monotonic clock.
    deadline: Instant,
    /// The credential's own expiry, by the wall clock: a forward wall-clock
    /// correction past it ends the token even before `deadline`.
    expires_at: Option<UtcDateTime>,
    refresh_at: Instant,
}

impl StoredToken {
    /// The time left before either the monotonic deadline or the wall-clock
    /// expiry; `None` once either has passed.
    fn remaining(&self, now: Instant, wall: UtcDateTime) -> Option<Duration> {
        let monotonic = self.deadline.checked_duration_since(now)?;
        let left = match self.expires_at {
            Some(expires_at) => monotonic.min(Duration::try_from(expires_at - wall).ok()?),
            None => monotonic,
        };
        (!left.is_zero()).then_some(left)
    }

    fn is_live(&self, now: Instant, wall: UtcDateTime) -> bool {
        self.remaining(now, wall).is_some()
    }

    /// The answer for this token, or `None` once it is no longer valid.
    fn answer(&self, now: Instant, wall: UtcDateTime) -> Option<ClientCredentialsOutcome> {
        let remaining = self.remaining(now, wall)?;
        let mut result = self.result.clone();
        result.cache = if self.stored {
            CachePolicy::MaxAge(remaining)
        } else {
            CachePolicy::NoStore
        };
        Some(ClientCredentialsOutcome::Issued(result))
    }
}

#[derive(Clone)]
enum FlightOutcome {
    /// The token, and the slot's generation right after the issuance
    /// committed it.
    Token(Arc<StoredToken>, u64),
    Rejected(RejectionReason),
    Failed(CanonicalError),
}

struct Flight {
    id: u64,
    /// Set when a forced or conditional caller waits on it: its error then
    /// removes the entry it replaces.
    forced: AtomicBool,
    outcome: watch::Receiver<Option<FlightOutcome>>,
}

/// How long a failed plain refresh keeps serving the live entry before the
/// next plain call tries again. Bounds repeated replacements of a token the
/// endpoint keeps answering unusably (the breaker sees those as successes).
pub const REFRESH_RETRY_BACKOFF: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Slot {
    entry: Option<Arc<StoredToken>>,
    flight: Option<Arc<Flight>>,
    last_used: Option<Instant>,
    /// After a failed plain refresh: plain calls are served from the entry
    /// until then.
    retry_at: Option<Instant>,
    /// Changes whenever the entry is stored, removed or evicted, but not when
    /// it merely expires: fences the fallback of a delayed waiter.
    generation: u64,
}

impl Slot {
    fn is_empty(&self) -> bool {
        self.entry.is_none() && self.flight.is_none()
    }
}

struct State {
    slots: HashMap<CacheKey, Slot>,
    next_seq: u64,
}

/// The wall clock, injectable for tests.
pub type WallClock = Arc<dyn Fn() -> UtcDateTime + Send + Sync>;

struct Inner {
    ttl: Duration,
    max_entries: usize,
    window: RefreshWindow,
    wall: WallClock,
    state: Mutex<State>,
}

/// The S2S token cache. Cloning shares it.
#[derive(Clone)]
pub struct S2sTokenCache {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for S2sTokenCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S2sTokenCache")
            .field("ttl", &self.inner.ttl)
            .field("max_entries", &self.inner.max_entries)
            .finish_non_exhaustive()
    }
}

impl S2sTokenCache {
    /// A cache keeping each token at most `ttl` (`0` stores nothing) and at
    /// most `max_entries` keys.
    pub fn new(ttl: Duration, max_entries: usize) -> Self {
        Self::with_window(ttl, max_entries, RefreshWindow::DEFAULT)
    }

    pub fn with_window(ttl: Duration, max_entries: usize, window: RefreshWindow) -> Self {
        Self::with_clock(ttl, max_entries, window, Arc::new(UtcDateTime::now))
    }

    pub fn with_clock(
        ttl: Duration,
        max_entries: usize,
        window: RefreshWindow,
        wall: WallClock,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                ttl,
                max_entries: max_entries.max(1),
                window,
                wall,
                state: Mutex::new(State {
                    slots: HashMap::new(),
                    next_seq: 0,
                }),
            }),
        }
    }

    /// Answer a call for `key`, issuing through `load` when the call is not
    /// served from the entry.
    ///
    /// # Errors
    ///
    /// The issuance error, unless a plain caller can be served the live entry.
    pub async fn get<L, F>(
        &self,
        key: CacheKey,
        kind: CallKind<'_>,
        load: L,
    ) -> Result<ClientCredentialsOutcome, CanonicalError>
    where
        L: FnOnce() -> F,
        F: Future<Output = Result<Loaded, CanonicalError>> + Send + 'static,
    {
        let plain = matches!(kind, CallKind::Plain);
        let flight = {
            let now = Instant::now();
            let wall = (self.inner.wall)();
            let mut state = self.inner.lock();
            let slot = Inner::slot(&mut state, &key, now, wall);
            let retry_at = slot.retry_at;
            if let Some(entry) = slot.entry.as_ref() {
                let served = match kind {
                    CallKind::Plain => {
                        now < entry.refresh_at || retry_at.is_some_and(|at| now < at)
                    }
                    CallKind::Conditional(rejected) => entry
                        .result
                        .access_token
                        .as_ref()
                        .is_some_and(|token| !token.same_as(rejected)),
                    CallKind::Forced => false,
                };
                if served && let Some(answer) = entry.answer(now, wall) {
                    return Ok(answer);
                }
            }
            // What a plain caller falls back to if the issuance it waits on
            // delivers a token that expired before it resumed.
            let fallback = slot.entry.clone();
            let flight = if let Some(flight) = &slot.flight {
                if !plain {
                    flight.forced.store(true, Ordering::Release);
                }
                Arc::clone(flight)
            } else {
                let (tx, rx) = watch::channel(None);
                let id = state.next_seq;
                state.next_seq += 1;
                let slot = Inner::slot(&mut state, &key, now, wall);
                let replaces = slot.entry.as_ref().map(|entry| entry.seq);
                let flight = Arc::new(Flight {
                    id,
                    forced: AtomicBool::new(!plain),
                    outcome: rx,
                });
                slot.flight = Some(Arc::clone(&flight));
                drop(state);
                let work = load();
                let inner = Arc::clone(&self.inner);
                let task_flight = Arc::clone(&flight);
                let task_key = key.clone();
                tokio::spawn(
                    async move {
                        // The work runs as its own task: if it panics, the
                        // completion below still runs and clears the flight.
                        let result =
                            tokio::spawn(work.in_current_span())
                                .await
                                .unwrap_or_else(|_| {
                                    Err(CanonicalError::internal("the S2S token issuance failed")
                                        .create())
                                });
                        let outcome = inner.complete(&task_key, &task_flight, replaces, result);
                        if tx.send(Some(outcome)).is_err() {
                            // Nobody waits any more; the entry is stored anyway.
                            tracing::trace!("S2S token issuance completed without waiters");
                        }
                    }
                    .in_current_span(),
                );
                flight
            };
            (flight, fallback)
        };
        let (flight, fallback) = flight;

        let mut outcome = flight.outcome.clone();
        let outcome = match outcome.wait_for(Option::is_some).await {
            Ok(outcome) => outcome.clone(),
            // The task ended without an outcome: it panicked.
            Err(_) => None,
        };
        let now = Instant::now();
        let wall = (self.inner.wall)();
        let error = match outcome {
            Some(FlightOutcome::Token(token, generation)) => {
                if let Some(answer) = token.answer(now, wall) {
                    return Ok(answer);
                }
                // This waiter resumed after the token expired: the entry it
                // replaced may still hold, unless the slot changed since (a
                // rejection, a forced failure, an eviction, a newer token).
                if plain
                    && self.inner.unchanged_since(&key, generation)
                    && let Some(answer) = fallback.and_then(|entry| entry.answer(now, wall))
                {
                    return Ok(answer);
                }
                expired_before_delivery()
            }
            Some(FlightOutcome::Rejected(reason)) => {
                return Ok(ClientCredentialsOutcome::Rejected(Rejection::new(reason)));
            }
            Some(FlightOutcome::Failed(error)) => error,
            None => CanonicalError::internal("the S2S token issuance did not complete").create(),
        };
        if plain
            && let Some(answer) = self
                .inner
                .live_entry(&key)
                .and_then(|entry| entry.answer(now, wall))
        {
            return Ok(answer);
        }
        Err(error)
    }
}

fn expired_before_delivery() -> CanonicalError {
    CanonicalError::service_unavailable()
        .with_detail("the issued token expired before delivery")
        .create()
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic while holding the lock leaves the map consistent: every
        // update is a single assignment.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The slot for `key`, created if absent. Drops an expired entry. Takes
    /// no stored space: capacity is enforced when a token is stored.
    fn slot<'s>(
        state: &'s mut State,
        key: &CacheKey,
        now: Instant,
        wall: UtcDateTime,
    ) -> &'s mut Slot {
        let slot = state.slots.entry(key.clone()).or_default();
        slot.last_used = Some(now);
        if slot
            .entry
            .as_ref()
            .is_some_and(|entry| !entry.is_live(now, wall))
        {
            slot.entry = None;
        }
        slot
    }

    fn live_entry(&self, key: &CacheKey) -> Option<Arc<StoredToken>> {
        let state = self.lock();
        state.slots.get(key).and_then(|slot| slot.entry.clone())
    }

    /// Keep at most `max_entries` stored tokens: concurrent issuances for
    /// distinct keys may each store one. Evicts the least recently used other
    /// keys' entries.
    fn trim(&self, state: &mut State, keep: &CacheKey) {
        loop {
            let stored = state
                .slots
                .values()
                .filter(|slot| slot.entry.is_some())
                .count();
            if stored <= self.max_entries {
                return;
            }
            let Some(oldest) = state
                .slots
                .iter()
                .filter(|(key, slot)| *key != keep && slot.entry.is_some())
                .min_by_key(|(_, slot)| slot.last_used)
                .map(|(key, _)| key.clone())
            else {
                return;
            };
            tracing::warn!(
                max_entries = self.max_entries,
                "S2S token cache at capacity, evicting least-recently-used entry"
            );
            let generation = state.next_seq;
            state.next_seq += 1;
            if let Some(slot) = state.slots.get_mut(&oldest) {
                slot.entry = None;
                slot.generation = generation;
                if slot.is_empty() {
                    state.slots.remove(&oldest);
                }
            }
        }
    }

    /// Record the outcome of `flight`, which replaces the entry `replaces`.
    fn complete(
        &self,
        key: &CacheKey,
        flight: &Flight,
        replaces: Option<u64>,
        result: Result<Loaded, CanonicalError>,
    ) -> FlightOutcome {
        let now = Instant::now();
        let wall = (self.wall)();
        let mut state = self.lock();
        let seq = state.next_seq;
        state.next_seq += 1;
        let forced = flight.forced.load(Ordering::Acquire);
        let outcome = match result {
            Ok(Loaded::Issued(issued)) => {
                let lifetime = issued.valid_for.min(self.ttl);
                let stored = !lifetime.is_zero();
                let lifetime = if stored { lifetime } else { issued.valid_for };
                let expires_at = issued.result.security_context.expires_at;
                let token = Arc::new(StoredToken {
                    seq,
                    result: issued.result,
                    stored,
                    deadline: now + lifetime,
                    expires_at,
                    refresh_at: now + self.window.point(lifetime, seq),
                });
                if token.is_live(now, wall) {
                    if stored {
                        let slot = Self::slot(&mut state, key, now, wall);
                        slot.entry = Some(Arc::clone(&token));
                        slot.retry_at = None;
                        slot.generation = seq;
                        self.trim(&mut state, key);
                    }
                    let generation = state.slots.get(key).map_or(seq, |slot| slot.generation);
                    FlightOutcome::Token(token, generation)
                } else {
                    // Expired by either clock before it could be committed:
                    // a failed load, which never displaces a live entry.
                    Self::failed(
                        &mut state,
                        key,
                        forced,
                        replaces,
                        now,
                        expired_before_delivery(),
                    )
                }
            }
            Ok(Loaded::Rejected(reason)) => {
                Self::remove_replaced(&mut state, key, replaces);
                FlightOutcome::Rejected(reason)
            }
            Err(error) => Self::failed(&mut state, key, forced, replaces, now, error),
        };
        if let Some(slot) = state.slots.get_mut(key) {
            if slot
                .flight
                .as_ref()
                .is_some_and(|current| current.id == flight.id)
            {
                slot.flight = None;
            }
            if slot.is_empty() {
                state.slots.remove(key);
            }
        }
        outcome
    }

    /// A failed issuance: a forced one removes the entry it replaces; a plain
    /// one leaves it and holds further plain refreshes off for the backoff.
    fn failed(
        state: &mut State,
        key: &CacheKey,
        forced: bool,
        replaces: Option<u64>,
        now: Instant,
        error: CanonicalError,
    ) -> FlightOutcome {
        if forced {
            Self::remove_replaced(state, key, replaces);
        } else if let Some(slot) = state.slots.get_mut(key)
            && slot.entry.is_some()
        {
            slot.retry_at = Some(now + REFRESH_RETRY_BACKOFF);
        }
        FlightOutcome::Failed(error)
    }

    fn remove_replaced(state: &mut State, key: &CacheKey, replaces: Option<u64>) {
        let generation = state.next_seq;
        state.next_seq += 1;
        if let Some(slot) = state.slots.get_mut(key)
            && slot.entry.as_ref().map(|entry| entry.seq) == replaces
        {
            slot.entry = None;
            slot.generation = generation;
        }
    }

    /// Whether the slot for `key` is still at `generation`.
    fn unchanged_since(&self, key: &CacheKey, generation: u64) -> bool {
        self.lock()
            .slots
            .get(key)
            .is_some_and(|slot| slot.generation == generation)
    }
}

#[cfg(test)]
#[path = "s2s_cache_tests.rs"]
mod s2s_cache_tests;
