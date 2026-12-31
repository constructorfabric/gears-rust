use std::{fmt, time::Duration};

use serde::{Deserialize, Serialize};

use crate::domain::ssrf::SsrfPolicy;

/// Configuration for the OAGW gear.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OagwConfig {
    /// Upstream request timeout. Between 1 and [`MAX_PROXY_TIMEOUT_SECS`].
    #[serde(default = "default_proxy_timeout_secs")]
    pub proxy_timeout_secs: u64,
    /// Largest request body the proxy buffers. Between 1 and
    /// [`MAX_BODY_SIZE_BYTES`].
    #[serde(default = "default_max_body_size_bytes")]
    pub max_body_size_bytes: usize,
    /// How much of a streamed request body is copied while it is sent, so
    /// the request can be resent: after a stale keep-alive connection or a
    /// graceful HTTP/2 `GOAWAY` (idempotent methods only), or an HTTP/2
    /// `REFUSED_STREAM` or `HTTP_1_1_REQUIRED` (any method). A longer body
    /// is not resendable; its copy is freed once it passes the limit. 0
    /// disables the copy. Between 0 and [`MAX_REQUEST_RETRY_BUFFER_BYTES`].
    /// Default: 1 MiB.
    #[serde(default = "default_request_retry_buffer_bytes")]
    pub request_retry_buffer_bytes: usize,
    /// Allow plaintext HTTP upstreams (and HTTP token endpoints). Default:
    /// `false`: an `http` endpoint is then rejected on write, and refused by
    /// the proxy for upstreams stored earlier.
    ///
    /// **FIPS:** allowed under `--features fips` as an explicit opt-in to
    /// plaintext; `toolkit-http` logs a warning for the token-endpoint client.
    #[serde(default)]
    pub allow_http_upstream: bool,
    /// TTL in seconds for cached OAuth2 access tokens.
    /// Default: 300 (5 minutes). Kept short because there is currently no
    /// cache-invalidation mechanism — a revoked or rotated token remains
    /// cached until TTL expiry. Increase only if IdP rate limits require it.
    #[serde(default = "default_token_cache_ttl_secs")]
    pub token_cache_ttl_secs: u64,
    /// Maximum number of entries in the OAuth2 token cache. Must be at least
    /// 1. Default: 10 000.
    #[serde(default = "default_token_cache_capacity")]
    pub token_cache_capacity: usize,
    /// Idle timeout in seconds for WebSocket streaming connections.
    /// A connection with no data in either direction for this duration
    /// will be torn down. Between 1 and [`MAX_PROXY_TIMEOUT_SECS`]. Default: 300 (5 minutes).
    #[serde(default = "default_websocket_idle_timeout_secs")]
    pub websocket_idle_timeout_secs: u64,
    /// Timeout in seconds for announcing a gateway-originated WebSocket close.
    /// On idle timeout or shutdown the gateway gives each leg this long to
    /// accept Close 1001 and half-close. Between 1 and [`MAX_PROXY_TIMEOUT_SECS`]. Default: 5.
    #[serde(default = "default_websocket_close_timeout_secs")]
    pub websocket_close_timeout_secs: u64,
    /// Largest body of an upstream's non-101 answer to a WebSocket upgrade
    /// that the gateway relays, on the SDK (`proxy_request`) and the REST
    /// path alike. A longer body is cut at this many bytes and marked as
    /// truncated (`BodyTruncated` in the SDK response extensions,
    /// `X-OAGW-Body-Truncated: true` in REST). Does not affect frame, message
    /// or tunnel buffer sizes. Between 1 and [`MAX_BODY_SIZE_BYTES`].
    /// Default: 64 KiB.
    #[serde(default = "default_websocket_rejection_body_limit_bytes")]
    pub websocket_rejection_body_limit_bytes: usize,
    /// Idle timeout in seconds for SSE streaming connections.
    /// A stream with no data received from upstream for this duration is
    /// cut with an error, not ended cleanly. Between 1 and
    /// [`MAX_PROXY_TIMEOUT_SECS`]. Default: 300 (5 minutes).
    #[serde(default = "default_streaming_idle_timeout_secs")]
    pub streaming_idle_timeout_secs: u64,
    /// TTL in seconds for cached HTTP protocol version (ALPN) negotiation
    /// results per upstream host. Avoids redundant ALPN re-negotiation on
    /// every connection. Set to 0 to disable the cache entirely (all requests
    /// will use ALPN H2H1 negotiation). Default: 3600 (1 hour).
    #[serde(default = "default_protocol_cache_ttl_secs")]
    pub protocol_cache_ttl_secs: u64,
    /// Whether the upstream/route management REST APIs are enabled.
    /// When `true`, all CRUD endpoints are registered. When `false`, only
    /// read-only endpoints (list / get) are available — write operations
    /// (create / update / delete) are omitted. Default: `true`.
    #[serde(default = "default_true")]
    pub management_api_enabled: bool,
    /// SSRF protection policy. Controls which upstream IPs and hostnames are
    /// blocked. See [`SsrfPolicy`] for available fields.
    /// Default: enabled with built-in deny-list, no extra rules.
    #[serde(default)]
    pub ssrf_policy: SsrfPolicy,
    /// Metrics naming configuration.
    #[serde(default)]
    pub metrics: MetricsConfig,
    /// The registry reconcile on a database backend (ADR-0018 *Startup
    /// Provisioning*).
    #[serde(default)]
    pub registry_provisioning: RegistryProvisioningConfig,
    /// The proxy configuration cache on a database backend (ADR-0020).
    #[serde(default)]
    pub proxy_cache: ProxyCacheConfig,
}

