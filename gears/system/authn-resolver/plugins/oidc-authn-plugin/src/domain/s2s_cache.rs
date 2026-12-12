//! The plugin's S2S token cache.
//!
//! Stores tokens the plugin issued **and validated**, per credential key, and
//! shares one issuance per key between concurrent callers. It is the only S2S
//! cache in-process and is shared by every remote consumer (authn-resolver DESIGN §4.2).
//!
//! A call is one of three kinds, read from the request:
//!
//! - **plain** (`fresh = false`, no `replace_if_token_sha256`): served from any
//!   live entry, otherwise joins or starts an issuance. There is no refresh
//!   point: renewal ahead of expiry is the SDK's job;
//! - **conditional** (`replace_if_token_sha256` set, which takes precedence over
//!   `fresh`): compared under the lock after the lookup by the full key — a
//!   live entry whose token digest differs is served; an equal digest or no
//!   live entry joins or starts an issuance. The `IdP` may return identical
//!   bytes; the caller detects that;
//! - **forced** (`fresh = true`): never served from the entry.
//!
//! One issuance per key runs at a time, in its own task, so a cancelled caller
//! does not cancel it for the others, and every caller waiting on it shares
//! its outcome. A failed issuance never hands out the old token: an error (an
//! issued token that is unusable or already expired counts as one) is
//! returned and keeps the entry; a rejection removes exactly the entry that
//! issuance would replace, never a newer one.
//!
//! At most `max_entries` tokens are stored: storing a validated token evicts
//! the least recently used other entry. An issuance in flight takes no space,
//! so a miss for other credentials never displaces a stored token.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use authn_resolver_sdk::{
    CachePolicy, ClientCredentialsOutcome, ClientCredentialsRequest, ClientCredentialsResult,
    Rejection, RejectionReason, ScopeSet, TokenSha256,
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
    /// When the token stops being valid, on the monotonic clock: the earliest
    /// of the OAuth `expires_in` and the JWT `exp`, fixed when it was
    /// validated, so the time until it is stored never extends it.
    pub valid_until: Instant,
}

