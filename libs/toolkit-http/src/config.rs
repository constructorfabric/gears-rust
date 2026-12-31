use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rustls_pki_types::CertificateDer;

/// Default User-Agent string for HTTP requests
pub const DEFAULT_USER_AGENT: &str = concat!("toolkit-http/", env!("CARGO_PKG_VERSION"));

/// Standard idempotency key header name (display form)
pub const IDEMPOTENCY_KEY_HEADER: &str = "Idempotency-Key";

/// Lowercase idempotency key header for `HeaderName` construction
const IDEMPOTENCY_KEY_HEADER_LOWER: &str = "idempotency-key";

/// Conditions that trigger a retry
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum RetryTrigger {
    /// Transport-level errors (connection refused, DNS failure, reset, etc.)
    TransportError,
    /// Request timeout
    Timeout,
    /// Specific HTTP status code
    Status(u16),
    /// Error that is never retryable (e.g., `DeadlineExceeded`, `ServiceClosed`)
    NonRetryable,
}

impl RetryTrigger {
    /// Create a trigger for HTTP 429 Too Many Requests
    pub const TOO_MANY_REQUESTS: Self = Self::Status(429);
    /// Create a trigger for HTTP 408 Request Timeout
    pub const REQUEST_TIMEOUT: Self = Self::Status(408);
    /// Create a trigger for HTTP 500 Internal Server Error
    pub const INTERNAL_SERVER_ERROR: Self = Self::Status(500);
    /// Create a trigger for HTTP 502 Bad Gateway
    pub const BAD_GATEWAY: Self = Self::Status(502);
    /// Create a trigger for HTTP 503 Service Unavailable
    pub const SERVICE_UNAVAILABLE: Self = Self::Status(503);
    /// Create a trigger for HTTP 504 Gateway Timeout
    pub const GATEWAY_TIMEOUT: Self = Self::Status(504);
}

/// Check if HTTP method is idempotent (safe to retry) per RFC 9110.
///
/// Idempotent methods: GET, HEAD, PUT, DELETE, OPTIONS, TRACE.
/// Non-idempotent methods: POST, PATCH.
#[must_use]
pub fn is_idempotent_method(method: &http::Method) -> bool {
    matches!(
        *method,
        http::Method::GET
            | http::Method::HEAD
            | http::Method::PUT
            | http::Method::DELETE
            | http::Method::OPTIONS
            | http::Method::TRACE
    )
}

/// Exponential backoff configuration for retries
///
/// Computes delay as: `min(initial * multiplier^attempt, max)` with optional jitter.
#[derive(Debug, Clone)]
pub struct ExponentialBackoff {
    /// Initial backoff duration (default: 100ms)
    pub initial: Duration,

    /// Maximum backoff duration (default: 10s)
    pub max: Duration,

    /// Backoff multiplier for exponential growth (default: 2.0)
    pub multiplier: f64,

    /// Enable jitter to prevent thundering herd (default: true)
    ///
    /// When enabled, adds random delay of 0-25% to each backoff.
    pub jitter: bool,
}

impl Default for ExponentialBackoff {
    fn default() -> Self {
        Self {
            initial: Duration::from_millis(100),
            max: Duration::from_secs(10),
            multiplier: 2.0,
            jitter: true,
        }
    }
}

impl ExponentialBackoff {
    /// Create backoff with custom initial and max durations
    #[must_use]
    pub fn new(initial: Duration, max: Duration) -> Self {
        Self {
            initial,
            max,
            ..Default::default()
        }
    }

    /// Create fast backoff for testing (1ms initial, 100ms max, no jitter)
    #[must_use]
    pub fn fast() -> Self {
        Self {
            initial: Duration::from_millis(1),
            max: Duration::from_millis(100),
            multiplier: 2.0,
            jitter: false,
        }
    }

    /// Create aggressive backoff (50ms initial, 30s max)
    #[must_use]
    pub fn aggressive() -> Self {
        Self {
            initial: Duration::from_millis(50),
            max: Duration::from_secs(30),
            multiplier: 2.0,
            jitter: true,
        }
    }
}

/// Retry policy configuration with exponential backoff
///
/// Retry decisions are based on two sets of triggers:
/// - `always_retry`: Conditions that always trigger retry (regardless of HTTP method)
/// - `idempotent_retry`: Conditions that trigger retry only for idempotent methods (GET, HEAD, PUT, DELETE, OPTIONS, TRACE)
///   OR when the request has an idempotency key header
///
/// **Safety by default**: Non-idempotent methods (POST, PATCH) are only retried on
/// triggers in `always_retry` unless the request contains an idempotency key header.
#[derive(Debug, Clone)]
pub struct RetryConfig {
    /// Maximum number of retries after the initial attempt (0 = no retries, default: 3)
    /// Total attempts = 1 (initial) + `max_retries`
    pub max_retries: usize,

    /// Backoff strategy configuration
    pub backoff: ExponentialBackoff,

    /// Triggers that always retry regardless of HTTP method
    /// Default: [Status(429)]
    ///
    /// **Note**: `TransportError` and `Timeout` are NOT in `always_retry` by default to avoid
    /// duplicating non-idempotent requests. They are in `idempotent_retry` instead.
    pub always_retry: HashSet<RetryTrigger>,

    /// Triggers that only retry for idempotent methods (GET, HEAD, OPTIONS, TRACE)
    /// OR when the request has an idempotency key header.
    /// Default: `[TransportError, Timeout, Status(408), Status(500), Status(502), Status(503), Status(504)]`
    pub idempotent_retry: HashSet<RetryTrigger>,

    /// If true, ignore the `Retry-After` HTTP header and always use backoff policy.
    /// If false (default), use `Retry-After` value when present for computing retry delay.
    pub ignore_retry_after: bool,

    /// Maximum bytes to drain from response body before retrying on HTTP status.
    /// Draining the body allows connection reuse. Default: 64 KiB.
    /// If the body exceeds this limit, draining stops and the connection may not be reused.
    ///
    /// **Note**: This limit applies to **decompressed** bytes. For compressed responses,
    /// the actual network traffic may be smaller than the configured limit.
    pub retry_response_drain_limit: usize,

    /// Whether to skip draining response body on retry.
    ///
    /// When `true`, the response body is not drained before retrying, meaning
    /// connections may not be reused after retryable errors. This saves CPU/memory
    /// by not decompressing error response bodies.
    ///
    /// # Performance Tradeoff
    ///
    /// Body draining operates on **decompressed** bytes (after `DecompressionLayer`).
    /// When servers return compressed error responses (e.g., gzip-compressed 503 HTML),
    /// draining requires CPU to decompress the body even though we discard the content.
    ///
    /// **Recommendation:**
    /// - Set to `true` for high-throughput services where connection reuse is less
    ///   important than CPU efficiency, or when error responses are typically compressed
    /// - Keep `false` (default) for low-to-medium throughput services where connection
    ///   reuse reduces latency and TCP connection overhead
    ///
    /// The `Content-Length` header is checked before draining; bodies larger than
    /// `retry_response_drain_limit` are skipped automatically regardless of this setting.
    ///
    /// Default: `false` (drain enabled for connection reuse)
    pub skip_drain_on_retry: bool,

    /// Header name that, when present on a request, enables retry for non-idempotent methods.
    /// Default: "Idempotency-Key"
    ///
    /// Set to `None` to disable idempotency-key based retry (only `always_retry` triggers
    /// will apply to non-idempotent methods).
    ///
    /// When a request includes this header, triggers in `idempotent_retry` will apply
    /// regardless of the HTTP method.
    ///
    /// Pre-parsed at config construction to avoid runtime parsing overhead.
    pub idempotency_key_header: Option<http::header::HeaderName>,
}