/// The per-replica cache of the configuration the proxy reads. Without a
/// database it has no effect: the in-memory store is read directly.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProxyCacheConfig {
    /// Whether proxy resolution reads through the cache. With `false` every
    /// lookup reads the database, writes publish nothing to the cluster change
    /// log, and no cluster is needed. Set it alike on every replica of one
    /// database: replicas that cache see a non-caching replica's writes only
    /// after the TTL. Default: `true`.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// How long an entry lives: the bound on staleness when a change is not
    /// delivered. Humantime (`60s`). From 1 second to 1 hour. Default:
    /// 60 seconds.
    #[serde(
        default = "default_proxy_cache_ttl",
        with = "toolkit_utils::humantime_serde"
    )]
    pub ttl: Duration,
    /// How long past the TTL an entry may still answer when its reload
    /// fails, so proxying keeps working while the database is down: the
    /// entry is reloaded on use and served only if the reload fails or is
    /// slow. Humantime (`15m`). From 0 (off: an expired entry is never
    /// served) to 24 hours. Default: 15 minutes.
    #[serde(
        default = "default_proxy_cache_max_stale",
        with = "toolkit_utils::humantime_serde"
    )]
    pub max_stale: Duration,
    /// Entries per section (upstream candidates by alias, routes by
    /// upstream); when a section is full the least recently used entry goes. From
    /// 1 to 1 000 000. Default: 10 000.
    #[serde(default = "default_proxy_cache_max_entries")]
    pub max_entries: usize,
}

impl Default for ProxyCacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            ttl: default_proxy_cache_ttl(),
            max_stale: default_proxy_cache_max_stale(),
            max_entries: default_proxy_cache_max_entries(),
        }
    }
}

fn default_proxy_cache_ttl() -> Duration {
    Duration::from_mins(1)
}

fn default_proxy_cache_max_stale() -> Duration {
    Duration::from_mins(15)
}

fn default_proxy_cache_max_entries() -> usize {
    10_000
}

/// Bounds of `proxy_cache.ttl`: below a second the cache barely serves a
/// burst; above an hour a lost change stays visible too long.
const PROXY_CACHE_TTL_MIN: Duration = Duration::from_secs(1);
const PROXY_CACHE_TTL_MAX: Duration = Duration::from_hours(1);

/// Upper bound of `proxy_cache.max_stale`: past a day an outage needs an
/// operator, not configuration this old.
const PROXY_CACHE_MAX_STALE_MAX: Duration = Duration::from_hours(24);

/// Upper bound of `proxy_cache.max_entries`, per section: two sections of a
/// million entries can hold gigabytes, so a larger value is a typo.
const PROXY_CACHE_MAX_ENTRIES_MAX: usize = 1_000_000;

