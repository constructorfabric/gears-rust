use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

fn default_require_auth_by_default() -> bool {
    true
}

fn default_internal_routes_on_edge() -> bool {
    true
}

fn default_body_limit_bytes() -> usize {
    16 * 1024 * 1024
}

/// Default per-request deadline: the value the gateway hard-coded before
/// `defaults.request_timeout` became configurable.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

fn default_healthcheck_timeout_ms() -> u64 {
    500
}

fn default_gateway_sync_interval_secs() -> u64 {
    10
}

/// API gateway configuration - reused from `api_gateway` gear
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)]
pub struct ApiGatewayConfig {
    pub bind_addr: String,

    /// Base URL other pods use to reach this gateway's REST endpoint, published
    /// for directory registration (required in Kubernetes, where the pod binds
    /// `0.0.0.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertise_uri: Option<String>,

    /// Bind address of the optional internal listener, for the routes other
    /// processes call (ADR-0013, "Flight Control internal listener"): the
    /// routes that are not exposed, platform-plane routes included (the
    /// types-registry, authz-resolver when co-hosted). No edge route
    /// (`/docs`, `/openapi.json`, health probes, the reverse proxy) is served
    /// there. Unset (the default): no internal listener. Required under
    /// `tls.between_processes: native`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal_bind_addr: Option<String>,

    /// URI other processes use to reach the internal listener, advertised in
    /// the service directory for the gears this gateway hosts instead of the
    /// edge address. Used verbatim (include `prefix_path`). Unset: derived
    /// from the bound address, `https` when `internal_tls` is set. Same rules
    /// as `oop_http.advertise_uri`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal_advertise_uri: Option<String>,

    /// Allow the internal listener to be advertised at a loopback host
    /// (`127.0.0.1`, `::1`, `localhost`), explicit or derived from a loopback
    /// `internal_bind_addr`. Off by default: a process on another host would
    /// dial its own loopback, so start-up fails. Set `true` only when every
    /// process that resolves through the directory runs on this host. The
    /// counterpart of `oop_http.allow_loopback_advertise`.
    #[serde(default)]
    pub internal_allow_loopback_advertise: bool,

    /// TLS of the internal listener, the same shape as `oop_http.tls`
    /// (`bundle` from `tls.bundles`, `client_auth: none | optional | required`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal_tls: Option<toolkit_security::tls::ListenerTlsConfig>,

    /// Whether the edge listener keeps serving the internal routes once the
    /// internal listener is configured. `true` (the default) keeps workers
    /// with a static edge endpoint working during the rollout; the secure
    /// installation profile sets `false`, and the edge then answers 404 for
    /// them. `false` requires `internal_bind_addr`.
    #[serde(default = "default_internal_routes_on_edge")]
    pub internal_routes_on_edge: bool,

    #[serde(default)]
    pub enable_docs: bool,
    #[serde(default)]
    pub cors_enabled: bool,
    /// Optional detailed CORS configuration
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cors: Option<CorsConfig>,

    /// `OpenAPI` document metadata
    #[serde(default)]
    pub openapi: OpenApiConfig,

    /// Global defaults
    #[serde(default)]
    pub defaults: Defaults,

    /// Disable authentication and authorization completely.
    /// When true, middleware automatically injects a default `SecurityContext` for all requests,
    /// providing access with no tenant filtering.
    /// This bypasses all tenant isolation and should only be used for single-user on-premise installations.
    /// Default: false (authentication required via `AuthN` Resolver).
    #[serde(default)]
    pub auth_disabled: bool,

    /// If true, routes without explicit security requirement still require authentication (AuthN-only).
    #[serde(default = "default_require_auth_by_default")]
    pub require_auth_by_default: bool,

    /// Optional URL path prefix prepended to every route (e.g. `"/cf"` → `/cf/users`).
    /// Must start with a leading slash; trailing slashes are stripped automatically.
    /// Empty string (the default) means no prefix.
    #[serde(default)]
    pub prefix_path: String,

    /// Route-level policy configuration.
    /// Allows early rejection of requests based on token scopes without calling the PDP.
    /// Rules are evaluated in declaration order (first match wins).
    #[serde(default)]
    pub route_policies: RoutePoliciesConfig,

    /// HTTP metrics configuration.
    #[serde(default)]
    pub metrics: MetricsConfig,

    /// Per-check `/health`/`/readyz` timeout (ms); raise for slow dependencies.
    #[serde(default = "default_healthcheck_timeout_ms")]
    pub healthcheck_timeout_ms: u64,

    /// Health-probe serving configuration (listener placement, bind address).
    #[serde(default)]
    pub health: HealthConfig,

