//! `ClientWiring` — typed config schema consumed by `#[toolkit::provides]`.
//!
//! Lives outside the feature-gated `runtime` module so the deserialization
//! itself is always available: any module loaded into the host must be able
//! to parse its wiring config regardless of which transport features its
//! provider SDK compiled in. The actual conversion to a runtime
//! [`ClientConfig`](crate::runtime::config::ClientConfig) is gated on
//! `runtime-client`.

use std::time::Duration;

use serde::Deserialize;

/// Fine-tuning knobs forwarded to the transport client when a remote
/// transport is selected. All fields are optional — missing values fall
/// back to the SDK defaults baked into
/// [`ClientConfig`](crate::runtime::config::ClientConfig).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ClientTuning {
    /// Per-call request deadline (e.g., `"5s"`, `"500ms"`).
    #[serde(default, with = "toolkit_utils::humantime_serde::option")]
    pub timeout: Option<Duration>,

    /// Override for the retry policy applied to `#[retryable]` methods.
    #[serde(default)]
    pub retry: Option<RetrySettings>,

    /// Override for the stream reconnect policy, of any framing.
    ///
    /// `alias = "sse_reconnect"` keeps already-deployed config files working:
    /// this struct has no `rename_all`, so the Rust field name *is* the JSON
    /// key, and the field was called `sse_reconnect` before the policy covered
    /// framings other than SSE.
    ///
    /// Supplying **both** `stream_reconnect` and `sse_reconnect` is rejected as
    /// a duplicate field — the two name the same field — so a config that adds
    /// the new key without removing the legacy one fails loudly at parse time
    /// rather than silently honouring one and dropping the other. This holds
    /// even though the field is `#[serde(flatten)]`-ed into [`ClientWiring`].
    #[serde(default, alias = "sse_reconnect")]
    pub stream_reconnect: Option<ReconnectSettings>,

    /// Reject plaintext `http://` endpoints.
    ///
    /// Defaults to `false` (the in-mesh convention), or `true` when
    /// `toolkit-http/fips` is enabled; there `require_tls: false` is the
    /// explicit opt-in to plaintext and logs a warning. Without this knob a
    /// discovery-resolved client always got the default, so a consumer talking
    /// to an endpoint outside a trusted boundary had no way to demand TLS —
    /// while forwarding a tenant bearer token over it.
    #[serde(default)]
    pub require_tls: Option<bool>,

    /// Circuit breaker for each endpoint this client calls. Missing keeps the
    /// defaults (on: opens when at least half of at least 10 calls in 30s
    /// failed at the transport level, open for 10s, then one probe);
    /// `{ enabled: false }` turns it off. Unknown keys and invalid values are
    /// rejected at parse time.
    #[cfg(feature = "runtime-client")]
    #[serde(default)]
    pub circuit_breaker: Option<toolkit_resilience::circuit_breaker::CircuitBreakerConfig>,

    /// Max idle keep-alive connections per upstream host. Raise this to at least
    /// the expected per-upstream request concurrency so HTTP/1.1 connections are
    /// reused instead of churned under load. Missing keeps the SDK default
    /// ([`ClientConfig::pool_max_idle_per_host`](crate::runtime::config::ClientConfig::pool_max_idle_per_host)).
    ///
    /// **REST transport only.** A gRPC client accepts this key but it has no
    /// effect (a warning is logged when such a client is wired).
    #[serde(default)]
    pub pool_max_idle_per_host: Option<usize>,

    /// How long idle keep-alive connections are retained (e.g. `"90s"`, `"2m"`)
    /// before being closed and reopened on the next request. Companion of
    /// `pool_max_idle_per_host`; raise it above the gap between successive bursts
    /// to a given upstream to keep connections warm. Missing keeps the SDK
    /// default ([`ClientConfig::pool_idle_timeout`](crate::runtime::config::ClientConfig::pool_idle_timeout)).
    ///
    /// **REST transport only** (see `pool_max_idle_per_host`).
    #[serde(default, with = "toolkit_utils::humantime_serde::option")]
    pub pool_idle_timeout: Option<Duration>,

    /// Max concurrent in-flight requests through this client at once. Requests
    /// beyond the cap are shed immediately (`HttpError::Overloaded`). Keep it at
    /// or above `pool_max_idle_per_host` so the pool can be fully reused. Missing
    /// keeps the SDK default
    /// ([`ClientConfig::max_concurrent_requests`](crate::runtime::config::ClientConfig::max_concurrent_requests)).
    ///
    /// **REST transport only** (see `pool_max_idle_per_host`).
    #[serde(default)]
    pub max_concurrent_requests: Option<usize>,

    /// Platform-plane credential source forwarded onto the built
    /// [`ClientConfig`](crate::runtime::config::ClientConfig). Injected by the
    /// runtime's proxy-wiring phase, never from config (`#[serde(skip)]`); gated
    /// on `runtime-client` since the type lives there.
    #[cfg(feature = "runtime-client")]
    #[serde(skip)]
    pub internal_token_provider: Option<crate::runtime::config::InternalTokenProvider>,
}