/// The registry reconcile's background task.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistryProvisioningConfig {
    /// The deployment's generation, monotonic across releases and rollbacks
    /// (Helm: `.Release.Revision`). A pod whose generation is older than the
    /// one stored by another pod does not reconcile. Unset: the guard is off
    /// (a startup warning says so), and an older pod can revert newer
    /// registry content. Ignored on the in-memory backend. At most
    /// `i64::MAX` (stored as BIGINT).
    #[serde(default)]
    pub generation: Option<u64>,
    /// How often every pod re-checks the registry state after a run, whatever
    /// its outcome (an unchanged state costs one query), with ±20% jitter.
    /// Humantime (`5m`). From 1 second to 24 hours. Default: 5 minutes. On
    /// the in-memory backend, which has no state row, every re-check
    /// reconciles, writing only what changed.
    #[serde(
        default = "default_recheck_interval",
        with = "toolkit_utils::humantime_serde"
    )]
    pub recheck_interval: Duration,
}

impl Default for RegistryProvisioningConfig {
    fn default() -> Self {
        Self {
            generation: None,
            recheck_interval: default_recheck_interval(),
        }
    }
}

fn default_recheck_interval() -> Duration {
    Duration::from_mins(5)
}

/// Bounds of `registry_provisioning.recheck_interval`: below a second every
/// pod hammers the registry-state row; above a day a reverted or failed
/// state waits too long (and the jitter's arithmetic stays far from
/// `Duration`'s range).
const RECHECK_INTERVAL_MIN: Duration = Duration::from_secs(1);
const RECHECK_INTERVAL_MAX: Duration = Duration::from_hours(24);

/// Metrics configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsConfig {
    /// Metric name prefix. When empty (the default), derived from the gear
    /// name by converting it to `snake_case` (e.g., `"oagw"` → `"oagw"`).
    #[serde(default)]
    pub prefix: String,
}

impl MetricsConfig {
    /// Resolve the effective prefix: explicit config value, or
    /// `snake_case(gear_name)`.
    #[must_use]
    pub fn effective_prefix(&self, gear_name: &str) -> String {
        let trimmed = self.prefix.trim();
        if trimmed.is_empty() {
            heck::ToSnakeCase::to_snake_case(gear_name)
        } else {
            trimmed.to_owned()
        }
    }
}

impl Default for OagwConfig {
    fn default() -> Self {
        Self {
            proxy_timeout_secs: default_proxy_timeout_secs(),
            max_body_size_bytes: default_max_body_size_bytes(),
            request_retry_buffer_bytes: default_request_retry_buffer_bytes(),
            allow_http_upstream: false,
            token_cache_ttl_secs: default_token_cache_ttl_secs(),
            token_cache_capacity: default_token_cache_capacity(),
            websocket_idle_timeout_secs: default_websocket_idle_timeout_secs(),
            websocket_close_timeout_secs: default_websocket_close_timeout_secs(),
            websocket_rejection_body_limit_bytes: default_websocket_rejection_body_limit_bytes(),
            streaming_idle_timeout_secs: default_streaming_idle_timeout_secs(),
            protocol_cache_ttl_secs: default_protocol_cache_ttl_secs(),
            management_api_enabled: true,
            ssrf_policy: SsrfPolicy::default(),
            metrics: MetricsConfig::default(),
            registry_provisioning: RegistryProvisioningConfig::default(),
            proxy_cache: ProxyCacheConfig::default(),
        }
    }
}

fn default_true() -> bool {
    true
}

/// Longest allowed `proxy_timeout_secs`, and the streaming and WebSocket
/// timeouts: a day. A deadline is computed as now plus the timeout, which
/// would overflow for values near `u64::MAX`.
pub const MAX_PROXY_TIMEOUT_SECS: u64 = 24 * 60 * 60;

/// Largest allowed `max_body_size_bytes`: the 100 MiB hard limit of DESIGN
/// (resource exhaustion).
pub const MAX_BODY_SIZE_BYTES: usize = 100 * 1024 * 1024;

/// Largest allowed `request_retry_buffer_bytes`: the copy is held per
/// in-flight request, so it stays well below the body limit.
pub const MAX_REQUEST_RETRY_BUFFER_BYTES: usize = 16 * 1024 * 1024;

fn default_request_retry_buffer_bytes() -> usize {
    1024 * 1024
}