/// Default drain limit for response bodies before retry (64 KiB)
pub const DEFAULT_RETRY_RESPONSE_DRAIN_LIMIT: usize = 64 * 1024;

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_retries: 3,
            backoff: ExponentialBackoff::default(),
            // Only 429 always retries - server explicitly requests retry
            always_retry: HashSet::from([RetryTrigger::TOO_MANY_REQUESTS]),
            // TransportError and Timeout moved here for safety - only retry idempotent methods
            // or when idempotency key header is present
            idempotent_retry: HashSet::from([
                RetryTrigger::TransportError,
                RetryTrigger::Timeout,
                RetryTrigger::REQUEST_TIMEOUT,
                RetryTrigger::INTERNAL_SERVER_ERROR,
                RetryTrigger::BAD_GATEWAY,
                RetryTrigger::SERVICE_UNAVAILABLE,
                RetryTrigger::GATEWAY_TIMEOUT,
            ]),
            ignore_retry_after: false,
            retry_response_drain_limit: DEFAULT_RETRY_RESPONSE_DRAIN_LIMIT,
            skip_drain_on_retry: false,
            idempotency_key_header: Some(http::header::HeaderName::from_static(
                IDEMPOTENCY_KEY_HEADER_LOWER,
            )),
        }
    }
}

impl RetryConfig {
    /// Create config with no retries
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            max_retries: 0,
            ..Default::default()
        }
    }

    /// Create config with aggressive retry policy (retries all 5xx for any method)
    ///
    /// **WARNING**: This policy retries non-idempotent methods on transport errors
    /// and timeouts, which may cause duplicate side effects. Use with caution.
    #[must_use]
    pub fn aggressive() -> Self {
        Self {
            max_retries: 5,
            backoff: ExponentialBackoff::aggressive(),
            always_retry: HashSet::from([
                RetryTrigger::TransportError,
                RetryTrigger::Timeout,
                RetryTrigger::TOO_MANY_REQUESTS,
                RetryTrigger::REQUEST_TIMEOUT,
                RetryTrigger::INTERNAL_SERVER_ERROR,
                RetryTrigger::BAD_GATEWAY,
                RetryTrigger::SERVICE_UNAVAILABLE,
                RetryTrigger::GATEWAY_TIMEOUT,
            ]),
            idempotent_retry: HashSet::new(),
            ignore_retry_after: false,
            retry_response_drain_limit: DEFAULT_RETRY_RESPONSE_DRAIN_LIMIT,
            skip_drain_on_retry: false,
            idempotency_key_header: Some(http::header::HeaderName::from_static(
                IDEMPOTENCY_KEY_HEADER_LOWER,
            )),
        }
    }

    /// Check if the given trigger should cause a retry for the given HTTP method
    ///
    /// # Arguments
    /// * `trigger` - The condition that triggered the retry consideration
    /// * `method` - The HTTP method of the request
    /// * `has_idempotency_key` - Whether the request has an idempotency key header
    ///
    /// # Retry Logic
    /// - Triggers in `always_retry` are always retried regardless of method
    /// - Triggers in `idempotent_retry` are retried if:
    ///   - The method is idempotent (GET, HEAD, PUT, DELETE, OPTIONS, TRACE), OR
    ///   - The request has an idempotency key header
    #[must_use]
    pub fn should_retry(
        &self,
        trigger: RetryTrigger,
        method: &http::Method,
        has_idempotency_key: bool,
    ) -> bool {
        if self.always_retry.contains(&trigger) {
            return true;
        }
        if self.idempotent_retry.contains(&trigger)
            && (is_idempotent_method(method) || has_idempotency_key)
        {
            return true;
        }
        false
    }
}

/// Concurrency-limit configuration.
///
/// Despite the name, this is a *concurrency* cap (max in-flight requests), not a
/// requests-per-second rate limit. Installed by
/// [`HttpClientBuilder::concurrency_limit`](crate::builder::HttpClientBuilder::concurrency_limit);
/// see there for the load-shedding behaviour.
#[derive(Debug, Clone)]
pub struct RateLimitConfig {
    /// Maximum in-flight requests at once. Defaults to 100
    /// ([`RateLimitConfig::default`]). `usize::MAX` disables the limiter
    /// entirely (the layer is skipped in `build`); `0` is clamped to `1` at
    /// `build` time so the client can never wedge shedding every request.
    pub max_concurrent_requests: usize,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            max_concurrent_requests: 100,
        }
    }
}

impl RateLimitConfig {
    /// Create config with unlimited concurrency
    #[must_use]
    pub fn unlimited() -> Self {
        Self {
            max_concurrent_requests: usize::MAX,
        }
    }

    /// Create config with very conservative limit
    #[must_use]
    pub fn conservative() -> Self {
        Self {
            max_concurrent_requests: 10,
        }
    }
}

/// Configuration for redirect behavior
///
/// Controls how the HTTP client handles 3xx redirect responses with security protections.
///
/// ## Security Features
///
/// - **Same-origin enforcement**: By default, only follows redirects to the same host
/// - **Header stripping**: Removes `Authorization`, `Cookie` on cross-origin redirects
/// - **Downgrade protection**: Blocks HTTPS → HTTP redirects
/// - **Host allow-list**: Configurable list of trusted redirect targets
///
/// ## Example
///
/// ```rust,ignore
/// use toolkit_http::RedirectConfig;
/// use std::collections::HashSet;
///
/// // Permissive mode for general-purpose clients
/// let config = RedirectConfig::permissive();
///
/// // Custom allow-list for trusted hosts
/// let config = RedirectConfig {
///     same_origin_only: true,
///     allowed_redirect_hosts: HashSet::from(["cdn.example.com".to_string()]),
///     ..Default::default()
/// };
/// ```
#[derive(Debug, Clone)]
pub struct RedirectConfig {
    /// Maximum number of redirects to follow (default: 10)
    ///
    /// Set to `0` to disable redirect following entirely.
    pub max_redirects: usize,

    /// Only allow same-origin redirects (default: true)
    ///
    /// When `true`, redirects to different hosts are blocked unless the target
    /// host is in `allowed_redirect_hosts`.
    ///
    /// **Security**: This is the safest default, preventing SSRF attacks where
    /// a malicious server redirects requests to internal services.
    pub same_origin_only: bool,

    /// Hosts that are allowed as redirect targets even when `same_origin_only` is true
    ///
    /// Use this to allow redirects to known, trusted hosts (e.g., CDN domains,
    /// authentication servers).
    ///
    /// **Note**: Entries should be hostnames only, without scheme or port.
    /// Example: `"cdn.example.com"`, not `"https://cdn.example.com"`.
    pub allowed_redirect_hosts: HashSet<String>,

    /// Strip sensitive headers on cross-origin redirects (default: true)
    ///
    /// When a redirect goes to a different origin (even if allowed), this removes:
    /// - `Authorization` header (prevents credential leakage)
    /// - `Cookie` header (prevents session hijacking)
    /// - `Proxy-Authorization` header
    ///
    /// **Security**: Always keep this enabled unless you have specific requirements.
    pub strip_sensitive_headers: bool,

    /// Allow HTTPS → HTTP downgrades (default: false)
    ///
    /// When `false`, redirects from HTTPS to HTTP are blocked.
    ///
    /// **Security**: Downgrades expose traffic to interception. Only enable
    /// for testing with local mock servers.
    pub allow_https_downgrade: bool,
}

