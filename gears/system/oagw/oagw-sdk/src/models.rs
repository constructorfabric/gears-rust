//! Public models for the `oagw` gear.
//!
//! These are transport-agnostic data structures that define the contract
//! between the `oagw` gear and its consumers. No serde derives —
//! serialization concerns belong to the REST layer.

use std::collections::HashMap;

use uuid::Uuid;

// ---------------------------------------------------------------------------
// Shared enums
// ---------------------------------------------------------------------------

/// Hierarchical configuration sharing mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SharingMode {
    #[default]
    Private,
    Inherit,
    Enforce,
}

// ---------------------------------------------------------------------------
// Endpoint / Server
// ---------------------------------------------------------------------------

/// Transport scheme for upstream endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Scheme {
    Http,
    #[default]
    Https,
    Wss,
    Wt,
    Grpc,
}

/// A single upstream endpoint (scheme + host + port).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub scheme: Scheme,
    pub host: String,
    pub port: u16,
}

impl Scheme {
    /// The port an endpoint of this scheme uses when none is given:
    /// 80 for `http`, 443 for the TLS schemes.
    #[must_use]
    pub fn default_port(self) -> u16 {
        match self {
            Self::Http => 80,
            Self::Https | Self::Wss | Self::Wt | Self::Grpc => 443,
        }
    }
}

impl Endpoint {
    /// Generate the alias contribution for this endpoint.
    /// The scheme's default port is omitted; any other port is appended as
    /// `:port` (`https` on 80 keeps it).
    #[must_use]
    pub fn alias_contribution(&self) -> String {
        if self.is_standard_port() {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// Whether the port is the default for the scheme.
    #[must_use]
    pub fn is_standard_port(&self) -> bool {
        self.port == self.scheme.default_port()
    }
}

/// Container for upstream server endpoints.
#[derive(Debug, Clone, PartialEq)]
pub struct Server {
    pub endpoints: Vec<Endpoint>,
}

// ---------------------------------------------------------------------------
// AuthConfig
// ---------------------------------------------------------------------------

/// Authentication plugin configuration for an upstream.
#[derive(Debug, Clone, PartialEq)]
pub struct AuthConfig {
    /// GTS identifier of the auth plugin type.
    pub plugin_type: String,
    pub sharing: SharingMode,
    /// Plugin-specific configuration (flat key-value pairs; schema varies by plugin type).
    pub config: Option<HashMap<String, String>>,
}

// ---------------------------------------------------------------------------
// HeadersConfig
// ---------------------------------------------------------------------------

/// Header transformation rules for request and response.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HeadersConfig {
    pub request: Option<RequestHeaderRules>,
    pub response: Option<ResponseHeaderRules>,
}

/// Header transformation rules for outbound requests.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RequestHeaderRules {
    /// Headers to set (overwrite if exists).
    pub set: HashMap<String, String>,
    /// Headers to add (append, allow duplicates).
    pub add: HashMap<String, String>,
    /// Header names to remove from inbound request.
    pub remove: Vec<String>,
    /// Which inbound headers to forward to upstream.
    pub passthrough: PassthroughMode,
    /// Headers to forward when passthrough is `allowlist`.
    pub passthrough_allowlist: Vec<String>,
}

/// Header transformation rules for upstream responses.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ResponseHeaderRules {
    pub set: HashMap<String, String>,
    pub add: HashMap<String, String>,
    pub remove: Vec<String>,
}

/// Controls which inbound headers are forwarded to upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PassthroughMode {
    #[default]
    None,
    Allowlist,
    All,
}

// ---------------------------------------------------------------------------
// RateLimitConfig
// ---------------------------------------------------------------------------

/// Rate limiting configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct RateLimitConfig {
    pub sharing: SharingMode,
    pub algorithm: RateLimitAlgorithm,
    pub sustained: SustainedRate,
    pub burst: Option<BurstConfig>,
    pub budget: Option<BudgetConfig>,
    pub scope: RateLimitScope,
    pub strategy: RateLimitStrategy,
    pub cost: u32,
    pub response_headers: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RateLimitAlgorithm {
    #[default]
    TokenBucket,
    SlidingWindow,
}

/// Sustained rate configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SustainedRate {
    /// Tokens replenished per window.
    pub rate: u32,
    pub window: Window,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Window {
    #[default]
    Second,
    Minute,
    Hour,
    Day,
}