impl ClientTuning {
    /// Every key a [`ClientTuning`] reads. It is flattened into
    /// [`ConsumerWiring`] and [`ClientWiring`], so serde cannot reject unknown
    /// keys there; the config reader checks against this list instead.
    pub const KEYS: &'static [&'static str] = &[
        "timeout",
        "retry",
        "stream_reconnect",
        "sse_reconnect",
        "require_tls",
        "circuit_breaker",
        "pool_max_idle_per_host",
        "pool_idle_timeout",
        "max_concurrent_requests",
    ];

    /// The knobs set on this tuning that a gRPC client does not apply.
    ///
    /// Used to warn when a gRPC client is wired: it reads the endpoint,
    /// `timeout`, `retry`, `require_tls` and `circuit_breaker`. The pool and
    /// concurrency knobs are REST-only, and gRPC streams do not reconnect yet,
    /// so `stream_reconnect` (or `sse_reconnect`) is not applied either.
    /// Returns their names (empty when none are set).
    #[must_use]
    pub fn grpc_ignored_knobs(&self) -> Vec<&'static str> {
        let mut set = Vec::new();
        if self.stream_reconnect.is_some() {
            set.push("stream_reconnect");
        }
        if self.pool_max_idle_per_host.is_some() {
            set.push("pool_max_idle_per_host");
        }
        if self.pool_idle_timeout.is_some() {
            set.push("pool_idle_timeout");
        }
        if self.max_concurrent_requests.is_some() {
            set.push("max_concurrent_requests");
        }
        set
    }
}

/// Deserializable mirror of
/// [`RetryConfig`](crate::runtime::config::RetryConfig). All fields optional;
/// missing values keep the runtime default.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetrySettings {
    pub max_attempts: Option<u32>,
    #[serde(default, with = "toolkit_utils::humantime_serde::option")]
    pub base_delay: Option<Duration>,
    #[serde(default, with = "toolkit_utils::humantime_serde::option")]
    pub max_delay: Option<Duration>,
    pub multiplier: Option<f64>,
}

/// Deserializable mirror of
/// [`ReconnectConfig`](crate::runtime::config::ReconnectConfig).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReconnectSettings {
    pub max_attempts: Option<u32>,
    #[serde(default, with = "toolkit_utils::humantime_serde::option")]
    pub base_delay: Option<Duration>,
    #[serde(default, with = "toolkit_utils::humantime_serde::option")]
    pub max_delay: Option<Duration>,
}

/// Transport choice + endpoint + tuning for one provided contract.
///
/// Read by `#[toolkit::provides]` from
/// `gears.<gear>.clients.provides.<contract_snake>`, with
/// `gears.<gear>.clients.defaults` merged under it. If the key is absent the
/// wiring defaults to [`ClientWiring::Local`].
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase", tag = "transport")]
pub enum ClientWiring {
    /// In-process. The provider gear's local factory is invoked.
    #[default]
    Local,
    /// Generated REST client points at `endpoint`, an absolute URI.
    Rest {
        #[serde(deserialize_with = "deserialize_endpoint")]
        endpoint: String,
        #[serde(default, flatten)]
        tuning: ClientTuning,
    },
    /// Generated gRPC client connects to `endpoint`, an absolute URI.
    Grpc {
        #[serde(deserialize_with = "deserialize_endpoint")]
        endpoint: String,
        #[serde(default, flatten)]
        tuning: ClientTuning,
    },
}

