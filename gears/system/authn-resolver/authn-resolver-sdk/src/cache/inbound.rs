//! Inbound `authenticate` cache keyed by token SHA-256 (authn-resolver DESIGN §4.1).
//!
//! Ordinary calls share a load per key, joining a forced load if needed.
//! `fresh` invalidates the entry and joins only a forced load. Older loads
//! can still answer their callers but cannot store results or take new callers.
//!
//! Reuse ends at `expires_at` or after the shorter of `MaxAge` and `max_ttl`
//! from RPC start. Hits return `MaxAge(remaining)`. A live credential can
//! still reach waiters after reuse ends. Expiry at delivery yields
//! `Rejected(expired)`. A nil subject or tenant yields `Internal`.
//!
//! Only explicit `MaxAge` results enter the two independent LRUs. A flood
//! of rejected tokens cannot evict authenticated identities. Errors and
//! `NoStore` answers reach waiters only. Zero `max_ttl` disables sharing too.
//! At `max_in_flight` we refuse new loads locally with `ServiceUnavailable`
//! until a load task exits. Each load, including discovery, is bounded by
//! `acquisition_timeout` even with the cache disabled.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, MutexGuard};

use lru::LruCache;
use tokio::sync::watch;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use toolkit_security::crypto::hash::Sha256;

use super::{
    Clock, Deadline, Now, expired, expiry_at, expiry_since, load_ended, lock_or_reset, overloaded,
    spawn_in_caller_context,
};
use crate::contract::AuthNResolverApi;
use crate::error::{Rejection, RejectionReason};
use crate::models::{AuthenticationOutcome, AuthenticationRequest, CachePolicy, WireSecret};
use crate::options::InboundCacheSettings;
use crate::rest_client::usable_authentication;

/// SHA-256 of a token. Never printed.
type Key = [u8; 32];

type Outcome = Result<AuthenticationOutcome, CanonicalError>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ordinary,
    Forced,
}

/// What a load hands to its callers.
#[derive(Clone)]
struct Delivery {
    outcome: Outcome,
    /// End of reuse for a verdict with `MaxAge` (possibly already past).
    reuse: Option<Deadline>,
    /// The credential's `expires_at` on both clocks, captured at publication.
    expiry: Option<Deadline>,
}

struct Entry {
    /// The id of the load that produced it.
    id: u64,
    outcome: AuthenticationOutcome,
    reuse: Deadline,
    expiry: Option<Deadline>,
}

struct Flight {
    id: u64,
    kind: Kind,
    delivery: watch::Receiver<Option<Delivery>>,
}

/// The running loads of one key; dropped with the last of them.
#[derive(Default)]
struct Loads {
    flights: Vec<Flight>,
    /// The latest forced load: older loads never store and are not joined.
    fence: u64,
}

impl Loads {
    fn joinable(&self, kind: Kind) -> Option<&Flight> {
        self.flights
            .iter()
            .rev()
            .find(|flight| flight.kind == kind && flight.id >= self.fence)
    }
}

struct State {
    /// At most `max_entries`, allocated as it fills.
    entries: LruCache<Key, Entry>,
    rejections: LruCache<Key, Entry>,
    loads: HashMap<Key, Loads>,
    /// The last load id handed out; never reset, so ids stay unique.
    next_id: u64,
    /// Running load tasks.
    running: usize,
    /// Loads up to this id started before the last poison recovery: they
    /// still deliver to their callers but never touch this state.
    recovered_through: u64,
}

impl State {
    fn new(max_entries: NonZeroUsize, max_negative_entries: NonZeroUsize) -> Self {
        Self {
            entries: LruCache::sparse(max_entries),
            rejections: LruCache::sparse(max_negative_entries),
            loads: HashMap::new(),
            next_id: 0,
            running: 0,
            recovered_through: 0,
        }
    }

    fn invalidate(&mut self, key: &Key) {
        self.entries.pop(key);
        self.rejections.pop(key);
    }

    fn lookup(&mut self, key: &Key) -> Option<&Entry> {
        self.entries.get(key).or_else(|| self.rejections.get(key))
    }

    fn superseded(&self, key: &Key, id: u64) -> bool {
        self.loads.get(key).is_some_and(|loads| id < loads.fence)
            || self
                .entries
                .peek(key)
                .or_else(|| self.rejections.peek(key))
                .is_some_and(|entry| entry.id > id)
    }

    /// Keep a key in at most one LRU, including when a forced check
    /// reverses an earlier verdict.
    fn store(&mut self, key: Key, entry: Entry) {
        match entry.outcome {
            AuthenticationOutcome::Authenticated(_) => {
                self.rejections.pop(&key);
                self.entries.put(key, entry);
            }
            AuthenticationOutcome::Rejected(_) => {
                self.entries.pop(&key);
                self.rejections.put(key, entry);
            }
        }
    }

