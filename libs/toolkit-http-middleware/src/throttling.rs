//! Zone-based throttling middleware.
//!
//! The host describes each operation's binding as a [`ThrottledRoute`] (the
//! gateway projects its `OperationSpec`s) and the zones and limits as
//! [`ThrottlingSettings`] (from its config). Two maps are built from them:
//!
//! - [`ThrottlingMapNoAuth`] — operations whose `ThrottlingSpec` has
//!   `require_security_context = false`. Enforced *before* authentication and
//!   restricted to IP- and instance-keyed zones (there is no identity yet).
//! - [`ThrottlingMap`] — operations with `require_security_context = true`.
//!   Enforced *after* authentication; identity- and tenant-keyed zones key on
//!   the identity validated by the route's own plane (see [`compute_key`]).
//!
//! Each `(method, path)` lands in exactly one map (decided by the per-operation
//! flag).
//!
//! On a served request, the rate-limit zone's `RateLimit-*` (and legacy
//! `X-RateLimit-*`) metadata headers are attached to the response.
//!
//! When an operation's `ThrottlingSpec` sets `dry_run = true`, limits are
//! observed but not enforced: a request that would have been rejected is served
//! instead, counted in the `throttling.dry_run_rejections` counter (attributes
//! `zone`/`kind`) and logged at `warn`.
//!
//! In-process calls do not pass this middleware. An operation that is reachable
//! both over REST and through its SDK charges a [`ServiceRateLimiter`] in its
//! service layer instead of binding a rate-limit zone here.
//!
//! All state is per process; replicas do not coordinate.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use axum::extract::Request;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use dashmap::mapref::entry::Entry;
use dashmap::{DashMap, DashSet};
use governor::clock::{Clock, DefaultClock};
use governor::middleware::StateInformationMiddleware;
use governor::state::keyed::DefaultKeyedStateStore;
use governor::{Quota, RateLimiter};
use opentelemetry::KeyValue;
use opentelemetry::metrics::Counter;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{PlatformIdentity, PlatformSecurityContext, RouteAuth, SecurityContext};

use crate::common;
use crate::errors::ApiGatewayGatewayError;

/// A [`ThrottlingConfigError`] with a formatted message.
macro_rules! config_error {
    ($($arg:tt)*) => {
        $crate::throttling::ThrottlingConfigError { message: format!($($arg)*), source: None }
    };
}

/// Return early with a [`ThrottlingConfigError`].
macro_rules! bail {
    ($($arg:tt)*) => { return Err(config_error!($($arg)*)) };
}

// Declared after the macros above, which it uses.
#[path = "throttling_service.rs"]
mod service;
#[path = "throttling_zones.rs"]
mod zones;
pub use service::{RateLimitRejection, ServiceRateLimiter, ServiceRateLimits};
pub use zones::{InFlightLimitZone, KeyConfig, KeyType, RateLimitZone, RateSpec, RetryAfter};

/// A throttling configuration the routes cannot be served with: an undefined or
/// invalid zone, or a zone binding the route's auth cannot key.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ThrottlingConfigError {
    message: String,
    #[source]
    source: Option<header::InvalidHeaderValue>,
}

type Result<T> = std::result::Result<T, ThrottlingConfigError>;

/// One operation's throttling binding (the gateway's `ThrottlingSpec`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RouteThrottling {
    /// Name of the rate-limit zone, if any.
    pub rate_limit_zone: Option<String>,
    /// Name of the in-flight (concurrency) zone, if any.
    pub in_flight_limit_zone: Option<String>,
    /// `true`: enforced after authentication (all key types allowed);
    /// `false`: before it (IP and instance keys only).
    pub require_security_context: bool,
    /// Observe the limits without enforcing them.
    pub dry_run: bool,
}

/// An operation as throttling sees it: its route, auth plane and binding.
#[derive(Clone, Debug)]
pub struct ThrottledRoute {
    /// HTTP method.
    pub method: Method,
    /// Route template, as matched by the router.
    pub path: String,
    /// The operation's auth plane; selects the identity a zone keys on.
    pub auth: RouteAuth,
    /// The binding; `None` leaves the operation unthrottled.
    pub throttling: Option<RouteThrottling>,
}

/// Zones and listener facts throttling is built from.
#[derive(Clone, Debug, Default)]
pub struct ThrottlingSettings {
    /// Rate-limit zones by name.
    pub rate_limit_zones: BTreeMap<String, RateLimitZone>,
    /// In-flight zones by name.
    pub in_flight_limit_zones: BTreeMap<String, InFlightLimitZone>,
    /// Trusted reverse-proxy hops for the client IP of IP-keyed zones
    /// (see [`crate::client_ip::resolve`]).
    pub trusted_proxy_hops: usize,
    /// Instrumentation scope of the throttling counters (the gear name).
    pub metrics_scope: String,
    /// Prefix of the throttling counter names; empty for none.
    pub metrics_prefix: String,
    /// Tenant authentication is disabled on the listener (every tenant request
    /// runs as the default subject), so identity and tenant keys would collapse.
    pub auth_disabled: bool,
}

type ThrottleKey = (Method, String);

/// Floor for the `Retry-After` hint on in-flight rejections (seconds).
const DEFAULT_IN_FLIGHT_RETRY_AFTER_SECS: u64 = 5;

/// Interval between background prunes of throttling keyed stores.
///
/// Both keyed stores create one entry per distinct key and never evict on the
/// request path, so a periodic off-hot-path sweep reclaims stale entries —
/// fully-replenished rate-limit buckets and idle in-flight gates — bounding
/// memory even when keys are attacker-influenced (e.g. per-IP zones).
const KEY_PRUNE_INTERVAL: Duration = Duration::from_secs(10);

/// Keyed token-bucket limiter (one entry per identity/IP key).
type KeyedRateLimiter =
    RateLimiter<String, DefaultKeyedStateStore<String>, DefaultClock, StateInformationMiddleware>;

