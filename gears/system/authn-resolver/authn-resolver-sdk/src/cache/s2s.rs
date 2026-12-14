//! S2S cache for `exchange_client_credentials` (authn-resolver DESIGN §4.1).
//!
//! Key by `(client_id, HMAC-SHA-256(k, client_secret), scopes)`. A random
//! per-cache `k` protects weak secrets against guessing. Never log the key.
//! Reuse ends at the earlier of `min(MaxAge, max_ttl)` from RPC start and
//! `expires_at - safety_margin` when expiry is known.
//!
//! - **Ordinary** misses wait for an in-flight conditional replacement
//!   and recheck the cache before starting a plain load.
//! - **Background** refresh starts on the first eligible hit past a jittered
//!   70–80% of the stored lifetime. Send the digest with `fresh = false`
//!   and keep serving the token. Apply the result (`NoStore` removes the entry).
//!   If the token is unchanged or reuse did not extend, delay only the next
//!   background refresh by at least `min_backoff`.
//! - **Forced** calls (`fresh`) join only forced loads.
//! - **Conditional** calls (`replace_if_token_sha256`) accept a different
//!   reusable token from the cache or a forced or plain load. Otherwise
//!   they request replacement by digest.
//!
//! Forced and conditional loads set the entry aside. Each key keeps one
//! generation floor: the latest forced or conditional load, or the latest
//! settled load. Older loads cannot update the entry or accept new callers. An outage (`ServiceUnavailable` or
//! `DeadlineExceeded`) keeps a live entry or restores it. So does any error
//! of a background refresh: it says nothing against the token in hand. A
//! rejection and every other failure drop it.
//!
//! During jittered exponential backoff (`min_backoff` to `max_backoff`), only
//! ordinary calls can use a live entry. All others get the last rejection
//! or `ServiceUnavailable` with `retry_after`. No call reaches the resolver.
//!
//! `max_entries` covers entries, loads, pending deliveries and backoff records.
//! At capacity, defer refreshes or reclaim this key's set-aside entry before
//! refusing a new load with `ServiceUnavailable`. Check expiry on both clocks
//! at delivery and count expiry as a failure once per generation.
//!
//! Zero `max_ttl` bypasses caching and forces `fresh` for conditional calls.
//! HMAC failure or a nil subject or tenant yields `Internal`. Loads exceeding
//! `acquisition_timeout` yield `ServiceUnavailable`.
//!
//! # Why not one async mutex per key
//!
//! A per-key `tokio::sync::Mutex<Slot>` held across the exchange would give
//! single flight for free, but it gets these cases wrong:
//!
//! - **Hits behind a refresh.** A background refresh holding the lock blocks
//!   every ordinary hit for the length of an `IdP` round trip, though the token
//!   in hand is valid. Releasing the lock while the exchange runs brings back
//!   the coordination this module does (flights, the generation floor).
//! - **A forced call overtaking a refresh.** A caller asks for a new token with
//!   `fresh` (no digest) while a background refresh is in flight. Serialized,
//!   the forced call waits for a load it supersedes; and when the older load
//!   completes last it must not overwrite the newer result. Here the forced
//!   load raises the generation floor above the older one
//!   (`a_forced_call_during_a_background_load_wins_over_its_late_completion`,
//!   `a_late_older_success_after_a_newer_rejection_is_fenced`). A 401 recovery
//!   sends a digest instead, and may join the refresh to compare its token.
//! - **Parked waiters.** Callers joined to a load must all get its outcome,
//!   including a `NoStore` success that is never stored, so they cannot reread
//!   it from the slot; and a conditional caller must recheck instead of taking
//!   a plain load's old token
//!   (`a_conditional_caller_joins_a_plain_load_and_issues_when_it_returns_the_rejected_token`).
//! - **Cancellation.** A lock owned by the calling future dies with it: a
//!   cancelled initiator would cancel the exchange for every waiter. Each load
//!   runs in its own task instead.
//! - **Late failures.** A delivery can expire after publication and still be
//!   counted once as a failure; pending deliveries hold capacity until taken
//!   (`an_expired_delivery_backs_off_only_its_own_generation`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::watch;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use toolkit_security::crypto::mac::HmacSha256;