/// Burst capacity configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BurstConfig {
    /// Maximum burst size. Defaults to sustained.rate if not specified.
    pub capacity: u32,
}

/// Budget allocation configuration for hierarchical rate limit management.
#[derive(Debug, Clone, PartialEq)]
pub struct BudgetConfig {
    pub mode: BudgetMode,
    /// Total budget capacity. Required for `Allocated` and `Shared` modes.
    pub total: Option<u32>,
    /// Over-provisioning ratio (1.0–2.0, default 1.0). Only for `Allocated` mode.
    pub overcommit_ratio: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BudgetMode {
    #[default]
    Unlimited,
    Allocated,
    Shared,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RateLimitScope {
    Global,
    #[default]
    Tenant,
    User,
    Ip,
    Route,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RateLimitStrategy {
    #[default]
    Reject,
    Queue,
    Degrade,
}

// ---------------------------------------------------------------------------
// CircuitBreakerConfig
// ---------------------------------------------------------------------------

/// Circuit breaker of an upstream. Each OAGW replica keeps its own breaker
/// state; nothing is shared between replicas. [`Default`] gives the
/// ADR-0005 defaults, which the REST API and types-registry provisioning
/// apply to omitted fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CircuitBreakerConfig {
    pub sharing: SharingMode,
    /// `false` keeps the configuration but sends every request through.
    pub enabled: bool,
    /// Consecutive failures that open the circuit. 1 to 1000.
    pub failure_threshold: u32,
    /// Seconds the circuit stays open before probes go through. 1 to 86400
    /// (a day).
    pub timeout_seconds: u32,
    /// Probes that must all succeed to close the circuit again; also how many
    /// run at once. 1 to 100.
    pub success_threshold: u32,
}

impl CircuitBreakerConfig {
    /// Default [`failure_threshold`](Self::failure_threshold).
    pub const DEFAULT_FAILURE_THRESHOLD: u32 = 5;
    /// Default [`timeout_seconds`](Self::timeout_seconds).
    pub const DEFAULT_TIMEOUT_SECONDS: u32 = 30;
    /// Default [`success_threshold`](Self::success_threshold).
    pub const DEFAULT_SUCCESS_THRESHOLD: u32 = 3;
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            sharing: SharingMode::Private,
            enabled: true,
            failure_threshold: Self::DEFAULT_FAILURE_THRESHOLD,
            timeout_seconds: Self::DEFAULT_TIMEOUT_SECONDS,
            success_threshold: Self::DEFAULT_SUCCESS_THRESHOLD,
        }
    }
}

// ---------------------------------------------------------------------------
// PluginBinding / PluginsConfig
// ---------------------------------------------------------------------------

/// A single plugin binding: reference + optional per-plugin config.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginBinding {
    pub plugin_ref: String,
    pub config: HashMap<String, String>,
}

/// Plugin chain configuration.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PluginsConfig {
    pub sharing: SharingMode,
    /// Plugin bindings: GTS identifiers (builtin) or UUIDs (custom) with optional config.
    pub items: Vec<PluginBinding>,
}

// ---------------------------------------------------------------------------
// CorsConfig
// ---------------------------------------------------------------------------

/// HTTP methods supported by CORS configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CorsHttpMethod {
    Get,
    Post,
    Put,
    Delete,
    Patch,
    Head,
    Options,
}

/// Cross-Origin Resource Sharing (CORS) configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct CorsConfig {
    pub sharing: SharingMode,
    pub enabled: bool,
    pub allowed_origins: Vec<String>,
    pub allowed_methods: Vec<CorsHttpMethod>,
    pub expose_headers: Vec<String>,
    pub allow_credentials: bool,
}

// ---------------------------------------------------------------------------
// Route matching
// ---------------------------------------------------------------------------

/// HTTP methods a route can match. A route matches only the methods it
/// lists: `Get` does not imply `Head`.
///
/// Non-exhaustive: the gateway may route more methods later. A `match` on it
/// needs a wildcard arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Delete,
    Patch,
    Head,
    Options,
}

/// How path_suffix from the proxy URL is handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PathSuffixMode {
    Disabled,
    #[default]
    Append,
}

