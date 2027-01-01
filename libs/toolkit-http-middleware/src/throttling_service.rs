//! Rate limits a gear charges from its own service layer.
//!
//! The throttling middleware only sees HTTP requests, so an in-process SDK call
//! bypasses it. An operation reachable both ways takes a [`ServiceRateLimiter`]
//! and charges it once, in the service method both entry points call.
//!
//! A rate-limit zone has one enforcement point in a process: the HTTP
//! middleware or the service layer. [`ServiceRateLimits`] refuses the second
//! one while the process starts, so a REST call cannot be counted twice.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use opentelemetry::KeyValue;
use opentelemetry::metrics::Counter;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;

use super::{
    INSTANCE_KEY, KEY_PRUNE_INTERVAL, KeyType, RateLimitZone, RateZone, Result, ThrottledRoute,
    ThrottlingSettings, ZoneRefusal, build_rate_zone, rejections_counter, subject_key, tenant_key,
    validate_zones,
};
use crate::errors::ApiGatewayGatewayError;

/// Status of every service-layer refusal: it leaves the gear as a canonical
/// `resource_exhausted` error, which has one HTTP status.
const SERVICE_REFUSAL_STATUS: u16 = 429;

/// The rate-limit zones of one process, as its service layers use them.
///
/// `api-gateway` registers its instance in the `ClientHub` before any gear's
/// `init`, built from `rate_limit_zones`. Budgets live in this value: two
/// processes never share one, so `N` replicas admit up to `N` times the
/// configured rate.
///
/// The one-enforcement-point rule holds within one registry too. A process
/// without the gateway builds its own with [`ServiceRateLimits::new`]: build it
/// **once**, share it between the gears (register it in the `ClientHub`), and
/// pass the routes of any HTTP throttling to
/// [`reserve_http`](Self::reserve_http). Two registries give one zone two
/// budgets. No registry sees another process, so an edge gateway cannot detect
/// that an out-of-process gear charges a zone of the same name.
pub struct ServiceRateLimits {
    zones: BTreeMap<String, RateLimitZone>,
    auth_disabled: bool,
    rejections: Counter<u64>,
    sweep_interval: Duration,
    claims: Mutex<Claims>,
}

/// Which enforcement point took each zone.
#[derive(Default)]
struct Claims {
    service: HashMap<String, Arc<ServiceZone>>,
    /// Zone name to the first HTTP operation bound to it, for the error text.
    http: HashMap<String, String>,
}

impl fmt::Debug for ServiceRateLimits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceRateLimits")
            .field("zones", &self.zones.keys())
            .field("auth_disabled", &self.auth_disabled)
            .finish_non_exhaustive()
    }
}

impl ServiceRateLimits {
    /// Build the registry from the host's throttling settings.
    ///
    /// # Errors
    /// Returns an error if a zone is invalid (see [`validate_zones`]).
    pub fn new(settings: &ThrottlingSettings) -> Result<Self> {
        validate_zones(&settings.rate_limit_zones, &settings.in_flight_limit_zones)?;
        Ok(Self {
            zones: settings.rate_limit_zones.clone(),
            auth_disabled: settings.auth_disabled,
            rejections: rejections_counter(settings),
            sweep_interval: KEY_PRUNE_INTERVAL,
            claims: Mutex::default(),
        })
    }

    #[cfg(test)]
    pub(super) fn with_sweep_interval(mut self, interval: Duration) -> Self {
        self.sweep_interval = interval;
        self
    }

    /// Take `zone` for the service layer and return its limiter.
    ///
    /// Call it while the gear starts (`init`, `post_init` or `register_rest`).
    /// Every caller naming the same zone gets the same budget.
    ///
    /// # Errors
    /// Returns an error if the zone is undefined, is already bound to an HTTP
    /// operation, is keyed by `ip` (a service call has no client address), is
    /// keyed by `tenant` or `identity` while `auth_disabled` is true (every
    /// caller would share one key), or sets a `response_status_code` other
    /// than 429.
    pub fn limiter(&self, zone: &str) -> Result<ServiceRateLimiter> {
        let Some(cfg) = self.zones.get(zone) else {
            bail!("service rate limit: undefined rate_limit zone '{zone}'");
        };
        let key_type = cfg.key.key_type;
        let key = match key_type {
            KeyType::Ip => bail!(
                "service rate limit: zone '{zone}' is ip-keyed; a service call has no client \
                 address, use a tenant, identity or instance key"
            ),
            KeyType::Tenant | KeyType::Identity if self.auth_disabled => bail!(
                "service rate limit: zone '{zone}' is {}-keyed but auth_disabled=true; every \
                 caller would share one key",
                key_type.label()
            ),
            KeyType::Tenant => ServiceKey::Tenant,
            KeyType::Identity => ServiceKey::Subject,
            KeyType::Instance => ServiceKey::Instance,
        };
        if cfg.response_status_code != SERVICE_REFUSAL_STATUS {
            bail!(
                "service rate limit: zone '{zone}' sets response_status_code {}; the service \
                 layer always answers {SERVICE_REFUSAL_STATUS}",
                cfg.response_status_code
            );
        }

        let mut claims = self.claims();
        if let Some(operation) = claims.http.get(zone) {
            bail!(
                "service rate limit: zone '{zone}' is already enforced over HTTP by {operation}; \
                 a REST call would be counted twice"
            );
        }
        let state = if let Some(existing) = claims.service.get(zone) {
            Arc::clone(existing)
        } else {
            let built = Arc::new(ServiceZone::new(
                build_rate_zone(zone, cfg)?,
                self.sweep_interval,
            ));
            claims.service.insert(zone.to_owned(), Arc::clone(&built));
            built
        };
        Ok(ServiceRateLimiter {
            state,
            key,
            rejections: self.rejections.clone(),
        })
    }