fn default_proxy_timeout_secs() -> u64 {
    30
}

fn default_max_body_size_bytes() -> usize {
    MAX_BODY_SIZE_BYTES
}

fn default_token_cache_ttl_secs() -> u64 {
    300 // 5 minutes — acts as a ceiling; the actual TTL also ends before the token expires
}

fn default_token_cache_capacity() -> usize {
    10_000
}

fn default_websocket_idle_timeout_secs() -> u64 {
    300 // 5 minutes
}

fn default_websocket_close_timeout_secs() -> u64 {
    5
}

/// Default of `websocket_rejection_body_limit_bytes`: 64 KiB.
pub const DEFAULT_WEBSOCKET_REJECTION_BODY_LIMIT_BYTES: usize = 64 * 1024;

fn default_websocket_rejection_body_limit_bytes() -> usize {
    DEFAULT_WEBSOCKET_REJECTION_BODY_LIMIT_BYTES
}

fn default_streaming_idle_timeout_secs() -> u64 {
    300 // 5 minutes — same as websocket idle timeout
}

fn default_protocol_cache_ttl_secs() -> u64 {
    3600 // 1 hour — per spec cpt-cf-oagw-algo-protocol-version-negotiation
}

impl OagwConfig {
    /// Validate configuration values. Returns an error for values that
    /// would cause broken runtime behaviour.
    pub fn validate(&self) -> Result<(), String> {
        // With 0 every proxied request times out, or every body is refused.
        if !(1..=MAX_PROXY_TIMEOUT_SECS).contains(&self.proxy_timeout_secs) {
            return Err(format!(
                "proxy_timeout_secs must be between 1 and {MAX_PROXY_TIMEOUT_SECS}"
            ));
        }
        if !(1..=MAX_BODY_SIZE_BYTES).contains(&self.max_body_size_bytes) {
            return Err(format!(
                "max_body_size_bytes must be between 1 and {MAX_BODY_SIZE_BYTES}"
            ));
        }
        if self.request_retry_buffer_bytes > MAX_REQUEST_RETRY_BUFFER_BYTES {
            return Err(format!(
                "request_retry_buffer_bytes must be at most {MAX_REQUEST_RETRY_BUFFER_BYTES}"
            ));
        }
        if self.token_cache_capacity == 0 {
            return Err("token_cache_capacity must be > 0".to_owned());
        }
        if !(1..=MAX_PROXY_TIMEOUT_SECS).contains(&self.websocket_idle_timeout_secs) {
            return Err(format!(
                "websocket_idle_timeout_secs must be between 1 and {MAX_PROXY_TIMEOUT_SECS}"
            ));
        }
        if !(1..=MAX_PROXY_TIMEOUT_SECS).contains(&self.websocket_close_timeout_secs) {
            return Err(format!(
                "websocket_close_timeout_secs must be between 1 and {MAX_PROXY_TIMEOUT_SECS}"
            ));
        }
        if !(1..=MAX_BODY_SIZE_BYTES).contains(&self.websocket_rejection_body_limit_bytes) {
            return Err(format!(
                "websocket_rejection_body_limit_bytes must be between 1 and {MAX_BODY_SIZE_BYTES}"
            ));
        }
        if !(1..=MAX_PROXY_TIMEOUT_SECS).contains(&self.streaming_idle_timeout_secs) {
            return Err(format!(
                "streaming_idle_timeout_secs must be between 1 and {MAX_PROXY_TIMEOUT_SECS}"
            ));
        }
        let recheck = self.registry_provisioning.recheck_interval;
        if !(RECHECK_INTERVAL_MIN..=RECHECK_INTERVAL_MAX).contains(&recheck) {
            return Err(format!(
                "registry_provisioning.recheck_interval must be between 1s and 24h, got {recheck:?}"
            ));
        }
        if let Some(generation) = self.registry_provisioning.generation
            && i64::try_from(generation).is_err()
        {
            return Err(format!(
                "registry_provisioning.generation must be at most {} (stored as BIGINT), got {generation}",
                i64::MAX
            ));
        }
        let ttl = self.proxy_cache.ttl;
        if !(PROXY_CACHE_TTL_MIN..=PROXY_CACHE_TTL_MAX).contains(&ttl) {
            return Err(format!(
                "proxy_cache.ttl must be between 1s and 1h, got {ttl:?}"
            ));
        }
        let max_stale = self.proxy_cache.max_stale;
        if max_stale > PROXY_CACHE_MAX_STALE_MAX {
            return Err(format!(
                "proxy_cache.max_stale must be at most 24h, got {max_stale:?}"
            ));
        }
        let max_entries = self.proxy_cache.max_entries;
        if max_entries == 0 {
            return Err(format!(
                "proxy_cache.max_entries must be at least 1, got {max_entries}"
            ));
        }
        if max_entries > PROXY_CACHE_MAX_ENTRIES_MAX {
            return Err(format!(
                "proxy_cache.max_entries must be at most {PROXY_CACHE_MAX_ENTRIES_MAX}, got {max_entries}"
            ));
        }
        Ok(())
    }
}