/// A resolved rate-limit zone: config + shared keyed limiter state.
struct RateZone {
    /// Zone name, used as the low-cardinality `zone` metric/log attribute.
    name: String,
    cfg: RateLimitZone,
    limiter: KeyedRateLimiter,
    policy: HeaderValue,
    /// Keys currently admitted into the limiter's keyed store, capped at
    /// `cfg.max_keys` (see [`RateZone::admit`]). Admits share the lock; only
    /// [`RateZone::reset_admitted`] takes it exclusively, to swap the value.
    admission: RwLock<Admission>,
}

/// The admitted keys and their count, always replaced together.
#[derive(Default)]
struct Admission {
    keys: DashSet<String>,
    /// Number of `keys`, kept as a counter so the hot path never walks every
    /// shard (`DashSet::len`) to check the cap.
    len: AtomicU64,
}

impl RateZone {
    /// Admit `key` into the zone, enforcing the `max_keys` cap.
    ///
    /// Returns `true` when the key is already admitted or the admission set is
    /// under `cfg.max_keys` (the key is then inserted); `false` when the set is
    /// saturated — the request should be rejected rather than allowed to grow
    /// the limiter's keyed store.
    ///
    /// The cap is approximate rather than exact, deliberately: the
    /// check-then-insert is not atomic (concurrent new keys can overshoot by
    /// their number), and the background prune resets the set while the limiter
    /// retains still-replenishing keys — a retained key that is not re-admitted
    /// gets no further `check_key` calls, replenishes untouched, and is dropped
    /// by the first sweep after the zone's replenish window
    /// `W = (burst_limit + 1) / rps`, so limiter size stays bounded by
    /// `max_keys x (1 + ceil(W / prune_interval))`. Making the cap exact would
    /// require locking the request hot path; the goal here is bounding memory
    /// growth, not a precise count. Unadmitted keys never reach the limiter —
    /// in enforce mode they are rejected, in dry-run mode logged and served
    /// without consulting it.
    fn admit(&self, key: &str) -> bool {
        // A poisoned lock still holds a usable value: a reset only swaps it.
        let admission = self
            .admission
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        if admission.keys.contains(key) {
            return true;
        }
        if admission.len.load(Ordering::Relaxed) >= self.cfg.max_keys {
            return false;
        }
        if admission.keys.insert(key.to_owned()) {
            admission.len.fetch_add(1, Ordering::Relaxed);
        }
        true
    }

    /// Reset admission tracking; called by the background prune right after the
    /// limiter's own stale-key sweep so freed capacity becomes admittable again.
    /// Keys that survived the limiter sweep are re-admitted on their next
    /// request.
    ///
    /// Atomic with concurrent admits: each of them sees either the old set with
    /// its counter or the new, empty pair. Resetting the two separately, in
    /// either order, leaves the counter above the set for a moment, and a key
    /// with budget is then refused. The old set is freed outside the lock.
    fn reset_admitted(&self) {
        let retired = std::mem::take(
            &mut *self
                .admission
                .write()
                .unwrap_or_else(PoisonError::into_inner),
        );
        drop(retired);
    }

    /// Spend one token of `key`, returning the burst capacity left.
    ///
    /// A new key beyond the `max_keys` cap is refused before it can grow the
    /// limiter's keyed store; keys already admitted are unaffected.
    fn charge(&self, key: &String) -> std::result::Result<u32, ZoneRefusal> {
        if !self.admit(key) {
            return Err(ZoneRefusal::MaxKeys);
        }
        match self.limiter.check_key(key) {
            Ok(snapshot) => Ok(snapshot.remaining_burst_capacity()),
            Err(not_until) => {
                let retry_after_seconds = match self.cfg.response_retry_after {
                    RetryAfter::Auto => {
                        // Round up: a positive sub-second wait must not become 0.
                        let wait = not_until.wait_time_from(self.limiter.clock().now());
                        wait.as_secs() + u64::from(wait.subsec_nanos() > 0)
                    }
                    RetryAfter::Seconds(n) => n,
                };
                Err(ZoneRefusal::RateLimit {
                    retry_after_seconds,
                })
            }
        }
    }
}

/// Why a rate zone refused to spend a token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ZoneRefusal {
    /// The key's bucket is empty.
    RateLimit { retry_after_seconds: u64 },
    /// The key is new and the zone is at its `max_keys` cap.
    MaxKeys,
}

impl ZoneRefusal {
    /// The `kind` of the refusal in metrics, logs and the problem detail.
    const fn kind(self) -> &'static str {
        match self {
            Self::RateLimit { .. } => "rate_limit",
            Self::MaxKeys => "max_keys",
        }
    }

    const fn retry_after_seconds(self) -> u64 {
        match self {
            Self::RateLimit {
                retry_after_seconds,
            } => retry_after_seconds,
            // Admission can reopen only at the next sweep.
            Self::MaxKeys => KEY_PRUNE_INTERVAL.as_secs(),
        }
    }
}

/// Per-key concurrency gate for an in-flight zone.
struct KeyGate {
    inflight: Arc<Semaphore>,
    backlog: Arc<Semaphore>,
}

impl KeyGate {
    /// Acquire an in-flight permit, optionally waiting in the backlog.
    ///
    /// Returns `None` when the request should be rejected (no in-flight slot and
    /// either no backlog capacity or the backlog wait timed out).
    async fn acquire(&self, backlog_timeout: Duration) -> Option<OwnedSemaphorePermit> {
        if let Ok(permit) = Arc::clone(&self.inflight).try_acquire_owned() {
            return Some(permit);
        }
        // No free slot: take a backlog slot and wait for one to free up.
        // cancel-safe: both permits are `OwnedSemaphorePermit` RAII guards and
        // tokio's `acquire_owned` is cancel-safe, so dropping this future while
        // it waits releases `_backlog_slot` and never leaks an in-flight permit.
        let _backlog_slot = Arc::clone(&self.backlog).try_acquire_owned().ok()?;
        if let Ok(Ok(permit)) =
            tokio::time::timeout(backlog_timeout, Arc::clone(&self.inflight).acquire_owned()).await
        {
            Some(permit)
        } else {
            None
        }
        // `_backlog_slot` is released here, before the in-flight permit is held.
    }