    /// Record the rate-limit zones the host enforces over HTTP for `routes`.
    ///
    /// The host calls it before it serves a router. Repeating it for a rebuilt
    /// router is allowed. In-flight zones are not involved: the service layer
    /// only limits rates.
    ///
    /// # Errors
    /// Returns an error if a route is bound to a zone the service layer took,
    /// in dry-run mode too. Nothing is recorded then.
    pub fn reserve_http(&self, routes: &[ThrottledRoute]) -> Result<()> {
        let bound = || {
            routes.iter().filter_map(|route| {
                let zone = route.throttling.as_ref()?.rate_limit_zone.as_deref()?;
                Some((route, zone))
            })
        };
        let mut claims = self.claims();
        for (route, zone) in bound() {
            if claims.service.contains_key(zone) {
                bail!(
                    "throttling: operation {} {} binds rate_limit zone '{zone}', which a gear \
                     already enforces in its service layer; a REST call would be counted twice",
                    route.method,
                    route.path
                );
            }
        }
        for (route, zone) in bound() {
            claims
                .http
                .entry(zone.to_owned())
                .or_insert_with(|| format!("{} {}", route.method, route.path));
        }
        Ok(())
    }

    /// A panic cannot leave the maps half-written, so a poisoned lock is usable.
    fn claims(&self) -> MutexGuard<'_, Claims> {
        self.claims.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The zone keys a service call can provide.
#[derive(Clone, Copy, Debug)]
enum ServiceKey {
    Tenant,
    Subject,
    Instance,
}

impl ServiceKey {
    /// The caller's key, or `None` for an anonymous context.
    fn of(self, ctx: &SecurityContext) -> Option<String> {
        match self {
            Self::Tenant => tenant_key(ctx),
            Self::Subject => subject_key(ctx),
            Self::Instance => Some(INSTANCE_KEY.to_owned()),
        }
    }
}

/// A rate-limit zone charged from a gear's service layer.
///
/// Clones share one budget.
#[derive(Clone)]
pub struct ServiceRateLimiter {
    state: Arc<ServiceZone>,
    key: ServiceKey,
    rejections: Counter<u64>,
}

impl fmt::Debug for ServiceRateLimiter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceRateLimiter")
            .field("zone", &self.state.zone.name)
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

impl ServiceRateLimiter {
    /// Charge one call to the caller's budget.
    ///
    /// Call it exactly once per operation, in the service method that both the
    /// REST handler and the in-process client call, before any side effect.
    /// Every `Ok` spends one token, also when the operation fails later.
    ///
    /// `ctx` must be the validated context of the caller. A `tenant` zone keys
    /// on its `subject_tenant_id`, an `identity` zone on its `subject_id`; an
    /// `instance` zone does not read it.
    ///
    /// # Errors
    /// Returns [`RateLimitRejection`] when the budget is spent, the zone tracks
    /// `max_keys` busy keys already, or `ctx` is anonymous and the zone needs
    /// an identity.
    pub fn check(&self, ctx: &SecurityContext) -> std::result::Result<(), RateLimitRejection> {
        let zone = &self.state.zone;
        let Some(key) = self.key.of(ctx) else {
            tracing::warn!(
                zone = %zone.name,
                key_type = zone.cfg.key.key_type.label(),
                "service rate limit reached without an authenticated caller"
            );
            return Err(RateLimitRejection::MissingIdentity {
                zone: zone.name.clone(),
            });
        };
        let Err(refusal) = self.state.charge(&key) else {
            return Ok(());
        };
        self.rejections.add(
            1,
            &[
                KeyValue::new("zone", zone.name.clone()),
                KeyValue::new("kind", refusal.kind()),
            ],
        );
        // `key` may identify a subject or a tenant: a field, never message text
        // or a metric attribute (as in the HTTP middleware).
        tracing::info!(
            kind = refusal.kind(),
            zone = %zone.name,
            key = %key,
            "service rate limit exceeded"
        );
        let zone = zone.name.clone();
        Err(match refusal {
            ZoneRefusal::RateLimit {
                retry_after_seconds,
            } => RateLimitRejection::LimitExceeded {
                zone,
                retry_after_seconds,
            },
            ZoneRefusal::MaxKeys => RateLimitRejection::KeyCapacity {
                zone,
                retry_after_seconds: refusal.retry_after_seconds(),
            },
        })
    }
}

/// Why [`ServiceRateLimiter::check`] refused a call.
///
/// `CanonicalError::from` gives the problem the HTTP middleware answers:
/// `resource_exhausted` with a retry hint, or `unauthenticated` for a missing
/// identity. A gear that wants its own resource scope maps the variants itself.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RateLimitRejection {
    /// The key's budget is spent.
    #[error("rate limit of zone '{zone}' exceeded")]
    LimitExceeded {
        /// Zone name.
        zone: String,
        /// Seconds to wait, from the zone's `response_retry_after`.
        retry_after_seconds: u64,
    },
    /// The key is new and the zone already tracks `max_keys` busy keys.
    #[error("key capacity of rate limit zone '{zone}' exceeded")]
    KeyCapacity {
        /// Zone name.
        zone: String,
        /// Seconds until the zone may drop idle keys again.
        retry_after_seconds: u64,
    },
    /// The context names no tenant or subject to key on.
    #[error("rate limit zone '{zone}' needs an authenticated caller")]
    MissingIdentity {
        /// Zone name.
        zone: String,
    },
}