/// Read-only runtime configuration exposed to handlers via `AppState`.
///
/// Derived from [`OagwConfig`] at init time.
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub max_body_size_bytes: usize,
    pub websocket_idle_timeout_secs: u64,
    pub websocket_close_timeout_secs: u64,
    pub streaming_idle_timeout_secs: u64,
    pub management_api_enabled: bool,
}

impl From<&OagwConfig> for RuntimeConfig {
    fn from(cfg: &OagwConfig) -> Self {
        Self {
            max_body_size_bytes: cfg.max_body_size_bytes,
            websocket_idle_timeout_secs: cfg.websocket_idle_timeout_secs,
            websocket_close_timeout_secs: cfg.websocket_close_timeout_secs,
            streaming_idle_timeout_secs: cfg.streaming_idle_timeout_secs,
            management_api_enabled: cfg.management_api_enabled,
        }
    }
}

/// Bundled cache configuration for the OAuth2 token cache.
#[derive(Debug, Clone)]
pub struct TokenCacheConfig {
    pub ttl: Duration,
    pub capacity: usize,
}

impl Default for TokenCacheConfig {
    fn default() -> Self {
        Self {
            ttl: Duration::from_secs(default_token_cache_ttl_secs()),
            capacity: default_token_cache_capacity(),
        }
    }
}

impl From<&OagwConfig> for TokenCacheConfig {
    fn from(cfg: &OagwConfig) -> Self {
        Self {
            ttl: Duration::from_secs(cfg.token_cache_ttl_secs),
            capacity: cfg.token_cache_capacity,
        }
    }
}