/// HTTP-protocol match rules for a route.
#[derive(Debug, Clone, PartialEq)]
pub struct HttpMatch {
    /// At least one method required.
    pub methods: Vec<HttpMethod>,
    /// Path prefix (must start with `/`).
    pub path: String,
    /// Allowed query parameters. Empty = allow none.
    pub query_allowlist: Vec<String>,
    pub path_suffix_mode: PathSuffixMode,
}

/// gRPC-protocol match rules for a route (future use).
#[derive(Debug, Clone, PartialEq)]
pub struct GrpcMatch {
    pub service: String,
    pub method: String,
}

/// Protocol-scoped matching rules. Exactly one of `http` or `grpc` must be present.
#[derive(Debug, Clone, PartialEq)]
pub struct MatchRules {
    pub http: Option<HttpMatch>,
    pub grpc: Option<GrpcMatch>,
}

// ---------------------------------------------------------------------------
// Domain entities
// ---------------------------------------------------------------------------

/// The version of a stored upstream or route: 1 on create, raised by every
/// successful write to the row (enabling and disabling included), never
/// lowered. Pass the one a read returned as the expected revision of an
/// update or a delete, and the write applies only if nothing changed the row
/// since. REST carries it as the `ETag` (`"<revision>"`).
///
/// It counts within one life of the row: a types-registry row that is removed
/// and added back keeps its ID and starts at 1 again. For the configuration a
/// proxy call uses, see [`ConfigurationRevision`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Revision(i64);

impl Revision {
    /// The revision of a newly created upstream or route.
    pub const INITIAL: Self = Self(1);

    /// The revision with the number `value`, as [`Self::get`] returned it.
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    /// The number, for storing it or sending it on.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl std::fmt::Display for Revision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// A route mapping inbound requests to an upstream endpoint.
#[derive(Debug, Clone, PartialEq)]
pub struct Route {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub upstream_id: Uuid,
    pub match_rules: MatchRules,
    pub plugins: Option<PluginsConfig>,
    pub rate_limit: Option<RateLimitConfig>,
    pub cors: Option<CorsConfig>,
    pub tags: Vec<String>,
    pub priority: i32,
    pub enabled: bool,
    /// The stored route's revision.
    pub revision: Revision,
}

/// An external upstream service configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct Upstream {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub alias: String,
    pub server: Server,
    /// Protocol GTS identifier (e.g. `gts.cf.core.oagw.protocol.v1~cf.core.oagw.http.v1`).
    pub protocol: String,
    pub enabled: bool,
    pub auth: Option<AuthConfig>,
    pub headers: Option<HeadersConfig>,
    pub plugins: Option<PluginsConfig>,
    pub rate_limit: Option<RateLimitConfig>,
    pub circuit_breaker: Option<CircuitBreakerConfig>,
    pub cors: Option<CorsConfig>,
    pub tags: Vec<String>,
    /// The stored upstream's revision. On the merged upstream of
    /// `resolve_proxy_target` it is the selected upstream's own: a change to
    /// an ancestor it inherits from does not show in it. Use
    /// [`ResolvedTarget::revision`] for the whole.
    pub revision: Revision,
}

/// The revision of a whole resolved configuration: it changes when any
/// upstream or route that takes part in the configuration is written, or is
/// removed and created again, also with the same ID and content. An earlier
/// revision does not come back, except in two cases:
///
/// - While replicas of a gateway version without configuration revisions
///   still run, the writes they make may leave the revision as it was. Rely
///   on revisions, those resolved earlier included, only from the moment
///   every replica runs a version that has them.
/// - Restoring the gateway database from a backup takes the stored state
///   back. Later writes can then repeat a revision that was given out between
///   the backup and the restore, for other content. After a restore, discard
///   every revision you stored and resolve again.
///
/// It may be stored. With a gateway database it stays valid across restarts
/// for as long as the configuration is untouched; a gateway without one makes
/// all revisions anew when it starts, so an earlier one is refused.
///
/// Opaque. Compare revisions only for equality; they have no order, and the
/// form of the text may change between OAGW versions. Get one from
/// [`ResolvedTarget::revision`] and send it with a proxy call as
/// [`ExpectedRevision`](crate::ExpectedRevision). It is not the [`Revision`]
/// of one stored upstream or route, which conditional updates and deletes
/// take.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ConfigurationRevision(String);