    /// Take a free in-flight permit without waiting in the backlog.
    ///
    /// Used by dry-run mode, which observes the limit but must never delay a
    /// request. Because it skips the backlog wait, dry-run `in_flight` counts
    /// over-report relative to enforce mode, which admits some requests after
    /// a wait.
    fn try_acquire(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.inflight).try_acquire_owned().ok()
    }
}

/// A resolved in-flight (concurrency) zone with per-key gates.
struct InFlightZone {
    /// Zone name, used as the low-cardinality `zone` metric/log attribute.
    name: String,
    cfg: InFlightLimitZone,
    keys: DashMap<String, Arc<KeyGate>>,
    /// Number of gates in `keys`, kept as a counter so the hot path never
    /// walks every shard (`DashMap::len`) to check the cap.
    tracked: AtomicU64,
    excluded: HashSet<String>,
}

impl InFlightZone {
    /// Resolve the per-key gate, enforcing the `max_keys` cap on admission.
    ///
    /// Returns the existing gate, or a new one while the zone tracks fewer than
    /// `cfg.max_keys` keys; `None` when the cap is reached, so a flood of
    /// distinct keys cannot grow the map until the periodic prune frees
    /// capacity. Like [`RateZone::admit`], the cap is approximate: concurrent
    /// first-time keys can overshoot it by their number.
    fn gate(&self, key: &str) -> Option<Arc<KeyGate>> {
        if let Some(existing) = self.keys.get(key) {
            return Some(Arc::clone(&existing));
        }
        if self.tracked.load(Ordering::Relaxed) >= self.cfg.max_keys {
            return None;
        }
        // Count only real insertions: `entry` may find a concurrent insert.
        let gate = match self.keys.entry(key.to_owned()) {
            Entry::Occupied(e) => Arc::clone(e.get()),
            Entry::Vacant(v) => {
                self.tracked.fetch_add(1, Ordering::Relaxed);
                Arc::clone(&v.insert(Arc::new(KeyGate {
                    inflight: Arc::new(Semaphore::new(self.cfg.in_flight_limit as usize)),
                    backlog: Arc::new(Semaphore::new(self.cfg.backlog_limit as usize)),
                })))
            }
        };
        Some(gate)
    }

    /// Drop gates no longer referenced by an in-flight request and reopen
    /// `max_keys` admission. Runs off the request hot path (periodic background
    /// sweep) so a flood of distinct keys cannot turn every request into an
    /// all-shard write-locking `DashMap::retain` scan. The counter check skips
    /// the scan entirely while the map is under its cap. A gate held by a live
    /// request is never evicted, so a cap filled by live requests stays closed
    /// until they finish. Not atomic with concurrent inserts: the counter may
    /// lag the map by their number for one interval; the next sweep
    /// resynchronises it.
    fn prune_idle_keys(&self) {
        if self.tracked.load(Ordering::Relaxed) >= self.cfg.max_keys {
            self.keys.retain(|_, v| Arc::strong_count(v) > 1);
            self.tracked
                .store(self.keys.len() as u64, Ordering::Relaxed);
        }
    }
}

/// A per-operation throttling entry.
struct ThrottlingEntry {
    spec: RouteThrottling,
    /// The operation's auth plane; selects the identity source in [`compute_key`].
    auth: RouteAuth,
    rate_zone: Option<Arc<RateZone>>,
    inflight_zone: Option<Arc<InFlightZone>>,
}

/// Shared inner state for both throttling maps.
///
/// Each [`ThrottlingEntry`] holds `Arc` handles to its resolved zones, so the
/// zone runtimes stay alive for as long as the routing table; no separate
/// zone registry is needed at request time.
#[derive(Default)]
struct ThrottlingInner {
    routes: HashMap<ThrottleKey, ThrottlingEntry>,
    /// Number of trusted reverse-proxy hops used when deriving the client IP for
    /// IP-keyed zones (see [`client_ip`]).
    trusted_proxy_hops: usize,
    /// Counter of enforced throttling rejections, labeled by `zone`/`kind`.
    /// `None` only for `Default`-constructed (empty) maps, which never reject.
    rejections: Option<Counter<u64>>,
    /// Counter of would-be rejections served because the operation is in
    /// dry-run mode, labeled by `zone`/`kind` like `rejections`. This is the
    /// graphable signal for tuning limits before enforcing them.
    dry_run: Option<Counter<u64>>,
}

/// Post-auth throttling map (all key types allowed).
#[derive(Clone, Default)]
pub struct ThrottlingMap {
    inner: Arc<ThrottlingInner>,
}

/// Pre-auth throttling map (IP- and instance-keyed zones only).
#[derive(Clone, Default)]
pub struct ThrottlingMapNoAuth {
    inner: Arc<ThrottlingInner>,
}

impl ThrottlingMap {
    /// Build the post-auth (`require_security_context = true`) throttling map.
    ///
    /// Prefer [`build_maps`] when constructing both partitions so that a zone
    /// referenced from both shares a single limiter instance. This constructor
    /// builds an isolated partition (its zone runtimes are not shared with any
    /// pre-auth map) and is only used by the unit tests.
    ///
    /// # Errors
    /// Returns an error if an entry references an undefined zone, an invalid
    /// (e.g. zero-limit) zone, an identity-keyed zone bound to an operation
    /// that allows anonymous access, or an identity-keyed zone on a tenant
    /// operation while `auth_disabled` is true. The dry-run consistency check
    /// is skipped here; only [`build_maps`] performs it.
    #[cfg(test)]
    fn from_specs(specs: &[ThrottledRoute], cfg: &ThrottlingSettings) -> Result<Self> {
        let mut rate_zones = HashMap::new();
        let mut inflight_zones = HashMap::new();
        Ok(Self {
            inner: Arc::new(build(
                specs,
                cfg,
                true,
                &mut rate_zones,
                &mut inflight_zones,
            )?),
        })
    }
}