impl Default for RedirectConfig {
    fn default() -> Self {
        Self {
            max_redirects: 10,
            same_origin_only: true,
            allowed_redirect_hosts: HashSet::new(),
            strip_sensitive_headers: true,
            allow_https_downgrade: false,
        }
    }
}

impl RedirectConfig {
    /// Create a permissive configuration that allows all redirects with header stripping
    ///
    /// This is suitable for general-purpose HTTP clients that need to follow
    /// redirects to any host, but still want protection against credential leakage.
    ///
    /// **Note**: This configuration still blocks HTTPS → HTTP downgrades.
    #[must_use]
    pub fn permissive() -> Self {
        Self {
            max_redirects: 10,
            same_origin_only: false,
            allowed_redirect_hosts: HashSet::new(),
            strip_sensitive_headers: true,
            allow_https_downgrade: false,
        }
    }

    /// Create a configuration that disables redirect following
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            max_redirects: 0,
            ..Default::default()
        }
    }

    /// Create a configuration for testing (allows HTTP, permissive)
    ///
    /// **WARNING**: Only use for local testing with mock servers.
    #[must_use]
    pub fn for_testing() -> Self {
        Self {
            max_redirects: 10,
            same_origin_only: false,
            allowed_redirect_hosts: HashSet::new(),
            strip_sensitive_headers: true, // Still strip headers even in tests
            allow_https_downgrade: true,   // Allow for HTTP mock servers
        }
    }
}

/// TLS root certificate configuration
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum TlsRootConfig {
    /// Use Mozilla's root certificates (webpki-roots, no OS dependency)
    #[default]
    WebPki,
    /// Use OS native root certificate store
    Native,
}

/// Transport security configuration
///
/// Controls whether the client enforces TLS or allows insecure HTTP.
///
/// [`TransportSecurity::default`] is `TlsOnly` under `--features fips` and
/// `AllowInsecureHttp` otherwise, the same as every non-testing preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransportSecurity {
    /// Require TLS for all connections (HTTPS only)
    TlsOnly,
    /// Allow insecure HTTP connections
    ///
    /// Use [`HttpClientBuilder::deny_insecure_http`] to switch to `TlsOnly`
    /// when TLS enforcement is required.
    ///
    /// **FIPS**: under `--features fips` this is never the default; it has to
    /// be selected explicitly, and [`HttpClientBuilder::build`] logs a warning
    /// when it is. FIPS 140-3 covers the crypto modules, not whether a given
    /// connection is encrypted, so whether plaintext is acceptable (e.g. to a
    /// loopback mTLS sidecar) is a deployment decision.
    ///
    /// [`HttpClientBuilder::deny_insecure_http`]: crate::builder::HttpClientBuilder::deny_insecure_http
    /// [`HttpClientBuilder::build`]: crate::builder::HttpClientBuilder::build
    AllowInsecureHttp,
    /// Require TLS, except plaintext `http://` to a loopback IP literal
    /// (`127.0.0.0/8`, `::1`). A host name gets no exemption, `localhost`
    /// included. The check runs on the request URL and again on every
    /// connection, so a redirect cannot reach another plaintext host.
    ///
    /// The client side of `tls.between_processes: native` (ADR-0013,
    /// "Exemptions").
    TlsOnlyExceptLoopback,
    /// Only loopback IP literals (`127.0.0.0/8`, `::1`), over `http://` or
    /// `https://`; every other host is refused, `localhost` included. The
    /// check runs on the request URL and again on every connection.
    ///
    /// The client side of the secure installation profile with
    /// `tls.between_processes: none` (ADR-0013, "Secure installation
    /// profile"): a single-host installation on loopback.
    LoopbackOnly,
    /// Only loopback IP literals, and only over `https://`: the host rule of
    /// [`Self::LoopbackOnly`] on top of [`Self::TlsOnly`]. The secure profile
    /// with mode `none` for a client that requires TLS (an explicit
    /// `require_tls: true`, or the FIPS-build default): the profile restricts
    /// the hosts and never loosens the scheme.
    LoopbackTlsOnly,
}

impl TransportSecurity {
    /// Whether an `http://` URL whose host is `host` may be used.
    #[must_use]
    pub fn allows_plaintext_to(self, host: &str) -> bool {
        match self {
            Self::AllowInsecureHttp => true,
            Self::TlsOnly | Self::LoopbackTlsOnly => false,
            Self::TlsOnlyExceptLoopback | Self::LoopbackOnly => {
                toolkit_security::tls::is_loopback_ip_literal(host)
            }
        }
    }

    /// Whether `host` may be dialled at all, whatever the scheme: only
    /// [`Self::LoopbackOnly`] and [`Self::LoopbackTlsOnly`] restrict it, to a
    /// loopback IP literal.
    #[must_use]
    pub fn allows_host(self, host: &str) -> bool {
        match self {
            Self::LoopbackOnly | Self::LoopbackTlsOnly => {
                toolkit_security::tls::is_loopback_ip_literal(host)
            }
            Self::AllowInsecureHttp | Self::TlsOnly | Self::TlsOnlyExceptLoopback => true,
        }
    }

    /// This transport restricted to loopback IP literals, keeping its scheme
    /// rule: a transport that refuses plaintext everywhere
    /// ([`Self::TlsOnly`]) becomes [`Self::LoopbackTlsOnly`]; one that allows
    /// plaintext to loopback becomes [`Self::LoopbackOnly`].
    #[must_use]
    pub fn restricted_to_loopback(self) -> Self {
        match self {
            Self::TlsOnly | Self::LoopbackTlsOnly => Self::LoopbackTlsOnly,
            Self::AllowInsecureHttp | Self::TlsOnlyExceptLoopback | Self::LoopbackOnly => {
                Self::LoopbackOnly
            }
        }
    }
}

impl Default for TransportSecurity {
    fn default() -> Self {
        DEFAULT_TRANSPORT
    }
}

/// Default transport security for built-in presets.
///
/// Under `--features fips` every non-testing preset defaults to
/// [`TransportSecurity::TlsOnly`] so cleartext HTTP cannot be selected by
/// accident; otherwise the historical [`TransportSecurity::AllowInsecureHttp`]
/// default is retained for local development convenience.
#[cfg(feature = "fips")]
const DEFAULT_TRANSPORT: TransportSecurity = TransportSecurity::TlsOnly;
#[cfg(not(feature = "fips"))]
const DEFAULT_TRANSPORT: TransportSecurity = TransportSecurity::AllowInsecureHttp;

/// Minimum TLS protocol version the client will negotiate.
///
/// Maps onto the rustls protocol-version slice passed to
/// `ClientConfig::builder_with_provider(..).with_protocol_versions(..)`:
/// - [`TlsVersion::Tls12`] advertises both TLS 1.2 and TLS 1.3 (the historical
///   `with_safe_default_protocol_versions()` behaviour).
/// - [`TlsVersion::Tls13`] advertises TLS 1.3 only.
///
/// This is a *user* knob; it does not relax FIPS hardening. Under
/// `--features fips`, `tls::apply_fips_hardening` still asserts
/// `ClientConfig::fips()`, so a version selection incompatible with the active
/// FIPS provider surfaces as a [`crate::error::HttpError::Tls`] at build time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum TlsVersion {
    /// Allow TLS 1.2 and TLS 1.3 (default — matches rustls safe defaults).
    #[default]
    Tls12,
    /// Require TLS 1.3; reject TLS 1.2 handshakes.
    Tls13,
}