impl ConfigurationRevision {
    /// A revision from the text an earlier [`Self::as_str`] returned.
    #[must_use]
    pub fn from_opaque(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The text of this revision, to store and compare.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ConfigurationRevision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// What [`resolve_proxy_target`](crate::ServiceGatewayClientV1::resolve_proxy_target)
/// answers: the configuration a proxy call for the same alias, method and
/// path would use. More fields may follow; build one with
/// [`ResolvedTarget::new`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ResolvedTarget {
    /// The selected upstream, with the settings of its ancestors merged in.
    pub upstream: Upstream,
    /// The matched route.
    pub route: Route,
    /// The revision of this configuration. It covers the selected upstream,
    /// the ancestor upstreams merged into it, the matched route, and every
    /// ancestor route whose enforced plugins are in `upstream.plugins`. It
    /// does not cover an ancestor route that passes only an enforced rate
    /// limit: this answer does not carry that limit, and the proxy applies
    /// its current value by itself.
    pub revision: ConfigurationRevision,
    /// The tenant whose upstream `upstream.auth` comes from: the caller's or
    /// an ancestor. Without `upstream.auth` it means nothing: there is no
    /// credential to own.
    pub auth_owner_tenant_id: Uuid,
}

impl ResolvedTarget {
    /// The answer of a [`ServiceGatewayClientV1`](crate::ServiceGatewayClientV1)
    /// implementation.
    #[must_use]
    pub fn new(
        upstream: Upstream,
        route: Route,
        revision: ConfigurationRevision,
        auth_owner_tenant_id: Uuid,
    ) -> Self {
        Self {
            upstream,
            route,
            revision,
            auth_owner_tenant_id,
        }
    }
}

// ---------------------------------------------------------------------------
// Pagination
// ---------------------------------------------------------------------------

/// Pagination parameters for list queries.
#[derive(Debug, Clone)]
pub struct ListQuery {
    /// Maximum number of items to return.
    pub top: u32,
    /// Number of items to skip.
    pub skip: u32,
}

impl Default for ListQuery {
    fn default() -> Self {
        Self { top: 50, skip: 0 }
    }
}

// ---------------------------------------------------------------------------
// Upstream DTOs
// ---------------------------------------------------------------------------

/// Request for creating an upstream. Construct via [`CreateUpstreamRequest::builder`].
#[derive(Debug, Clone, PartialEq)]
pub struct CreateUpstreamRequest {
    server: Server,
    protocol: String,
    alias: Option<String>,
    auth: Option<AuthConfig>,
    headers: Option<HeadersConfig>,
    plugins: Option<PluginsConfig>,
    rate_limit: Option<RateLimitConfig>,
    circuit_breaker: Option<CircuitBreakerConfig>,
    cors: Option<CorsConfig>,
    tags: Vec<String>,
    enabled: bool,
}

impl CreateUpstreamRequest {
    /// Start building a new request. `server` and `protocol` are required.
    pub fn builder(server: Server, protocol: impl Into<String>) -> CreateUpstreamRequestBuilder {
        CreateUpstreamRequestBuilder {
            server,
            protocol: protocol.into(),
            alias: None,
            auth: None,
            headers: None,
            plugins: None,
            rate_limit: None,
            circuit_breaker: None,
            cors: None,
            tags: vec![],
            enabled: true,
        }
    }