use super::{
    Clock, Deadline, Now, expired, expiry_at, expiry_since, load_ended, lock_or_reset,
    spawn_in_caller_context,
};
use crate::contract::AuthNResolverApi;
use crate::error::Rejection;
use crate::models::{
    CachePolicy, ClientCredentialsOutcome, ClientCredentialsRequest, ClientCredentialsResult,
    TokenSha256,
};
use crate::options::S2sCacheSettings;
use crate::rest_client::usable_issuance;
use crate::scopes::ScopeSet;

type Outcome = Result<ClientCredentialsOutcome, CanonicalError>;

/// SHA-256 of an access token, for comparisons only. Never printed.
type TokenDigest = TokenSha256;

/// Bound on the steps of one call (joins that end in a recheck).
const MAX_ROUNDS: usize = 4;

/// See the module docs. Never printed: no `Debug`.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    client_id: String,
    secret: [u8; 32],
    scopes: Option<ScopeSet>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ordinary,
    Background,
    Forced,
    Conditional(TokenDigest),
}

impl Kind {
    const fn is_plain(self) -> bool {
        matches!(self, Self::Ordinary | Self::Background)
    }

    const fn is_conditional(self) -> bool {
        matches!(self, Self::Conditional(_))
    }
}

#[derive(Clone)]
struct Delivery {
    /// The load that produced it.
    id: u64,
    outcome: Outcome,
    reuse: Option<Deadline>,
    /// The credential's `expires_at` on both clocks, captured at publication.
    expiry: Option<Deadline>,
}

struct Entry {
    /// The load that produced it.
    id: u64,
    result: ClientCredentialsResult,
    token: Option<TokenDigest>,
    reuse: Deadline,
    expiry: Option<Deadline>,
    /// The jittered background refresh point.
    refresh_at: Deadline,
    /// After a background load without progress: no background attempt before
    /// this monotonic instant (a wall-clock jump cannot shorten it).
    not_before: Option<tokio::time::Instant>,
}

#[derive(Clone)]
enum Last {
    Rejected(Rejection),
    /// `ServiceUnavailable` or `DeadlineExceeded`, or any error of a
    /// background refresh: a live entry may still serve.
    Unavailable,
    /// Any other error: nothing is served until the window ends.
    Failed,
}

struct Backoff {
    /// The end of the window, on the monotonic clock only: a wall-clock jump
    /// cannot end it early.
    retry_at: tokio::time::Instant,
    last: Last,
}

struct Flight {
    id: u64,
    kind: Kind,
    delivery: watch::Receiver<Option<Delivery>>,
    /// Held by each of its waiters until it has taken its delivery.
    ticket: Arc<()>,
}

impl Flight {
    fn waiter(&self) -> Waiter {
        Waiter {
            delivery: self.delivery.clone(),
            _ticket: Arc::clone(&self.ticket),
        }
    }
}

/// A caller's handle on a load: its delivery, and its ticket.
struct Waiter {
    delivery: watch::Receiver<Option<Delivery>>,
    _ticket: Arc<()>,
}

/// Keep the key and its capacity unit until waiters take delivery.
/// An expired delivery can then use that unit for backoff.
struct Pending {
    id: u64,
    ticket: Arc<()>,
}

impl Pending {
    fn outstanding(&self) -> bool {
        Arc::strong_count(&self.ticket) > 1
    }
}

#[derive(Default)]
struct Slot {
    entry: Option<Entry>,
    /// The entry a forced or conditional load took out of service.
    set_aside: Option<Entry>,
    backoff: Option<Backoff>,
    /// Every running load, superseded ones included.
    flights: Vec<Flight>,
    /// Settled loads with waiters yet to take a delivery that can expire.
    pending: Vec<Pending>,
    /// Consecutive failed loads, for the backoff length.
    failures: u32,
    /// The generation floor: the latest forced or conditional load launched,
    /// or the latest load that settled this key, whichever is newer. Older
    /// loads are stale: they neither update the slot nor take new callers.
    floor: u64,
    /// The load whose expired delivery was already counted as a failure.
    failed_delivery: u64,
}

impl Slot {
    fn live_entry(&self, now: Now) -> Option<&Entry> {
        self.entry
            .as_ref()
            .filter(|entry| entry.reuse.is_live(now) && !expired(entry.expiry, now))
    }

    fn in_backoff(&self, now: Now) -> Option<&Backoff> {
        self.backoff
            .as_ref()
            .filter(|backoff| now.monotonic < backoff.retry_at)
    }