/// Client-certificate (mutual TLS) identity.
///
/// Holds filesystem paths to PEM-encoded material rather than parsed key bytes
/// so that [`HttpClientConfig`] stays cheaply `Clone`/`Debug` and no private-key
/// bytes are held in the config. The files are read and parsed lazily in
/// [`HttpClientBuilder::build`]; IO or parse failures are reported as
/// [`crate::error::HttpError::Tls`].
///
/// [`HttpClientBuilder::build`]: crate::builder::HttpClientBuilder::build
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClientAuthConfig {
    /// Path to a PEM file containing the client certificate chain
    /// (leaf first, then intermediates).
    pub cert_chain: PathBuf,
    /// Path to a PEM file containing the client private key
    /// (PKCS#8, PKCS#1/RSA, or SEC1/EC).
    pub key: PathBuf,
}

impl ClientAuthConfig {
    /// Construct a mutual-TLS identity from PEM cert-chain and key file paths.
    #[must_use]
    pub fn new(cert_chain: impl Into<PathBuf>, key: impl Into<PathBuf>) -> Self {
        Self {
            cert_chain: cert_chain.into(),
            key: key.into(),
        }
    }
}

/// TLS handshake configuration for the HTTP client.
///
/// Carries knobs that shape the rustls `ClientConfig` beyond the root-trust
/// strategy (which lives in [`TlsRootConfig`]):
/// - [`TlsConfig::min_version`] — minimum negotiated protocol version.
/// - [`TlsConfig::client_auth`] — optional mutual-TLS client identity.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TlsConfig {
    /// Minimum TLS protocol version (default: [`TlsVersion::Tls12`]).
    pub min_version: TlsVersion,
    /// Optional client-certificate identity for mutual TLS (default: `None`).
    pub client_auth: Option<ClientAuthConfig>,
}

/// Overall HTTP client configuration
#[derive(Clone)]
#[non_exhaustive]
pub struct HttpClientConfig {
    /// Per-request timeout (default: 30 seconds)
    ///
    /// This timeout applies to each individual HTTP request/attempt.
    /// If retries are enabled, each retry attempt gets its own timeout.
    pub request_timeout: Duration,

    /// Total timeout spanning all retry attempts (default: None)
    ///
    /// When set, the entire operation (including all retries and backoff delays)
    /// must complete within this duration. If the deadline is exceeded,
    /// the request fails with `HttpError::DeadlineExceeded(total_timeout)`.
    ///
    /// When `None`, there is no total deadline - each attempt can take up to
    /// `request_timeout`, and retries can continue indefinitely within their limits.
    pub total_timeout: Option<Duration>,

    /// Maximum response body size in bytes (default: 10 MB)
    pub max_body_size: usize,

    /// User-Agent header value (default: "toolkit-http/1.0")
    pub user_agent: String,

    /// Retry policy configuration
    pub retry: Option<RetryConfig>,

    /// Rate limiting / concurrency configuration
    pub rate_limit: Option<RateLimitConfig>,

    /// Transport security mode.
    ///
    /// Default: `TlsOnly` under `--features fips`, `AllowInsecureHttp` otherwise.
    /// Only [`HttpClientConfig::for_testing`] keeps `AllowInsecureHttp` regardless
    /// of features. Under `--features fips`, setting `AllowInsecureHttp` is an
    /// explicit opt-in: [`HttpClientBuilder::build`] accepts it and logs a warning.
    ///
    /// Use [`HttpClientBuilder::deny_insecure_http`] to enforce TLS for all connections.
    ///
    /// [`HttpClientBuilder::build`]: crate::builder::HttpClientBuilder::build
    pub transport: TransportSecurity,

    /// TLS root certificate strategy (default: `WebPki`). See also
    /// [`extra_root_certs`](Self::extra_root_certs).
    pub tls_roots: TlsRootConfig,

    /// TLS handshake configuration: minimum protocol version and optional
    /// mutual-TLS client identity (default: [`TlsConfig::default`] — TLS 1.2
    /// floor, no client auth).
    pub tls: TlsConfig,

    /// Enable OpenTelemetry tracing layer (default: false)
    /// Creates spans for outbound requests and injects trace context headers.
    pub otel: bool,

    /// Buffer capacity for concurrent request handling (default: 1024)
    ///
    /// The HTTP client uses an internal buffer to allow multiple concurrent
    /// requests without external locking. This sets the maximum number of
    /// requests that can be queued waiting for processing.
    pub buffer_capacity: usize,

    /// Redirect policy configuration (default: same-origin only with header stripping)
    ///
    /// Controls how 3xx redirect responses are handled with security protections:
    /// - Same-origin enforcement (SSRF protection)
    /// - Sensitive header stripping on cross-origin redirects
    /// - HTTPS downgrade protection
    ///
    /// Use `RedirectConfig::permissive()` for general-purpose HTTP client behavior
    /// that allows cross-origin redirects with header stripping.
    ///
    /// Use `RedirectConfig::disabled()` to turn off redirect following entirely.
    pub redirect: RedirectConfig,

    /// Timeout for idle connections in the pool (default: 90 seconds)
    ///
    /// Connections that remain idle (unused) for longer than this duration
    /// will be closed and removed from the pool. This prevents resource leaks
    /// and ensures connections don't become stale.
    ///
    /// Set to `None` to use hyper-util's default idle timeout.
    pub pool_idle_timeout: Option<Duration>,

    /// Maximum number of idle connections per host (default: 32)
    ///
    /// Limits how many idle connections are kept in the pool for each host.
    /// Setting this to `0` disables connection reuse entirely.
    /// Setting this too high may waste resources on rarely-used connections.
    ///
    /// **Note**: This only limits *idle* connections. Active connections are
    /// not limited by this setting.
    pub pool_max_idle_per_host: usize,

    /// Bound on establishing a connection: DNS, TCP connect (to the destination
    /// or the proxy), proxy `CONNECT` and TLS handshake together (default:
    /// `None`, bounded only by `request_timeout`). A connect timeout surfaces
    /// as [`HttpError::Transport`](crate::HttpError::Transport).
    pub connect_timeout: Option<Duration>,