    pub fn server(&self) -> &Server {
        &self.server
    }
    pub fn protocol(&self) -> &str {
        &self.protocol
    }
    pub fn alias(&self) -> Option<&str> {
        self.alias.as_deref()
    }
    pub fn auth(&self) -> Option<&AuthConfig> {
        self.auth.as_ref()
    }
    pub fn headers(&self) -> Option<&HeadersConfig> {
        self.headers.as_ref()
    }
    pub fn plugins(&self) -> Option<&PluginsConfig> {
        self.plugins.as_ref()
    }
    pub fn rate_limit(&self) -> Option<&RateLimitConfig> {
        self.rate_limit.as_ref()
    }
    pub fn circuit_breaker(&self) -> Option<&CircuitBreakerConfig> {
        self.circuit_breaker.as_ref()
    }
    pub fn cors(&self) -> Option<&CorsConfig> {
        self.cors.as_ref()
    }
    pub fn tags(&self) -> &[String] {
        &self.tags
    }
    pub fn enabled(&self) -> bool {
        self.enabled
    }
}

pub struct CreateUpstreamRequestBuilder {
    server: Server,
    protocol: String,
    alias: Option<String>,
    auth: Option<AuthConfig>,
    headers: Option<HeadersConfig>,
    plugins: Option<PluginsConfig>,
    rate_limit: Option<RateLimitConfig>,
    circuit_breaker: Option<CircuitBreakerConfig>,
    cors: Option<CorsConfig>,
    tags: Vec<String>,
    enabled: bool,
}

impl CreateUpstreamRequestBuilder {
    pub fn alias(mut self, alias: impl Into<String>) -> Self {
        self.alias = Some(alias.into());
        self
    }
    pub fn auth(mut self, auth: AuthConfig) -> Self {
        self.auth = Some(auth);
        self
    }
    pub fn headers(mut self, headers: HeadersConfig) -> Self {
        self.headers = Some(headers);
        self
    }
    pub fn plugins(mut self, plugins: PluginsConfig) -> Self {
        self.plugins = Some(plugins);
        self
    }
    pub fn rate_limit(mut self, rate_limit: RateLimitConfig) -> Self {
        self.rate_limit = Some(rate_limit);
        self
    }
    pub fn circuit_breaker(mut self, circuit_breaker: CircuitBreakerConfig) -> Self {
        self.circuit_breaker = Some(circuit_breaker);
        self
    }
    pub fn cors(mut self, cors: CorsConfig) -> Self {
        self.cors = Some(cors);
        self
    }
    pub fn tags(mut self, tags: Vec<String>) -> Self {
        self.tags = tags;
        self
    }
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
    pub fn build(self) -> CreateUpstreamRequest {
        CreateUpstreamRequest {
            server: self.server,
            protocol: self.protocol,
            alias: self.alias,
            auth: self.auth,
            headers: self.headers,
            plugins: self.plugins,
            rate_limit: self.rate_limit,
            circuit_breaker: self.circuit_breaker,
            cors: self.cors,
            tags: self.tags,
            enabled: self.enabled,
        }
    }
}

/// Request for replacing an upstream (PUT semantics). Construct via
/// [`UpdateUpstreamRequest::builder`].
#[derive(Debug, Clone, PartialEq)]
pub struct UpdateUpstreamRequest {
    server: Server,
    protocol: String,
    alias: Option<String>,
    auth: Option<AuthConfig>,
    headers: Option<HeadersConfig>,
    plugins: Option<PluginsConfig>,
    rate_limit: Option<RateLimitConfig>,
    circuit_breaker: Option<CircuitBreakerConfig>,
    cors: Option<CorsConfig>,
    tags: Vec<String>,
    enabled: bool,
    expected_revision: Option<Revision>,
}

impl UpdateUpstreamRequest {
    /// Start building an update request. `server` and `protocol` are required.
    pub fn builder(server: Server, protocol: impl Into<String>) -> UpdateUpstreamRequestBuilder {
        UpdateUpstreamRequestBuilder {
            server,
            protocol: protocol.into(),
            alias: None,
            auth: None,
            headers: None,
            plugins: None,
            rate_limit: None,
            circuit_breaker: None,
            cors: None,
            tags: vec![],
            enabled: true,
            expected_revision: None,
        }
    }