    /// Reverse-proxy (embedded edge) configuration. When enabled, the gateway
    /// discovers out-of-process gears via the `DirectoryService` and
    /// reverse-proxies their public routes. Default: disabled (Profile 1
    /// monolith is unaffected).
    #[serde(default)]
    pub gateway_proxy: GatewayProxyConfig,

    /// Platform-plane credential for the embedded flight-control host, serving
    /// **both directions** from one block:
    ///
    /// - **Inbound** — `internal_auth_middleware`, installed ahead of the tenant
    ///   plane, validates the `X-ToolKit-Internal-Token` on co-hosted internal
    ///   routes (e.g. `authz-resolver`'s `/evaluate`) into a
    ///   `PlatformSecurityContext`. Permissive on a missing token, so tenant
    ///   traffic is unaffected. The validator is built at `init` whenever
    ///   `internal_auth` is set, whether or not any platform routes are served,
    ///   so kube always needs the `verify` block (`audiences`); without it the
    ///   gateway fails `init`.
    /// - **Outbound** — the credential attached to the edge's own
    ///   `DirectoryService` polls (when [`GatewayProxyConfig::enabled`]). Kube
    ///   needs the `present` block (`token_path`); without it the gateway fails
    ///   `init`, rather than polling the directory unauthenticated.
    ///
    /// Each direction reads only its own part, so one block (e.g.
    /// `Kube { verify, present }`) configures the whole platform plane
    /// (`cpt-cf-adr-two-plane-auth`). Default: `None` (Profile 1 monolith).
    ///
    /// A host may instead register its own inbound validator in the
    /// `ClientHub` as a `DynInternalAuthenticator` (`RunOptions::with_clients`),
    /// e.g. one that accepts `OAuth2` client-credentials tokens. It must leave
    /// `internal_auth` unset: both at once fail `init`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal_auth: Option<toolkit_security::InternalAuthConfig>,

    /// Named rate-limit zones (token-bucket limits keyed per zone strategy).
    #[serde(default)]
    pub rate_limit_zones: BTreeMap<String, RateLimitZone>,

    /// Named in-flight (concurrency) limit zones.
    #[serde(default)]
    pub in_flight_limit_zones: BTreeMap<String, InFlightLimitZone>,

    /// Number of trusted reverse-proxy hops in front of the gateway.
    ///
    /// Controls how the client IP is derived for IP-keyed throttling and for
    /// the `toolkit::http::ClientIp` extension handed to handlers. When `0`
    /// (the default) the immediate peer address from `ConnectInfo` is used and
    /// the client-supplied `X-Forwarded-For` / `X-Real-IP` headers are ignored,
    /// preventing a caller from spoofing or rotating the throttling bucket key
    /// to bypass pre-auth IP limits. When set to `n >= 1`, the client IP is
    /// taken from the `X-Forwarded-For` entry `n` positions from the right (the
    /// value written by the outermost trusted proxy), which an untrusted client
    /// cannot forge. Entries are counted across all `X-Forwarded-For` field
    /// lines in order, so a proxy may append to the client's line or add its
    /// own. When `X-Forwarded-For` is absent or too short, the immediate
    /// peer's `X-Real-IP` is used under the same trust assumption, unless it
    /// appears more than once (then the peer address is used).
    ///
    /// Deployment requirement for `n >= 1`: the gateway must not be reachable
    /// except through the trusted proxies, and those proxies must overwrite or
    /// append the forwarding headers rather than pass client values through.
    /// The gateway does not verify the peer address; a directly reachable
    /// gateway lets a client choose its own throttling key.
    #[serde(default)]
    pub trusted_proxy_hops: usize,
}

/// Reverse-proxy (embedded edge) configuration.
///
/// When [`enabled`](Self::enabled), a background task polls the
/// `DirectoryService` at [`directory_endpoint`](Self::directory_endpoint) and
/// keeps a reverse-proxy route table in sync, so requests for out-of-process
/// gears' public routes are forwarded to the owning gear pod.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct GatewayProxyConfig {
    /// Enable the directory-driven reverse proxy.
    pub enabled: bool,
    /// gRPC endpoint of the `DirectoryService` (e.g. the grpc-hub endpoint,
    /// `http://service-discovery:50051`). Required when `enabled` is true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directory_endpoint: Option<String>,
    /// Interval (seconds) between directory polls that refresh the proxy route
    /// table.
    pub sync_interval_secs: u64,
}

/// The gateway logs its effective configuration, and the endpoint can carry
/// credentials, so it is shown redacted.
impl fmt::Debug for GatewayProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            enabled,
            directory_endpoint,
            sync_interval_secs,
        } = self;
        f.debug_struct("GatewayProxyConfig")
            .field("enabled", enabled)
            .field(
                "directory_endpoint",
                &directory_endpoint
                    .as_deref()
                    .map(toolkit_security::tls::redact_endpoint),
            )
            .field("sync_interval_secs", sync_interval_secs)
            .finish()
    }
}