impl ThrottlingMapNoAuth {
    /// Build the pre-auth (`require_security_context = false`) throttling map.
    ///
    /// Prefer [`build_maps`] when constructing both partitions so that a zone
    /// referenced from both shares a single limiter instance. This constructor
    /// builds an isolated partition and is only used by the unit tests.
    ///
    /// # Errors
    /// Returns an error if an entry references an undefined zone, an invalid
    /// zone, or an identity-keyed zone (forbidden before authentication). That
    /// last rule fires first in this partition, so the post-auth identity
    /// rules — an operation that allows anonymous access, or `auth_disabled =
    /// true` — cannot be reached here. The dry-run consistency check is
    /// skipped here; only [`build_maps`] performs it.
    #[cfg(test)]
    fn from_specs(specs: &[ThrottledRoute], cfg: &ThrottlingSettings) -> Result<Self> {
        let mut rate_zones = HashMap::new();
        let mut inflight_zones = HashMap::new();
        Ok(Self {
            inner: Arc::new(build(
                specs,
                cfg,
                false,
                &mut rate_zones,
                &mut inflight_zones,
            )?),
        })
    }
}

/// Build both throttling partitions, sharing zone runtimes across them.
///
/// A single set of zone caches is populated across both the post-auth and
/// pre-auth passes, so any operation referencing the same zone name shares the
/// same `Arc<RateZone>` / `Arc<InFlightZone>` regardless of
/// `require_security_context`. This guarantees a zone's token bucket / in-flight
/// gate is a single instance rather than one per auth partition.
///
/// # Errors
/// Returns an error if any entry references an undefined or invalid zone, an
/// identity-keyed zone from a pre-auth operation, an identity-keyed zone bound
/// to an operation that allows anonymous access, or an identity-keyed zone on
/// a tenant operation while `auth_disabled` is true. A tenant-keyed zone has
/// the same rules and is refused on a platform operation as well. It also fails
/// when one zone is bound by both dry-run and enforced operations. Every
/// configured zone, bound or not, is first checked with [`validate_zones`].
///
/// A host that publishes [`ServiceRateLimits`] also passes the routes to
/// [`ServiceRateLimits::reserve_http`]: this function does not know which zones
/// the service layers took.
pub fn build_maps(
    specs: &[ThrottledRoute],
    cfg: &ThrottlingSettings,
) -> Result<(ThrottlingMap, ThrottlingMapNoAuth, ThrottleKeyPruner)> {
    validate_zones(&cfg.rate_limit_zones, &cfg.in_flight_limit_zones)?;
    check_dry_run_consistency(specs)?;
    let mut rate_zones: HashMap<String, Arc<RateZone>> = HashMap::new();
    let mut inflight_zones: HashMap<String, Arc<InFlightZone>> = HashMap::new();
    let auth = build(specs, cfg, true, &mut rate_zones, &mut inflight_zones)?;
    let noauth = build(specs, cfg, false, &mut rate_zones, &mut inflight_zones)?;
    // These caches hold one deduplicated `Arc` per named zone shared across both
    // partitions, so they are exactly the sets the pruner must sweep.
    let pruner = ThrottleKeyPruner {
        rate_zones: rate_zones.into_values().collect(),
        inflight_zones: inflight_zones.into_values().collect(),
    };
    Ok((
        ThrottlingMap {
            inner: Arc::new(auth),
        },
        ThrottlingMapNoAuth {
            inner: Arc::new(noauth),
        },
        pruner,
    ))
}

/// Owns the throttling zones whose keyed stores require periodic pruning.
///
/// Neither keyed store evicts on the request path: both zone kinds cap growth
/// on admission (`max_keys`, see [`RateZone::admit`] and [`InFlightZone::gate`])
/// and rely on this sweep to drop stale buckets / idle gates and reopen
/// admission. Doing the prune off the hot path avoids
/// turning a distinct-key flood into a per-request all-shard write-locking
/// scan. Call [`ThrottleKeyPruner::spawn`] once the gear's lifecycle token is
/// available.
#[derive(Clone)]
pub struct ThrottleKeyPruner {
    rate_zones: Vec<Arc<RateZone>>,
    inflight_zones: Vec<Arc<InFlightZone>>,
}

impl ThrottleKeyPruner {
    /// Spawn a background task that periodically prunes stale keys from every
    /// throttling zone's keyed store, keeping memory bounded. The task runs
    /// until `cancel` is triggered (gear shutdown) and then exits.
    ///
    /// Returns `None` (spawning nothing) when there are no throttling zones.
    #[must_use]
    pub fn spawn(self, cancel: CancellationToken) -> Option<tokio::task::JoinHandle<()>> {
        if self.rate_zones.is_empty() && self.inflight_zones.is_empty() {
            return None;
        }
        Some(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(KEY_PRUNE_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Consume the immediate first tick so pruning starts one interval in.
            ticker.tick().await;
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    _ = ticker.tick() => {
                        for zone in &self.rate_zones {
                            // Drop buckets that have fully replenished
                            // (indistinguishable from never-seen keys), then
                            // release the reclaimed capacity and reopen
                            // `max_keys` admission.
                            zone.limiter.retain_recent();
                            zone.limiter.shrink_to_fit();
                            zone.reset_admitted();
                        }
                        for zone in &self.inflight_zones {
                            // Drop gates no longer held by an in-flight request
                            // and reopen `max_keys` admission.
                            zone.prune_idle_keys();
                        }
                    }
                }
            }
        }))
    }
}

/// Validate zone definitions on their own, before any route binds them.
///
/// Checks that every zone's limits are non-zero (`rate_limit`, `burst_limit`,
/// `in_flight_limit`, `max_keys`) and that its `response_status_code` is a
/// 4xx or 5xx status. [`build_maps`] runs this first; a host may also call it
/// at config load time to fail before collecting its routes.
///
/// # Errors
/// Returns an error describing the first invalid zone found.
pub fn validate_zones(
    rate_limit_zones: &BTreeMap<String, RateLimitZone>,
    in_flight_limit_zones: &BTreeMap<String, InFlightLimitZone>,
) -> Result<()> {
    for (name, zone) in rate_limit_zones {
        if zone.rate_limit.rps == 0 {
            bail!("rate_limit_zone '{name}': rate_limit must be greater than 0");
        }
        if zone.burst_limit == 0 {
            bail!("rate_limit_zone '{name}': burst_limit must be greater than 0");
        }
        if zone.max_keys == 0 {
            bail!("rate_limit_zone '{name}': max_keys must be greater than 0");
        }
        validate_status(name, zone.response_status_code)?;
    }
    for (name, zone) in in_flight_limit_zones {
        if zone.in_flight_limit == 0 {
            bail!("in_flight_limit_zone '{name}': in_flight_limit must be greater than 0");
        }
        if zone.max_keys == 0 {
            bail!("in_flight_limit_zone '{name}': max_keys must be greater than 0");
        }
        validate_status(name, zone.response_status_code)?;
    }
    Ok(())
}