impl fmt::Debug for OagwConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OagwConfig")
            .field("proxy_timeout_secs", &self.proxy_timeout_secs)
            .field("max_body_size_bytes", &self.max_body_size_bytes)
            .field(
                "request_retry_buffer_bytes",
                &self.request_retry_buffer_bytes,
            )
            .field("allow_http_upstream", &self.allow_http_upstream)
            .field("token_cache_ttl_secs", &self.token_cache_ttl_secs)
            .field("token_cache_capacity", &self.token_cache_capacity)
            .field(
                "websocket_idle_timeout_secs",
                &self.websocket_idle_timeout_secs,
            )
            .field(
                "websocket_close_timeout_secs",
                &self.websocket_close_timeout_secs,
            )
            .field(
                "websocket_rejection_body_limit_bytes",
                &self.websocket_rejection_body_limit_bytes,
            )
            .field(
                "streaming_idle_timeout_secs",
                &self.streaming_idle_timeout_secs,
            )
            .field("protocol_cache_ttl_secs", &self.protocol_cache_ttl_secs)
            .field("management_api_enabled", &self.management_api_enabled)
            .field("ssrf_policy", &self.ssrf_policy)
            .field("registry_provisioning", &self.registry_provisioning)
            .field("proxy_cache", &self.proxy_cache)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_shows_timeout_and_body_size() {
        let config = OagwConfig::default();
        let debug_output = format!("{config:?}");
        assert!(debug_output.contains("proxy_timeout_secs"));
        assert!(debug_output.contains("max_body_size_bytes"));
    }

    #[test]
    fn token_cache_ttl_defaults_to_300() {
        let config = OagwConfig::default();
        assert_eq!(config.token_cache_ttl_secs, 300);
    }

    #[test]
    fn token_cache_capacity_defaults_to_10000() {
        let config = OagwConfig::default();
        assert_eq!(config.token_cache_capacity, 10_000);
    }

    #[test]
    fn validate_bounds_proxy_timeout_body_limit_and_token_cache() {
        let timeout = OagwConfig {
            proxy_timeout_secs: 0,
            ..Default::default()
        };
        assert!(
            timeout
                .validate()
                .unwrap_err()
                .contains("proxy_timeout_secs")
        );
        let body = OagwConfig {
            max_body_size_bytes: 0,
            ..Default::default()
        };
        assert!(body.validate().unwrap_err().contains("max_body_size_bytes"));
        // Each upper bound, at N+1 and at the type's maximum, names its key.
        let over = |key: &str, config: OagwConfig| {
            let err = config.validate().unwrap_err();
            assert!(err.contains(key), "{key}: {err}");
        };
        for (key, value) in [
            ("proxy_timeout_secs", MAX_PROXY_TIMEOUT_SECS + 1),
            ("proxy_timeout_secs", u64::MAX),
        ] {
            over(
                key,
                OagwConfig {
                    proxy_timeout_secs: value,
                    ..Default::default()
                },
            );
        }
        over(
            "max_body_size_bytes",
            OagwConfig {
                max_body_size_bytes: MAX_BODY_SIZE_BYTES + 1,
                ..Default::default()
            },
        );
        over(
            "request_retry_buffer_bytes",
            OagwConfig {
                request_retry_buffer_bytes: MAX_REQUEST_RETRY_BUFFER_BYTES + 1,
                ..Default::default()
            },
        );
        for request_retry_buffer_bytes in [0, MAX_REQUEST_RETRY_BUFFER_BYTES] {
            assert!(
                OagwConfig {
                    request_retry_buffer_bytes,
                    ..Default::default()
                }
                .validate()
                .is_ok()
            );
        }
        for value in [MAX_PROXY_TIMEOUT_SECS + 1, u64::MAX] {
            over(
                "streaming_idle_timeout_secs",
                OagwConfig {
                    streaming_idle_timeout_secs: value,
                    ..Default::default()
                },
            );
            over(
                "websocket_idle_timeout_secs",
                OagwConfig {
                    websocket_idle_timeout_secs: value,
                    ..Default::default()
                },
            );
            over(
                "websocket_close_timeout_secs",
                OagwConfig {
                    websocket_close_timeout_secs: value,
                    ..Default::default()
                },
            );
        }
        assert!(
            OagwConfig {
                streaming_idle_timeout_secs: MAX_PROXY_TIMEOUT_SECS,
                websocket_idle_timeout_secs: MAX_PROXY_TIMEOUT_SECS,
                websocket_close_timeout_secs: MAX_PROXY_TIMEOUT_SECS,
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
        assert!(
            OagwConfig {
                proxy_timeout_secs: MAX_PROXY_TIMEOUT_SECS,
                max_body_size_bytes: MAX_BODY_SIZE_BYTES,
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
        let cache = OagwConfig {
            token_cache_capacity: 0,
            ..Default::default()
        };
        assert!(
            cache
                .validate()
                .unwrap_err()
                .contains("token_cache_capacity")
        );
    }

    #[test]
    fn validate_rejects_zero_idle_timeout() {
        let config = OagwConfig {
            websocket_idle_timeout_secs: 0,
            ..Default::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_rejects_zero_close_timeout() {
        let config = OagwConfig {
            websocket_close_timeout_secs: 0,
            ..Default::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn websocket_rejection_body_limit_defaults_and_old_config_without_field() {
        assert_eq!(
            OagwConfig::default().websocket_rejection_body_limit_bytes,
            64 * 1024
        );
        // A config written before the field existed still loads, with the default.
        let old: OagwConfig = serde_json::from_str(r#"{"websocket_idle_timeout_secs": 60}"#)
            .expect("old config without the field deserializes");
        assert_eq!(old.websocket_rejection_body_limit_bytes, 64 * 1024);
        let set: OagwConfig =
            serde_json::from_str(r#"{"websocket_rejection_body_limit_bytes": 16}"#).unwrap();
        assert_eq!(set.websocket_rejection_body_limit_bytes, 16);
        assert!(set.validate().is_ok());
    }

    #[test]
    fn validate_bounds_websocket_rejection_body_limit() {
        for bad in [0, MAX_BODY_SIZE_BYTES + 1] {
            let err = OagwConfig {
                websocket_rejection_body_limit_bytes: bad,
                ..Default::default()
            }
            .validate()
            .unwrap_err();
            assert!(
                err.contains("websocket_rejection_body_limit_bytes"),
                "{err}"
            );
        }
        for ok in [1, MAX_BODY_SIZE_BYTES] {
            assert!(
                OagwConfig {
                    websocket_rejection_body_limit_bytes: ok,
                    ..Default::default()
                }
                .validate()
                .is_ok()
            );
        }
    }

    #[test]
    fn validate_accepts_nonzero_timeouts() {
        let config = OagwConfig::default();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn protocol_cache_ttl_defaults_to_3600() {
        let config = OagwConfig::default();
        assert_eq!(config.protocol_cache_ttl_secs, 3600);
    }

    #[test]
    fn streaming_idle_timeout_defaults_to_300() {
        let config = OagwConfig::default();
        assert_eq!(config.streaming_idle_timeout_secs, 300);
    }

    #[test]
    fn validate_rejects_zero_streaming_idle_timeout() {
        let config = OagwConfig {
            streaming_idle_timeout_secs: 0,
            ..Default::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_accepts_zero_protocol_cache_ttl() {
        let config = OagwConfig {
            protocol_cache_ttl_secs: 0,
            ..Default::default()
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn registry_provisioning_defaults_to_no_generation_and_five_minutes() {
        let config = OagwConfig::default();
        assert_eq!(config.registry_provisioning.generation, None);
        assert_eq!(
            config.registry_provisioning.recheck_interval,
            Duration::from_mins(5)
        );
    }

    #[test]
    fn registry_provisioning_reads_generation_and_humantime_interval() {
        let config: OagwConfig = serde_json::from_value(serde_json::json!({
            "registry_provisioning": { "generation": 42, "recheck_interval": "30s" }
        }))
        .unwrap();
        assert_eq!(config.registry_provisioning.generation, Some(42));
        assert_eq!(
            config.registry_provisioning.recheck_interval,
            Duration::from_secs(30)
        );
        let unknown = serde_json::from_value::<OagwConfig>(serde_json::json!({
            "registry_provisioning": { "generations": 1 }
        }));
        assert!(unknown.is_err(), "unknown keys are rejected");
    }

    /// ADR-0018: PERS-LOOP-010.
    #[test]
    fn validate_bounds_the_recheck_interval_from_one_second_to_a_day() {
        let with = |interval| {
            let mut config = OagwConfig::default();
            config.registry_provisioning.recheck_interval = interval;
            config.validate()
        };
        for rejected in [
            Duration::ZERO,
            Duration::from_millis(999),
            Duration::from_hours(24) + Duration::from_secs(1),
            Duration::MAX,
        ] {
            let err = with(rejected).expect_err("out of range");
            assert!(
                err.contains("registry_provisioning.recheck_interval"),
                "{err}"
            );
        }
        for accepted in [
            Duration::from_secs(1),
            Duration::from_mins(5),
            Duration::from_hours(24),
        ] {
            assert_eq!(with(accepted), Ok(()));
        }
    }

    #[test]
    fn validate_rejects_a_generation_beyond_bigint() {
        let with = |generation| {
            let mut config = OagwConfig::default();
            config.registry_provisioning.generation = Some(generation);
            config.validate()
        };
        assert_eq!(with(i64::MAX as u64), Ok(()));
        let err = with(i64::MAX as u64 + 1).expect_err("beyond BIGINT");
        assert!(err.contains("registry_provisioning.generation"), "{err}");
    }

    #[test]
    fn proxy_cache_defaults_to_enabled_one_minute_and_ten_thousand_entries() {
        let config: OagwConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(config.proxy_cache.enabled);
        assert_eq!(config.proxy_cache.ttl, Duration::from_secs(60));
        assert_eq!(config.proxy_cache.max_stale, Duration::from_mins(15));
        assert_eq!(config.proxy_cache.max_entries, 10_000);
        let partial: OagwConfig = serde_json::from_value(serde_json::json!({
            "proxy_cache": { "enabled": false }
        }))
        .unwrap();
        assert!(!partial.proxy_cache.enabled);
        assert_eq!(
            partial.proxy_cache.ttl,
            Duration::from_secs(60),
            "the rest defaults"
        );
        assert_eq!(partial.proxy_cache.max_entries, 10_000);
    }

    #[test]
    fn proxy_cache_reads_a_humantime_ttl_and_rejects_unknown_keys() {
        let config: OagwConfig = serde_json::from_value(serde_json::json!({
            "proxy_cache": { "enabled": true, "ttl": "2m 30s", "max_entries": 5 }
        }))
        .unwrap();
        assert_eq!(config.proxy_cache.ttl, Duration::from_secs(150));
        assert_eq!(config.proxy_cache.max_entries, 5);
        let unknown = serde_json::from_value::<OagwConfig>(serde_json::json!({
            "proxy_cache": { "ttl_secs": 60 }
        }));
        assert!(unknown.is_err(), "unknown keys are rejected");
    }

    #[test]
    fn validate_bounds_the_proxy_cache_ttl_from_one_second_to_an_hour() {
        let with = |ttl| {
            let mut config = OagwConfig::default();
            config.proxy_cache.ttl = ttl;
            config.validate()
        };
        for rejected in [
            Duration::ZERO,
            Duration::from_millis(999),
            Duration::from_hours(1) + Duration::from_millis(1),
        ] {
            let err = with(rejected).expect_err("out of range");
            assert!(err.contains("proxy_cache.ttl"), "{err}");
            assert!(err.contains(&format!("{rejected:?}")), "{err}");
        }
        for accepted in [
            Duration::from_secs(1),
            Duration::from_mins(1),
            Duration::from_hours(1),
        ] {
            assert_eq!(with(accepted), Ok(()));
        }
    }

    #[test]
    fn proxy_cache_reads_a_humantime_max_stale() {
        let config: OagwConfig = serde_json::from_value(serde_json::json!({
            "proxy_cache": { "max_stale": "30m" }
        }))
        .unwrap();
        assert_eq!(config.proxy_cache.max_stale, Duration::from_mins(30));
        let off: OagwConfig = serde_json::from_value(serde_json::json!({
            "proxy_cache": { "max_stale": "0s" }
        }))
        .unwrap();
        assert_eq!(off.proxy_cache.max_stale, Duration::ZERO);
    }

    #[test]
    fn validate_bounds_the_proxy_cache_max_stale_at_a_day() {
        let with = |max_stale| {
            let mut config = OagwConfig::default();
            config.proxy_cache.max_stale = max_stale;
            config.validate()
        };
        for accepted in [
            Duration::ZERO,
            Duration::from_hours(1),
            Duration::from_hours(24),
        ] {
            assert_eq!(with(accepted), Ok(()));
        }
        let rejected = Duration::from_hours(24) + Duration::from_millis(1);
        let err = with(rejected).expect_err("over a day");
        assert!(err.contains("proxy_cache.max_stale"), "{err}");
        assert!(err.contains(&format!("{rejected:?}")), "{err}");
    }

    #[test]
    fn validate_needs_at_least_one_proxy_cache_entry() {
        let with = |max_entries| {
            let mut config = OagwConfig::default();
            config.proxy_cache.max_entries = max_entries;
            config.validate()
        };
        let err = with(0).expect_err("no room");
        assert!(err.contains("proxy_cache.max_entries"), "{err}");
        assert!(err.contains("got 0"), "{err}");
        assert_eq!(with(1), Ok(()));
    }

    #[test]
    fn validate_bounds_the_proxy_cache_entries_at_a_million() {
        let with = |max_entries| {
            let mut config = OagwConfig::default();
            config.proxy_cache.max_entries = max_entries;
            config.validate()
        };
        assert_eq!(with(1_000_000), Ok(()));
        let err = with(1_000_001).expect_err("too many");
        assert!(err.contains("proxy_cache.max_entries"), "{err}");
        assert!(err.contains("got 1000001"), "{err}");
    }

    /// Plaintext upstreams are a deployment opt-in, in FIPS builds too.
    #[test]
    fn validate_accepts_allow_http_upstream() {
        let config = OagwConfig {
            allow_http_upstream: true,
            ..Default::default()
        };
        assert_eq!(config.validate(), Ok(()));
    }
}