/// What one issuance produced.
pub enum Loaded {
    Issued(Issued),
    Rejected(RejectionReason),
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
#[derive(Clone, Copy)]
pub enum CallKind {
    Plain,
    Conditional(TokenSha256),
    Forced,
}

impl CallKind {
    pub fn of(request: &ClientCredentialsRequest) -> Self {
        match (request.replace_if_token_sha256, request.fresh) {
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
    Token(Arc<StoredToken>),
    Rejected(RejectionReason),
    Failed(CanonicalError),
}

struct Flight {
    id: u64,
    outcome: watch::Receiver<Option<FlightOutcome>>,
}

#[derive(Default)]
struct Slot {
    entry: Option<Arc<StoredToken>>,
    flight: Option<Arc<Flight>>,
    last_used: Option<Instant>,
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
        Self::with_clock(ttl, max_entries, Arc::new(UtcDateTime::now))
    }

    pub fn with_clock(ttl: Duration, max_entries: usize, wall: WallClock) -> Self {
        Self {
            inner: Arc::new(Inner {
                ttl,
                max_entries: max_entries.max(1),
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
    /// The error of the issuance the call waited on.
    pub async fn get<L, F>(
        &self,
        key: CacheKey,
        kind: CallKind,
        load: L,
    ) -> Result<ClientCredentialsOutcome, CanonicalError>
    where
        L: FnOnce() -> F,
        F: Future<Output = Result<Loaded, CanonicalError>> + Send + 'static,
    {
        let flight = {
            // The clocks are read once the lock is held: a wait for it must
            // not hand out a token that expired meanwhile.
            let mut state = self.inner.lock();
            let now = Instant::now();
            let wall = (self.inner.wall)();
            let slot = Inner::slot(&mut state, &key, now, wall);
            if let Some(entry) = slot.entry.as_ref() {
                let served = match kind {
                    CallKind::Plain => true,
                    CallKind::Conditional(replace) => entry
                        .result
                        .access_token
                        .as_ref()
                        .is_some_and(|token| TokenSha256::of(token.expose_secret()) != replace),
                    CallKind::Forced => false,
                };
                if served && let Some(answer) = entry.answer(now, wall) {
                    return Ok(answer);
                }
            }
            // Every issuance issues a new token, so any running one serves
            // every kind of caller that got this far.
            if let Some(flight) = &slot.flight {
                Arc::clone(flight)
            } else {
                let (tx, rx) = watch::channel(None);
                let id = state.next_seq;
                state.next_seq += 1;
                let slot = Inner::slot(&mut state, &key, now, wall);
                let replaces = slot.entry.as_ref().map(|entry| entry.seq);
                let flight = Arc::new(Flight { id, outcome: rx });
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
                        let result = tokio::spawn(work.in_current_span()).await.unwrap_or_else(
                            |join_error| {
                                // A fixed category, never the panic payload.
                                let category = if join_error.is_panic() {
                                    "panicked"
                                } else {
                                    "cancelled"
                                };
                                tracing::error!(
                                    category,
                                    "the S2S token issuance task ended early"
                                );
                                Err(CanonicalError::internal("the S2S token issuance failed")
                                    .create())
                            },
                        );
                        let outcome = inner.complete(&task_key, &task_flight, replaces, result);
                        if tx.send(Some(outcome)).is_err() {
                            // Nobody waits any more; the entry is stored anyway.
                            tracing::trace!("S2S token issuance completed without waiters");
                        }
                    }
                    .in_current_span(),
                );
                flight
            }
        };

        let mut outcome = flight.outcome.clone();
        let outcome = match outcome.wait_for(Option::is_some).await {
            Ok(outcome) => outcome.clone(),
            // The task ended without an outcome: it panicked.
            Err(_) => None,
        };
        match outcome {
            // A waiter that resumed after the token expired gets an error,
            // never the entry that token replaced.
            Some(FlightOutcome::Token(token)) => token
                .answer(Instant::now(), (self.inner.wall)())
                .ok_or_else(expired_before_delivery),
            Some(FlightOutcome::Rejected(reason)) => {
                Ok(ClientCredentialsOutcome::Rejected(Rejection::new(reason)))
            }
            Some(FlightOutcome::Failed(error)) => Err(error),
            None => {
                Err(CanonicalError::internal("the S2S token issuance did not complete").create())
            }
        }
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
            if let Some(slot) = state.slots.get_mut(&oldest) {
                slot.entry = None;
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
        let mut state = self.lock();
        let now = Instant::now();
        let wall = (self.wall)();
        let seq = state.next_seq;
        state.next_seq += 1;
        let outcome = match result {
            Ok(Loaded::Issued(issued)) => {
                let valid_for = issued.valid_until.saturating_duration_since(now);
                let lifetime = valid_for.min(self.ttl);
                let stored = !lifetime.is_zero();
                let lifetime = if stored { lifetime } else { valid_for };
                let expires_at = issued.result.security_context.expires_at;
                let token = Arc::new(StoredToken {
                    seq,
                    result: issued.result,
                    stored,
                    deadline: now + lifetime,
                    expires_at,
                });
                if token.is_live(now, wall) {
                    if stored {
                        let slot = Self::slot(&mut state, key, now, wall);
                        slot.entry = Some(Arc::clone(&token));
                        self.trim(&mut state, key);
                    }
                    FlightOutcome::Token(token)
                } else {
                    // Expired by either clock before it could be committed:
                    // a failed load, which never displaces a live entry.
                    FlightOutcome::Failed(expired_before_delivery())
                }
            }
            Ok(Loaded::Rejected(reason)) => {
                Self::remove_replaced(&mut state, key, replaces);
                FlightOutcome::Rejected(reason)
            }
            // An error keeps the entry: it is returned, never substituted.
            Err(error) => FlightOutcome::Failed(error),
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

    /// Remove the entry `replaces` if it is still the stored one.
    fn remove_replaced(state: &mut State, key: &CacheKey, replaces: Option<u64>) {
        if let Some(slot) = state.slots.get_mut(key)
            && replaces.is_some()
            && slot.entry.as_ref().map(|entry| entry.seq) == replaces
        {
            slot.entry = None;
        }
    }
}

#[cfg(test)]
#[path = "s2s_cache_tests.rs"]
mod s2s_cache_tests;
