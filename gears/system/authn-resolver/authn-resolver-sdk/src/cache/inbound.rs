//! The inbound (`authenticate`) cache (authn-resolver DESIGN §4.1).
//!
//! - **Key:** SHA-256 of the token.
//! - **Reuse:** until the earliest of the plugin's `MaxAge` and `max_ttl`, both
//!   counted from the start of the RPC, and the credential's `expires_at`.
//!   `NoStore` (or `max_ttl = 0`) is never stored. A hit answers
//!   `MaxAge(remaining)`.
//! - **Delivery check:** a success past its `expires_at` when handed out (from
//!   the cache or a shared load) is `Rejected(expired)`. A live result whose
//!   reuse budget ran out in transit still reaches that load's callers.
//! - **Single flight** per key and kind. An ordinary call joins an ordinary
//!   load, else a forced one; a forced call (`fresh`) closes the entry and joins
//!   only a forced load. A load started before the latest forced one never
//!   stores its (older) result, and no new caller joins it.
//! - **Identity:** a success with a nil subject or tenant is `Internal`, never
//!   stored or delivered as a success.
//! - **Limits:** `max_entries` bounds stored entries only (when full, a result
//!   is delivered without being stored); `max_in_flight` bounds running loads,
//!   counted until their task ends. Only an exhausted load budget refuses a
//!   call (`ServiceUnavailable`), without reaching the resolver.
//! - Rejections and errors are shared with the joined callers and not cached.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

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
    /// End of reuse for a success with `MaxAge` (possibly already past).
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

#[derive(Default)]
struct State {
    entries: HashMap<Key, Entry>,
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
    /// The state after a poison recovery, fencing every load started before.
    fn recovered(&self) -> Self {
        Self {
            next_id: self.next_id,
            recovered_through: self.next_id,
            ..Self::default()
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
        self.api
            .authenticate(PlatformSecurityContext::outbound_marker(), request)
            .await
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
        Self {
            shared: Arc::new(Shared {
                api,
                settings,
                clock,
                state: Mutex::new(State::default()),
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
                if let Some(entry) = state.entries.get(&key) {
                    if entry.reuse.is_live(now) {
                        return Step::Done(hand_out(
                            Ok(entry.outcome.clone()),
                            Some(entry.reuse),
                            entry.expiry,
                            now,
                        ));
                    }
                    state.entries.remove(&key);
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
                state.entries.remove(&key);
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

/// Record a finished load: store a reusable success if no newer load
/// superseded it and there is room, release the flight and the load budget.
fn settle(shared: &Shared, key: Key, id: u64, started: Option<Now>, outcome: Outcome) -> Delivery {
    let reuse = match (&outcome, started) {
        (Ok(AuthenticationOutcome::Authenticated(result)), Some(started)) => match result.cache {
            CachePolicy::MaxAge(max_age) => {
                let budget = Deadline::after(started, max_age.min(shared.settings.max_ttl));
                Some(match result.security_context.expires_at {
                    Some(expires_at) => budget.min(Deadline::at_wall(expires_at, started)),
                    None => budget,
                })
            }
            _ => None,
        },
        _ => None,
    };

    let mut state = shared.lock();
    let now = shared.clock.now();
    let expiry = match &outcome {
        Ok(AuthenticationOutcome::Authenticated(result)) => {
            expiry_since(result.security_context.expires_at, started, now)
        }
        _ => None,
    };
    if id <= state.recovered_through {
        return Delivery {
            outcome,
            reuse,
            expiry,
        };
    }
    let fenced = state.loads.get(&key).is_some_and(|loads| id < loads.fence);
    if let (Ok(outcome @ AuthenticationOutcome::Authenticated(_)), Some(reuse)) = (&outcome, reuse)
    {
        let newer = state.entries.get(&key).is_some_and(|entry| entry.id > id);
        if reuse.is_live(now)
            && !expired(expiry, now)
            && !fenced
            && !newer
            && has_room(&mut state, key, shared, now)
        {
            state.entries.insert(
                key,
                Entry {
                    id,
                    outcome: outcome.clone(),
                    reuse,
                    expiry,
                },
            );
        }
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

/// Whether `key` can be stored: it already has an entry, or there is a free
/// slot after dropping expired entries.
fn has_room(state: &mut State, key: Key, shared: &Shared, now: Now) -> bool {
    if state.entries.contains_key(&key) || state.entries.len() < shared.settings.max_entries {
        return true;
    }
    state.entries.retain(|_, entry| entry.reuse.is_live(now));
    state.entries.len() < shared.settings.max_entries
}

/// The answer one caller gets: a success past its expiry (on either clock)
/// is `Rejected(expired)`; otherwise the remaining reuse budget as its policy.
fn hand_out(
    outcome: Outcome,
    reuse: Option<Deadline>,
    expiry: Option<Deadline>,
    now: Now,
) -> Outcome {
    match outcome {
        Ok(AuthenticationOutcome::Authenticated(mut result)) => {
            let expiry = expiry.or_else(|| expiry_at(result.security_context.expires_at, now));
            if expired(expiry, now) {
                return Ok(AuthenticationOutcome::Rejected(Rejection::new(
                    RejectionReason::Expired,
                )));
            }
            // No live reuse budget (bypass, or ran out in transit): `NoStore`.
            result.cache = match reuse {
                Some(reuse) if reuse.is_live(now) => CachePolicy::MaxAge(reuse.remaining(now)),
                _ => CachePolicy::NoStore,
            };
            Ok(AuthenticationOutcome::Authenticated(result))
        }
        other => other,
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "inbound_tests.rs"]
mod inbound_tests;
