//! OIDC S2S token cache (authn-resolver DESIGN §4.2). This is the only
//! in-process S2S cache and all remote consumers of this plugin share it.
//! Only the SDK renews tokens ahead of expiry.
//!
//! Under the lock, look up the full credential key before comparing digests.
//!
//! - Plain calls reuse any live entry.
//! - `replace_if_token_sha256` overrides `fresh` and reuses a live entry only
//!   if its digest differs. The caller must detect identical bytes reissued
//!   by the `IdP`.
//! - Forced calls (`fresh`) bypass the entry.
//!
//! On a miss, callers share one issuance task per key. Cancelling a waiter
//! leaves the task running. Failed issuance never returns the old token.
//! Errors (including unusable or expired tokens) preserve the entry.
//! Rejection removes only the entry being replaced.
//!
//! Validated tokens live in an LRU of `max_entries` keys; running issuances
//! live in a separate map and take no space, so a pending miss never
//! displaces a token. Storing a token for a new key at capacity evicts the
//! least recently used other one. Only an answer from the entry and storing
//! a token make an entry recently used; a miss does not.

use std::collections::HashMap;
use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use authn_resolver_sdk::{
    CachePolicy, ClientCredentialsOutcome, ClientCredentialsRequest, ClientCredentialsResult,
    Rejection, RejectionReason, ScopeSet, TokenSha256,
};
use lru::LruCache;
use secrecy::zeroize::Zeroizing;
use time::UtcDateTime;
use tokio::sync::watch;
use tokio::time::Instant;
use toolkit_canonical_errors::CanonicalError;
use toolkit_macros::domain_model;
use toolkit_security::crypto::{mac::HmacSha256, rng};
use tracing::Instrument as _;

/// A token issued and validated by the plugin, ready to answer with.
#[domain_model]
pub struct Issued {
    /// The result; its `cache` is set by the cache on every answer.
    pub result: ClientCredentialsResult,
    /// When the token stops being valid, on the monotonic clock: the earliest
    /// of the OAuth `expires_in` and the JWT `exp`, fixed when it was
    /// validated, so the time until it is stored never extends it.
    pub valid_until: Instant,
}

/// What one issuance produced.
#[domain_model]
pub enum Loaded {
    /// A token was issued and validated.
    Issued(Issued),
    /// The token endpoint refused the credentials.
    Rejected(RejectionReason),
}

/// Client ID, scopes and a cache-local HMAC of the secret. Never printed.
#[domain_model]
#[derive(Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    client_id: String,
    scopes: Option<ScopeSet>,
    secret: [u8; 32],
}

/// The kind of a call (see the module docs).
#[domain_model]
#[derive(Clone, Copy)]
enum CallKind {
    /// A stored token may answer.
    Plain,
    /// A stored token may answer unless its SHA-256 is this one, which the
    /// caller saw rejected.
    Conditional(TokenSha256),
    /// No stored token answers: a new one is issued.
    Forced,
}

impl CallKind {
    /// The kind of `request`, from `replace_if_token_sha256` and `fresh`.
    fn of(request: &ClientCredentialsRequest) -> Self {
        match (request.replace_if_token_sha256, request.fresh) {
            (Some(rejected), _) => Self::Conditional(rejected),
            (None, true) => Self::Forced,
            (None, false) => Self::Plain,
        }
    }