    /// The newest running load a new caller may join: never one below the
    /// generation floor.
    fn joinable(&self, matches: impl Fn(Kind) -> bool) -> Option<&Flight> {
        self.flights
            .iter()
            .rev()
            .find(|flight| flight.id >= self.floor && matches(flight.kind))
    }

    /// Count entries (including set-aside), loads, backoffs and pending
    /// deliveries. A delivery shares a unit with its own stored entry.
    fn units(&self, now: Now) -> usize {
        let entry = self.live_entry(now).map(|entry| entry.id);
        let set_aside = self
            .set_aside
            .as_ref()
            .is_some_and(|entry| entry.reuse.is_live(now) && !expired(entry.expiry, now));
        let pending = self
            .pending
            .iter()
            .filter(|pending| pending.outstanding() && Some(pending.id) != entry)
            .count();
        usize::from(entry.is_some())
            + usize::from(set_aside)
            + self.flights.len()
            + pending
            + usize::from(self.in_backoff(now).is_some())
    }

    /// Retire expired entries and elapsed backoffs permanently so a clock
    /// rollback cannot revive them.
    fn retire_ended(&mut self, now: Now) {
        let ended = |entry: &Entry| !entry.reuse.is_live(now) || expired(entry.expiry, now);
        if self.entry.as_ref().is_some_and(ended) {
            self.entry = None;
        }
        if self.set_aside.as_ref().is_some_and(ended) {
            self.set_aside = None;
        }
        if self.in_backoff(now).is_none() {
            self.backoff = None;
        }
    }

    /// Take the entry out of service for a forced or conditional load.
    fn set_entry_aside(&mut self) {
        if let Some(entry) = self.entry.take() {
            self.set_aside = Some(entry);
        }
    }

    /// Nothing left that the cache must remember.
    fn is_idle(&self, now: Now) -> bool {
        self.units(now) == 0
    }
}

#[derive(Default)]
struct State {
    slots: HashMap<Key, Slot>,
    /// The last load id handed out; never reset, so ids stay unique.
    next_id: u64,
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
    settings: S2sCacheSettings,
    clock: Clock,
    state: Mutex<State>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        lock_or_reset(&self.state, |state| *state = state.recovered())
    }
}

/// See the module docs.
pub(super) struct S2sCache {
    shared: Arc<Shared>,
    /// `None` when the cache is off (`max_ttl = 0`, nothing is keyed) or the
    /// platform cannot key HMAC (then every cached call fails as `Internal`).
    mac: Option<HmacSha256>,
}

/// What a call does once the state lock is released.
enum Step {
    Done(Outcome),
    /// A hit that also starts the background refresh.
    Refresh(Outcome, Launch),
    Wait(Waiter, Recheck),
    Launch(Launch),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Recheck {
    /// The outcome is the answer.
    No,
    /// A plain load: only an eligible replacement is an answer.
    Compare,
    /// A load whose outcome is not this call's answer (another conditional
    /// load; for an ordinary call, a conditional one): step again.
    Step,
}

struct Launch {
    guard: FlightGuard,
    request: ClientCredentialsRequest,
    waiter: Waiter,
}

struct FlightGuard {
    shared: Arc<Shared>,
    key: Key,
    id: u64,
    tx: watch::Sender<Option<Delivery>>,
    done: bool,
}

impl FlightGuard {
    fn complete(mut self, started: Now, outcome: Outcome) {
        self.done = true;
        let delivery = settle(&self.shared, &self.key, self.id, Some(started), outcome);
        self.tx.send_replace(Some(delivery));
    }
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        if !self.done {
            let delivery = settle(&self.shared, &self.key, self.id, None, Err(load_ended()));
            self.tx.send_replace(Some(delivery));
        }
    }
}

impl S2sCache {
    pub(super) fn new(
        api: Arc<dyn AuthNResolverApi>,
        settings: S2sCacheSettings,
        clock: Clock,
    ) -> Self {
        let mac = if settings.max_ttl.is_zero() {
            None
        } else {
            let mut key = [0_u8; 32];
            toolkit_security::crypto::rng::fill(&mut key)
                .and_then(|()| HmacSha256::new(&key))
                .inspect_err(|_| {
                    tracing::error!(
                        "the AuthN client cannot key its S2S cache; S2S calls will fail"
                    );
                })
                .ok()
        };
        Self {
            shared: Arc::new(Shared {
                api,
                settings,
                clock,
                state: Mutex::new(State::default()),
            }),
            mac,
        }
    }