impl Default for GatewayProxyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            directory_endpoint: None,
            sync_interval_secs: default_gateway_sync_interval_secs(),
        }
    }
}

impl GatewayProxyConfig {
    /// Validate the reverse-proxy configuration at config-load time.
    ///
    /// `enabled: true` without a `directory_endpoint` would otherwise start a
    /// proxy that can never populate its route table: it emits a single `warn!`
    /// and then silently serves `404` for every out-of-process route while the
    /// gateway still reports healthy. Failing `init` instead surfaces a clean,
    /// actionable error at startup rather than a runtime surprise.
    ///
    /// # Errors
    /// Returns a human-readable description when `enabled` is `true` but
    /// `directory_endpoint` is unset or blank.
    pub fn validate(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        match self.directory_endpoint.as_deref() {
            Some(endpoint) if !endpoint.trim().is_empty() => Ok(()),
            _ => Err(
                "invalid gateway_proxy configuration: `gateway_proxy.enabled` is true but \
                 `gateway_proxy.directory_endpoint` is unset or empty; set it to the \
                 DirectoryService gRPC endpoint (e.g. \"http://service-discovery:50051\") \
                 or disable the reverse proxy"
                    .to_owned(),
            ),
        }
    }
}

/// Which listener(s) serve the health-probe endpoints (`/healthz`, `/readyz`, `/health`).
///
/// Health endpoints are unauthenticated in every mode; see [`HealthConfig`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum HealthServeMode {
    /// Serve health endpoints on the main gateway listener (`bind_addr`). Default.
    #[default]
    Main,
    /// Serve health endpoints only on a separate listener (`health.bind_addr`), e.g. a
    /// private/management port not exposed alongside the main API.
    Separate,
    /// Serve health endpoints on both the main and the separate listener.
    Both,
}

/// Health-probe serving configuration.
///
/// The endpoints (`/healthz`, `/readyz`, `/health`) never require authentication in any mode.
/// In `main`/`both` mode they ride the main listener as public routes on the gateway
/// middleware surface and inherit `prefix_path` (e.g. `/cf/healthz`), but their `GET` and implicit `HEAD`
/// requests write no access log record and no HTTP metric; operators must keep the
/// main gateway on a private network if the per-component detail in `/health` is sensitive. In
/// `separate`/`both` mode they are also served at unprefixed paths on `bind_addr`, protected
/// only by network placement of that listener.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct HealthConfig {
    /// Which listener(s) serve the health endpoints.
    pub serve: HealthServeMode,
    /// Bind address for the separate health listener (e.g. `"0.0.0.0:8081"`).
    /// Required when `serve` is `separate` or `both`; unused for `main`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bind_addr: Option<String>,
}

impl Default for ApiGatewayConfig {
    // Manual (not derived) so defaults match the `#[serde(default = ...)]` fns above;
    // a derived Default would zero each field (e.g. timeout 0 = instant probe failure).
    fn default() -> Self {
        Self {
            bind_addr: String::default(),
            advertise_uri: None,
            internal_bind_addr: None,
            internal_advertise_uri: None,
            internal_allow_loopback_advertise: false,
            internal_tls: None,
            internal_routes_on_edge: default_internal_routes_on_edge(),
            enable_docs: false,
            cors_enabled: false,
            cors: None,
            openapi: OpenApiConfig::default(),
            defaults: Defaults::default(),
            auth_disabled: false,
            require_auth_by_default: default_require_auth_by_default(),
            prefix_path: String::default(),
            route_policies: RoutePoliciesConfig::default(),
            metrics: MetricsConfig::default(),
            healthcheck_timeout_ms: default_healthcheck_timeout_ms(),
            health: HealthConfig::default(),
            gateway_proxy: GatewayProxyConfig::default(),
            internal_auth: None,
            rate_limit_zones: BTreeMap::new(),
            in_flight_limit_zones: BTreeMap::new(),
            trusted_proxy_hops: 0,
        }
    }
}