    pub fn server(&self) -> &Server {
        &self.server
    }
    pub fn protocol(&self) -> &str {
        &self.protocol
    }
    pub fn alias(&self) -> Option<&str> {
        self.alias.as_deref()
    }
    pub fn auth(&self) -> Option<&AuthConfig> {
        self.auth.as_ref()
    }
    pub fn headers(&self) -> Option<&HeadersConfig> {
        self.headers.as_ref()
    }
    pub fn plugins(&self) -> Option<&PluginsConfig> {
        self.plugins.as_ref()
    }
    pub fn rate_limit(&self) -> Option<&RateLimitConfig> {
        self.rate_limit.as_ref()
    }
    pub fn circuit_breaker(&self) -> Option<&CircuitBreakerConfig> {
        self.circuit_breaker.as_ref()
    }
    pub fn cors(&self) -> Option<&CorsConfig> {
        self.cors.as_ref()
    }
    pub fn tags(&self) -> &[String] {
        &self.tags
    }
    pub fn enabled(&self) -> bool {
        self.enabled
    }
    pub fn expected_revision(&self) -> Option<Revision> {
        self.expected_revision
    }
}

pub struct UpdateUpstreamRequestBuilder {
    server: Server,
    protocol: String,
    alias: Option<String>,
    auth: Option<AuthConfig>,
    headers: Option<HeadersConfig>,
    plugins: Option<PluginsConfig>,
    rate_limit: Option<RateLimitConfig>,
    circuit_breaker: Option<CircuitBreakerConfig>,
    cors: Option<CorsConfig>,
    tags: Vec<String>,
    enabled: bool,
    expected_revision: Option<Revision>,
}

impl UpdateUpstreamRequestBuilder {
    pub fn alias(mut self, alias: impl Into<String>) -> Self {
        self.alias = Some(alias.into());
        self
    }
    pub fn auth(mut self, auth: AuthConfig) -> Self {
        self.auth = Some(auth);
        self
    }
    pub fn headers(mut self, headers: HeadersConfig) -> Self {
        self.headers = Some(headers);
        self
    }
    pub fn plugins(mut self, plugins: PluginsConfig) -> Self {
        self.plugins = Some(plugins);
        self
    }
    pub fn rate_limit(mut self, rate_limit: RateLimitConfig) -> Self {
        self.rate_limit = Some(rate_limit);
        self
    }
    pub fn circuit_breaker(mut self, circuit_breaker: CircuitBreakerConfig) -> Self {
        self.circuit_breaker = Some(circuit_breaker);
        self
    }
    pub fn cors(mut self, cors: CorsConfig) -> Self {
        self.cors = Some(cors);
        self
    }
    pub fn tags(mut self, tags: Vec<String>) -> Self {
        self.tags = tags;
        self
    }
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
    /// Apply the update only if the stored row still has this revision;
    /// otherwise it fails with
    /// [`crate::precondition::VERSION`] and changes nothing. Without it the
    /// update always applies.
    pub fn expected_revision(mut self, revision: Revision) -> Self {
        self.expected_revision = Some(revision);
        self
    }
    pub fn build(self) -> UpdateUpstreamRequest {
        UpdateUpstreamRequest {
            server: self.server,
            protocol: self.protocol,
            alias: self.alias,
            auth: self.auth,
            headers: self.headers,
            plugins: self.plugins,
            rate_limit: self.rate_limit,
            circuit_breaker: self.circuit_breaker,
            cors: self.cors,
            tags: self.tags,
            enabled: self.enabled,
            expected_revision: self.expected_revision,
        }
    }
}

// ---------------------------------------------------------------------------
// Route DTOs
// ---------------------------------------------------------------------------

/// Request for creating a route. Construct via [`CreateRouteRequest::builder`].
#[derive(Debug, Clone, PartialEq)]
pub struct CreateRouteRequest {
    upstream_id: Uuid,
    match_rules: MatchRules,
    plugins: Option<PluginsConfig>,
    rate_limit: Option<RateLimitConfig>,
    cors: Option<CorsConfig>,
    tags: Vec<String>,
    priority: i32,
    enabled: bool,
}

impl CreateRouteRequest {
    /// Start building a new route request. `upstream_id` and `match_rules` are required.
    pub fn builder(upstream_id: Uuid, match_rules: MatchRules) -> CreateRouteRequestBuilder {
        CreateRouteRequestBuilder {
            upstream_id,
            match_rules,
            plugins: None,
            rate_limit: None,
            cors: None,
            tags: vec![],
            priority: 0,
            enabled: true,
        }
    }