    pub(super) async fn exchange(&self, mut req: ClientCredentialsRequest) -> Outcome {
        let shared = &self.shared;
        if shared.settings.max_ttl.is_zero() {
            // A conditional acquisition is always a fresh one.
            req.fresh |= req.replace_if_token_sha256.is_some();
            let started = shared.clock.now();
            let outcome = bounded(shared, req).await;
            let now = shared.clock.now();
            let expiry = match &outcome {
                Ok(ClientCredentialsOutcome::Issued(result)) => {
                    expiry_since(result.security_context.expires_at, Some(started), now)
                }
                _ => None,
            };
            if delivered_expired(&outcome, expiry, now) {
                return Err(expired_token());
            }
            return hand_out(outcome, None, now);
        }
        let secret = self
            .mac
            .as_ref()
            .and_then(|mac| mac.sign(req.client_secret.expose_secret().as_bytes()).ok());
        // Not an outage: the key never appears, so a retry cannot succeed.
        let Some(secret) = secret else {
            return Err(
                CanonicalError::internal("the AuthN client cannot key the S2S request").create(),
            );
        };
        let key = Key {
            client_id: req.client_id.clone(),
            secret,
            scopes: req.scopes.clone(),
        };
        let kind = match req.replace_if_token_sha256 {
            Some(rejected) => Kind::Conditional(rejected),
            None if req.fresh => Kind::Forced,
            None => Kind::Ordinary,
        };
        let mut must_issue = false;
        for _ in 0..MAX_ROUNDS {
            let (mut delivery, recheck) = match self.step(&key, kind, &req, must_issue) {
                Step::Done(outcome) => return outcome,
                Step::Refresh(outcome, launch) => {
                    spawn_in_caller_context(load(launch.guard, launch.request));
                    return outcome;
                }
                Step::Wait(waiter, recheck) => (waiter, recheck),
                Step::Launch(launch) => {
                    let Launch {
                        guard,
                        request,
                        waiter,
                    } = launch;
                    spawn_in_caller_context(load(guard, request));
                    (waiter, Recheck::No)
                }
            };
            // The ticket is held until this round ends, past `fail_delivery`.
            let Ok(ready) = delivery.delivery.wait_for(Option::is_some).await else {
                return Err(load_ended());
            };
            if recheck == Recheck::Step {
                // Only the signal that the load settled: its outcome is not
                // this call's answer, so it is neither taken nor checked.
                drop(ready);
                continue;
            }
            let Some(Delivery {
                id,
                outcome,
                reuse,
                expiry,
            }) = ready.clone()
            else {
                return Err(load_ended());
            };
            drop(ready);
            let now = shared.clock.now();
            if delivered_expired(&outcome, expiry, now) {
                self.fail_delivery(&key, id);
                return Err(expired_token());
            }
            match recheck {
                Recheck::No => return hand_out(outcome, reuse, now),
                // Stepped again above, before the delivery was taken.
                Recheck::Step => {}
                Recheck::Compare => {
                    let (Kind::Conditional(rejected), Ok(ClientCredentialsOutcome::Issued(result))) =
                        (kind, &outcome)
                    else {
                        return hand_out(outcome, reuse, now);
                    };
                    let replacement = digest_of(result).is_some_and(|token| token != rejected)
                        && reuse.is_some_and(|reuse| reuse.is_live(now));
                    if replacement {
                        return hand_out(outcome, reuse, now);
                    }
                    must_issue = true;
                }
            }
        }
        Err(CanonicalError::service_unavailable()
            .with_detail("the AuthN client could not settle the S2S request")
            .create())
    }