/// Gateway-wide default limits and timeouts applied to routes that do not override them.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Defaults {
    /// Default transport and extractor body limits in bytes.
    pub body_limit_bytes: usize,

    /// Maximum transport body limit an operation can declare. Unset, it is
    /// `body_limit_bytes`, so no operation can raise its limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_body_limit_bytes: Option<usize>,

    /// Deadline for producing a response, as a humantime duration (`"30s"`,
    /// `"2m"`, `"1500ms"`). A request whose handler has not returned a
    /// response by then is answered with a canonical `deadline_exceeded`
    /// problem (HTTP 504). Default `"30s"`.
    ///
    /// The deadline covers the handler future only, up to the response
    /// headers. A streamed body (SSE, chunked downloads, a proxied stream) and
    /// an upgraded WebSocket connection are not cut off once their response
    /// has been returned.
    #[serde(with = "humantime_serde")]
    pub request_timeout: Duration,

    /// Optional maximum deadline any route may declare. When set, longer
    /// route deadlines and explicit no-timeout declarations are limited to
    /// this duration. The cap applies only until response headers are sent.
    #[serde(
        default,
        with = "humantime_serde::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_request_timeout: Option<Duration>,
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            body_limit_bytes: default_body_limit_bytes(),
            max_body_limit_bytes: None,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            max_request_timeout: None,
        }
    }
}