    pub fn upstream_id(&self) -> Uuid {
        self.upstream_id
    }
    pub fn match_rules(&self) -> &MatchRules {
        &self.match_rules
    }
    pub fn plugins(&self) -> Option<&PluginsConfig> {
        self.plugins.as_ref()
    }
    pub fn rate_limit(&self) -> Option<&RateLimitConfig> {
        self.rate_limit.as_ref()
    }
    pub fn cors(&self) -> Option<&CorsConfig> {
        self.cors.as_ref()
    }
    pub fn tags(&self) -> &[String] {
        &self.tags
    }
    pub fn priority(&self) -> i32 {
        self.priority
    }
    pub fn enabled(&self) -> bool {
        self.enabled
    }
}

pub struct CreateRouteRequestBuilder {
    upstream_id: Uuid,
    match_rules: MatchRules,
    plugins: Option<PluginsConfig>,
    rate_limit: Option<RateLimitConfig>,
    cors: Option<CorsConfig>,
    tags: Vec<String>,
    priority: i32,
    enabled: bool,
}

impl CreateRouteRequestBuilder {
    pub fn plugins(mut self, plugins: PluginsConfig) -> Self {
        self.plugins = Some(plugins);
        self
    }
    pub fn rate_limit(mut self, rate_limit: RateLimitConfig) -> Self {
        self.rate_limit = Some(rate_limit);
        self
    }
    pub fn cors(mut self, cors: CorsConfig) -> Self {
        self.cors = Some(cors);
        self
    }
    pub fn tags(mut self, tags: Vec<String>) -> Self {
        self.tags = tags;
        self
    }
    pub fn priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
    pub fn build(self) -> CreateRouteRequest {
        CreateRouteRequest {
            upstream_id: self.upstream_id,
            match_rules: self.match_rules,
            plugins: self.plugins,
            rate_limit: self.rate_limit,
            cors: self.cors,
            tags: self.tags,
            priority: self.priority,
            enabled: self.enabled,
        }
    }
}

/// Request for replacing a route (PUT semantics). Construct via
/// [`UpdateRouteRequest::builder`].
#[derive(Debug, Clone, PartialEq)]
pub struct UpdateRouteRequest {
    match_rules: MatchRules,
    plugins: Option<PluginsConfig>,
    rate_limit: Option<RateLimitConfig>,
    cors: Option<CorsConfig>,
    tags: Vec<String>,
    priority: i32,
    enabled: bool,
    expected_revision: Option<Revision>,
}

impl UpdateRouteRequest {
    /// Start building an update request. `match_rules` is required.
    pub fn builder(match_rules: MatchRules) -> UpdateRouteRequestBuilder {
        UpdateRouteRequestBuilder {
            match_rules,
            plugins: None,
            rate_limit: None,
            cors: None,
            tags: vec![],
            priority: 0,
            enabled: true,
            expected_revision: None,
        }
    }