    /// Whether a call of this kind may be answered with `entry`.
    fn served_by(self, entry: &StoredToken) -> bool {
        match self {
            Self::Plain => true,
            Self::Conditional(replace) => entry
                .result
                .access_token
                .as_ref()
                .is_some_and(|token| TokenSha256::of(token.expose_secret()) != replace),
            Self::Forced => false,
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

struct State {
    /// Stored tokens, at most `max_entries`, in least-recently-used order.
    tokens: LruCache<CacheKey, Arc<StoredToken>>,
    /// The running issuance of each key; takes no stored space.
    flights: HashMap<CacheKey, Arc<Flight>>,
    next_seq: u64,
}

/// The wall clock, injectable for tests.
pub type WallClock = Arc<dyn Fn() -> UtcDateTime + Send + Sync>;

struct Inner {
    /// Shared by clones. Even with zero TTL, concurrent issuances need a key.
    mac: Option<HmacSha256>,
    ttl: Duration,
    max_entries: NonZeroUsize,
    wall: WallClock,
    state: Mutex<State>,
}

/// The S2S token cache. Cloning shares it.
#[domain_model]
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

    /// As [`Self::new`], with `wall` as the wall clock.
    pub fn with_clock(ttl: Duration, max_entries: usize, wall: WallClock) -> Self {
        let max_entries = NonZeroUsize::new(max_entries).unwrap_or(NonZeroUsize::MIN);
        // A leaked fingerprint alone must not allow guessing a weak client secret.
        let mut key = Zeroizing::new([0_u8; 32]);
        let mac = rng::fill(&mut key[..])
            .and_then(|()| HmacSha256::new(&key[..]))
            .inspect_err(|_| tracing::error!("cannot initialize the OIDC S2S cache key"))
            .ok();
        Self {
            inner: Arc::new(Inner {
                mac,
                ttl,
                max_entries,
                wall,
                state: Mutex::new(State {
                    tokens: LruCache::sparse(max_entries),
                    flights: HashMap::new(),
                    next_seq: 0,
                }),
            }),
        }
    }

    fn key_for(&self, request: &ClientCredentialsRequest) -> Result<CacheKey, CanonicalError> {
        let secret = self
            .inner
            .mac
            .as_ref()
            .and_then(|mac| {
                mac.sign(request.client_secret.expose_secret().as_bytes())
                    .ok()
            })
            .ok_or_else(|| CanonicalError::internal("cannot key the OIDC S2S request").create())?;
        Ok(CacheKey {
            client_id: request.client_id.clone(),
            scopes: request.scopes.clone(),
            secret,
        })
    }

    /// Answer a call for `request`, issuing through `load` when the call is not
    /// served from the entry.
    ///
    /// # Errors
    ///
    /// Returns `Internal` if fingerprinting fails, or the issuance error.
    pub async fn get<L, F>(
        &self,
        request: &ClientCredentialsRequest,
        load: L,
    ) -> Result<ClientCredentialsOutcome, CanonicalError>
    where
        L: FnOnce() -> F,
        F: Future<Output = Result<Loaded, CanonicalError>> + Send + 'static,
    {
        let key = self.key_for(request)?;
        let kind = CallKind::of(request);
        let flight = {
            // The clocks are read once the lock is held: a wait for it must
            // not hand out a token that expired meanwhile.
            let mut state = self.inner.lock();
            let now = Instant::now();
            let wall = (self.inner.wall)();
            let replaces = match Inner::lookup(&mut state, &key, kind, now, wall) {
                Lookup::Answer(answer) => return Ok(answer),
                Lookup::Miss { replaces } => replaces,
            };
            // Every issuance issues a new token, so any running one serves
            // every kind of caller that got this far.
            if let Some(flight) = state.flights.get(&key) {
                Arc::clone(flight)
            } else {
                let (tx, rx) = watch::channel(None);
                let id = state.next_seq;
                state.next_seq += 1;
                let flight = Arc::new(Flight { id, outcome: rx });
                state.flights.insert(key.clone(), Arc::clone(&flight));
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

/// What a lookup under the lock found.
enum Lookup {
    /// The stored token answers the call.
    Answer(ClientCredentialsOutcome),
    /// The call needs an issuance, which replaces the live entry `replaces`.
    Miss { replaces: Option<u64> },
}

fn expired_before_delivery() -> CanonicalError {
    CanonicalError::service_unavailable()
        .with_detail("the issued token expired before delivery")
        .create()
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic while holding the lock leaves the state consistent: the
        // clocks are read before any update, and each update is a single
        // LRU push, pop or promotion or a single flight insert or removal,
        // with no logging or other caller code in between.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Look up the entry of `key` for a call of `kind`. Drops an expired
    /// entry. Only an answer makes the entry recently used.
    fn lookup(
        state: &mut State,
        key: &CacheKey,
        kind: CallKind,
        now: Instant,
        wall: UtcDateTime,
    ) -> Lookup {
        let Some(entry) = state.tokens.peek(key) else {
            return Lookup::Miss { replaces: None };
        };
        if !entry.is_live(now, wall) {
            state.tokens.pop(key);
            return Lookup::Miss { replaces: None };
        }
        if kind.served_by(entry)
            && let Some(answer) = entry.answer(now, wall)
        {
            state.tokens.promote(key);
            return Lookup::Answer(answer);
        }
        Lookup::Miss {
            replaces: Some(entry.seq),
        }
    }

    /// Store `token` as the entry of `key`, its most recently used. A new key
    /// at capacity evicts the least recently used other entry; returns
    /// whether it did, for the caller to log once the lock is released.
    fn store(state: &mut State, key: &CacheKey, token: Arc<StoredToken>) -> bool {
        // `push` also hands back the entry the token replaces under `key`.
        state
            .tokens
            .push(key.clone(), token)
            .is_some_and(|(displaced_key, _)| displaced_key != *key)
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
        let mut evicted = false;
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
                        evicted = Self::store(&mut state, key, Arc::clone(&token));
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
        if state
            .flights
            .get(key)
            .is_some_and(|current| current.id == flight.id)
        {
            state.flights.remove(key);
        }
        drop(state);
        if evicted {
            // Logged without the lock, so a slow or panicking subscriber
            // neither stalls other callers nor leaves the flight behind. The
            // key is never logged: it carries the client id and a
            // fingerprint of the secret.
            tracing::warn!(
                max_entries = self.max_entries.get(),
                "S2S token cache at capacity, evicting least-recently-used entry"
            );
        }
        outcome
    }

    /// Remove the entry `replaces` if it is still the stored one.
    fn remove_replaced(state: &mut State, key: &CacheKey, replaces: Option<u64>) {
        if replaces.is_some() && state.tokens.peek(key).map(|entry| entry.seq) == replaces {
            state.tokens.pop(key);
        }
    }
}

#[cfg(test)]
#[path = "s2s_cache_tests.rs"]
mod s2s_cache_tests;