/// A zone's rejection status must be a valid 4xx or 5xx status.
fn validate_status(zone: &str, status: u16) -> Result<()> {
    let code = StatusCode::from_u16(status)
        .map_err(|_| config_error!("zone '{zone}': invalid response_status_code {status}"))?;
    if !(code.is_client_error() || code.is_server_error()) {
        bail!("zone '{zone}': response_status_code {status} must be a 4xx or 5xx error status");
    }
    Ok(())
}

/// Reject a zone bound by both dry-run and enforced operations.
///
/// Zone state is shared by name, so dry-run traffic would spend the rate
/// tokens and in-flight permits of an enforced operation. Isolating
/// observational state is a design item; until then the binding is refused
/// at startup. The standalone `from_specs` constructors (tests) skip this.
fn check_dry_run_consistency(specs: &[ThrottledRoute]) -> Result<()> {
    let mut seen: HashMap<(&str, &str), (bool, &ThrottledRoute)> = HashMap::new();
    for spec in specs {
        let Some(thr) = spec.throttling.as_ref() else {
            continue;
        };
        let bindings = [
            ("rate_limit", thr.rate_limit_zone.as_deref()),
            ("in_flight_limit", thr.in_flight_limit_zone.as_deref()),
        ];
        for (kind, zone) in bindings {
            let Some(zone) = zone else { continue };
            match seen.get(&(kind, zone)) {
                Some((dry_run, first)) if *dry_run != thr.dry_run => bail!(
                    "throttling: {kind} zone '{zone}' is bound with dry_run={} by {} {} and \
                     dry_run={} by {} {}; a zone must be all dry-run or all enforced",
                    dry_run,
                    first.method,
                    first.path,
                    thr.dry_run,
                    spec.method,
                    spec.path
                ),
                Some(_) => {}
                None => {
                    seen.insert((kind, zone), (thr.dry_run, spec));
                }
            }
        }
    }
    Ok(())
}

/// Shared builder used by both maps, selecting specs by `require_ctx`.
///
/// `rate_zones` / `inflight_zones` are caches shared across partitions so the
/// same named zone resolves to a single `Arc` instance regardless of which
/// partition first builds it.
fn build(
    specs: &[ThrottledRoute],
    cfg: &ThrottlingSettings,
    require_ctx: bool,
    rate_zones: &mut HashMap<String, Arc<RateZone>>,
    inflight_zones: &mut HashMap<String, Arc<InFlightZone>>,
) -> Result<ThrottlingInner> {
    let mut routes: HashMap<ThrottleKey, ThrottlingEntry> = HashMap::new();

    for spec in specs {
        let Some(thr) = spec.throttling.as_ref() else {
            continue;
        };
        if thr.require_security_context != require_ctx {
            continue;
        }

        let rate_zone = if let Some(zone_name) = thr.rate_limit_zone.as_deref() {
            let zcfg = cfg.rate_limit_zones.get(zone_name).ok_or_else(|| {
                config_error!(
                    "throttling: operation {} {} references undefined rate_limit zone '{}'",
                    spec.method,
                    spec.path,
                    zone_name
                )
            })?;
            check_key_type(spec, cfg, require_ctx, zone_name, zcfg.key.key_type)?;
            Some(get_or_build_rate_zone(rate_zones, zone_name, zcfg)?)
        } else {
            None
        };

        let inflight_zone = if let Some(zone_name) = thr.in_flight_limit_zone.as_deref() {
            let zcfg = cfg.in_flight_limit_zones.get(zone_name).ok_or_else(|| {
                config_error!(
                    "throttling: operation {} {} references undefined in_flight_limit zone '{}'",
                    spec.method,
                    spec.path,
                    zone_name
                )
            })?;
            check_key_type(spec, cfg, require_ctx, zone_name, zcfg.key.key_type)?;
            Some(get_or_build_inflight_zone(inflight_zones, zone_name, zcfg))
        } else {
            None
        };

        let key = (spec.method.clone(), spec.path.clone());
        routes.insert(
            key,
            ThrottlingEntry {
                spec: thr.clone(),
                auth: spec.auth,
                rate_zone,
                inflight_zone,
            },
        );
    }

    Ok(ThrottlingInner {
        routes,
        trusted_proxy_hops: cfg.trusted_proxy_hops,
        rejections: Some(rejections_counter(cfg)),
        dry_run: Some(build_counter(
            cfg,
            "throttling.dry_run_rejections",
            "Number of requests that exceeded a throttling limit but were served (dry-run)",
        )),
    })
}

/// The counter of enforced rejections, shared by the HTTP and service paths.
fn rejections_counter(cfg: &ThrottlingSettings) -> Counter<u64> {
    build_counter(
        cfg,
        "throttling.rejections",
        "Number of requests rejected by enforced throttling (429)",
    )
}

/// Build a throttling counter, honoring the configured metrics prefix.
///
/// Instruments are deduplicated by name within a meter, so building this once
/// per partition yields a single time series. Attributes are limited to the
/// low-cardinality `zone`/`kind`; the per-client bucket key is never a label.
fn build_counter(cfg: &ThrottlingSettings, suffix: &str, description: &str) -> Counter<u64> {
    let prefix = cfg.metrics_prefix.trim().trim_end_matches('.');
    let name = if prefix.is_empty() {
        suffix.to_owned()
    } else {
        format!("{prefix}.{suffix}")
    };
    let scope = opentelemetry::InstrumentationScope::builder(cfg.metrics_scope.clone()).build();
    let meter = opentelemetry::global::meter_with_scope(scope);
    meter
        .u64_counter(name)
        .with_description(description.to_owned())
        .build()
}