    /// Extra trust anchors added to the store selected by `tls_roots`
    /// (default: none). Use for a private CA without touching the OS store.
    /// With [`TlsRootConfig::Native`], they also stand in for an OS store
    /// that has no usable certificate.
    pub extra_root_certs: Arc<[CertificateDer<'static>]>,

    /// Outbound (forward) proxy (default: [`OutboundProxy::None`]).
    pub outbound_proxy: OutboundProxy,

    /// A reloadable TLS bundle (ADR-0013) for destinations (default: none).
    ///
    /// When the bundle has a `ca`, it is the complete trust set: `tls_roots`
    /// and `extra_root_certs` are not used for destinations. When it has a
    /// certificate and key, they are the client identity; setting
    /// [`TlsConfig::client_auth`] as well fails the build. The lowest TLS
    /// version is the stricter of the bundle's and [`TlsConfig::min_version`].
    /// Each new connection uses the bundle's current material, so a reload
    /// applies to new connections without rebuilding the client. Open
    /// connections keep the material they were made with, pooled ones
    /// included: an idle pooled connection is closed after
    /// [`Self::pool_idle_timeout`] (hyper's 90 s when `None`), but one that is
    /// reused without a pause that long keeps the old trust and identity
    /// until either side closes it. The client sets no maximum connection
    /// lifetime. An `https://` proxy is still verified with `tls_roots` and
    /// `extra_root_certs`.
    pub tls_bundle: Option<Arc<toolkit_security::tls::TlsBundle>>,

    /// Decides which addresses the client may connect to (default: `None`,
    /// every address). See [`ConnectFilter`]. Cannot be combined with an
    /// outbound proxy: [`HttpClientBuilder::build`] fails.
    ///
    /// [`HttpClientBuilder::build`]: crate::builder::HttpClientBuilder::build
    pub connect_filter: Option<Arc<dyn ConnectFilter>>,
}

/// Decides whether the client may connect to an address (an SSRF policy).
///
/// The client resolves the request host itself, asks the filter about every
/// address and connects only to one the filter allowed, so the address checked
/// is the address dialed: a name that resolves differently a moment later
/// (DNS rebinding) cannot pass. An IP-literal host is checked the same way.
/// Every connection goes through the filter, including one made to follow a
/// redirect.
pub trait ConnectFilter: Send + Sync {
    /// `Err(reason)` refuses `addr`, which `host` resolved to (or names, when
    /// the host is an IP literal). The refusal covers that address only: the
    /// client still connects to the host's other addresses that the filter
    /// allows. When every address is refused, the request fails with
    /// [`HttpError::ConnectDenied`](crate::HttpError::ConnectDenied) and is
    /// not retried.
    ///
    /// # Errors
    ///
    /// Returns the reason when the address must not be dialed.
    fn check(&self, host: &str, addr: &std::net::SocketAddr) -> Result<(), String>;
}

/// Outbound (forward) proxy for client connections.
///
/// HTTPS destinations go through an HTTP `CONNECT` tunnel; TLS still runs end
/// to end with the destination, so `tls_roots`, `extra_root_certs` and FIPS
/// hardening apply unchanged. Plain-HTTP destinations (only reachable with
/// [`TransportSecurity::AllowInsecureHttp`]) are forwarded in absolute form.
///
/// Proxy URLs use `http` (a missing scheme means `http`) or `https`; anything
/// else fails [`HttpClientBuilder::build`]. An `https://` proxy is verified
/// with the same roots as destinations but is never sent the client
/// certificate. SOCKS and OS proxy settings are not supported. Credentials in
/// the URL (`http://user:pass@host:port`, percent-encoded, `@` included) are sent to the
/// proxy as `Basic` `Proxy-Authorization`; with an `http://` proxy that hop,
/// and the credentials, are cleartext.
///
/// [`HttpClientBuilder::build`]: crate::builder::HttpClientBuilder::build
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum OutboundProxy {
    /// Connect directly (default).
    #[default]
    None,
    /// Read `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY` and `NO_PROXY` once, when
    /// the client is built.
    ///
    /// `HTTPS_PROXY` is used for HTTPS destinations and `HTTP_PROXY` for plain
    /// HTTP; `ALL_PROXY` fills in when that variable is unset or empty. Of
    /// each upper/lower case pair the upper case one wins when it is set, even
    /// to an empty value (curl prefers lower case). Only the URLs that will be
    /// used are validated: `HTTP_PROXY` is ignored unless plain HTTP is
    /// allowed.
    ///
    /// When `REQUEST_METHOD` is set (a CGI process), the environment proxy is
    /// ignored: `HTTP_PROXY` there can come from a request header (httpoxy).
    FromEnv,
    /// Use the given proxies.
    Explicit(ExplicitProxy),
}

impl From<ExplicitProxy> for OutboundProxy {
    fn from(proxy: ExplicitProxy) -> Self {
        Self::Explicit(proxy)
    }
}

/// Proxies for [`OutboundProxy::Explicit`].
#[derive(Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExplicitProxy {
    /// Proxy for `http://` destinations.
    pub http: Option<String>,
    /// Proxy for `https://` destinations.
    pub https: Option<String>,
    /// Comma-separated bypass list in `NO_PROXY` syntax: host names
    /// (matching subdomains too), IPs, CIDRs, or `*`.
    pub no_proxy: Option<String>,
}

impl ExplicitProxy {
    /// Use `proxy_url` for both `http://` and `https://` destinations.
    #[must_use]
    pub fn all(proxy_url: impl Into<String>) -> Self {
        let url = proxy_url.into();
        Self {
            http: Some(url.clone()),
            https: Some(url),
            no_proxy: None,
        }
    }

    /// Set the proxy for `http://` destinations.
    #[must_use]
    pub fn with_http(mut self, proxy_url: impl Into<String>) -> Self {
        self.http = Some(proxy_url.into());
        self
    }

    /// Set the proxy for `https://` destinations.
    #[must_use]
    pub fn with_https(mut self, proxy_url: impl Into<String>) -> Self {
        self.https = Some(proxy_url.into());
        self
    }

    /// Set the bypass list.
    #[must_use]
    pub fn with_no_proxy(mut self, list: impl Into<String>) -> Self {
        self.no_proxy = Some(list.into());
        self
    }
}

impl std::fmt::Debug for ExplicitProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExplicitProxy")
            .field("http", &self.http.as_deref().map(redact_userinfo))
            .field("https", &self.https.as_deref().map(redact_userinfo))
            .field("no_proxy", &self.no_proxy)
            .finish()
    }
}

/// Replace everything between the scheme and the last `@` with `***`.
///
/// Uses the last `@` of the whole string, not of the authority: unencoded
/// `/`, `?` or `#` in a password would otherwise end the authority early.
/// Proxy URLs have no meaningful path, so over-redacting one is harmless.
pub fn redact_userinfo(url: &str) -> String {
    // Only a real scheme counts: a `://` inside a scheme-less password must
    // not shield the credentials before it.
    let after_scheme = url
        .find("://")
        .filter(|&i| {
            let scheme = &url[..i];
            scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        })
        .map_or(0, |i| i + 3);
    match url[after_scheme..].rfind('@') {
        Some(at) => format!(
            "{}***@{}",
            &url[..after_scheme],
            &url[after_scheme + at + 1..]
        ),
        None => url.to_owned(),
    }
}

// Manual so `extra_root_certs` prints as a count, not as kilobytes of DER.
impl std::fmt::Debug for HttpClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpClientConfig")
            .field("request_timeout", &self.request_timeout)
            .field("total_timeout", &self.total_timeout)
            .field("max_body_size", &self.max_body_size)
            .field("user_agent", &self.user_agent)
            .field("retry", &self.retry)
            .field("rate_limit", &self.rate_limit)
            .field("transport", &self.transport)
            .field("tls_roots", &self.tls_roots)
            .field("tls", &self.tls)
            .field("otel", &self.otel)
            .field("buffer_capacity", &self.buffer_capacity)
            .field("redirect", &self.redirect)
            .field("pool_idle_timeout", &self.pool_idle_timeout)
            .field("pool_max_idle_per_host", &self.pool_max_idle_per_host)
            .field("connect_timeout", &self.connect_timeout)
            .field("extra_root_certs", &self.extra_root_certs.len())
            .field("outbound_proxy", &self.outbound_proxy)
            .field("tls_bundle", &self.tls_bundle.as_ref().map(|b| b.name()))
            .field("connect_filter", &self.connect_filter.is_some())
            .finish()
    }
}

impl Default for HttpClientConfig {
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(30),
            total_timeout: None,
            max_body_size: 10 * 1024 * 1024, // 10 MB
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            retry: Some(RetryConfig::default()),
            rate_limit: Some(RateLimitConfig::default()),
            transport: DEFAULT_TRANSPORT,
            tls_roots: TlsRootConfig::default(),
            tls: TlsConfig::default(),
            otel: false,
            buffer_capacity: 1024,
            redirect: RedirectConfig::default(),
            pool_idle_timeout: Some(Duration::from_secs(90)),
            pool_max_idle_per_host: 32,
            connect_timeout: None,
            extra_root_certs: Arc::default(),
            outbound_proxy: OutboundProxy::None,
            tls_bundle: None,
            connect_filter: None,
        }
    }
}