impl Defaults {
    /// Validate the gateway-wide defaults at config-load time.
    ///
    /// A zero `request_timeout` would fail every request with 504 before its
    /// handler could run, so it is refused at startup. There is deliberately no
    /// upper bound on operation deadlines unless `max_request_timeout` is
    /// configured. Operation body limits cannot exceed `body_limit_bytes`
    /// unless `max_body_limit_bytes` is configured. A configured cap must be at
    /// least as large as its default.
    ///
    /// # Errors
    /// Returns an error if `request_timeout` is zero, if `max_request_timeout`
    /// is shorter than `request_timeout`, or if `max_body_limit_bytes` is
    /// smaller than `body_limit_bytes`.
    pub fn validate(&self) -> Result<(), String> {
        if self
            .max_body_limit_bytes
            .is_some_and(|max| max < self.body_limit_bytes)
        {
            return Err(
                "invalid api_gateway configuration: `defaults.max_body_limit_bytes` must be greater than or equal to `defaults.body_limit_bytes`"
                    .to_owned(),
            );
        }
        if self.request_timeout.is_zero() {
            return Err(
                "invalid api_gateway configuration: `defaults.request_timeout` must be greater \
                 than zero (e.g. \"30s\")"
                    .to_owned(),
            );
        }
        if self
            .max_request_timeout
            .is_some_and(|max| max < self.request_timeout)
        {
            return Err(
                "invalid api_gateway configuration: `defaults.max_request_timeout` must be greater \
                 than or equal to `defaults.request_timeout`"
                    .to_owned(),
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct CorsConfig {
    /// Allowed origins: `["*"]` means any
    pub allowed_origins: Vec<String>,
    /// Allowed HTTP methods, e.g. `["GET","POST","OPTIONS","PUT","DELETE","PATCH"]`
    pub allowed_methods: Vec<String>,
    /// Allowed request headers; `["*"]` means any
    pub allowed_headers: Vec<String>,
    /// Response headers exposed to browser JavaScript via
    /// `Access-Control-Expose-Headers`; `["*"]` means any (do not combine
    /// with `allow_credentials` — the wildcard is invalid with credentials).
    /// Defaults to `["ETag"]`: the optimistic-concurrency write contract
    /// requires clients to read the `ETag` response header to build
    /// `If-Match` guarded writes, and `ETag` is not on the CORS safelist —
    /// without exposing it every ETag-guarded write is impossible from a
    /// cross-origin browser client.
    pub exposed_headers: Vec<String>,
    /// Whether to allow credentials
    pub allow_credentials: bool,
    /// Max age for preflight caching in seconds
    pub max_age_seconds: u64,
}

impl Default for CorsConfig {
    fn default() -> Self {
        Self {
            allowed_origins: vec!["*".to_owned()],
            allowed_methods: vec![
                "GET".to_owned(),
                "POST".to_owned(),
                "PUT".to_owned(),
                "PATCH".to_owned(),
                "DELETE".to_owned(),
                "OPTIONS".to_owned(),
            ],
            allowed_headers: vec!["*".to_owned()],
            exposed_headers: vec!["ETag".to_owned()],
            allow_credentials: false,
            max_age_seconds: 600,
        }
    }
}

/// HTTP metrics configuration.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct MetricsConfig {
    /// Optional prefix for HTTP metrics instrument names.
    ///
    /// When set, metric names become `{prefix}.http.server.request.duration`
    /// and `{prefix}.http.server.active_requests` instead of the default
    /// OpenTelemetry semantic convention names.
    ///
    /// Empty string (the default) means no prefix — standard `OTel` names are used.
    pub prefix: String,
}

/// `OpenAPI` document metadata configuration
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct OpenApiConfig {
    /// API title shown in `OpenAPI` documentation
    pub title: String,
    /// API version
    pub version: String,
    /// API description (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl Default for OpenApiConfig {
    fn default() -> Self {
        Self {
            title: "API Documentation".to_owned(),
            version: "0.1.0".to_owned(),
            description: None,
        }
    }
}

/// Route-level policy configuration.
///
/// Enables coarse-grained early rejection of requests based on token scopes
/// without calling the PDP. This is an optimization for performance-critical routes.
///
/// # Example YAML
///
/// ```yaml
/// route_policies:
///   enabled: true
///   rules:
///     - path: "/admin/**"
///       required_scopes: ["admin"]
///     - path: "/events/v1/*"
///       required_scopes: ["read:events", "write:events"]  # any of these
/// ```
///
/// # Behavior
///
/// - Rules are evaluated in declaration order (first match wins)
/// - If `token_scopes: ["*"]` → always pass (first-party app)
/// - If `token_scopes` contains any of `required_scopes` → pass
/// - Otherwise → 403 Forbidden (before PDP call)
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct RoutePoliciesConfig {
    /// Whether route policy enforcement is enabled.
    pub enabled: bool,
    /// Route policy rules evaluated in declaration order.
    /// Patterns support glob syntax (e.g., `/admin/*`, `/events/v1/**`).
    pub rules: Vec<RoutePolicyRule>,
}

/// A single route policy rule.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RoutePolicyRule {
    /// Path pattern to match. Supports glob syntax (`*` = one segment, `**` = any depth).
    pub path: String,
    /// HTTP method to match (GET, POST, PUT, PATCH, DELETE, etc.).
    /// If not specified, matches any method.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    /// Required scopes for this route. Request passes if token has ANY of these scopes.
    /// Must not be empty.
    pub required_scopes: Vec<String>,
    // Future fields: rate_limit, operation_id, etc. (per-route timeouts are
    // declared on the operation via `OperationSpec::request_timeout`, not here).
}

// =================================================================================================
// Throttling configuration (zone-based, NGINX-style)
// =================================================================================================

// The zone types moved to `toolkit-http-middleware` with the throttling engine;
// they are re-exported here so the YAML shape and these paths stay as they were.
pub use toolkit_http_middleware::throttling::{InFlightLimitZone, RateLimitZone};
#[cfg(test)]
use toolkit_http_middleware::throttling::{KeyType, RateSpec, RetryAfter};

impl ApiGatewayConfig {
    /// Validate that the internal listener's settings come with
    /// `internal_bind_addr`: without it they would configure nothing, and
    /// `internal_routes_on_edge: false` would leave the internal routes served
    /// nowhere.
    ///
    /// # Errors
    /// Returns a human-readable description naming the first setting that is
    /// set without `internal_bind_addr`.
    pub fn validate_internal_listener(&self) -> Result<(), String> {
        if self.internal_bind_addr.is_some() {
            return Ok(());
        }
        let dangling = [
            (
                "internal_advertise_uri",
                self.internal_advertise_uri.is_some(),
            ),
            (
                "internal_allow_loopback_advertise: true",
                self.internal_allow_loopback_advertise,
            ),
            ("internal_tls", self.internal_tls.is_some()),
            (
                "internal_routes_on_edge: false",
                !self.internal_routes_on_edge,
            ),
        ];
        match dangling.iter().find(|(_, set)| *set) {
            Some((key, _)) => Err(format!(
                "invalid configuration: `{key}` is set but `internal_bind_addr` is not; the \
                 internal listener is configured by `internal_bind_addr`"
            )),
            None => Ok(()),
        }
    }

    /// Validate that every edge route without a declared auth requirement
    /// needs a bearer: the secure installation profile (`tls.secure_profile`,
    /// ADR-0013 "Secure installation profile") requires it. A raw route, which
    /// a gear registers without an `OperationSpec`, stays on the edge under the
    /// profile, and the default policy is its only bearer check.
    ///
    /// # Errors
    /// Returns a human-readable description naming the first setting that
    /// turns the check off.
    pub fn validate_secure_profile_auth(&self) -> Result<(), String> {
        if self.auth_disabled {
            return Err(
                "api-gateway.config.auth_disabled: `true` is refused under the secure profile \
                 (tls.secure_profile): it turns off the bearer check of every route; set it to \
                 `false`"
                    .to_owned(),
            );
        }
        if !self.require_auth_by_default {
            return Err(
                "api-gateway.config.require_auth_by_default: `false` is refused under the secure \
                 profile (tls.secure_profile): a raw route (one without an OperationSpec) on the \
                 edge listener would have no bearer check; set it to `true`"
                    .to_owned(),
            );
        }
        Ok(())
    }

    /// Validate that an enabled reverse proxy can present an outbound
    /// platform-plane credential on its `DirectoryService` polls.
    ///
    /// An `internal_auth` that cannot supply an outbound credential (kube
    /// without a `present` block, an empty token path, an unusable shared
    /// secret) is known from config alone, so it fails `init` — like a missing
    /// `directory_endpoint` — rather than surfacing after startup as a proxy
    /// that serves 404 for every out-of-process route. The check is
    /// [`InternalAuthConfig::outbound`](toolkit_security::InternalAuthConfig::outbound),
    /// shared with the credential builder.
    ///
    /// # Errors
    /// Returns a human-readable description when `gateway_proxy.enabled` is
    /// `true` and `internal_auth` is set but refused by `outbound()`.
    pub fn validate_proxy_credential(&self) -> Result<(), String> {
        if !self.gateway_proxy.enabled {
            return Ok(());
        }
        // Profile 1 (no `internal_auth`) polls without a credential.
        let Some(internal_auth) = &self.internal_auth else {
            return Ok(());
        };
        internal_auth.outbound().map(drop).map_err(|err| {
            format!(
                "invalid configuration: `gateway_proxy.enabled` is true but `internal_auth` \
                 cannot authenticate the reverse proxy's DirectoryService polls ({err}); fix \
                 `internal_auth` or disable the reverse proxy"
            )
        })
    }

    /// Validate the throttling configuration at load time.
    ///
    /// Checks that:
    /// - zone numeric fields are non-zero where required,
    /// - response status codes are valid 4xx/5xx HTTP statuses.
    ///
    /// The rules are the shared engine's
    /// [`validate_zones`](toolkit_http_middleware::throttling::validate_zones),
    /// which `build_maps` also runs.
    ///
    /// # Errors
    /// Returns an error describing the first invalid entry encountered.
    pub fn validate_throttling(&self) -> anyhow::Result<()> {
        toolkit_http_middleware::throttling::validate_zones(
            &self.rate_limit_zones,
            &self.in_flight_limit_zones,
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{ApiGatewayConfig, GatewayProxyConfig};
    use toolkit_security::{InternalAuthConfig, KubePresent, KubeVerify};

    fn kube(present: Option<&str>) -> InternalAuthConfig {
        InternalAuthConfig::Kube {
            verify: Some(KubeVerify {
                audiences: vec!["toolkit-internal".to_owned()],
            }),
            present: present.map(|p| KubePresent {
                token_path: p.into(),
            }),
        }
    }

    fn gateway(enabled: bool, internal_auth: Option<InternalAuthConfig>) -> ApiGatewayConfig {
        ApiGatewayConfig {
            gateway_proxy: GatewayProxyConfig {
                enabled,
                directory_endpoint: Some("http://directory:50051".to_owned()),
                ..Default::default()
            },
            internal_auth,
            ..Default::default()
        }
    }

    #[test]
    fn enabled_proxy_with_kube_but_no_present_block_is_rejected() {
        let err = gateway(true, Some(kube(None)))
            .validate_proxy_credential()
            .expect_err("the proxy could never authenticate its directory polls");
        assert!(err.contains("present"), "got: {err}");
    }

    /// The init check is `InternalAuthConfig::outbound`, so it refuses every
    /// config the credential builder would, not only kube without `present`.
    #[test]
    fn enabled_proxy_with_unusable_shared_secret_is_rejected() {
        let err = gateway(
            true,
            Some(InternalAuthConfig::SharedSecret {
                secret: String::new().into(),
                peer_name: "toolkit-internal".to_owned(),
            }),
        )
        .validate_proxy_credential()
        .expect_err("an empty secret can never authenticate the directory polls");
        assert!(err.contains("shared_secret"), "got: {err}");
    }

    #[test]
    fn proxy_credential_is_only_required_when_it_is_used() {
        // Proxy disabled: kube without `present` is a valid inbound-only edge.
        gateway(false, Some(kube(None)))
            .validate_proxy_credential()
            .expect("no outbound calls, no outbound credential needed");
        // Proxy enabled with a `present` block, or with no internal_auth at all
        // (Profile 1), or with a shared secret: nothing to refuse here.
        gateway(true, Some(kube(Some("/var/run/secrets/tokens/t"))))
            .validate_proxy_credential()
            .expect("present block configured");
        gateway(true, None)
            .validate_proxy_credential()
            .expect("no internal_auth configured");
        gateway(
            true,
            Some(InternalAuthConfig::SharedSecret {
                secret: "s".to_owned().into(),
                peer_name: "toolkit-internal".to_owned(),
            }),
        )
        .validate_proxy_credential()
        .expect("a shared secret is symmetric");
    }

    #[test]
    fn disabled_proxy_needs_no_endpoint() {
        let cfg = GatewayProxyConfig::default();
        assert!(!cfg.enabled);
        assert!(cfg.validate().is_ok());
    }

    /// The gateway logs the `Debug` form of its whole configuration.
    #[test]
    fn debug_shows_the_directory_endpoint_without_its_credentials() {
        let cfg = ApiGatewayConfig {
            gateway_proxy: GatewayProxyConfig {
                enabled: true,
                directory_endpoint: Some("http://user:s3cret@hub:50051/?token=s3cret".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        };
        let shown = format!("{cfg:#?}");
        assert!(shown.contains("http://hub:50051"), "{shown}");
        assert!(!shown.contains("s3cret"), "{shown}");
    }

    #[test]
    fn enabled_proxy_without_endpoint_is_rejected() {
        let cfg = GatewayProxyConfig {
            enabled: true,
            directory_endpoint: None,
            ..GatewayProxyConfig::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn enabled_proxy_with_blank_endpoint_is_rejected() {
        let cfg = GatewayProxyConfig {
            enabled: true,
            directory_endpoint: Some("   ".to_owned()),
            ..GatewayProxyConfig::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn enabled_proxy_with_endpoint_is_accepted() {
        let cfg = GatewayProxyConfig {
            enabled: true,
            directory_endpoint: Some("http://service-discovery:50051".to_owned()),
            ..GatewayProxyConfig::default()
        };
        assert!(cfg.validate().is_ok());
    }
}

#[cfg(test)]
mod defaults_tests {
    use super::*;

    fn parse(yaml: &str) -> ApiGatewayConfig {
        serde_saphyr::from_str(yaml).expect("config should deserialize")
    }

    #[test]
    fn request_timeout_defaults_to_30s_when_absent() {
        let cfg = parse(
            "bind_addr: \"0.0.0.0:8086\"
",
        );
        assert_eq!(cfg.defaults.request_timeout, Duration::from_secs(30));
        assert_eq!(cfg.defaults.max_request_timeout, None);

        let cfg = parse(
            "bind_addr: \"0.0.0.0:8086\"
defaults:
  body_limit_bytes: 1024
",
        );
        assert_eq!(cfg.defaults.request_timeout, Duration::from_secs(30));
        assert_eq!(cfg.defaults.max_request_timeout, None);
        assert_eq!(cfg.defaults.body_limit_bytes, 1024);

        assert_eq!(
            ApiGatewayConfig::default().defaults.request_timeout,
            DEFAULT_REQUEST_TIMEOUT
        );
    }

    #[test]
    fn request_timeout_parses_humantime() {
        let cfg = parse(
            "bind_addr: \"0.0.0.0:8086\"
defaults:
  request_timeout: 2m
",
        );
        assert_eq!(cfg.defaults.request_timeout, Duration::from_secs(120));
        assert_eq!(cfg.defaults.body_limit_bytes, default_body_limit_bytes());

        let cfg = parse(
            "bind_addr: \"0.0.0.0:8086\"
defaults:
  request_timeout: 1500ms
",
        );
        assert_eq!(cfg.defaults.request_timeout, Duration::from_millis(1500));
        assert!(cfg.defaults.validate().is_ok());
    }

    #[test]
    fn max_request_timeout_parses_humantime_and_round_trips() {
        let cfg = parse(
            r#"
bind_addr: "0.0.0.0:8086"
defaults:
  max_request_timeout: 2m
"#,
        );
        assert_eq!(
            cfg.defaults.max_request_timeout,
            Some(Duration::from_secs(120))
        );
        assert!(cfg.defaults.validate().is_ok());

        let json = serde_json::to_value(&cfg.defaults).expect("serialize");
        assert_eq!(json["max_request_timeout"], "2m");
    }

    #[test]
    fn max_request_timeout_must_not_be_below_default() {
        let cfg = parse(
            r#"
bind_addr: "0.0.0.0:8086"
defaults:
  request_timeout: 30s
  max_request_timeout: 20s
"#,
        );
        let err = cfg.defaults.validate().unwrap_err();
        assert!(
            err.contains("max_request_timeout"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn request_timeout_rejects_a_bare_number() {
        let res = serde_saphyr::from_str::<ApiGatewayConfig>(
            "bind_addr: \"0.0.0.0:8086\"
defaults:
  request_timeout: 30
",
        );
        assert!(res.is_err(), "a unitless number must not parse");
    }

    #[test]
    fn zero_request_timeout_is_rejected() {
        let cfg = parse(
            "bind_addr: \"0.0.0.0:8086\"
defaults:
  request_timeout: 0s
",
        );
        let err = cfg.defaults.validate().unwrap_err();
        assert!(err.contains("request_timeout"), "unexpected error: {err}");
    }

    #[test]
    fn request_timeout_round_trips_through_serialize() {
        let defaults = Defaults::default();
        let json = serde_json::to_value(&defaults).expect("serialize");
        assert_eq!(json["request_timeout"], "30s");
        assert!(json.get("max_request_timeout").is_none());
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod throttling_tests {
    use super::*;

    const FULL_CONFIG: &str = r#"
bind_addr: "0.0.0.0:8086"
rate_limit_zones:
  rl_identity:
    rate_limit: 50/s
    burst_limit: 100
    response_status_code: 429
    response_retry_after: auto
    key:
      type: identity
    max_keys: 50000
in_flight_limit_zones:
  ifl_identity:
    in_flight_limit: 64
    backlog_limit: 128
    backlog_timeout: 30s
    response_status_code: 429
    key:
      type: identity
    max_keys: 50000
  ifl_identity_expensive_op:
    in_flight_limit: 4
    backlog_limit: 8
    backlog_timeout: 30s
    response_status_code: 429
    key:
      type: identity
    max_keys: 50000
    excluded_keys:
      - "150853ab-322c-455d-9793-8d71bf6973d9"
"#;

    fn parse(yaml: &str) -> ApiGatewayConfig {
        serde_saphyr::from_str(yaml).expect("config should deserialize")
    }

    #[test]
    fn parses_rate_limit_zones() {
        let cfg = parse(FULL_CONFIG);
        assert_eq!(cfg.rate_limit_zones.len(), 1);
        let rl = &cfg.rate_limit_zones["rl_identity"];
        assert_eq!(rl.rate_limit, RateSpec { rps: 50 });
        assert_eq!(rl.burst_limit, 100);
        assert_eq!(rl.response_status_code, 429);
        assert_eq!(rl.response_retry_after, RetryAfter::Auto);
        assert_eq!(rl.key.key_type, KeyType::Identity);
        assert_eq!(rl.max_keys, 50000);
    }

    #[test]
    fn parses_in_flight_zones() {
        let cfg = parse(FULL_CONFIG);
        assert_eq!(cfg.in_flight_limit_zones.len(), 2);

        let ifl = &cfg.in_flight_limit_zones["ifl_identity"];
        assert_eq!(ifl.in_flight_limit, 64);
        assert_eq!(ifl.backlog_limit, 128);
        assert_eq!(ifl.backlog_timeout, Duration::from_secs(30));
        assert!(ifl.excluded_keys.is_empty());

        let expensive = &cfg.in_flight_limit_zones["ifl_identity_expensive_op"];
        assert_eq!(expensive.in_flight_limit, 4);
        assert_eq!(
            expensive.excluded_keys,
            vec!["150853ab-322c-455d-9793-8d71bf6973d9".to_owned()]
        );
    }

    #[test]
    fn full_config_validates() {
        parse(FULL_CONFIG)
            .validate_throttling()
            .expect("config is valid");
    }

    #[test]
    fn rate_spec_rejects_non_per_second_unit() {
        let err = serde_saphyr::from_str::<RateSpec>("50/m")
            .unwrap_err()
            .to_string();
        assert!(err.contains("/s"), "unexpected error: {err}");
    }

    #[test]
    fn rate_spec_rejects_non_integer() {
        assert!(serde_saphyr::from_str::<RateSpec>("abc/s").is_err());
    }

    #[test]
    fn retry_after_parses_auto_and_seconds() {
        assert_eq!(
            serde_saphyr::from_str::<RetryAfter>("auto").unwrap(),
            RetryAfter::Auto
        );
        assert_eq!(
            serde_saphyr::from_str::<RetryAfter>("15").unwrap(),
            RetryAfter::Seconds(15)
        );
    }

    #[test]
    fn validation_rejects_non_error_status() {
        // The shared zone rules are the gateway's; this pins the delegation.
        let mut cfg = parse(FULL_CONFIG);
        cfg.in_flight_limit_zones
            .get_mut("ifl_identity")
            .expect("zone")
            .response_status_code = 200;
        let err = cfg.validate_throttling().unwrap_err().to_string();
        assert_eq!(
            err,
            "zone 'ifl_identity': response_status_code 200 must be a 4xx or 5xx error status"
        );
    }

    #[test]
    fn validation_rejects_zero_limit() {
        let yaml = r#"
bind_addr: "0.0.0.0:8086"
rate_limit_zones:
  bad:
    rate_limit: 0/s
    burst_limit: 100
    key:
      type: identity
    max_keys: 100
"#;
        let cfg = parse(yaml);
        assert!(cfg.validate_throttling().is_err());
    }

    #[test]
    fn empty_config_validates() {
        let cfg = ApiGatewayConfig::default();
        cfg.validate_throttling().expect("empty config is valid");
    }
}