/// Identity keying is only valid on an authenticated or platform operation,
/// after authentication. Otherwise every client would share one bucket (the
/// anonymous or the `auth_disabled` default subject). A platform operation is
/// allowed even with `auth_disabled`: its caller is still validated by the
/// platform plane, never replaced by the default subject.
///
/// Tenant keying follows the same rules, and is refused on a platform operation
/// too: a platform caller has no tenant. IP and instance keys need no identity.
fn check_key_type(
    spec: &ThrottledRoute,
    cfg: &ThrottlingSettings,
    require_ctx: bool,
    zone: &str,
    kt: KeyType,
) -> Result<()> {
    match kt {
        KeyType::Ip | KeyType::Instance => return Ok(()),
        KeyType::Identity | KeyType::Tenant => {}
    }
    let label = kt.label();
    if !require_ctx {
        bail!(
            "throttling: zone '{zone}' is {label}-keyed but is referenced by a pre-auth \
             (require_security_context=false) operation; {label} keying requires authentication"
        );
    }
    match (spec.auth, kt) {
        (RouteAuth::Anonymous, _) => bail!(
            "throttling: zone '{zone}' is {label}-keyed but operation {} {} allows anonymous \
             access; every anonymous client would share one key",
            spec.method,
            spec.path
        ),
        (RouteAuth::Platform, KeyType::Tenant) => bail!(
            "throttling: zone '{zone}' is tenant-keyed but operation {} {} is \
             platform-authenticated; a platform caller has no tenant",
            spec.method,
            spec.path
        ),
        (RouteAuth::Platform, _) => return Ok(()),
        (RouteAuth::Authenticated, _) => {}
    }
    if cfg.auth_disabled {
        bail!(
            "throttling: zone '{zone}' is {label}-keyed but auth_disabled=true; every request \
             would share one key"
        );
    }
    Ok(())
}

fn get_or_build_rate_zone(
    zones: &mut HashMap<String, Arc<RateZone>>,
    name: &str,
    cfg: &RateLimitZone,
) -> Result<Arc<RateZone>> {
    if let Some(existing) = zones.get(name) {
        return Ok(Arc::clone(existing));
    }
    let zone = Arc::new(build_rate_zone(name, cfg)?);
    zones.insert(name.to_owned(), Arc::clone(&zone));
    Ok(zone)
}

/// A rate zone with fresh limiter state.
fn build_rate_zone(name: &str, cfg: &RateLimitZone) -> Result<RateZone> {
    let rps = NonZeroU32::new(cfg.rate_limit.rps)
        .ok_or_else(|| config_error!("throttling: rate_limit zone '{name}' has rps = 0"))?;
    let burst = NonZeroU32::new(cfg.burst_limit)
        .ok_or_else(|| config_error!("throttling: rate_limit zone '{name}' has burst_limit = 0"))?;
    let limiter = RateLimiter::keyed(Quota::per_second(rps).allow_burst(burst))
        .with_middleware::<StateInformationMiddleware>();
    let policy = HeaderValue::from_str(&format!(
        "\"burst\";q={};w={}",
        cfg.burst_limit, cfg.rate_limit.rps
    ))
    .map_err(|source| ThrottlingConfigError {
        message: "throttling: failed to build RateLimit-Policy header".to_owned(),
        source: Some(source),
    })?;
    Ok(RateZone {
        name: name.to_owned(),
        cfg: cfg.clone(),
        limiter,
        policy,
        admission: RwLock::default(),
    })
}

fn get_or_build_inflight_zone(
    zones: &mut HashMap<String, Arc<InFlightZone>>,
    name: &str,
    cfg: &InFlightLimitZone,
) -> Arc<InFlightZone> {
    if let Some(existing) = zones.get(name) {
        return Arc::clone(existing);
    }
    let zone = Arc::new(InFlightZone {
        name: name.to_owned(),
        cfg: cfg.clone(),
        keys: DashMap::new(),
        tracked: AtomicU64::new(0),
        excluded: cfg.excluded_keys.iter().cloned().collect(),
    });
    zones.insert(name.to_owned(), Arc::clone(&zone));
    zone
}

/// Post-auth throttling middleware (uses [`ThrottlingMap`]).
pub async fn throttling_middleware(map: ThrottlingMap, req: Request, next: Next) -> Response {
    enforce(&map.inner, req, next).await
}

/// Pre-auth throttling middleware (uses [`ThrottlingMapNoAuth`]).
pub async fn throttling_no_auth_middleware(
    map: ThrottlingMapNoAuth,
    req: Request,
    next: Next,
) -> Response {
    enforce(&map.inner, req, next).await
}