    /// The state after a poison recovery, fencing every load started before.
    fn recovered(&self) -> Self {
        Self {
            next_id: self.next_id,
            recovered_through: self.next_id,
            ..Self::new(self.entries.cap(), self.rejections.cap())
        }
    }
}

struct Shared {
    api: Arc<dyn AuthNResolverApi>,
    settings: InboundCacheSettings,
    clock: Clock,
    state: Mutex<State>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        lock_or_reset(&self.state, |state| *state = state.recovered())
    }

    /// One call to the resolver; an unusable identity is `Internal`.
    async fn call(&self, request: AuthenticationRequest) -> Outcome {
        // A shared load outlives its callers. Bound discovery and HTTP together
        // so an abandoned load cannot hold its slot indefinitely.
        let call = self
            .api
            .authenticate(PlatformSecurityContext::outbound_marker(), request);
        tokio::time::timeout(self.settings.acquisition_timeout, call)
            .await
            .map_err(|_| {
                CanonicalError::service_unavailable()
                    .with_detail("the AuthN client gave up waiting for validation")
                    .create()
            })?
            .and_then(usable_authentication)
    }
}

/// See the module docs.
pub(super) struct InboundCache {
    shared: Arc<Shared>,
}

/// What a call does once the state lock is released.
enum Step {
    Done(Outcome),
    Wait(watch::Receiver<Option<Delivery>>),
    Launch(Launch),
}

/// A load reserved under the lock, spawned after it is released.
struct Launch {
    guard: FlightGuard,
    token: WireSecret,
    delivery: watch::Receiver<Option<Delivery>>,
}

/// Settles a load when its task ends, also by panic: the callers get an
/// error, the load budget is released.
struct FlightGuard {
    shared: Arc<Shared>,
    key: Key,
    kind: Kind,
    id: u64,
    tx: watch::Sender<Option<Delivery>>,
    done: bool,
}

impl FlightGuard {
    fn complete(mut self, started: Now, outcome: Outcome) {
        self.done = true;
        let delivery = settle(&self.shared, self.key, self.id, Some(started), outcome);
        self.tx.send_replace(Some(delivery));
    }
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        if !self.done {
            let delivery = settle(&self.shared, self.key, self.id, None, Err(load_ended()));
            self.tx.send_replace(Some(delivery));
        }
    }
}

impl InboundCache {
    pub(super) fn new(
        api: Arc<dyn AuthNResolverApi>,
        settings: InboundCacheSettings,
        clock: Clock,
    ) -> Self {
        // `validate` keeps it within `1..=100_000`.
        let max_entries = NonZeroUsize::new(settings.max_entries).unwrap_or(NonZeroUsize::MIN);
        let max_negative_entries =
            NonZeroUsize::new(settings.negative.max_entries).unwrap_or(NonZeroUsize::MIN);
        Self {
            shared: Arc::new(Shared {
                api,
                settings,
                clock,
                state: Mutex::new(State::new(max_entries, max_negative_entries)),
            }),
        }
    }

    pub(super) async fn authenticate(&self, req: AuthenticationRequest) -> Outcome {
        let shared = &self.shared;
        if shared.settings.max_ttl.is_zero() {
            let started = shared.clock.now();
            let outcome = shared.call(req).await;
            let now = shared.clock.now();
            let expiry = match &outcome {
                Ok(AuthenticationOutcome::Authenticated(result)) => {
                    expiry_since(result.security_context.expires_at, Some(started), now)
                }
                _ => None,
            };
            return hand_out(outcome, None, expiry, now);
        }
        let key = Sha256::digest(req.bearer_token.expose_secret().as_bytes());
        let kind = if req.fresh {
            Kind::Forced
        } else {
            Kind::Ordinary
        };
        let mut delivery = match self.step(key, kind, req.bearer_token) {
            Step::Done(outcome) => return outcome,
            Step::Wait(delivery) => delivery,
            Step::Launch(launch) => {
                let Launch {
                    guard,
                    token,
                    delivery,
                } = launch;
                spawn_in_caller_context(load(guard, token));
                delivery
            }
        };
        let Ok(ready) = delivery.wait_for(Option::is_some).await else {
            return Err(load_ended());
        };
        let Some(Delivery {
            outcome,
            reuse,
            expiry,
        }) = ready.clone()
        else {
            return Err(load_ended());
        };
        drop(ready);
        hand_out(outcome, reuse, expiry, shared.clock.now())
    }

