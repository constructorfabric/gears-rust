//! Throttling zone definitions (zone-based, NGINX-style), deserialized from the
//! host's configuration (`rate_limit_zones` / `in_flight_limit_zones`).

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::time::Duration;

/// Default HTTP status of a throttling rejection.
const fn default_throttle_status() -> u16 {
    429
}

/// A steady-state rate expressed as requests-per-second.
///
/// Parsed from the string form `"<n>/s"` (e.g. `"50/s"`). Only the `/s` unit is
/// supported; any other unit is rejected with an explanatory error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateSpec {
    /// Requests per second.
    pub rps: u32,
}

impl<'de> Deserialize<'de> for RateSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        let s = raw.trim();
        let value = s.strip_suffix("/s").ok_or_else(|| {
            de::Error::custom(format!(
                "invalid rate '{s}': only the '/s' (per-second) unit is supported, e.g. '50/s'"
            ))
        })?;
        let rps: u32 = value.trim().parse().map_err(|_| {
            de::Error::custom(format!(
                "invalid rate '{s}': '{value}' is not a valid integer"
            ))
        })?;
        Ok(Self { rps })
    }
}

impl Serialize for RateSpec {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&format!("{}/s", self.rps))
    }
}

/// `Retry-After` response policy for a rate-limit zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RetryAfter {
    /// Compute the retry delay automatically from the limiter state.
    #[default]
    Auto,
    /// Always advertise a fixed number of seconds.
    Seconds(u64),
}

impl<'de> Deserialize<'de> for RetryAfter {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct RetryAfterVisitor;

        impl Visitor<'_> for RetryAfterVisitor {
            type Value = RetryAfter;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("the string \"auto\" or a non-negative integer number of seconds")
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(RetryAfter::Seconds(v))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                u64::try_from(v)
                    .map(RetryAfter::Seconds)
                    .map_err(|_| E::custom("response_retry_after must be non-negative"))
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                if v.eq_ignore_ascii_case("auto") {
                    Ok(RetryAfter::Auto)
                } else {
                    Err(E::custom(format!(
                        "invalid response_retry_after '{v}': expected \"auto\" or a number of seconds"
                    )))
                }
            }
        }

        deserializer.deserialize_any(RetryAfterVisitor)
    }
}

impl Serialize for RetryAfter {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Auto => serializer.serialize_str("auto"),
            Self::Seconds(n) => serializer.serialize_u64(*n),
        }
    }
}

/// The keying strategy used by a throttling zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum KeyType {
    /// Key by the identity the operation's auth plane validated:
    ///
    /// - tenant (`.authenticated()`): the subject UUID
    ///   (`SecurityContext::subject_id()`), e.g.
    ///   `150853ab-322c-455d-9793-8d71bf6973d9`;
    /// - platform (`.platform_authenticated()`): the calling workload, never its
    ///   instance — `platform:k8s:<namespace>/<service_account>`,
    ///   `platform:spiffe:<trust_domain>/<name>` or `platform:shared:<name>`,
    ///   with `%` and `/` in a component percent-encoded.
    ///
    /// Identity keying requires authentication, so identity-keyed zones may only
    /// be referenced by operations marked `require_security_context = true`, and
    /// never by anonymous operations. With `auth_disabled = true` they are
    /// allowed only on platform operations, whose callers are still validated.
    /// A zone may serve both planes: their keys never collide, and they share
    /// its budget, including `max_keys`; use separate zones to isolate them.
    Identity,
    /// Key by client IP address. Usable before authentication.
    Ip,
    /// Key by the caller's tenant: the raw UUID of the validated
    /// `SecurityContext::subject_tenant_id()`, never a header or a parameter.
    /// All subjects of a tenant share one budget.
    ///
    /// Only for tenant-authenticated (`.authenticated()`) operations marked
    /// `require_security_context = true`, and not with `auth_disabled = true`.
    /// Platform callers have no tenant, so platform operations are refused too.
    Tenant,
    /// One key for the whole zone, so all its callers share one budget.
    ///
    /// The budget belongs to this process. Replicas do not coordinate: `N`
    /// replicas together admit up to `N` times the configured limit. Usable on
    /// every operation, before authentication too. The key is `instance`.
    ///
    /// A binding with `require_security_context = false` lets unauthenticated
    /// requests spend this one budget, so one client can lock out every caller.
    /// On an operation that authenticates, set `require_security_context = true`;
    /// limit unauthenticated traffic with an [`Ip`](Self::Ip) zone.
    Instance,
}

impl KeyType {
    /// The configuration name of the strategy, for messages and logs.
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Identity => "identity",
            Self::Ip => "ip",
            Self::Tenant => "tenant",
            Self::Instance => "instance",
        }
    }
}

/// Key configuration block for a zone (`key: { type: identity }`).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct KeyConfig {
    /// Keying strategy.
    #[serde(rename = "type")]
    pub key_type: KeyType,
}

/// A rate-limit zone definition.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimitZone {
    /// Steady-state rate (e.g. `50/s`).
    pub rate_limit: RateSpec,
    /// Maximum burst size (token-bucket capacity).
    pub burst_limit: u32,
    /// HTTP status returned when the limit is exceeded.
    #[serde(default = "default_throttle_status")]
    pub response_status_code: u16,
    /// `Retry-After` policy.
    #[serde(default)]
    pub response_retry_after: RetryAfter,
    /// Keying strategy.
    pub key: KeyConfig,
    /// Cap on distinct keys tracked at once (approximate). Requests with a new
    /// key beyond the cap are rejected with `response_status_code` until the
    /// periodic prune drops stale keys and reopens admission.
    pub max_keys: u64,
}

/// An in-flight (concurrency) limit zone definition.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InFlightLimitZone {
    /// Maximum number of concurrently in-flight requests per key.
    pub in_flight_limit: u32,
    /// Maximum number of queued (waiting) requests per key.
    pub backlog_limit: u32,
    /// Maximum time a request may wait in the backlog before rejection.
    #[serde(with = "humantime_serde")]
    pub backlog_timeout: Duration,
    /// HTTP status returned when the limit is exceeded.
    #[serde(default = "default_throttle_status")]
    pub response_status_code: u16,
    /// Keying strategy.
    pub key: KeyConfig,
    /// Cap on distinct keys tracked at once (approximate). Requests with a new
    /// key beyond the cap are rejected with `response_status_code` until the
    /// periodic prune drops gates not held by an in-flight request and reopens
    /// admission (a held gate is never evicted, so a cap filled by live
    /// requests stays closed until they finish).
    pub max_keys: u64,
    /// Keys that bypass this zone entirely (e.g. privileged identities), in the
    /// zone's key format (see [`KeyType`]): a client IP, a tenant subject UUID,
    /// a `platform:` workload key, or a tenant UUID.
    #[serde(default)]
    pub excluded_keys: Vec<String>,
}