async fn enforce(inner: &ThrottlingInner, req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = common::policy_path(&req);
    let key = (method, path);

    let Some(entry) = inner.routes.get(&key) else {
        return next.run(req).await;
    };

    // Rate-limit metadata headers to attach to the *response* once we have one.
    let mut rate_headers: Option<RateHeaders> = None;

    // Rate limiting.
    if let Some(zone) = entry.rate_zone.as_ref() {
        let Some(id) = compute_key(
            zone.cfg.key.key_type,
            entry.auth,
            &req,
            inner.trusted_proxy_hops,
        ) else {
            return missing_context_response(&key, &zone.name, entry.auth);
        };
        // In dry-run mode a refusal is only recorded. A key refused by the
        // `max_keys` cap never reaches the limiter in either mode: it would
        // create keyed-store state past the cap, unbounding memory.
        match zone.charge(&id) {
            Ok(remaining) => {
                rate_headers = Some(RateHeaders {
                    policy: zone.policy.clone(),
                    burst: HeaderValue::from(zone.cfg.burst_limit),
                    remaining: HeaderValue::from(remaining),
                });
            }
            Err(refusal) if entry.spec.dry_run => {
                record_dry_run(inner, &key, &zone.name, refusal.kind(), &id);
            }
            Err(refusal) => {
                record_rejection(inner, &key, &zone.name, refusal.kind(), &id);
                return throttle_response(
                    zone.cfg.response_status_code,
                    Some(refusal.retry_after_seconds()),
                    Some((&zone.policy, zone.cfg.burst_limit)),
                    refusal.kind(),
                );
            }
        }
    }

    // In-flight concurrency limiting.
    if let Some(zone) = entry.inflight_zone.as_ref() {
        let Some(id) = compute_key(
            zone.cfg.key.key_type,
            entry.auth,
            &req,
            inner.trusted_proxy_hops,
        ) else {
            return missing_context_response(&key, &zone.name, entry.auth);
        };
        if !zone.excluded.contains(&id) {
            // `max_keys` admission cap, same contract as the rate zone above:
            // a never-seen key past the cap is refused before it can grow the
            // gate map; dry-run logs and serves without a gate.
            let Some(gate) = zone.gate(&id) else {
                if entry.spec.dry_run {
                    record_dry_run(inner, &key, &zone.name, "max_keys", &id);
                    let mut response = next.run(req).await;
                    apply_rate_headers(&mut response, rate_headers.as_ref());
                    return response;
                }
                record_rejection(inner, &key, &zone.name, "max_keys", &id);
                return throttle_response(
                    zone.cfg.response_status_code,
                    Some(KEY_PRUNE_INTERVAL.as_secs()),
                    None,
                    "max_keys",
                );
            };
            // Dry-run must never delay a request: no backlog wait.
            let permit = if entry.spec.dry_run {
                gate.try_acquire()
            } else {
                gate.acquire(zone.cfg.backlog_timeout).await
            };
            let Some(permit) = permit else {
                if entry.spec.dry_run {
                    // Dry-run: observe but don't enforce. Count, log and serve
                    // the request without holding an in-flight permit.
                    record_dry_run(inner, &key, &zone.name, "in_flight", &id);
                    let mut response = next.run(req).await;
                    apply_rate_headers(&mut response, rate_headers.as_ref());
                    return response;
                }
                record_rejection(inner, &key, &zone.name, "in_flight", &id);
                // Suggest a retry after roughly the backlog wait window, with a
                // sensible floor so clients always get a usable hint.
                let retry_after = zone
                    .cfg
                    .backlog_timeout
                    .as_secs()
                    .max(DEFAULT_IN_FLIGHT_RETRY_AFTER_SECS);
                return throttle_response(
                    zone.cfg.response_status_code,
                    Some(retry_after),
                    None,
                    "in_flight",
                );
            };
            let mut response = next.run(req).await;
            drop(permit);
            apply_rate_headers(&mut response, rate_headers.as_ref());
            return response;
        }
    }

    let mut response = next.run(req).await;
    apply_rate_headers(&mut response, rate_headers.as_ref());
    response
}

/// Rate-limit metadata headers echoed on successful (served) responses.
struct RateHeaders {
    policy: HeaderValue,
    burst: HeaderValue,
    remaining: HeaderValue,
}

/// Attach `RateLimit-*` (and legacy `X-RateLimit-*`) headers to a response.
fn apply_rate_headers(response: &mut Response, rate_headers: Option<&RateHeaders>) {
    let Some(h) = rate_headers else {
        return;
    };
    let headers = response.headers_mut();
    headers.insert("RateLimit-Policy", h.policy.clone());
    headers.insert("RateLimit-Limit", h.burst.clone());
    headers.insert("RateLimit-Remaining", h.remaining.clone());
    // Legacy `X-RateLimit-*` headers for compatibility with the pre-zone limiter.
    headers.insert("X-RateLimit-Limit", h.burst.clone());
    headers.insert("X-RateLimit-Remaining", h.remaining.clone());
}

/// Compute the throttling key for a request according to the zone key type.
///
/// An identity key comes only from the plane of the operation's `auth`, never
/// from the other one:
///
/// - tenant (`Authenticated`): the raw `SecurityContext::subject_id()` UUID;
/// - `Platform`: the [`platform_key`] of the validated `PlatformSecurityContext`.
///
/// Tenant and platform operations may share an identity zone: their keys never
/// collide, and they share the zone's budget, including `max_keys`.
///
/// A tenant key is the [`tenant_key`] of the validated `SecurityContext`, on
/// tenant operations only. An instance key is the constant [`INSTANCE_KEY`].
///
/// Returns `None` when that identity is missing, names no caller or tenant, or
/// the operation's plane cannot provide it. It never falls back to the IP or a
/// shared key. Startup validation guarantees identity and tenant zones run
/// after authentication on operations that can provide the key, so `None` is an
/// invariant violation, not a limit; dry-run does not soften it.
fn compute_key(
    kind: KeyType,
    auth: RouteAuth,
    req: &Request,
    trusted_proxy_hops: usize,
) -> Option<String> {
    match (kind, auth) {
        (KeyType::Ip, _) => Some(client_ip(req, trusted_proxy_hops)),
        (KeyType::Instance, _) => Some(INSTANCE_KEY.to_owned()),
        (KeyType::Tenant, RouteAuth::Authenticated) => req
            .extensions()
            .get::<SecurityContext>()
            .and_then(tenant_key),
        (KeyType::Identity, RouteAuth::Authenticated) => req
            .extensions()
            .get::<SecurityContext>()
            .map(|sc| sc.subject_id().to_string()),
        (KeyType::Identity, RouteAuth::Platform) => req
            .extensions()
            .get::<PlatformSecurityContext>()
            .and_then(|ctx| platform_key(ctx.identity())),
        // Rejected at startup; never key on an anonymous or synthetic context.
        (KeyType::Identity, RouteAuth::Anonymous)
        | (KeyType::Tenant, RouteAuth::Anonymous | RouteAuth::Platform) => None,
    }
}

/// The one key of an instance-keyed zone.
const INSTANCE_KEY: &str = "instance";

/// The tenant key of a validated caller: its raw tenant UUID, or `None` for an
/// anonymous context (nil subject or tenant).
fn tenant_key(ctx: &SecurityContext) -> Option<String> {
    (!ctx.is_anonymous()).then(|| ctx.subject_tenant_id().to_string())
}