/// Transport of a consumer's remote client: the value of
/// `clients.consumes.<dep>.transport` (contract-binding ADR-0004, "Client
/// entries").
///
/// Picks among the transports `#[toolkit::consumes(transports = [...])]`
/// compiled in. There is no `local`: a provider in the process is used when it
/// is there, whatever the entry says.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteTransport {
    /// The contract's `<Contract>RestResolvingClient`, resolved by gear name.
    Rest,
    /// The contract's `<Contract>GrpcResolvingClient`, resolved by gRPC
    /// service name.
    Grpc,
}

impl RemoteTransport {
    /// Every value, in the order config errors list them.
    pub const ALL: &'static [Self] = &[Self::Rest, Self::Grpc];

    /// The config spelling: `rest` or `grpc`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rest => "rest",
            Self::Grpc => "grpc",
        }
    }

    /// The value spelled `s` in config, if any.
    #[must_use]
    pub fn from_config(s: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|t| t.as_str() == s)
    }
}

impl std::fmt::Display for RemoteTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether `s` is an absolute URI (scheme + authority) — the shape a usable
/// static endpoint must have. A bare host, relative path or empty string
/// would otherwise be marked resolved with no probe (`/readyz` 200 while every
/// call fails). Enforced at parse time for [`ConsumerWiring`]'s `endpoint` and
/// `grpc_endpoint` and for the `endpoint` of [`ClientWiring::Rest`] and
/// [`ClientWiring::Grpc`], whose process-wide client consumers treat as
/// resolved at wiring time.
#[must_use]
pub fn is_absolute_endpoint(s: &str) -> bool {
    s.parse::<http::Uri>()
        .is_ok_and(|uri| uri.scheme().is_some() && uri.authority().is_some())
}

/// The message for an endpoint that is not an absolute URI.
#[must_use]
pub fn not_absolute_message(endpoint: &str) -> String {
    format!("`{endpoint}` is not an absolute URI (needs scheme + host, e.g. `http://host:port`)")
}

/// `deserialize_with` for the `endpoint` of [`ClientWiring::Rest`] and
/// [`ClientWiring::Grpc`]: rejects a value that is not an absolute URI.
fn deserialize_endpoint<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let endpoint = String::deserialize(deserializer)?;
    if !is_absolute_endpoint(&endpoint) {
        return Err(serde::de::Error::custom(not_absolute_message(&endpoint)));
    }
    Ok(endpoint)
}

/// `deserialize_with` for [`ConsumerWiring::endpoint`]: keeps the field a plain
/// `Option<String>` while rejecting a present, non-absolute value at parse time
/// (see [`is_absolute_endpoint`]).
fn deserialize_optional_endpoint<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let endpoint = Option::<String>::deserialize(deserializer)?;
    if let Some(ref s) = endpoint
        && !is_absolute_endpoint(s)
    {
        return Err(serde::de::Error::custom(not_absolute_message(s)));
    }
    Ok(endpoint)
}