    fn step(
        &self,
        key: &Key,
        kind: Kind,
        req: &ClientCredentialsRequest,
        must_issue: bool,
    ) -> Step {
        let shared = &self.shared;
        let mut state = shared.lock();
        let now = shared.clock.now();
        let max_entries = shared.settings.max_entries;
        forget_idle(&mut state, key, max_entries, now);
        let slot = state.slots.entry(key.clone()).or_default();
        // An end observed now is final for every decision below.
        slot.retire_ended(now);

        match kind {
            Kind::Ordinary | Kind::Background => {
                // A live entry inside a backoff window implies an outage or a
                // failed background refresh: every other failure drops it.
                if let Some(entry) = slot.live_entry(now) {
                    let hit = hit(entry, now);
                    // At most one refresh: a running load is joinable until
                    // it settles or a newer load supersedes it.
                    let refresh = slot.in_backoff(now).is_none()
                        && !entry.refresh_at.is_live(now)
                        && entry.not_before.is_none_or(|at| now.monotonic >= at)
                        && slot.joinable(|_| true).is_none();
                    // A refresh that does not fit waits: the entry still serves.
                    if !refresh || used_units(&mut state, now) >= max_entries {
                        return Step::Done(hit);
                    }
                    let launch = launch(&mut state, shared, key, Kind::Background, req);
                    return Step::Refresh(hit, launch);
                }
                if let Some(backoff) = slot.in_backoff(now) {
                    return Step::Done(last_outcome(backoff, now));
                }
                if let Some(flight) = slot.joinable(|kind| !kind.is_conditional()) {
                    return Step::Wait(flight.waiter(), Recheck::No);
                }
                // Wait and recheck. A newer plain load could fetch the old token
                // and overwrite the replacement.
                if let Some(flight) = slot.joinable(Kind::is_conditional) {
                    return Step::Wait(flight.waiter(), Recheck::Step);
                }
            }
            Kind::Forced => {
                if let Some(backoff) = slot.in_backoff(now) {
                    return Step::Done(last_outcome(backoff, now));
                }
                slot.set_entry_aside();
                if let Some(flight) = slot.joinable(|kind| kind == Kind::Forced) {
                    return Step::Wait(flight.waiter(), Recheck::No);
                }
            }
            Kind::Conditional(rejected) => {
                if let Some(backoff) = slot.in_backoff(now) {
                    return Step::Done(last_outcome(backoff, now));
                }
                if let Some(entry) = slot
                    .live_entry(now)
                    .filter(|entry| entry.token.is_some_and(|token| token != rejected))
                {
                    return Step::Done(hit(entry, now));
                }
                if let Some(flight) = slot.joinable(|kind| kind == Kind::Conditional(rejected)) {
                    return Step::Wait(flight.waiter(), Recheck::No);
                }
                if !must_issue {
                    let plain = slot
                        .joinable(|kind| kind == Kind::Forced)
                        .or_else(|| slot.joinable(Kind::is_plain));
                    if let Some(flight) = plain {
                        return Step::Wait(flight.waiter(), Recheck::Compare);
                    }
                }
                if let Some(flight) = slot.joinable(Kind::is_conditional) {
                    return Step::Wait(flight.waiter(), Recheck::Step);
                }
                slot.set_entry_aside();
            }
        }
        // Every new load is one more unit; joining a load is free. At capacity
        // this key's set-aside entry (live after the sweep) gives its unit up.
        // An exact count: setting an entry aside can briefly exceed the cap
        // (its parked delivery no longer shares its unit).
        let mut used = used_units(&mut state, now);
        if used >= max_entries
            && let Some(slot) = state.slots.get_mut(key)
            && slot.set_aside.take().is_some()
        {
            used -= 1;
        }
        if used >= max_entries {
            return Step::Done(Err(CanonicalError::service_unavailable()
                .with_detail("the AuthN client is at its S2S capacity")
                .create()));
        }
        Step::Launch(launch(&mut state, shared, key, kind, req))
    }

    /// Count expired delivery once for the latest settled load. The waiter's
    /// ticket reserves the key and the unit needed for backoff.
    fn fail_delivery(&self, key: &Key, id: u64) {
        let shared = &self.shared;
        let mut state = shared.lock();
        let now = shared.clock.now();
        if id <= state.recovered_through {
            return;
        }
        let Some(slot) = state.slots.get_mut(key) else {
            return;
        };
        // A delivery implies its load settled: it is at the floor only with no
        // newer settlement and no newer forced or conditional launch since
        // (ordinary and background launches do not advance the floor).
        if slot.floor != id || slot.failed_delivery == id {
            return;
        }
        slot.failed_delivery = id;
        slot.pending.retain(|pending| pending.id != id);
        if slot.entry.as_ref().is_some_and(|entry| entry.id == id) {
            slot.entry = None;
        }
        // The pending unit just freed makes room; the check keeps the hard cap.
        if used_units(&mut state, now) >= shared.settings.max_entries {
            return;
        }
        if let Some(slot) = state.slots.get_mut(key) {
            back_off(slot, Last::Unavailable, shared, now);
        }
    }
}