/// The subject key of a validated caller, or `None` for an anonymous context.
fn subject_key(ctx: &SecurityContext) -> Option<String> {
    (!ctx.is_anonymous()).then(|| ctx.subject_id().to_string())
}

/// The identity key of a validated platform caller.
///
/// The key names the workload, not its instance, so every replica shares one
/// budget: `platform:k8s:<namespace>/<service_account>` (the pod is dropped),
/// `platform:spiffe:<trust_domain>/<name>` (the version is dropped, so a
/// rolling upgrade does not double the budget) and `platform:shared:<name>`.
/// `%` and `/` in a component are percent-encoded, so the key is unambiguous;
/// a tenant UUID never starts with `platform:`. Identities that name no caller
/// (`OutboundMarker`, `Unknown`, or a variant this build does not know) have
/// no key.
fn platform_key(identity: &PlatformIdentity) -> Option<String> {
    let escape = |part: &str| part.replace('%', "%25").replace('/', "%2F");
    match identity {
        PlatformIdentity::KubernetesServiceAccount {
            namespace,
            service_account,
            ..
        } => Some(format!(
            "platform:k8s:{}/{}",
            escape(namespace),
            escape(service_account)
        )),
        PlatformIdentity::Spiffe {
            trust_domain, name, ..
        } => Some(format!(
            "platform:spiffe:{}/{}",
            escape(trust_domain),
            escape(name)
        )),
        PlatformIdentity::Shared { name } => Some(format!("platform:shared:{}", escape(name))),
        _ => None,
    }
}

/// Internal error for an identity- or tenant-keyed zone reached without the
/// identity of the operation's plane; see [`compute_key`].
fn missing_context_response(key: &ThrottleKey, zone: &str, auth: RouteAuth) -> Response {
    tracing::error!(
        method = %key.0,
        path = %key.1,
        zone,
        auth = ?auth,
        "throttling: zone reached without a keyable identity"
    );
    CanonicalError::internal("throttling: zone reached without a keyable identity")
        .create()
        .into_response()
}

/// Resolve the client IP used as the throttling bucket key: the address of
/// [`client_ip::resolve`](crate::client_ip::resolve), else `"unknown"`.
fn client_ip(req: &Request, trusted_proxy_hops: usize) -> String {
    crate::client_ip::resolve(req, trusted_proxy_hops)
        .map_or_else(|| "unknown".to_owned(), |ip| ip.to_string())
}

/// Build a throttling rejection response.
///
/// `rate_headers` carries `(policy, burst_limit)` for rate-limit rejections so
/// the `RateLimit-*` / legacy `X-RateLimit-Limit` headers are echoed on the
/// error (matching the legacy rate limiter); it is `None` for in-flight
/// rejections, which have no token-bucket policy. `kind` (`rate_limit`,
/// `max_keys`, `in_flight`) is carried in the problem detail and violation so
/// clients can tell the rejections apart; the violation subject stays
/// `throttling`.
fn throttle_response(
    status: u16,
    retry_after_seconds: Option<u64>,
    rate_headers: Option<(&HeaderValue, u32)>,
    kind: &str,
) -> Response {
    let err =
        ApiGatewayGatewayError::resource_exhausted(format!("throttling limit exceeded ({kind})"))
            .with_quota_violation("throttling", format!("{kind} limit exceeded"));
    let err = match retry_after_seconds {
        Some(secs) => err.with_quota_violation_retry_after_seconds(secs).create(),
        None => err.create(),
    };
    let mut response = err.into_response();
    if let Ok(code) = StatusCode::from_u16(status) {
        *response.status_mut() = code;
    }
    let headers = response.headers_mut();
    if let Some((policy, burst_limit)) = rate_headers {
        let burst = HeaderValue::from(burst_limit);
        headers.insert("RateLimit-Policy", policy.clone());
        headers.insert("RateLimit-Limit", burst.clone());
        headers.insert("X-RateLimit-Limit", burst);
    }
    if let Some(secs) = retry_after_seconds
        && let Ok(value) = HeaderValue::from_str(&secs.to_string())
    {
        headers.insert(header::RETRY_AFTER, value);
    }
    response
}

/// Record an enforced throttling rejection: bump the `zone`/`kind` counter and
/// log at `info` so operators have production visibility at the default level.
///
/// The high-cardinality bucket key stays a structured field (`key`) — never in
/// the message body and never a metric attribute. `key` may carry personal
/// data (a client IP or a subject UUID); keeping it a separate field lets a
/// log pipeline redact it or shorten its retention. The request id is attached
/// through the enclosing `http_request` span.
fn record_rejection(inner: &ThrottlingInner, key: &ThrottleKey, zone: &str, kind: &str, id: &str) {
    if let Some(counter) = inner.rejections.as_ref() {
        counter.add(
            1,
            &[
                KeyValue::new("zone", zone.to_owned()),
                KeyValue::new("kind", kind.to_owned()),
            ],
        );
    }
    tracing::info!(
        method = %key.0,
        path = %key.1,
        kind,
        zone,
        key = %id,
        "throttling limit exceeded"
    );
}

/// Record a dry-run event: the request exceeded a limit (`kind` is
/// `rate_limit`, `max_keys` or `in_flight`) but is served because the
/// operation is in dry-run mode. Bumps the `zone`/`kind` dry-run counter and
/// logs at `warn` with the same structured shape as [`record_rejection`],
/// including the personal-data note on the `key` field.
///
/// For `max_keys` the keyed store is deliberately not touched, so it stays
/// capped in observe mode too.
fn record_dry_run(inner: &ThrottlingInner, key: &ThrottleKey, zone: &str, kind: &str, id: &str) {
    if let Some(counter) = inner.dry_run.as_ref() {
        counter.add(
            1,
            &[
                KeyValue::new("zone", zone.to_owned()),
                KeyValue::new("kind", kind.to_owned()),
            ],
        );
    }
    tracing::warn!(
        method = %key.0,
        path = %key.1,
        kind,
        zone,
        key = %id,
        "throttling limit exceeded, serving because of dry-run mode"
    );
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "throttling_tests.rs"]
mod tests;