impl HttpClientConfig {
    /// Create minimal configuration (no retry, no rate limit, small timeout)
    #[must_use]
    pub fn minimal() -> Self {
        Self {
            request_timeout: Duration::from_secs(10),
            total_timeout: None,
            max_body_size: 1024 * 1024, // 1 MB
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            retry: None,
            rate_limit: None,
            transport: DEFAULT_TRANSPORT,
            tls_roots: TlsRootConfig::default(),
            tls: TlsConfig::default(),
            otel: false,
            buffer_capacity: 256,
            redirect: RedirectConfig::default(),
            pool_idle_timeout: Some(Duration::from_secs(30)),
            pool_max_idle_per_host: 8,
            connect_timeout: None,
            extra_root_certs: Arc::default(),
            outbound_proxy: OutboundProxy::None,
            tls_bundle: None,
            connect_filter: None,
        }
    }

    /// Create configuration for infrastructure services (aggressive retry, large timeout)
    #[must_use]
    pub fn infra_default() -> Self {
        Self {
            request_timeout: Duration::from_mins(1),
            total_timeout: None,
            max_body_size: 50 * 1024 * 1024, // 50 MB
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            retry: Some(RetryConfig::aggressive()),
            rate_limit: Some(RateLimitConfig::default()),
            transport: DEFAULT_TRANSPORT,
            tls_roots: TlsRootConfig::default(),
            tls: TlsConfig::default(),
            otel: false,
            buffer_capacity: 1024,
            redirect: RedirectConfig::default(),
            pool_idle_timeout: Some(Duration::from_mins(2)),
            pool_max_idle_per_host: 64,
            connect_timeout: None,
            extra_root_certs: Arc::default(),
            outbound_proxy: OutboundProxy::None,
            tls_bundle: None,
            connect_filter: None,
        }
    }

    /// Create configuration for `OAuth2` token endpoints (conservative retry)
    ///
    /// Token endpoints use POST but are effectively idempotent for retry purposes:
    /// - Getting a token twice is safe (you'd just use the second one)
    /// - Transport errors before response mean no token was issued
    ///
    /// This config retries on transport errors, timeout, and 429 for all methods.
    #[must_use]
    pub fn token_endpoint() -> Self {
        Self {
            request_timeout: Duration::from_secs(30),
            total_timeout: None,
            max_body_size: 1024 * 1024, // 1 MB
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            retry: Some(RetryConfig {
                max_retries: 3,
                // For token endpoints: retry transport errors, timeout, and 429
                // Note: Token requests (POST) are effectively idempotent - getting
                // a token twice is safe, so we put these in always_retry
                always_retry: HashSet::from([
                    RetryTrigger::TransportError,
                    RetryTrigger::Timeout,
                    RetryTrigger::TOO_MANY_REQUESTS,
                ]),
                idempotent_retry: HashSet::new(), // No additional retries for 5xx
                ignore_retry_after: false,
                retry_response_drain_limit: DEFAULT_RETRY_RESPONSE_DRAIN_LIMIT,
                idempotency_key_header: None, // Not needed - always_retry handles all cases
                ..RetryConfig::default()
            }),
            rate_limit: Some(RateLimitConfig::conservative()),
            transport: DEFAULT_TRANSPORT,
            tls_roots: TlsRootConfig::default(),
            tls: TlsConfig::default(),
            otel: false,
            buffer_capacity: 256,
            redirect: RedirectConfig::default(),
            pool_idle_timeout: Some(Duration::from_mins(1)),
            pool_max_idle_per_host: 4,
            connect_timeout: None,
            extra_root_certs: Arc::default(),
            outbound_proxy: OutboundProxy::None,
            tls_bundle: None,
            connect_filter: None,
        }
    }

    /// Create configuration for testing with mock servers.
    ///
    /// **This is the only built-in preset that sets
    /// `transport: TransportSecurity::AllowInsecureHttp`** — every other
    /// preset (`default`, `minimal`, `infra_default`, `token_endpoint`, `sse`)
    /// uses `DEFAULT_TRANSPORT`, which is `TlsOnly` under `--features fips`.
    ///
    /// Intended for test code that wires up `httpmock` or other plaintext mock
    /// servers. Under `--features fips` the client still builds, and
    /// [`HttpClientBuilder::build`] logs a plaintext warning.
    ///
    /// [`HttpClientBuilder::build`]: crate::builder::HttpClientBuilder::build
    #[must_use]
    pub fn for_testing() -> Self {
        Self {
            request_timeout: Duration::from_secs(10),
            total_timeout: None,
            max_body_size: 1024 * 1024, // 1 MB
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            retry: None,
            rate_limit: None,
            transport: TransportSecurity::AllowInsecureHttp,
            tls_roots: TlsRootConfig::default(),
            tls: TlsConfig::default(),
            otel: false,
            buffer_capacity: 256,
            redirect: RedirectConfig::for_testing(),
            pool_idle_timeout: Some(Duration::from_secs(10)),
            pool_max_idle_per_host: 4,
            connect_timeout: None,
            extra_root_certs: Arc::default(),
            outbound_proxy: OutboundProxy::None,
            tls_bundle: None,
            connect_filter: None,
        }
    }

    /// Create configuration optimized for Server-Sent Events (SSE) streaming.
    ///
    /// SSE connections are long-lived HTTP requests where the server holds the
    /// connection open and pushes events. This preset disables retry and rate
    /// limiting, and sets a permissive request timeout.
    ///
    /// # Timeout behavior
    ///
    /// `request_timeout` is set to 24 hours rather than truly unlimited,
    /// because `TimeoutLayer` requires a finite `Duration`. Override if needed:
    ///
    /// ```rust,ignore
    /// let mut config = HttpClientConfig::sse();
    /// config.request_timeout = Duration::from_secs(3600); // 1 hour
    /// let client = HttpClientBuilder::with_config(config).build()?;
    /// ```
    ///
    /// # Streaming
    ///
    /// Use [`HttpResponse::into_body()`] for streaming — it bypasses the
    /// `max_body_size` limit. SSE reconnection with `Last-Event-ID` is the
    /// caller's responsibility.
    ///
    /// ```rust,ignore
    /// let client = HttpClientBuilder::with_config(HttpClientConfig::sse()).build()?;
    ///
    /// let response = client
    ///     .get("https://api.example.com/events")
    ///     .header("accept", "text/event-stream")
    ///     .send()
    ///     .await?;
    ///
    /// let mut body = response.into_body();
    /// while let Some(frame) = body.frame().await {
    ///     let frame = frame?;
    ///     if let Some(chunk) = frame.data_ref() {
    ///         // parse SSE event data
    ///     }
    /// }
    /// ```
    #[must_use]
    pub fn sse() -> Self {
        Self {
            request_timeout: Duration::from_hours(24), // 24 hours
            total_timeout: None,
            max_body_size: 10 * 1024 * 1024, // 10 MB (only for bytes()/json(), not into_body())
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            retry: None, // SSE reconnection is protocol-level (Last-Event-ID)
            rate_limit: None,
            transport: DEFAULT_TRANSPORT,
            tls_roots: TlsRootConfig::default(),
            tls: TlsConfig::default(),
            otel: false,
            buffer_capacity: 64,
            redirect: RedirectConfig::default(),
            pool_idle_timeout: None, // use hyper-util default
            pool_max_idle_per_host: 1,
            connect_timeout: None,
            extra_root_certs: Arc::default(),
            outbound_proxy: OutboundProxy::None,
            tls_bundle: None,
            connect_filter: None,
        }
    }