/// Reserve a load of `kind` for `key` (whose slot exists).
fn launch(
    state: &mut State,
    shared: &Arc<Shared>,
    key: &Key,
    kind: Kind,
    req: &ClientCredentialsRequest,
) -> Launch {
    state.next_id += 1;
    let id = state.next_id;
    let (tx, delivery) = watch::channel(None);
    let flight = Flight {
        id,
        kind,
        delivery,
        ticket: Arc::new(()),
    };
    let waiter = flight.waiter();
    if let Some(slot) = state.slots.get_mut(key) {
        if matches!(kind, Kind::Forced | Kind::Conditional(_)) {
            slot.floor = id;
        }
        slot.flights.push(flight);
    }
    let mut request =
        ClientCredentialsRequest::new(req.client_id.clone(), req.client_secret.clone())
            .with_scopes(req.scopes.clone())
            .with_fresh(matches!(kind, Kind::Forced | Kind::Conditional(_)));
    request.replace_if_token_sha256 = match kind {
        Kind::Conditional(rejected) => Some(rejected),
        // Replace the token the entry holds: a plugin that already holds a
        // newer one returns it, otherwise one replacement is issued.
        Kind::Background => state
            .slots
            .get(key)
            .and_then(|slot| slot.entry.as_ref())
            .and_then(|entry| entry.token),
        Kind::Ordinary | Kind::Forced => None,
    };
    Launch {
        guard: FlightGuard {
            shared: Arc::clone(shared),
            key: key.clone(),
            id,
            tx,
            done: false,
        },
        request,
        waiter,
    }
}

/// The units in use, in one sweep that retires expired state first so freed
/// units stay free.
fn used_units(state: &mut State, now: Now) -> usize {
    state
        .slots
        .values_mut()
        .map(|slot| {
            slot.retire_ended(now);
            slot.units(now)
        })
        .sum()
}

/// Keep idle keys' failure history and generation until the map exceeds
/// the budget. Always retain `key`.
fn forget_idle(state: &mut State, key: &Key, max_entries: usize, now: Now) {
    if state.slots.len() > max_entries {
        state
            .slots
            .retain(|other, slot| other == key || !slot.is_idle(now));
    }
}

/// One call to the resolver, bounded by `acquisition_timeout`; an unusable
/// identity is `Internal`.
async fn bounded(shared: &Shared, request: ClientCredentialsRequest) -> Outcome {
    let call = shared
        .api
        .exchange_client_credentials(PlatformSecurityContext::outbound_marker(), request);
    tokio::time::timeout(shared.settings.acquisition_timeout, call)
        .await
        .unwrap_or_else(|_| {
            Err(CanonicalError::service_unavailable()
                .with_detail("the AuthN client gave up waiting for an S2S token")
                .create())
        })
        .and_then(usable_issuance)
}

async fn load(guard: FlightGuard, request: ClientCredentialsRequest) {
    let shared = Arc::clone(&guard.shared);
    let started = shared.clock.now();
    let outcome = bounded(&shared, request).await;
    guard.complete(started, outcome);
}

/// A failed background refresh, logged once the state lock is released.
struct RefreshFailed {
    category: &'static str,
    /// Superseded by a newer load: it changed nothing.
    superseded: bool,
    /// Whether the live entry still serves.
    retained: bool,
}

impl RefreshFailed {
    /// For a background load whose outcome is an error or a rejection.
    fn of(kind: Option<Kind>, outcome: &Outcome) -> Option<Self> {
        if kind != Some(Kind::Background) {
            return None;
        }
        let category = match outcome {
            Ok(ClientCredentialsOutcome::Issued(_)) => return None,
            Ok(_) => "Rejected",
            Err(err) => err.title(),
        };
        Some(Self {
            category,
            superseded: false,
            retained: false,
        })
    }

    /// Nobody may wait on a background load: its failure is logged here.
    /// The category only, never the error text, the key or a digest.
    fn log(&self) {
        tracing::warn!(
            category = self.category,
            superseded = self.superseded,
            retained = self.retained,
            "the AuthN client's S2S background refresh failed"
        );
    }
}

/// Record a finished load and release it.
fn settle(shared: &Shared, key: &Key, id: u64, started: Option<Now>, outcome: Outcome) -> Delivery {
    let (delivery, failed) = record(shared, key, id, started, outcome);
    if let Some(failed) = failed {
        failed.log();
    }
    delivery
}