impl From<RateLimitRejection> for CanonicalError {
    fn from(rejection: RateLimitRejection) -> Self {
        let (kind, retry_after_seconds) = match rejection {
            RateLimitRejection::LimitExceeded {
                retry_after_seconds,
                ..
            } => ("rate_limit", retry_after_seconds),
            RateLimitRejection::KeyCapacity {
                retry_after_seconds,
                ..
            } => ("max_keys", retry_after_seconds),
            RateLimitRejection::MissingIdentity { .. } => {
                return Self::unauthenticated()
                    .with_reason("IDENTITY_REQUIRED")
                    .create();
            }
        };
        ApiGatewayGatewayError::resource_exhausted(format!("throttling limit exceeded ({kind})"))
            .with_quota_violation("throttling", format!("{kind} limit exceeded"))
            .with_quota_violation_retry_after_seconds(retry_after_seconds)
            .create()
    }
}

/// A zone with its own sweep, so that a service limiter needs no background
/// task and works the same in every host.
struct ServiceZone {
    zone: RateZone,
    /// Earliest next sweep; `None` before the first one. Held for the whole
    /// sweep, so two sweeps never overlap.
    next_sweep: Mutex<Option<Instant>>,
    sweep_interval: Duration,
}

impl ServiceZone {
    fn new(zone: RateZone, sweep_interval: Duration) -> Self {
        Self {
            zone,
            next_sweep: Mutex::default(),
            sweep_interval,
        }
    }

    /// Charge `key`. A new key refused by `max_keys` is tried once more after a
    /// sweep that freed capacity. Only the sweeping call retries: other new keys
    /// that found the zone full meanwhile are refused.
    fn charge(&self, key: &String) -> std::result::Result<u32, ZoneRefusal> {
        match self.zone.charge(key) {
            Err(ZoneRefusal::MaxKeys) if self.sweep() => self.zone.charge(key),
            result => result,
        }
    }

    /// Drop replenished buckets; `true` when that reopened admission.
    ///
    /// Runs at most once per interval, and only for a full zone, so a flood of
    /// new keys cannot turn every call into a scan. Admission stays closed
    /// while `max_keys` buckets are still in use, which bounds the limiter to
    /// `2 x max_keys` buckets (approximately, see [`RateZone::admit`]). Never
    /// waits: a call that meets a running sweep gets `false`.
    fn sweep(&self) -> bool {
        let mut next_sweep = match self.next_sweep.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        let now = Instant::now();
        if next_sweep.is_some_and(|due| now < due) {
            return false;
        }
        *next_sweep = Some(now + self.sweep_interval);
        self.zone.limiter.retain_recent();
        self.zone.limiter.shrink_to_fit();
        if self.zone.limiter.len() as u64 >= self.zone.cfg.max_keys {
            return false;
        }
        self.zone.reset_admitted();
        true
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "throttling_service_tests.rs"]
mod tests;