/// Consumer-side wiring for one dependency, read from
/// `gears.<owner>.clients.consumes.<dep>` (with `gears.<owner>.clients.defaults`
/// merged under it) by the runtime's proxy-wiring phase and applied to the
/// directory-resolving client that `#[toolkit::consumes]` registers.
///
/// An object with an optional `transport`, an optional `endpoint` (omit to
/// keep discovery) plus a flattened [`ClientTuning`]:
///
/// ```yaml
/// clients:
///   consumes:
///     api-contracts:
///       timeout: "5s"
///       max_concurrent_requests: 256
///       # transport: grpc               # optional; one of the transports compiled in
///       # endpoint: "http://..."        # optional; address of the transport in use
///       # grpc_endpoint: "http://..."   # deprecated; for a gear on both transports
///       # options: { ... }              # optional; schema owned by the contract's SDK
/// ```
///
/// `transport` picks among the transports the code compiled in
/// (`#[toolkit::consumes(.., transports = [rest, grpc])]`); without it the
/// code's `transport =` applies. A transport no contract of the dependency
/// compiled in is a boot error. Unlike [`ClientWiring`] it is not a tag: the
/// entry is the same object for either value, and a co-located provider still
/// wins. A gRPC client uses `grpc_endpoint` when set, else `endpoint`; it
/// ignores the REST-only pool and concurrency knobs and `stream_reconnect`
/// (see [`ClientTuning::grpc_ignored_knobs`]).
///
/// Must be an object; a bare `<dep>: "http://host"` string (the old shape) is
/// rejected at parse time — use the `endpoint` field.
///
/// `#[non_exhaustive]`: outside this crate, get one by deserializing an entry
/// or from [`Default`], then set the public fields.
#[derive(Clone, Debug, Default, Deserialize)]
#[non_exhaustive]
pub struct ConsumerWiring {
    /// Static-endpoint override (ADR-0004 dev/test escape hatch): when set, the
    /// dep is wired to this fixed endpoint instead of being discovered. Rejected
    /// at parse time unless it is an absolute URI (see [`is_absolute_endpoint`]).
    ///
    /// The address of the transport in use: REST lookups get it, and so do
    /// gRPC lookups when `grpc_endpoint` is not set.
    #[serde(default, deserialize_with = "deserialize_optional_endpoint")]
    pub endpoint: Option<String>,
    /// Static-endpoint override for gRPC clients of this dep. Deprecated: only
    /// a gear that consumes the dep over both REST and gRPC at once needs it,
    /// next to `endpoint` for REST; otherwise `endpoint` is the address of the
    /// transport in use. When set it still wins for gRPC. Validated like
    /// `endpoint`.
    #[serde(default, deserialize_with = "deserialize_optional_endpoint")]
    pub grpc_endpoint: Option<String>,
    /// Transport of the client (`rest` or `grpc`), among those the code
    /// compiled in; `None` keeps the code's default.
    #[serde(default)]
    pub transport: Option<RemoteTransport>,
    /// Client options (`clients.consumes.<dep>.options`): owned by the SDK of
    /// the consumed contract, which parses and validates them
    /// (`runtime::client_options::ConsumedClient`, feature `runtime-client`).
    /// Kept unparsed here; `None` when the entry has no `options`.
    #[serde(default)]
    pub options: Option<serde_json::Value>,
    /// Client tuning, flattened into the same map as `endpoint`.
    #[serde(default, flatten)]
    pub tuning: ClientTuning,
}

impl ConsumerWiring {
    /// Split the wiring into its static-endpoint override (if any) and the
    /// [`ClientTuning`] to apply.
    #[must_use]
    pub fn into_parts(self) -> (Option<String>, ClientTuning) {
        (self.endpoint, self.tuning)
    }
}

#[cfg(feature = "runtime-client")]
impl ClientTuning {
    /// `require_tls` with the default applied: an unset value is `false`, or
    /// `true` when `toolkit-http/fips` is on. Use this instead of reading the
    /// `Option` directly; [`Self::apply_to`] resolves it the same way.
    #[must_use]
    pub fn effective_require_tls(&self) -> bool {
        self.require_tls
            .unwrap_or_else(crate::runtime::config::default_require_tls)
    }