/// [`settle`] under the state lock.
fn record(
    shared: &Shared,
    key: &Key,
    id: u64,
    started: Option<Now>,
    outcome: Outcome,
) -> (Delivery, Option<RefreshFailed>) {
    let settings = &shared.settings;
    let mut state = shared.lock();
    let now = shared.clock.now();
    let expiry = match &outcome {
        Ok(ClientCredentialsOutcome::Issued(result)) => {
            expiry_since(result.security_context.expires_at, started, now)
        }
        _ => None,
    };
    let outcome = if delivered_expired(&outcome, expiry, now) {
        Err(expired_token())
    } else {
        outcome
    };
    let reuse = match (&outcome, started) {
        (Ok(ClientCredentialsOutcome::Issued(result)), Some(started)) => {
            reuse_of(result, started, settings)
        }
        _ => None,
    };
    let delivery = |outcome| Delivery {
        id,
        outcome,
        reuse,
        expiry,
    };
    if id <= state.recovered_through {
        return (delivery(outcome), None);
    }
    let Some(slot) = state.slots.get_mut(key) else {
        return (delivery(outcome), None);
    };
    slot.pending.retain(Pending::outstanding);
    let mut kind = None;
    if let Some(at) = slot.flights.iter().position(|flight| flight.id == id) {
        let flight = slot.flights.remove(at);
        kind = Some(flight.kind);
        // Only a delivery that is still a live issuance can expire later.
        if expiry.is_some() && matches!(outcome, Ok(ClientCredentialsOutcome::Issued(_))) {
            slot.pending.push(Pending {
                id,
                ticket: flight.ticket,
            });
        }
    }
    let mut failed = RefreshFailed::of(kind, &outcome);
    if id < slot.floor {
        if let Some(failed) = failed.as_mut() {
            failed.superseded = true;
            failed.retained = slot.live_entry(now).is_some();
        }
        return (delivery(outcome), failed);
    }
    slot.floor = id;
    let background = kind == Some(Kind::Background);
    let failure = match &outcome {
        Ok(ClientCredentialsOutcome::Issued(result)) => {
            slot.backoff = None;
            slot.failures = 0;
            slot.set_aside = None;
            let token = digest_of(result);
            // A background load without progress (see the module docs).
            let stalled = kind == Some(Kind::Background)
                && slot.entry.as_ref().is_some_and(|old| {
                    old.token == token
                        || reuse
                            .is_none_or(|reuse| reuse.remaining(now) <= old.reuse.remaining(now))
                });
            slot.entry = reuse.filter(|reuse| reuse.is_live(now)).map(|reuse| {
                let lifetime = reuse.remaining(now);
                let point = 0.7 + 0.1 * shared.clock.jitter();
                Entry {
                    id,
                    result: result.clone(),
                    token,
                    reuse,
                    expiry,
                    refresh_at: Deadline::after(now, lifetime.mul_f64(point)),
                    not_before: stalled.then(|| now.monotonic + settings.min_backoff),
                }
            });
            None
        }
        Ok(ClientCredentialsOutcome::Rejected(rejection)) => {
            Some(Last::Rejected(rejection.clone()))
        }
        Err(
            CanonicalError::ServiceUnavailable { .. } | CanonicalError::DeadlineExceeded { .. },
        ) => Some(Last::Unavailable),
        // The refreshed token is still in its reuse window: a fault of its
        // replacement (a proxy's 429 or 500 included) is no evidence against it.
        Err(_) if background => Some(Last::Unavailable),
        Err(_) => Some(Last::Failed),
    };
    if let Some(last) = failure {
        back_off(slot, last, shared, now);
    }
    if let Some(failed) = failed.as_mut() {
        failed.retained = slot.entry.is_some();
    }
    (delivery(outcome), failed)
}

