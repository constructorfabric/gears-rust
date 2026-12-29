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
//! settled load. Older loads cannot update the entry or accept new callers.
//! They deliver live tokens to their original callers with `NoStore`.
//! An outage (`ServiceUnavailable` or `DeadlineExceeded`) keeps a live
//! entry or restores it. So does any error
//! of a background refresh: it says nothing against the token in hand. A
//! rejection and every other failure drop it.
//!
//! During jittered exponential backoff (`min_backoff` to `max_backoff`), only
//! ordinary calls can use a live entry. All others get the last rejection
//! or `ServiceUnavailable` with `retry_after`. No call reaches the resolver.
//!
//! # Storage and limits
//!
//! Separate bounds, none of them a sweep over the keys under the lock:
//!
//! - **Tokens.** Ready tokens live in an LRU of `max_entries`: storing one
//!   evicts the least recently used. A full store never refuses a call and
//!   never holds back a refresh.
//! - **Loads.** `max_in_flight` bounds the loads that have not settled,
//!   superseded ones included. A key's running loads keep its generation
//!   floor and the entry a forced or conditional load set aside, outside the
//!   token LRU, so eviction cannot take the fallback. A background refresh
//!   also keeps the digest and reuse deadline it replaces, so "no progress"
//!   is judged against them even if the entry is evicted meanwhile.
//! - **Deliveries.** A settled load whose live token some caller has yet to
//!   take keeps its key's record until every caller has taken it, so an
//!   expiry seen late counts once as a failure of that generation. Running
//!   and delivering loads together stay under `2 × max_in_flight`.
//! - **Backoff.** An open window is never evicted, so no exchange for its key
//!   (`fresh` or conditional included) reaches the resolver inside it,
//!   however many other keys fail. At most `max_backoffs` windows are open:
//!   each new load reserves one, with the delivering loads. Failure counts of
//!   closed windows live in an LRU of `max_backoffs`; losing one only
//!   restarts that key's growth.
//!
//! A new load that does not fit is refused with `ServiceUnavailable`; a
//! background refresh that does not fit waits for a later hit while the
//! entry serves. An expired delivery always retires its own generation,
//! stored or set aside, whatever settled since.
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
//!   counted once as a failure; the load keeps its key's record until its
//!   callers have taken the delivery
//!   (`an_expired_delivery_backs_off_only_its_own_generation`).

use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use lru::LruCache;
use secrecy::zeroize::Zeroizing;
use tokio::sync::watch;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use toolkit_security::crypto::mac::HmacSha256;

use super::{
    Clock, Deadline, Now, expired, expired_token, expiry_at, expiry_since, load_ended,
    lock_or_reset, overloaded, spawn_in_caller_context,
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

/// A caller's handle on a load's delivery. Holding it keeps a tracked
/// delivery (and its key's load record) until the caller is done with it.
type Waiter = watch::Receiver<Option<Delivery>>;

/// Bound on the steps of one call (joins that end in a recheck).
const MAX_ROUNDS: usize = 4;

/// See the module docs. Never printed: no `Debug`.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    client_id: String,
    secret: [u8; 32],
    scopes: Option<ScopeSet>,
}

/// The caller can request a token or a replacement. Only the cache can
/// start a background refresh.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestKind {
    Ordinary,
    Forced,
    Conditional(TokenDigest),
}