    /// Apply tuning overrides onto a fresh [`ClientConfig`] built from `endpoint`.
    #[must_use]
    pub fn apply_to(&self, endpoint: impl Into<String>) -> crate::runtime::config::ClientConfig {
        use crate::runtime::config::{ClientConfig, ReconnectConfig, RetryConfig};

        let mut cfg = ClientConfig::new(endpoint);
        if let Some(timeout) = self.timeout {
            cfg = cfg.with_timeout(timeout);
        }
        if let Some(ref r) = self.retry {
            let base = cfg.retry.clone();
            cfg = cfg.with_retry(RetryConfig {
                max_attempts: r.max_attempts.unwrap_or(base.max_attempts),
                base_delay: r.base_delay.unwrap_or(base.base_delay),
                max_delay: r.max_delay.unwrap_or(base.max_delay),
                multiplier: r.multiplier.unwrap_or(base.multiplier),
            });
        }
        if let Some(ref s) = self.stream_reconnect {
            let base = cfg.stream_reconnect.clone();
            cfg = cfg.with_stream_reconnect(ReconnectConfig {
                max_attempts: s.max_attempts.unwrap_or(base.max_attempts),
                base_delay: s.base_delay.unwrap_or(base.base_delay),
                max_delay: s.max_delay.unwrap_or(base.max_delay),
                // Not exposed as wiring keys yet; inherit the base policy.
                min_healthy_uptime: base.min_healthy_uptime,
                max_total_reopens: base.max_total_reopens,
            });
        }
        if let Some(require_tls) = self.require_tls {
            cfg = cfg.with_require_tls(require_tls);
        }
        if let Some(max) = self.pool_max_idle_per_host {
            cfg = cfg.with_pool_max_idle_per_host(max);
        }
        if let Some(timeout) = self.pool_idle_timeout {
            cfg = cfg.with_pool_idle_timeout(Some(timeout));
        }
        if let Some(max) = self.max_concurrent_requests {
            cfg = cfg.with_max_concurrent_requests(Some(max));
        }
        cfg = cfg.with_internal_token_provider(self.internal_token_provider.clone());
        cfg
    }

    /// The circuit breaker this tuning asks for, named `name` in logs and
    /// rejections; `None` when it is turned off.
    #[must_use]
    pub fn circuit_breaker_for(
        &self,
        name: &str,
    ) -> Option<std::sync::Arc<toolkit_resilience::circuit_breaker::CircuitBreaker>> {
        use toolkit_resilience::circuit_breaker::{CircuitBreaker, CircuitBreakerConfig};

        let config = self.circuit_breaker.clone().unwrap_or_default();
        if !config.enabled() {
            return None;
        }
        // Parsed configs are validated already; a hand-built invalid one runs
        // with the defaults rather than without a breaker.
        let breaker = CircuitBreaker::new(config).or_else(|err| {
            tracing::warn!(breaker = name, error = %err, "invalid circuit breaker config; using defaults");
            CircuitBreaker::new(CircuitBreakerConfig::default())
        });
        breaker.ok().map(|b| std::sync::Arc::new(b.with_name(name)))
    }