    /// Create configuration for a reverse-proxy data plane (e.g. the
    /// api-gateway edge forwarding to out-of-process gears).
    ///
    /// A gateway data plane has different requirements from a general-purpose
    /// client, because it forwards on behalf of an external caller rather than
    /// making its own calls:
    ///
    /// - **No retries.** The edge must not silently re-send a client's request
    ///   (duplicating non-idempotent side effects) nor amplify load against an
    ///   upstream that is already failing. Retry/idempotency is the client's or
    ///   the upstream's concern.
    /// - **No client-side rate limit.** A single shared concurrency semaphore
    ///   across the whole gateway would turn request N+1 into a spurious `503`
    ///   `Overloaded`; back-pressure belongs to the upstream and the listener.
    /// - **No response body cap.** [`max_body_size`](Self::max_body_size) is set
    ///   effectively unbounded so large downloads stream through untruncated
    ///   (the forwarder streams the body via
    ///   [`HttpResponse::into_limited_body`](crate::HttpResponse::into_limited_body)).
    ///   The upstream gear owns its own size limits.
    /// - **No blanket request timeout.** Set to 24h (the `TimeoutLayer` floor is
    ///   a finite `Duration`) so long-lived responses — SSE, chat streaming —
    ///   are not cut off mid-stream at 30s.
    /// - **No redirect following.** A reverse proxy returns `3xx` to the client
    ///   verbatim rather than resolving it server-side.
    #[must_use]
    pub fn proxy() -> Self {
        Self {
            request_timeout: Duration::from_hours(24), // effectively "no blanket timeout"
            total_timeout: None,
            max_body_size: usize::MAX, // no cap: stream large downloads untruncated
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            retry: None,      // the edge must not re-send or amplify load
            rate_limit: None, // no gateway-wide concurrency semaphore
            transport: DEFAULT_TRANSPORT,
            tls_roots: TlsRootConfig::default(),
            tls: TlsConfig::default(),
            otel: false,
            buffer_capacity: 1024,
            redirect: RedirectConfig::disabled(), // pass 3xx back to the client
            pool_idle_timeout: Some(Duration::from_secs(90)),
            pool_max_idle_per_host: 64, // fan out to many upstream gears
            connect_timeout: None,
            extra_root_certs: Arc::default(),
            outbound_proxy: OutboundProxy::None,
            tls_bundle: None,
            connect_filter: None,
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn redact_userinfo_hides_credentials() {
        assert_eq!(
            redact_userinfo("http://user:pa@ss@proxy:3128/x"),
            "http://***@proxy:3128/x"
        );
        assert_eq!(redact_userinfo("user:pass@proxy:3128"), "***@proxy:3128");
        assert_eq!(redact_userinfo("http://proxy:3128"), "http://proxy:3128");
        assert_eq!(redact_userinfo("user:a://b@proxy:3128"), "***@proxy:3128");
        for url in [
            "http://user:p?ss@proxy:3128",
            "http://user:p#ss@proxy:3128",
            "http://user:p/ss@proxy:3128",
        ] {
            assert_eq!(redact_userinfo(url), "http://***@proxy:3128", "{url}");
        }
    }

    #[test]
    fn outbound_proxy_debug_hides_credentials() {
        let text = format!(
            "{:?}",
            OutboundProxy::from(ExplicitProxy::all("http://user:p?secret@proxy:3128"))
        );
        assert!(!text.contains("secret"), "{text}");
        assert!(text.contains("proxy:3128"), "{text}");
    }

    #[test]
    fn test_retry_trigger_constants() {
        assert_eq!(RetryTrigger::TOO_MANY_REQUESTS, RetryTrigger::Status(429));
        assert_eq!(RetryTrigger::REQUEST_TIMEOUT, RetryTrigger::Status(408));
        assert_eq!(
            RetryTrigger::INTERNAL_SERVER_ERROR,
            RetryTrigger::Status(500)
        );
        assert_eq!(RetryTrigger::BAD_GATEWAY, RetryTrigger::Status(502));
        assert_eq!(RetryTrigger::SERVICE_UNAVAILABLE, RetryTrigger::Status(503));
        assert_eq!(RetryTrigger::GATEWAY_TIMEOUT, RetryTrigger::Status(504));
    }

    #[test]
    fn test_is_idempotent_method() {
        // Idempotent per RFC 9110
        assert!(is_idempotent_method(&http::Method::GET));
        assert!(is_idempotent_method(&http::Method::HEAD));
        assert!(is_idempotent_method(&http::Method::PUT));
        assert!(is_idempotent_method(&http::Method::DELETE));
        assert!(is_idempotent_method(&http::Method::OPTIONS));
        assert!(is_idempotent_method(&http::Method::TRACE));
        // Non-idempotent
        assert!(!is_idempotent_method(&http::Method::POST));
        assert!(!is_idempotent_method(&http::Method::PATCH));
    }

    #[test]
    fn test_retry_config_defaults() {
        let config = RetryConfig::default();
        assert_eq!(config.max_retries, 3);
        assert_eq!(config.backoff.initial, Duration::from_millis(100));
        assert_eq!(config.backoff.max, Duration::from_secs(10));
        assert!((config.backoff.multiplier - 2.0).abs() < f64::EPSILON);
        assert!(config.backoff.jitter);

        // Check always_retry defaults - only 429 is always retried
        assert!(
            config
                .always_retry
                .contains(&RetryTrigger::TOO_MANY_REQUESTS)
        );
        assert_eq!(config.always_retry.len(), 1);

        // Check idempotent_retry defaults - includes TransportError and Timeout for safety
        assert!(
            config
                .idempotent_retry
                .contains(&RetryTrigger::TransportError)
        );
        assert!(config.idempotent_retry.contains(&RetryTrigger::Timeout));
        assert!(
            config
                .idempotent_retry
                .contains(&RetryTrigger::REQUEST_TIMEOUT)
        );
        assert!(
            config
                .idempotent_retry
                .contains(&RetryTrigger::INTERNAL_SERVER_ERROR)
        );
        assert!(config.idempotent_retry.contains(&RetryTrigger::BAD_GATEWAY));
        assert!(
            config
                .idempotent_retry
                .contains(&RetryTrigger::SERVICE_UNAVAILABLE)
        );
        assert!(
            config
                .idempotent_retry
                .contains(&RetryTrigger::GATEWAY_TIMEOUT)
        );
        assert_eq!(config.idempotent_retry.len(), 7);

        // Default respects Retry-After header
        assert!(!config.ignore_retry_after);

        // Default drain limit
        assert_eq!(
            config.retry_response_drain_limit,
            DEFAULT_RETRY_RESPONSE_DRAIN_LIMIT
        );

        // Default idempotency key header
        assert_eq!(
            config.idempotency_key_header,
            Some(http::header::HeaderName::from_static(
                IDEMPOTENCY_KEY_HEADER_LOWER
            ))
        );
    }

    #[test]
    fn test_retry_config_disabled() {
        let config = RetryConfig::disabled();
        assert_eq!(config.max_retries, 0);
    }

    #[test]
    fn test_retry_config_aggressive() {
        let config = RetryConfig::aggressive();
        assert_eq!(config.max_retries, 5);
        assert_eq!(config.backoff.initial, Duration::from_millis(50));
        assert_eq!(config.backoff.max, Duration::from_secs(30));
        // Aggressive moves all 5xx to always_retry
        assert!(
            config
                .always_retry
                .contains(&RetryTrigger::INTERNAL_SERVER_ERROR)
        );
        assert!(config.idempotent_retry.is_empty());
    }

    #[test]
    fn test_should_retry_always() {
        let config = RetryConfig::default();

        // 429 always retries regardless of method or idempotency key
        assert!(config.should_retry(RetryTrigger::TOO_MANY_REQUESTS, &http::Method::GET, false));
        assert!(config.should_retry(RetryTrigger::TOO_MANY_REQUESTS, &http::Method::POST, false));
        assert!(config.should_retry(RetryTrigger::TOO_MANY_REQUESTS, &http::Method::POST, true));
    }

    #[test]
    fn test_should_retry_idempotent_only() {
        let config = RetryConfig::default();

        // TransportError retries for idempotent methods only (by default)
        assert!(config.should_retry(RetryTrigger::TransportError, &http::Method::GET, false));
        assert!(!config.should_retry(RetryTrigger::TransportError, &http::Method::POST, false));

        // 500 only retries for idempotent methods
        assert!(config.should_retry(
            RetryTrigger::INTERNAL_SERVER_ERROR,
            &http::Method::GET,
            false
        ));
        assert!(!config.should_retry(
            RetryTrigger::INTERNAL_SERVER_ERROR,
            &http::Method::POST,
            false
        ));

        // 503 only retries for idempotent methods
        assert!(config.should_retry(
            RetryTrigger::SERVICE_UNAVAILABLE,
            &http::Method::HEAD,
            false
        ));
        assert!(!config.should_retry(
            RetryTrigger::SERVICE_UNAVAILABLE,
            &http::Method::POST,
            false
        ));

        // Timeout only retries for idempotent methods
        assert!(config.should_retry(RetryTrigger::Timeout, &http::Method::GET, false));
        assert!(!config.should_retry(RetryTrigger::Timeout, &http::Method::POST, false));
    }

    #[test]
    fn test_should_retry_with_idempotency_key() {
        let config = RetryConfig::default();

        // TransportError retries for non-idempotent methods when idempotency key is present
        assert!(config.should_retry(RetryTrigger::TransportError, &http::Method::POST, true));
        assert!(config.should_retry(RetryTrigger::TransportError, &http::Method::PUT, true));
        assert!(config.should_retry(RetryTrigger::TransportError, &http::Method::DELETE, true));
        assert!(config.should_retry(RetryTrigger::TransportError, &http::Method::PATCH, true));

        // Timeout retries for non-idempotent methods when idempotency key is present
        assert!(config.should_retry(RetryTrigger::Timeout, &http::Method::POST, true));

        // 500 retries for non-idempotent methods when idempotency key is present
        assert!(config.should_retry(
            RetryTrigger::INTERNAL_SERVER_ERROR,
            &http::Method::POST,
            true
        ));
    }

    #[test]
    fn test_should_retry_not_configured() {
        let config = RetryConfig::default();

        // 400 Bad Request is not in any retry set
        assert!(!config.should_retry(RetryTrigger::Status(400), &http::Method::GET, false));
        assert!(!config.should_retry(RetryTrigger::Status(400), &http::Method::POST, false));
        assert!(!config.should_retry(RetryTrigger::Status(400), &http::Method::POST, true)); // Even with idempotency key

        // 404 Not Found is not in any retry set
        assert!(!config.should_retry(RetryTrigger::Status(404), &http::Method::GET, false));
    }

    #[test]
    fn test_rate_limit_config_defaults() {
        let config = RateLimitConfig::default();
        assert_eq!(config.max_concurrent_requests, 100);
    }

    #[test]
    fn test_rate_limit_config_unlimited() {
        let config = RateLimitConfig::unlimited();
        assert_eq!(config.max_concurrent_requests, usize::MAX);
    }

    #[test]
    fn test_rate_limit_config_conservative() {
        let config = RateLimitConfig::conservative();
        assert_eq!(config.max_concurrent_requests, 10);
    }

    #[test]
    fn test_http_client_config_defaults() {
        let config = HttpClientConfig::default();
        assert_eq!(config.request_timeout, Duration::from_secs(30));
        assert_eq!(config.max_body_size, 10 * 1024 * 1024);
        assert_eq!(config.user_agent, DEFAULT_USER_AGENT);
        assert!(config.retry.is_some());
        assert!(config.rate_limit.is_some());
        #[cfg(not(feature = "fips"))]
        assert_eq!(config.transport, TransportSecurity::AllowInsecureHttp);
        #[cfg(feature = "fips")]
        assert_eq!(config.transport, TransportSecurity::TlsOnly);
        // TLS knobs default to a TLS 1.2 floor with no mutual-TLS identity.
        assert_eq!(config.tls.min_version, TlsVersion::Tls12);
        assert!(config.tls.client_auth.is_none());
        assert!(!config.otel);
        assert_eq!(config.buffer_capacity, 1024);
    }

    #[test]
    fn test_http_client_config_minimal() {
        let config = HttpClientConfig::minimal();
        assert_eq!(config.request_timeout, Duration::from_secs(10));
        assert_eq!(config.max_body_size, 1024 * 1024);
        assert!(config.retry.is_none());
        assert!(config.rate_limit.is_none());
    }

    #[test]
    fn test_http_client_config_infra_default() {
        let config = HttpClientConfig::infra_default();
        assert_eq!(config.request_timeout, Duration::from_mins(1));
        assert_eq!(config.max_body_size, 50 * 1024 * 1024);
        assert!(config.retry.is_some());
        assert_eq!(config.retry.unwrap().max_retries, 5);
    }

    #[test]
    fn test_http_client_config_token_endpoint() {
        let config = HttpClientConfig::token_endpoint();
        assert_eq!(config.request_timeout, Duration::from_secs(30));

        let retry = config.retry.unwrap();
        // Token endpoint: no idempotent-only retries (conservative for auth)
        assert!(retry.idempotent_retry.is_empty());
        // But still retry transport errors and 429
        assert!(retry.always_retry.contains(&RetryTrigger::TransportError));
        assert!(
            retry
                .always_retry
                .contains(&RetryTrigger::TOO_MANY_REQUESTS)
        );

        let rate_limit = config.rate_limit.unwrap();
        assert_eq!(rate_limit.max_concurrent_requests, 10); // Conservative
    }

    #[test]
    fn test_http_client_config_for_testing() {
        let config = HttpClientConfig::for_testing();
        assert_eq!(config.transport, TransportSecurity::AllowInsecureHttp);
        assert!(config.retry.is_none());
    }

    #[test]
    fn test_http_client_config_sse() {
        let config = HttpClientConfig::sse();
        assert_eq!(config.request_timeout, Duration::from_hours(24));
        assert!(config.total_timeout.is_none());
        assert!(config.retry.is_none());
        assert!(config.rate_limit.is_none());
        assert!(!config.otel);
        assert_eq!(config.buffer_capacity, 64);
        assert!(config.pool_idle_timeout.is_none());
        assert_eq!(config.pool_max_idle_per_host, 1);
    }

    #[test]
    fn test_http_client_config_proxy() {
        let config = HttpClientConfig::proxy();
        // No retries, no client-side rate limit: the edge must not re-send or
        // impose a gateway-wide concurrency ceiling.
        assert!(config.retry.is_none());
        assert!(config.rate_limit.is_none());
        // No response body cap: large downloads stream untruncated.
        assert_eq!(config.max_body_size, usize::MAX);
        // No blanket request timeout that would cut SSE/streaming at 30s.
        assert_eq!(config.request_timeout, Duration::from_hours(24));
        assert!(config.total_timeout.is_none());
        // A reverse proxy returns 3xx to the client rather than following it.
        assert_eq!(config.redirect.max_redirects, 0);
    }
}