impl RequestKind {
    fn of(req: &ClientCredentialsRequest) -> Self {
        match req.replace_if_token_sha256 {
            Some(rejected) => Self::Conditional(rejected),
            None if req.fresh => Self::Forced,
            None => Self::Ordinary,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoadKind {
    Requested(RequestKind),
    Background,
}

impl LoadKind {
    const fn is_plain(self) -> bool {
        matches!(
            self,
            Self::Requested(RequestKind::Ordinary) | Self::Background
        )
    }

    const fn is_conditional(self) -> bool {
        matches!(self, Self::Requested(RequestKind::Conditional(_)))
    }

    const fn is_forced(self) -> bool {
        matches!(self, Self::Requested(RequestKind::Forced))
    }

    const fn raises_floor(self) -> bool {
        matches!(
            self,
            Self::Requested(RequestKind::Forced | RequestKind::Conditional(_))
        )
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
    /// For a delivery that can still expire: holds its key's record and a
    /// delivering place until the last copy (the channel's and every
    /// caller's) is dropped.
    hold: Option<Arc<Hold>>,
}

/// Releases a tracked delivery when the last copy of it is dropped: at once,
/// in the caller that drops it, never waiting for the load's task to run.
/// Created only after the state lock is released, so it is never dropped
/// under it.
struct Hold {
    shared: Weak<Shared>,
    key: Key,
    id: u64,
}

impl Drop for Hold {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.upgrade() {
            release(&shared, &self.key, self.id);
        }
    }
}

struct Entry {
    /// The load that produced it.
    id: u64,
    result: ClientCredentialsResult,
    token: TokenDigest,
    reuse: Deadline,
    expiry: Option<Deadline>,
    /// The jittered background refresh point.
    refresh_at: Deadline,
    /// After a background load without progress: no background attempt before
    /// this monotonic instant (a wall-clock jump cannot shorten it).
    not_before: Option<tokio::time::Instant>,
}

impl Entry {
    /// Reuse or the credential has ended at `now`, on either clock.
    fn ended(&self, now: Now) -> bool {
        !self.reuse.is_live(now) || expired(self.expiry, now)
    }

    /// Past the refresh point and outside a no-progress delay.
    fn refresh_due(&self, now: Now) -> bool {
        !self.refresh_at.is_live(now) && self.not_before.is_none_or(|at| now.monotonic >= at)
    }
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

/// A key's open backoff window. Never evicted: it closes only when its
/// window ends (then its failure count moves to the history LRU) or a
/// success clears it.
struct Backoff {
    /// The end of the window, on the monotonic clock only: a wall-clock jump
    /// cannot end it early.
    retry_at: tokio::time::Instant,
    last: Last,
    /// Consecutive failed loads, for the backoff length.
    failures: u32,
    /// Unique within the cache: orders windows that end together.
    stamp: u64,
}

/// What a background refresh replaces: the entry's token and reuse deadline
/// at launch. Kept with the load, so "no progress" is judged against them
/// even if the entry is evicted meanwhile.
#[derive(Clone, Copy)]
struct Basis {
    token: TokenDigest,
    reuse: Deadline,
}

struct Flight {
    id: u64,
    kind: LoadKind,
    delivery: Waiter,
    /// Background loads only.
    basis: Option<Basis>,
}

/// The running loads of one key, and what they need to coordinate. Dropped
/// once no load runs and no tracked delivery waits, so the map holds at
/// most `2 × max_in_flight` keys.
#[derive(Default)]
struct Loads {
    /// Every running load, superseded ones included.
    flights: Vec<Flight>,
    /// Settled loads whose tracked delivery some caller has yet to take.
    pending: usize,
    /// The entry a forced or conditional load took out of service.
    set_aside: Option<Entry>,
    /// The generation floor: the latest forced or conditional load launched,
    /// or the latest load that settled this key, whichever is newer. Older
    /// loads are stale: they neither update the key nor take new callers.
    floor: u64,
    /// The load whose expired delivery was already counted as a failure.
    failed_delivery: u64,
}

impl Loads {
    /// The newest running load a new caller may join: never one below the
    /// generation floor.
    fn joinable(&self, matches: impl Fn(LoadKind) -> bool) -> Option<&Flight> {
        self.flights
            .iter()
            .rev()
            .find(|flight| flight.id >= self.floor && matches(flight.kind))
    }

    fn is_idle(&self) -> bool {
        self.flights.is_empty() && self.pending == 0
    }
}

/// Ready tokens and retry state, each bounded on its own.
struct Stores {
    /// Ready tokens: an LRU of `max_entries`.
    entries: LruCache<Key, Entry>,
    /// Open backoff windows: at most `max_backoffs`, never evicted.
    active: HashMap<Key, Backoff>,
    /// The open windows by end, to close them in order without a sweep.
    ends: BTreeMap<(tokio::time::Instant, u64), Key>,
    /// Failure counts of closed windows: an LRU of `max_backoffs`. Losing
    /// one only restarts that key's backoff growth.
    history: LruCache<Key, u32>,
    next_stamp: u64,
}

impl Stores {
    fn new(max_entries: NonZeroUsize, max_backoffs: NonZeroUsize) -> Self {
        Self {
            entries: LruCache::sparse(max_entries),
            active: HashMap::new(),
            ends: BTreeMap::new(),
            history: LruCache::sparse(max_backoffs),
            next_stamp: 0,
        }
    }

    /// Close the key's own window if it has ended, and the oldest window if
    /// it has: a fixed number of `O(log n)` map operations per call, never a
    /// sweep. Windows that ended together close one per call; until then
    /// admission counts them, which only refuses early.
    fn close_ended(&mut self, key: &Key, now: Now) {
        if let Some(backoff) = self.active.get(key)
            && now.monotonic >= backoff.retry_at
        {
            let end = (backoff.retry_at, backoff.stamp);
            self.ends.remove(&end);
            self.close(key.clone());
        }
        if let Some(entry) = self.ends.first_entry()
            && entry.key().0 <= now.monotonic
        {
            let oldest = entry.remove();
            self.close(oldest);
        }
    }

    /// Move a window's failure count to the history.
    fn close(&mut self, key: Key) {
        if let Some(backoff) = self.active.remove(&key) {
            self.history.put(key, backoff.failures);
        }
    }

    /// Drop the key's entry once it has ended, so a clock rollback cannot
    /// revive it.
    fn retire_ended(&mut self, key: &Key, now: Now) {
        if self.entries.peek(key).is_some_and(|entry| entry.ended(now)) {
            self.entries.pop(key);
        }
    }

    /// The key's live entry, marked as recently used.
    fn live_entry(&mut self, key: &Key, now: Now) -> Option<&Entry> {
        self.retire_ended(key, now);
        self.entries.get(key)
    }

    /// The key's backoff while its window is open.
    fn in_backoff(&self, key: &Key, now: Now) -> Option<&Backoff> {
        self.active
            .get(key)
            .filter(|backoff| now.monotonic < backoff.retry_at)
    }

    /// Remove the key's retry state after a success.
    fn clear_backoff(&mut self, key: &Key) {
        if let Some(backoff) = self.active.remove(key) {
            self.ends.remove(&(backoff.retry_at, backoff.stamp));
        }
        self.history.pop(key);
    }

    /// Start (or extend) the backoff after a failed load. [`Last::Unavailable`]
    /// (an outage, or any error of a background refresh) keeps a live entry
    /// serving and puts back `set_aside`; other failures drop the entry.
    /// Admission reserved room for the window.
    fn back_off(
        &mut self,
        key: &Key,
        set_aside: Option<Entry>,
        last: Last,
        shared: &Shared,
        now: Now,
    ) {
        let settings = &shared.settings;
        // An entry that ended during the load stays ended: never kept, so a
        // wall-clock rewind cannot revive it.
        self.retire_ended(key, now);
        let set_aside = set_aside.filter(|entry| !entry.ended(now));
        if matches!(last, Last::Unavailable) {
            if let Some(entry) = set_aside
                && !self.entries.contains(key)
            {
                self.entries.put(key.clone(), entry);
            }
        } else {
            self.entries.pop(key);
        }
        let previous = match self.active.remove(key) {
            Some(backoff) => {
                self.ends.remove(&(backoff.retry_at, backoff.stamp));
                backoff.failures
            }
            None => self.history.pop(key).unwrap_or(0),
        };
        let failures = previous.saturating_add(1);
        // In nanoseconds, wide enough for any valid min/max ratio.
        let factor = 1_u128
            .checked_shl(failures.saturating_sub(1))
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
        let retry_at = now.monotonic + jittered;
        self.next_stamp += 1;
        let stamp = self.next_stamp;
        self.ends.insert((retry_at, stamp), key.clone());
        self.active.insert(
            key.clone(),
            Backoff {
                retry_at,
                last,
                failures,
                stamp,
            },
        );
    }
}

struct State {
    stores: Stores,
    /// Keys with a running load or a tracked delivery.
    loads: HashMap<Key, Loads>,
    /// Loads that have not settled, at most `max_in_flight`.
    running: usize,
    /// Settled loads whose tracked delivery callers have yet to take. With
    /// `running`, at most `2 × max_in_flight`.
    pending: usize,
    /// The last load id handed out; never reset, so ids stay unique.
    next_id: u64,
    /// Loads up to this id started before the last poison recovery: they
    /// still deliver to their callers but never touch this state.
    recovered_through: u64,
}

impl State {
    fn new(max_entries: NonZeroUsize, max_backoffs: NonZeroUsize) -> Self {
        Self {
            stores: Stores::new(max_entries, max_backoffs),
            loads: HashMap::new(),
            running: 0,
            pending: 0,
            next_id: 0,
            recovered_through: 0,
        }
    }

    /// The state after a poison recovery, fencing every load started before.
    fn recovered(&self) -> Self {
        Self {
            next_id: self.next_id,
            recovered_through: self.next_id,
            ..Self::new(self.stores.entries.cap(), self.stores.history.cap())
        }
    }

    fn joinable(&self, key: &Key, matches: impl Fn(LoadKind) -> bool) -> Option<&Flight> {
        self.loads.get(key)?.joinable(matches)
    }

    /// Whether a new load fits. It needs a running place; with the settled
    /// loads still delivering, a place among `2 × max_in_flight`, so its own
    /// delivery can always be tracked; and a reserved backoff window, so its
    /// failure (or its delivery's late expiry) can always be recorded
    /// without shortening another key's window. Constant work.
    fn admission(&self, settings: &S2sCacheSettings) -> Result<(), CanonicalError> {
        let loads = self.running + self.pending;
        if self.running >= settings.max_in_flight
            || loads >= settings.max_in_flight.saturating_mul(2)
        {
            return Err(overloaded());
        }
        if self.stores.active.len() + loads >= settings.max_backoffs {
            return Err(CanonicalError::service_unavailable()
                .with_detail("the AuthN client is at its S2S backoff limit")
                .create());
        }
        Ok(())
    }

    /// Drop the key's load record once nothing holds it.
    fn forget_if_idle(&mut self, key: &Key) {
        if self.loads.get(key).is_some_and(Loads::is_idle) {
            self.loads.remove(key);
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

/// Settles a load when its task ends, also by panic or runtime shutdown:
/// the callers get an error, the running place is released.
struct FlightGuard {
    shared: Arc<Shared>,
    key: Key,
    id: u64,
    tx: watch::Sender<Option<Delivery>>,
    done: bool,
}

impl FlightGuard {
    /// Record the outcome and hand it to the waiters.
    fn publish(&mut self, started: Option<Now>, outcome: Outcome) {
        self.done = true;
        let delivery = settle(&self.shared, &self.key, self.id, started, outcome, &self.tx);
        self.tx.send_replace(Some(delivery));
    }
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        if !self.done {
            self.publish(None, Err(load_ended()));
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
            let mut key = Zeroizing::new([0_u8; 32]);
            toolkit_security::crypto::rng::fill(&mut key[..])
                .and_then(|()| HmacSha256::new(&key[..]))
                .inspect_err(|_| {
                    tracing::error!(
                        "the AuthN client cannot key its S2S cache; S2S calls will fail"
                    );
                })
                .ok()
        };
        // `validate` keeps both within `1..=100_000`.
        let max_entries = NonZeroUsize::new(settings.max_entries).unwrap_or(NonZeroUsize::MIN);
        let max_backoffs = NonZeroUsize::new(settings.max_backoffs).unwrap_or(NonZeroUsize::MIN);
        Self {
            shared: Arc::new(Shared {
                api,
                settings,
                clock,
                state: Mutex::new(State::new(max_entries, max_backoffs)),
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
        let kind = RequestKind::of(&req);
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
            // The waiter is held until this round ends, past `fail_delivery`.
            let Ok(ready) = delivery.wait_for(Option::is_some).await else {
                return Err(load_ended());
            };
            if recheck == Recheck::Step {
                // Only the signal that the load settled: its outcome is not
                // this call's answer, so it is neither taken nor checked.
                drop(ready);
                continue;
            }
            // `_hold` keeps a tracked delivery's record past `fail_delivery`.
            let Some(Delivery {
                id,
                outcome,
                reuse,
                expiry,
                hold: _hold,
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
                    let (
                        RequestKind::Conditional(rejected),
                        Ok(ClientCredentialsOutcome::Issued(result)),
                    ) = (kind, &outcome)
                    else {
                        return hand_out(outcome, reuse, now);
                    };
                    let replacement = digest_of(result) != rejected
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

    /// One decision under the lock. Only this key's running loads are
    /// searched. Closing retry windows takes O(log n) time.
    fn step(
        &self,
        key: &Key,
        kind: RequestKind,
        req: &ClientCredentialsRequest,
        must_issue: bool,
    ) -> Step {
        let shared = &self.shared;
        let mut guard = shared.lock();
        let state = &mut *guard;
        let now = shared.clock.now();
        let settings = &shared.settings;
        // An end observed now is final for every decision below.
        state.stores.close_ended(key, now);
        state.stores.retire_ended(key, now);
        if let Some(loads) = state.loads.get_mut(key)
            && loads
                .set_aside
                .as_ref()
                .is_some_and(|entry| entry.ended(now))
        {
            loads.set_aside = None;
        }

        match kind {
            RequestKind::Ordinary => {
                // A live entry inside a backoff window implies an outage or a
                // failed background refresh: every other failure drops it.
                if let Some((hit, due)) = state
                    .stores
                    .live_entry(key, now)
                    .map(|entry| (hit(entry, now), entry.refresh_due(now)))
                {
                    // At most one refresh: a running load is joinable until
                    // it settles or a newer load supersedes it. A refresh
                    // that does not fit the load limits waits: the entry
                    // still serves.
                    let refresh = due
                        && state.stores.in_backoff(key, now).is_none()
                        && state.joinable(key, |_| true).is_none()
                        && state.admission(settings).is_ok();
                    if !refresh {
                        return Step::Done(hit);
                    }
                    let launch = launch(state, shared, key, LoadKind::Background, req);
                    return Step::Refresh(hit, launch);
                }
                if let Some(backoff) = state.stores.in_backoff(key, now) {
                    return Step::Done(last_outcome(backoff, now));
                }
                if let Some(flight) = state.joinable(key, |load| !load.is_conditional()) {
                    return Step::Wait(flight.delivery.clone(), Recheck::No);
                }
                // Wait and recheck. A newer plain load could fetch the old token
                // and overwrite the replacement.
                if let Some(flight) = state.joinable(key, LoadKind::is_conditional) {
                    return Step::Wait(flight.delivery.clone(), Recheck::Step);
                }
            }
            RequestKind::Forced => {
                if let Some(backoff) = state.stores.in_backoff(key, now) {
                    return Step::Done(last_outcome(backoff, now));
                }
                if let Some(flight) = state.joinable(key, LoadKind::is_forced) {
                    return Step::Wait(flight.delivery.clone(), Recheck::No);
                }
            }
            RequestKind::Conditional(rejected) => {
                if let Some(backoff) = state.stores.in_backoff(key, now) {
                    return Step::Done(last_outcome(backoff, now));
                }
                if let Some(entry) = state
                    .stores
                    .live_entry(key, now)
                    .filter(|entry| entry.token != rejected)
                {
                    return Step::Done(hit(entry, now));
                }
                if let Some(flight) = state.joinable(key, |load| load == LoadKind::Requested(kind))
                {
                    return Step::Wait(flight.delivery.clone(), Recheck::No);
                }
                if !must_issue {
                    let plain = state
                        .joinable(key, LoadKind::is_forced)
                        .or_else(|| state.joinable(key, LoadKind::is_plain));
                    if let Some(flight) = plain {
                        return Step::Wait(flight.delivery.clone(), Recheck::Compare);
                    }
                }
                if let Some(flight) = state.joinable(key, LoadKind::is_conditional) {
                    return Step::Wait(flight.delivery.clone(), Recheck::Step);
                }
            }
        }
        // Joining a load is free; a new one needs room (`State::admission`).
        // The token store never refuses: it evicts.
        if let Err(refused) = state.admission(settings) {
            return Step::Done(Err(refused));
        }
        Step::Launch(launch(state, shared, key, LoadKind::Requested(kind), req))
    }

    /// Retire the generation `id` of an expired delivery, and count the
    /// expiry once as a failure if it is still the latest settled load. The
    /// waiter still holds the delivery, so its load keeps the key's record
    /// (and its generation floor) until this returns.
    fn fail_delivery(&self, key: &Key, id: u64) {
        let shared = &self.shared;
        let mut guard = shared.lock();
        let state = &mut *guard;
        let now = shared.clock.now();
        if id <= state.recovered_through {
            return;
        }
        // The expired token never serves again, stored or held as a forced
        // or conditional load's fallback, whatever settled since: a wall
        // rewind cannot revive it.
        if state
            .stores
            .entries
            .peek(key)
            .is_some_and(|entry| entry.id == id)
        {
            state.stores.entries.pop(key);
        }
        let Some(loads) = state.loads.get_mut(key) else {
            return;
        };
        if loads.set_aside.as_ref().is_some_and(|entry| entry.id == id) {
            loads.set_aside = None;
        }
        // A delivery implies its load settled: it is at the floor only with no
        // newer settlement and no newer forced or conditional launch since
        // (ordinary and background launches do not advance the floor). A
        // newer generation's backoff is left alone.
        if loads.floor != id || loads.failed_delivery == id {
            return;
        }
        loads.failed_delivery = id;
        state
            .stores
            .back_off(key, None, Last::Unavailable, shared, now);
    }
}

/// Reserve a load of `kind` for `key`. A forced or conditional load raises
/// the generation floor and sets the entry aside.
fn launch(
    state: &mut State,
    shared: &Arc<Shared>,
    key: &Key,
    kind: LoadKind,
    req: &ClientCredentialsRequest,
) -> Launch {
    state.next_id += 1;
    let id = state.next_id;
    state.running += 1;
    let (tx, waiter) = watch::channel(None);
    // Replace the token the entry holds: a plugin that already holds a
    // newer one returns it, otherwise one replacement is issued.
    let basis = match kind {
        LoadKind::Background => state.stores.entries.peek(key).map(|entry| Basis {
            token: entry.token,
            reuse: entry.reuse,
        }),
        LoadKind::Requested(_) => None,
    };
    let set_aside = if kind.raises_floor() {
        state.stores.entries.pop(key)
    } else {
        None
    };
    let loads = state.loads.entry(key.clone()).or_default();
    if kind.raises_floor() {
        loads.floor = id;
    }
    if set_aside.is_some() {
        loads.set_aside = set_aside;
    }
    loads.flights.push(Flight {
        id,
        kind,
        delivery: waiter.clone(),
        basis,
    });
    let mut request =
        ClientCredentialsRequest::new(req.client_id.clone(), req.client_secret.clone())
            .with_scopes(req.scopes.clone())
            .with_fresh(kind.raises_floor());
    request.replace_if_token_sha256 = match kind {
        LoadKind::Requested(RequestKind::Conditional(rejected)) => Some(rejected),
        LoadKind::Background => basis.map(|basis| basis.token),
        LoadKind::Requested(RequestKind::Ordinary | RequestKind::Forced) => None,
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

/// Release a tracked delivery once every copy of it is gone.
fn release(shared: &Shared, key: &Key, id: u64) {
    let mut state = shared.lock();
    if id <= state.recovered_through {
        return;
    }
    state.pending = state.pending.saturating_sub(1);
    if let Some(loads) = state.loads.get_mut(key) {
        loads.pending = loads.pending.saturating_sub(1);
    }
    state.forget_if_idle(key);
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

/// Run one load and publish it.
async fn load(mut guard: FlightGuard, request: ClientCredentialsRequest) {
    let shared = Arc::clone(&guard.shared);
    let started = shared.clock.now();
    let outcome = bounded(&shared, request).await;
    guard.publish(Some(started), outcome);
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
    fn of(kind: Option<LoadKind>, outcome: &Outcome) -> Option<Self> {
        if kind != Some(LoadKind::Background) {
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

/// Record a finished load and release its running place.
fn settle(
    shared: &Arc<Shared>,
    key: &Key,
    id: u64,
    started: Option<Now>,
    outcome: Outcome,
    tx: &watch::Sender<Option<Delivery>>,
) -> Delivery {
    let (mut delivery, tracked, failed) = record(shared, key, id, started, outcome, tx);
    // Created only once the lock is released: a `Hold` dropped while the
    // lock is held (by a panic unwinding through `record`) would lock again.
    if tracked {
        delivery.hold = Some(Arc::new(Hold {
            shared: Arc::downgrade(shared),
            key: key.clone(),
            id,
        }));
    }
    if let Some(failed) = failed {
        failed.log();
    }
    delivery
}

/// [`settle`] under the state lock.
fn record(
    shared: &Arc<Shared>,
    key: &Key,
    id: u64,
    started: Option<Now>,
    outcome: Outcome,
    tx: &watch::Sender<Option<Delivery>>,
) -> (Delivery, bool, Option<RefreshFailed>) {
    let settings = &shared.settings;
    let mut guard = shared.lock();
    let state = &mut *guard;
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
    // Superseded loads can answer their original waiters, but only the
    // current generation may grant permission to reuse a token.
    let delivery = |outcome, reuse| Delivery {
        id,
        outcome,
        reuse,
        expiry,
        hold: None,
    };
    if id <= state.recovered_through {
        return (delivery(outcome, None), false, None);
    }
    state.running = state.running.saturating_sub(1);
    let Some(loads) = state.loads.get_mut(key) else {
        return (delivery(outcome, None), false, None);
    };
    let (kind, basis) = loads
        .flights
        .iter()
        .position(|flight| flight.id == id)
        .map(|at| loads.flights.remove(at))
        .map_or((None, None), |flight| (Some(flight.kind), flight.basis));
    // Only a delivery that is still a live issuance can expire later; track
    // it while a caller (not the flight record, just dropped) still waits.
    // Admission kept a place for it.
    let tracked = expiry.is_some()
        && matches!(outcome, Ok(ClientCredentialsOutcome::Issued(_)))
        && tx.receiver_count() > 0;
    if tracked {
        loads.pending += 1;
        state.pending += 1;
    }
    let mut failed = RefreshFailed::of(kind, &outcome);
    if id < loads.floor {
        if let Some(failed) = failed.as_mut() {
            failed.superseded = true;
            // `peek`: a stale outcome must not reorder the token LRU.
            failed.retained = state
                .stores
                .entries
                .peek(key)
                .is_some_and(|entry| !entry.ended(now));
        }
        state.forget_if_idle(key);
        return (delivery(outcome, None), tracked, failed);
    }
    loads.floor = id;
    let reuse = match (&outcome, started) {
        (Ok(ClientCredentialsOutcome::Issued(result)), Some(started)) => {
            reuse_of(result, started, settings)
        }
        _ => None,
    };
    let background = kind == Some(LoadKind::Background);
    let failure = match &outcome {
        Ok(ClientCredentialsOutcome::Issued(result)) => {
            state.stores.clear_backoff(key);
            loads.set_aside = None;
            let token = digest_of(result);
            // A background load without progress (see the module docs),
            // judged against the entry it was launched to replace.
            let stalled = background
                && basis.is_some_and(|old| {
                    old.token == token
                        || reuse
                            .is_none_or(|reuse| reuse.remaining(now) <= old.reuse.remaining(now))
                });
            match reuse.filter(|reuse| reuse.is_live(now)) {
                Some(reuse) => {
                    let lifetime = reuse.remaining(now);
                    let point = 0.7 + 0.1 * shared.clock.jitter();
                    state.stores.entries.put(
                        key.clone(),
                        Entry {
                            id,
                            result: result.clone(),
                            token,
                            reuse,
                            expiry,
                            refresh_at: Deadline::after(now, lifetime.mul_f64(point)),
                            not_before: stalled.then(|| now.monotonic + settings.min_backoff),
                        },
                    );
                }
                None => {
                    state.stores.entries.pop(key);
                }
            }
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
        let set_aside = loads.set_aside.take();
        state.stores.back_off(key, set_aside, last, shared, now);
    }
    if let Some(failed) = failed.as_mut() {
        failed.retained = state.stores.entries.contains(key);
    }
    state.forget_if_idle(key);
    (delivery(outcome, reuse), tracked, failed)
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

fn digest_of(result: &ClientCredentialsResult) -> TokenDigest {
    TokenSha256::of(result.access_token.expose_secret())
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