    /// Attach the platform-plane credential source forwarded onto the built
    /// [`ClientConfig`](crate::runtime::config::ClientConfig). Used by the
    /// proxy-wiring phase to thread the process credential into a
    /// directory-resolving (`#[toolkit::consumes]`) client.
    #[must_use]
    pub fn with_internal_token_provider(
        mut self,
        provider: Option<crate::runtime::config::InternalTokenProvider>,
    ) -> Self {
        self.internal_token_provider = provider;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A static override is only usable if it is an absolute URI. An empty string,
    /// a bare host, or a relative path would otherwise reach the wiring code, take
    /// the static branch, and mark the dep resolved with no probe — 200 on
    /// `/readyz` while every call fails.
    #[test]
    fn is_absolute_endpoint_accepts_only_scheme_plus_authority() {
        assert!(is_absolute_endpoint("http://host:8081"));
        assert!(is_absolute_endpoint("https://billing.svc/base"));
        assert!(!is_absolute_endpoint(""));
        assert!(!is_absolute_endpoint("billing"));
        assert!(!is_absolute_endpoint("/path/only"));
        assert!(!is_absolute_endpoint("not a uri"));
    }

    /// `ConsumerWiring` validates the endpoint at parse time: a present-but-invalid
    /// value fails to deserialize (rather than yielding an unchecked string), the
    /// valid value survives verbatim, and an omitted `endpoint` keeps discovery
    /// while still parsing the tuning.
    #[test]
    fn consumer_wiring_validates_endpoint_on_deserialize() {
        let ok: ConsumerWiring = serde_json::from_value(serde_json::json!({
            "endpoint": "http://billing:8080",
            "max_concurrent_requests": 256
        }))
        .expect("valid absolute endpoint must parse");
        let (endpoint, tuning) = ok.into_parts();
        assert_eq!(endpoint.as_deref(), Some("http://billing:8080"));
        assert_eq!(tuning.max_concurrent_requests, Some(256));

        assert!(
            serde_json::from_value::<ConsumerWiring>(serde_json::json!({ "endpoint": "" }))
                .is_err(),
            "an empty endpoint must be rejected at deserialize time"
        );
        assert!(
            serde_json::from_value::<ConsumerWiring>(serde_json::json!({ "endpoint": "billing" }))
                .is_err(),
            "a bare host must be rejected at deserialize time"
        );

        let no_endpoint: ConsumerWiring =
            serde_json::from_value(serde_json::json!({ "max_concurrent_requests": 1 }))
                .expect("omitted endpoint keeps discovery");
        assert_eq!(no_endpoint.endpoint, None);
        assert_eq!(no_endpoint.tuning.max_concurrent_requests, Some(1));
    }

    /// A provided REST or gRPC client needs an absolute `endpoint`: its
    /// consumers treat it as resolved at wiring time.
    #[test]
    fn client_wiring_validates_endpoint_on_deserialize() {
        for transport in ["rest", "grpc"] {
            let ok: ClientWiring = serde_json::from_value(serde_json::json!({
                "transport": transport,
                "endpoint": "http://payments:8080",
                "timeout": "1s"
            }))
            .expect(transport);
            assert!(!matches!(ok, ClientWiring::Local), "{transport}");
            for bad in ["", "x", "payments:8080", "/path"] {
                let err = serde_json::from_value::<ClientWiring>(serde_json::json!({
                    "transport": transport,
                    "endpoint": bad
                }))
                .expect_err(bad)
                .to_string();
                assert!(
                    err.contains("is not an absolute URI"),
                    "{transport} {bad}: {err}"
                );
            }
        }
    }

    /// `transport` takes `rest` or `grpc`; anything else, `local` included,
    /// does not parse, and an entry without it keeps the code's default.
    #[test]
    fn consumer_wiring_parses_transport() {
        for (value, expected) in [
            ("rest", RemoteTransport::Rest),
            ("grpc", RemoteTransport::Grpc),
        ] {
            let wiring: ConsumerWiring = serde_json::from_value(serde_json::json!({
                "transport": value,
                "timeout": "1s"
            }))
            .expect(value);
            assert_eq!(wiring.transport, Some(expected));
            assert_eq!(expected.as_str(), value);
            assert_eq!(RemoteTransport::from_config(value), Some(expected));
        }
        for bad in ["local", "REST", "soap"] {
            assert!(
                serde_json::from_value::<ConsumerWiring>(serde_json::json!({ "transport": bad }))
                    .is_err(),
                "{bad}"
            );
            assert_eq!(RemoteTransport::from_config(bad), None);
        }
        let none: ConsumerWiring =
            serde_json::from_value(serde_json::json!({ "timeout": "1s" })).expect("no transport");
        assert_eq!(none.transport, None);
    }

    /// `options` is kept as an unparsed block next to the flattened tuning; it
    /// is not mistaken for a tuning key, and an entry without it has none.
    #[test]
    fn consumer_wiring_keeps_options_unparsed() {
        let wiring: ConsumerWiring = serde_json::from_value(serde_json::json!({
            "timeout": "2s",
            "options": { "cache": { "max_entries": 8 } }
        }))
        .expect("options next to tuning must parse");
        assert_eq!(
            wiring.options,
            Some(serde_json::json!({ "cache": { "max_entries": 8 } }))
        );
        assert_eq!(wiring.tuning.timeout, Some(Duration::from_secs(2)));

        let none: ConsumerWiring =
            serde_json::from_value(serde_json::json!({ "timeout": "2s" })).expect("no options");
        assert_eq!(none.options, None);
    }
}