    fn step(&self, key: Key, kind: Kind, token: WireSecret) -> Step {
        let shared = &self.shared;
        let mut state = shared.lock();
        let now = shared.clock.now();
        match kind {
            Kind::Ordinary => {
                if let Some(entry) = state.lookup(&key) {
                    if entry.reuse.is_live(now) {
                        return Step::Done(hand_out(
                            Ok(entry.outcome.clone()),
                            Some(entry.reuse),
                            entry.expiry,
                            now,
                        ));
                    }
                    state.invalidate(&key);
                }
                let joined = state.loads.get(&key).and_then(|loads| {
                    loads
                        .joinable(Kind::Ordinary)
                        .or_else(|| loads.joinable(Kind::Forced))
                });
                if let Some(flight) = joined {
                    return Step::Wait(flight.delivery.clone());
                }
            }
            Kind::Forced => {
                state.invalidate(&key);
                let joined = state
                    .loads
                    .get(&key)
                    .and_then(|loads| loads.joinable(Kind::Forced));
                if let Some(flight) = joined {
                    return Step::Wait(flight.delivery.clone());
                }
            }
        }
        if state.running >= shared.settings.max_in_flight {
            return Step::Done(Err(overloaded()));
        }
        state.next_id += 1;
        let id = state.next_id;
        state.running += 1;
        let (tx, delivery) = watch::channel(None);
        let loads = state.loads.entry(key).or_default();
        if kind == Kind::Forced {
            loads.fence = id;
        }
        loads.flights.push(Flight {
            id,
            kind,
            delivery: delivery.clone(),
        });
        Step::Launch(Launch {
            guard: FlightGuard {
                shared: Arc::clone(shared),
                key,
                kind,
                id,
                tx,
                done: false,
            },
            token,
            delivery,
        })
    }
}

/// Run one load and settle it.
async fn load(guard: FlightGuard, token: WireSecret) {
    let shared = Arc::clone(&guard.shared);
    let started = shared.clock.now();
    let request = AuthenticationRequest::new(token).with_fresh(guard.kind == Kind::Forced);
    let outcome = shared.call(request).await;
    guard.complete(started, outcome);
}

/// Record a finished load: store a reusable verdict if no newer load
/// superseded it (evicting the least recently used entry at capacity),
/// release the flight and the load budget.
fn settle(shared: &Shared, key: Key, id: u64, started: Option<Now>, outcome: Outcome) -> Delivery {
    let (policy, expires_at, ceiling) = match &outcome {
        Ok(AuthenticationOutcome::Authenticated(result)) => (
            result.cache,
            result.security_context.expires_at,
            shared.settings.max_ttl,
        ),
        Ok(AuthenticationOutcome::Rejected(rejection)) => (
            rejection.cache,
            None,
            shared
                .settings
                .max_ttl
                .min(shared.settings.negative.max_ttl),
        ),
        Err(_) => (CachePolicy::NoStore, None, shared.settings.max_ttl),
    };
    let mut state = shared.lock();
    let now = shared.clock.now();
    let expiry = expiry_since(expires_at, started, now);
    // A superseded load can answer its original callers, but cannot
    // authorize them to reuse the stale verdict in another layer.
    if id <= state.recovered_through {
        return Delivery {
            outcome,
            reuse: None,
            expiry,
        };
    }
    let reuse = match (policy, started) {
        (CachePolicy::MaxAge(age), Some(started)) if !state.superseded(&key, id) => {
            let budget = Deadline::after(started, age.min(ceiling));
            Some(expiry.map_or(budget, |end| budget.min(end)))
        }
        _ => None,
    };
    if let (Ok(outcome), Some(reuse)) = (&outcome, reuse)
        && reuse.is_live(now)
        && !expired(expiry, now)
    {
        state.store(
            key,
            Entry {
                id,
                outcome: outcome.clone(),
                reuse,
                expiry,
            },
        );
    }
    if let Some(loads) = state.loads.get_mut(&key) {
        loads.flights.retain(|flight| flight.id != id);
        if loads.flights.is_empty() {
            state.loads.remove(&key);
        }
    }
    state.running = state.running.saturating_sub(1);
    Delivery {
        outcome,
        reuse,
        expiry,
    }
}

/// The answer one caller gets: a success past its expiry (on either clock)
/// is `Rejected(expired)`; otherwise the remaining reuse budget as its policy.
fn hand_out(
    outcome: Outcome,
    reuse: Option<Deadline>,
    expiry: Option<Deadline>,
    now: Now,
) -> Outcome {
    let mut verdict = outcome?;
    let policy = match &mut verdict {
        AuthenticationOutcome::Authenticated(result) => {
            let expiry = expiry.or_else(|| expiry_at(result.security_context.expires_at, now));
            if expired(expiry, now) {
                return Ok(AuthenticationOutcome::Rejected(Rejection::new(
                    RejectionReason::Expired,
                )));
            }
            &mut result.cache
        }
        AuthenticationOutcome::Rejected(rejection) => &mut rejection.cache,
    };
    // A bypass or time spent in transit can consume the whole budget.
    *policy = match reuse {
        Some(reuse) if reuse.is_live(now) => CachePolicy::MaxAge(reuse.remaining(now)),
        _ => CachePolicy::NoStore,
    };
    Ok(verdict)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "inbound_tests.rs"]
mod inbound_tests;