    pub fn match_rules(&self) -> &MatchRules {
        &self.match_rules
    }
    pub fn plugins(&self) -> Option<&PluginsConfig> {
        self.plugins.as_ref()
    }
    pub fn rate_limit(&self) -> Option<&RateLimitConfig> {
        self.rate_limit.as_ref()
    }
    pub fn cors(&self) -> Option<&CorsConfig> {
        self.cors.as_ref()
    }
    pub fn tags(&self) -> &[String] {
        &self.tags
    }
    pub fn priority(&self) -> i32 {
        self.priority
    }
    pub fn enabled(&self) -> bool {
        self.enabled
    }
    pub fn expected_revision(&self) -> Option<Revision> {
        self.expected_revision
    }
}

pub struct UpdateRouteRequestBuilder {
    match_rules: MatchRules,
    plugins: Option<PluginsConfig>,
    rate_limit: Option<RateLimitConfig>,
    cors: Option<CorsConfig>,
    tags: Vec<String>,
    priority: i32,
    enabled: bool,
    expected_revision: Option<Revision>,
}

impl UpdateRouteRequestBuilder {
    pub fn plugins(mut self, plugins: PluginsConfig) -> Self {
        self.plugins = Some(plugins);
        self
    }
    pub fn rate_limit(mut self, rate_limit: RateLimitConfig) -> Self {
        self.rate_limit = Some(rate_limit);
        self
    }
    pub fn cors(mut self, cors: CorsConfig) -> Self {
        self.cors = Some(cors);
        self
    }
    pub fn tags(mut self, tags: Vec<String>) -> Self {
        self.tags = tags;
        self
    }
    pub fn priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
    /// Apply the update only if the stored row still has this revision;
    /// otherwise it fails with
    /// [`crate::precondition::VERSION`] and changes nothing. Without it the
    /// update always applies.
    pub fn expected_revision(mut self, revision: Revision) -> Self {
        self.expected_revision = Some(revision);
        self
    }
    pub fn build(self) -> UpdateRouteRequest {
        UpdateRouteRequest {
            match_rules: self.match_rules,
            plugins: self.plugins,
            rate_limit: self.rate_limit,
            cors: self.cors,
            tags: self.tags,
            priority: self.priority,
            enabled: self.enabled,
            expected_revision: self.expected_revision,
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// ADR-0005 defaults.
    #[test]
    fn circuit_breaker_defaults() {
        assert_eq!(
            CircuitBreakerConfig::default(),
            CircuitBreakerConfig {
                sharing: SharingMode::Private,
                enabled: true,
                failure_threshold: 5,
                timeout_seconds: 30,
                success_threshold: 3,
            }
        );
    }

    #[test]
    fn alias_standard_port_omitted() {
        let ep = Endpoint {
            scheme: Scheme::Https,
            host: "api.openai.com".into(),
            port: 443,
        };
        assert_eq!(ep.alias_contribution(), "api.openai.com");
    }

    #[test]
    fn alias_http_port_80_omitted() {
        let ep = Endpoint {
            scheme: Scheme::Http,
            host: "example.com".into(),
            port: 80,
        };
        assert_eq!(ep.alias_contribution(), "example.com");
    }

    /// Only the scheme's own default port is dropped (#4979).
    #[test]
    fn alias_keeps_the_other_schemes_default_port() {
        let https_80 = Endpoint {
            scheme: Scheme::Https,
            host: "example.com".into(),
            port: 80,
        };
        assert_eq!(https_80.alias_contribution(), "example.com:80");
        let http_443 = Endpoint {
            scheme: Scheme::Http,
            host: "example.com".into(),
            port: 443,
        };
        assert_eq!(http_443.alias_contribution(), "example.com:443");
    }

    #[test]
    fn default_port_per_scheme() {
        assert_eq!(Scheme::Http.default_port(), 80);
        for scheme in [Scheme::Https, Scheme::Wss, Scheme::Wt, Scheme::Grpc] {
            assert_eq!(scheme.default_port(), 443, "{scheme:?}");
        }
    }

    #[test]
    fn alias_nonstandard_port_included() {
        let ep = Endpoint {
            scheme: Scheme::Https,
            host: "api.openai.com".into(),
            port: 8443,
        };
        assert_eq!(ep.alias_contribution(), "api.openai.com:8443");
    }

    #[test]
    fn default_scheme_is_https() {
        assert_eq!(Scheme::default(), Scheme::Https);
    }

    #[test]
    fn endpoint_round_trip() {
        let ep = Endpoint {
            scheme: Scheme::Wss,
            host: "stream.example.com".into(),
            port: 9090,
        };
        let ep2 = ep.clone();
        assert_eq!(ep, ep2);
    }

    #[test]
    fn route_construction() {
        let route = Route {
            id: Uuid::nil(),
            tenant_id: Uuid::nil(),
            upstream_id: Uuid::nil(),
            match_rules: MatchRules {
                http: Some(HttpMatch {
                    methods: vec![HttpMethod::Post],
                    path: "/v1/chat/completions".into(),
                    query_allowlist: vec![],
                    path_suffix_mode: PathSuffixMode::Append,
                }),
                grpc: None,
            },
            plugins: None,
            rate_limit: None,
            cors: None,
            tags: vec![],
            priority: 0,
            enabled: true,
            revision: Revision::INITIAL,
        };
        assert!(route.enabled);
        assert_eq!(route.priority, 0);
        let http = route.match_rules.http.unwrap();
        assert_eq!(http.path_suffix_mode, PathSuffixMode::Append);
        assert!(http.query_allowlist.is_empty());
    }

    #[test]
    fn http_method_equality() {
        assert_eq!(HttpMethod::Post, HttpMethod::Post);
        assert_ne!(HttpMethod::Get, HttpMethod::Post);
    }

    #[test]
    fn default_sharing_mode_is_private() {
        assert_eq!(SharingMode::default(), SharingMode::Private);
    }

    #[test]
    fn default_passthrough_mode_is_none() {
        assert_eq!(PassthroughMode::default(), PassthroughMode::None);
    }

    #[test]
    fn default_rate_limit_algorithm_is_token_bucket() {
        assert_eq!(
            RateLimitAlgorithm::default(),
            RateLimitAlgorithm::TokenBucket
        );
    }

    #[test]
    fn default_window_is_second() {
        assert_eq!(Window::default(), Window::Second);
    }

    #[test]
    fn default_path_suffix_mode_is_append() {
        assert_eq!(PathSuffixMode::default(), PathSuffixMode::Append);
    }
}