/// Start (or extend) the backoff after a failed load. [`Last::Unavailable`]
/// (an outage, or any error of a background refresh) keeps a live entry
/// serving and puts back one that was set aside; other failures drop it.
fn back_off(slot: &mut Slot, last: Last, shared: &Shared, now: Now) {
    let settings = &shared.settings;
    // An entry that ended during the load stays ended: never kept, so a
    // wall-clock rewind cannot revive it.
    slot.retire_ended(now);
    let set_aside = slot.set_aside.take();
    if matches!(last, Last::Unavailable) {
        if slot.entry.is_none() {
            slot.entry = set_aside;
        }
    } else {
        slot.entry = None;
    }
    slot.failures = slot.failures.saturating_add(1);
    // In nanoseconds, wide enough for any valid min/max ratio.
    let factor = 1_u128
        .checked_shl(slot.failures.saturating_sub(1))
        .unwrap_or(u128::MAX);
    let min = settings.min_backoff.as_nanos();
    let max = settings.max_backoff.as_nanos();
    let delay = min.saturating_mul(factor).min(max);
    // Jitter even the first retry to spread simultaneous failures. Sample
    // from [upper / 2, upper], bounded below by `min_backoff` even at the cap.
    let upper = delay.saturating_mul(2).min(max);
    let lower = (upper >> 1).max(min).min(upper);
    let lower = Duration::from_nanos(u64::try_from(lower).unwrap_or(u64::MAX));
    let upper = Duration::from_nanos(u64::try_from(upper).unwrap_or(u64::MAX));
    let jittered = lower + upper.saturating_sub(lower).mul_f64(shared.clock.jitter());
    slot.backoff = Some(Backoff {
        retry_at: now.monotonic + jittered,
        last,
    });
}

/// How long a success may be reused: `min(started + MaxAge, started +
/// max_ttl, expires_at − safety_margin)`, the last term absent when the
/// expiry is unknown.
fn reuse_of(
    result: &ClientCredentialsResult,
    started: Now,
    settings: &S2sCacheSettings,
) -> Option<Deadline> {
    let CachePolicy::MaxAge(max_age) = result.cache else {
        return None;
    };
    // `MaxAge` is the plugin's permission to reuse; the margin only keeps a
    // token from expiring in use, so it applies to the expiry alone.
    let budget = Deadline::after(started, max_age.min(settings.max_ttl));
    Some(match result.security_context.expires_at {
        Some(expires_at) => {
            let margin =
                time::Duration::try_from(settings.safety_margin).unwrap_or(time::Duration::MAX);
            budget.min(Deadline::at_wall(
                expires_at.saturating_sub(margin),
                started,
            ))
        }
        None => budget,
    })
}

/// Whether `outcome` is a success whose credential has expired at `now`, on
/// either clock (`expiry` as captured at publication, else read now).
fn delivered_expired(outcome: &Outcome, expiry: Option<Deadline>, now: Now) -> bool {
    match outcome {
        Ok(ClientCredentialsOutcome::Issued(result)) => expired(
            expiry.or_else(|| expiry_at(result.security_context.expires_at, now)),
            now,
        ),
        _ => false,
    }
}

fn expired_token() -> CanonicalError {
    CanonicalError::service_unavailable()
        .with_detail("the AuthN resolver issued an expired token")
        .create()
}

fn digest_of(result: &ClientCredentialsResult) -> Option<TokenDigest> {
    result
        .access_token
        .as_ref()
        .map(|token| TokenSha256::of(token.expose_secret()))
}

fn hit(entry: &Entry, now: Now) -> Outcome {
    hand_out(
        Ok(ClientCredentialsOutcome::Issued(entry.result.clone())),
        Some(entry.reuse),
        now,
    )
}

/// The outcome a call inside the backoff window gets.
fn last_outcome(backoff: &Backoff, now: Now) -> Outcome {
    match &backoff.last {
        Last::Rejected(rejection) => Ok(ClientCredentialsOutcome::Rejected(rejection.clone())),
        Last::Unavailable | Last::Failed => {
            let seconds = backoff
                .retry_at
                .saturating_duration_since(now.monotonic)
                .as_secs_f64()
                .ceil();
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "a non-negative backoff of at most 24h"
            )]
            let seconds = seconds as u64;
            Err(CanonicalError::service_unavailable()
                .with_detail("the AuthN client is backing off after a failed S2S exchange")
                .with_retry_after_seconds(seconds.max(1))
                .create())
        }
    }
}

/// The answer one caller gets (expiry already checked): the remaining reuse
/// as its policy.
fn hand_out(outcome: Outcome, reuse: Option<Deadline>, now: Now) -> Outcome {
    match outcome {
        Ok(ClientCredentialsOutcome::Issued(mut result)) => {
            result.cache = match reuse {
                Some(reuse) if reuse.is_live(now) => CachePolicy::MaxAge(reuse.remaining(now)),
                _ => CachePolicy::NoStore,
            };
            Ok(ClientCredentialsOutcome::Issued(result))
        }
        other => other,
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "s2s_tests.rs"]
mod s2s_tests;
