use crate::config::{
    ClientAuthConfig, HttpClientConfig, OutboundProxy, RateLimitConfig, RedirectConfig,
    RetryConfig, TlsConfig, TlsRootConfig, TlsVersion, TransportSecurity,
};
use crate::connector::{self, ConnectTimeout, ProxyConnector};
use crate::error::HttpError;
use crate::layers::{OtelLayer, RetryLayer, SecureRedirectPolicy, UserAgentLayer};
use crate::response::ResponseBody;
use crate::tls;
use crate::tls_connector::TlsConnector;
use bytes::Bytes;
use http::Response;
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::proxy::matcher::Matcher;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use rustls_pki_types::CertificateDer;
use std::sync::Arc;
use std::time::Duration;
use tower::buffer::Buffer;
use tower::limit::ConcurrencyLimitLayer;
use tower::load_shed::LoadShedLayer;
use tower::timeout::TimeoutLayer;
use tower::util::BoxCloneService;
use tower::{ServiceBuilder, ServiceExt};
use tower_http::decompression::DecompressionLayer;
use tower_http::follow_redirect::FollowRedirectLayer;

/// Type-erased inner service between layer composition steps in [`HttpClientBuilder::build`].
type InnerService =
    BoxCloneService<http::Request<Full<Bytes>>, http::Response<ResponseBody>, HttpError>;

/// Builder for constructing an [`HttpClient`] with a layered tower middleware stack.
pub struct HttpClientBuilder {
    config: HttpClientConfig,
    auth_layer: Option<Box<dyn FnOnce(InnerService) -> InnerService + Send>>,
    attempt_layer: Option<Box<dyn FnOnce(InnerService) -> InnerService + Send>>,
    metrics_layer: Option<Box<dyn FnOnce(InnerService) -> InnerService + Send>>,
}

impl HttpClientBuilder {
    /// Create a new builder with default configuration
    #[must_use]
    pub fn new() -> Self {
        Self {
            config: HttpClientConfig::default(),
            auth_layer: None,
            attempt_layer: None,
            metrics_layer: None,
        }
    }

    /// Create a builder with a specific configuration
    #[must_use]
    pub fn with_config(config: HttpClientConfig) -> Self {
        Self {
            config,
            auth_layer: None,
            attempt_layer: None,
            metrics_layer: None,
        }
    }

    /// Set the per-request timeout
    ///
    /// This timeout applies to each individual HTTP request/attempt.
    /// If retries are enabled, each retry attempt gets its own timeout.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.config.request_timeout = timeout;
        self
    }

    /// Set the total timeout spanning all retry attempts
    ///
    /// When set, the entire operation (including all retries and backoff delays)
    /// must complete within this duration. If the deadline is exceeded,
    /// the request fails with `HttpError::DeadlineExceeded(total_timeout)`.
    #[must_use]
    pub fn total_timeout(mut self, timeout: Duration) -> Self {
        self.config.total_timeout = Some(timeout);
        self
    }

    /// Set the user agent string
    #[must_use]
    pub fn user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.config.user_agent = user_agent.into();
        self
    }

    /// Set the retry configuration
    #[must_use]
    pub fn retry(mut self, retry: Option<RetryConfig>) -> Self {
        self.config.retry = retry;
        self
    }

    /// Set the maximum response body size
    #[must_use]
    pub fn max_body_size(mut self, size: usize) -> Self {
        self.config.max_body_size = size;
        self
    }

    /// Set the concurrency-limit configuration.
    ///
    /// This installs a *concurrency* cap (max in-flight requests), not a
    /// requests-per-second rate limit. `None` disables the limiter entirely.
    /// `Some(cfg)` installs a load-shedding
    /// [`ConcurrencyLimitLayer`](tower::limit::ConcurrencyLimitLayer) capped at
    /// `cfg.max_concurrent_requests`; requests beyond the cap fail fast with
    /// [`HttpError::Overloaded`](crate::error::HttpError::Overloaded) rather
    /// than queueing. A `max_concurrent_requests` of `usize::MAX` is treated as
    /// unlimited (the layer is skipped); `0` is clamped to `1` at
    /// [`build`](Self::build) time so the client can never wedge shedding every
    /// request.
    #[must_use]
    pub fn concurrency_limit(mut self, rate_limit: Option<RateLimitConfig>) -> Self {
        self.config.rate_limit = rate_limit;
        self
    }

    /// Set transport security mode
    ///
    /// Use `TransportSecurity::TlsOnly` to enforce HTTPS for all connections.
    #[must_use]
    pub fn transport(mut self, transport: TransportSecurity) -> Self {
        self.config.transport = transport;
        self
    }

    /// Restrict the current transport security to loopback IP literals,
    /// keeping its scheme rule
    /// ([`TransportSecurity::restricted_to_loopback`]). Call it after any
    /// [`Self::transport`] or [`Self::deny_insecure_http`].
    #[must_use]
    pub fn restrict_to_loopback(mut self) -> Self {
        self.config.transport = self.config.transport.restricted_to_loopback();
        self
    }

    /// Deny insecure HTTP connections, enforcing TLS for all traffic
    ///
    /// Equivalent to `.transport(TransportSecurity::TlsOnly)`.
    ///
    /// Use this when TLS enforcement is required (e.g., production environments).
    #[must_use]
    pub fn deny_insecure_http(mut self) -> Self {
        tracing::debug!(
            target: "toolkit_http::security",
            "deny_insecure_http() called - enforcing TLS for all connections"
        );
        self.config.transport = TransportSecurity::TlsOnly;
        self
    }

    /// Set the TLS handshake configuration (minimum protocol version and
    /// optional mutual-TLS client identity).
    ///
    /// Replaces the entire [`TlsConfig`]; use [`crate::config::TlsConfig`]'s
    /// fields to set `min_version` and `client_auth`. The root-trust strategy
    /// is configured separately via [`tls_roots`](Self::tls_roots).
    ///
    /// Mutual-TLS PEM material referenced by `client_auth` is read and parsed
    /// in [`HttpClientBuilder::build`]; IO/parse failures surface there as
    /// [`HttpError::Tls`].
    ///
    /// [`HttpClientBuilder::build`]: crate::builder::HttpClientBuilder::build
    #[must_use]
    pub fn tls(mut self, tls: TlsConfig) -> Self {
        self.config.tls = tls;
        self
    }

    /// Select the root certificate store (default: [`TlsRootConfig::WebPki`]).
    /// Extra roots from [`add_root_certificates`](Self::add_root_certificates)
    /// are added to it.
    #[must_use]
    pub fn tls_roots(mut self, roots: TlsRootConfig) -> Self {
        self.config.tls_roots = roots;
        self
    }

    /// Set the minimum TLS protocol version, leaving the rest of the
    /// [`TlsConfig`] (e.g. `client_auth`) untouched.
    ///
    /// Convenience shortcut for mutating `config.tls.min_version` without
    /// rebuilding the whole [`TlsConfig`] via [`HttpClientBuilder::tls`].
    ///
    /// [`HttpClientBuilder::tls`]: crate::builder::HttpClientBuilder::tls
    #[must_use]
    pub fn tls_min_version(mut self, min_version: TlsVersion) -> Self {
        self.config.tls.min_version = min_version;
        self
    }

    /// Set the mutual-TLS client identity, leaving the rest of the
    /// [`TlsConfig`] (e.g. `min_version`) untouched.
    ///
    /// Convenience shortcut for mutating `config.tls.client_auth` without
    /// rebuilding the whole [`TlsConfig`] via [`HttpClientBuilder::tls`]. The
    /// referenced PEM material is read and parsed in
    /// [`HttpClientBuilder::build`]; IO/parse failures surface there as
    /// [`HttpError::Tls`].
    ///
    /// [`HttpClientBuilder::tls`]: crate::builder::HttpClientBuilder::tls
    /// [`HttpClientBuilder::build`]: crate::builder::HttpClientBuilder::build
    #[must_use]
    pub fn client_auth(mut self, client_auth: ClientAuthConfig) -> Self {
        self.config.tls.client_auth = Some(client_auth);
        self
    }

    /// Use a reloadable TLS bundle for destinations (ADR-0013): its `ca`
    /// replaces the roots, its certificate and key are the client identity,
    /// and every new connection uses its current material. See
    /// [`HttpClientConfig::tls_bundle`].
    #[must_use]
    pub fn tls_bundle(mut self, bundle: Arc<toolkit_security::tls::TlsBundle>) -> Self {
        self.config.tls_bundle = Some(bundle);
        self
    }

    /// Enable OpenTelemetry tracing layer
    ///
    /// When enabled, creates spans for outbound requests with HTTP metadata
    /// and injects W3C trace context headers (when `otel` feature is enabled).
    #[must_use]
    pub fn with_otel(mut self) -> Self {
        self.config.otel = true;
        self
    }

    /// Insert an optional auth layer between retry and timeout in the stack.
    ///
    /// Stack position: `… → Retry → **this layer** → Timeout → …`
    ///
    /// The layer sits inside the retry loop so each attempt re-executes it
    /// (e.g. re-reads a refreshed bearer token). Only one auth layer can be
    /// set; a second call replaces the first.
    #[must_use]
    pub fn with_auth_layer(
        mut self,
        wrap: impl FnOnce(InnerService) -> InnerService + Send + 'static,
    ) -> Self {
        self.auth_layer = Some(Box::new(wrap));
        self
    }

    /// Insert a layer that sees every attempt as it leaves for the network.
    ///
    /// Stack position: `… → Retry → Auth → **this layer** → ErrorMapping → Timeout → …`
    ///
    /// The layer runs once per attempt, after credentials are attached, and
    /// sees the transport outcome of that attempt: a response with any status,
    /// or a connect, TLS or timeout error. A circuit breaker belongs here.
    /// Only one attempt layer can be set; a second call replaces the first.
    #[must_use]
    pub fn with_attempt_layer(
        mut self,
        wrap: impl FnOnce(InnerService) -> InnerService + Send + 'static,
    ) -> Self {
        self.attempt_layer = Some(Box::new(wrap));
        self
    }

    /// Insert a metrics layer between the rate-limit and retry layers.
    ///
    /// Stack position: `… → RateLimit → **this layer** → Retry → Auth → Timeout → …`
    ///
    /// The layer sits outside the retry loop so it observes a single logical
    /// request once, regardless of how many transport-level retries the retry
    /// layer issues. If the use case is "count every attempt", the equivalent
    /// observation can be made with [`with_otel`](Self::with_otel) (one span
    /// per attempt) and a `tracing` → metrics bridge.
    ///
    /// Only one metrics layer can be set; a second call replaces the first.
    #[must_use]
    pub fn with_metrics_layer(
        mut self,
        wrap: impl FnOnce(InnerService) -> InnerService + Send + 'static,
    ) -> Self {
        self.metrics_layer = Some(Box::new(wrap));
        self
    }

    /// Record OpenTelemetry client metrics using the default route classifier.
    ///
    /// Emits `http.client.request.duration` (a histogram, in seconds) for each
    /// logical request. `client_type` names the instrumentation scope (the
    /// meter), like the server-side gear name. The default classifier labels
    /// each request `"METHOD host"` via the `http.route` attribute — a bounded
    /// value that never contains a raw path, so metric cardinality stays
    /// controlled. Use [`with_metrics_by`](Self::with_metrics_by)
    /// to supply route templates.
    ///
    /// Like [`with_metrics_layer`](Self::with_metrics_layer), the layer sits
    /// outside the retry loop, so it observes one logical request, not each
    /// attempt.
    #[cfg(feature = "otel")]
    #[must_use]
    pub fn with_metrics(self, client_type: impl Into<String>) -> Self {
        self.with_metrics_by(client_type, crate::layers::default_classify)
    }

    /// Record OpenTelemetry client metrics with a custom route classifier.
    ///
    /// Like [`with_metrics`](Self::with_metrics) but accepts a classifier — `classify` produces the
    /// `http.route` attribute for each request (the Rust analogue of go-appkit's
    /// `ClassifyRequest`). It MUST return a bounded set of values (e.g.
    /// `"GET /users/{id}"`), never raw paths, to avoid unbounded metric
    /// cardinality.
    #[cfg(feature = "otel")]
    #[must_use]
    pub fn with_metrics_by(
        self,
        client_type: impl Into<String>,
        classify: impl Fn(&http::Request<Full<Bytes>>) -> std::borrow::Cow<'static, str>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        let client_type = client_type.into();
        let classify: crate::layers::ClassifyFn = std::sync::Arc::new(classify);
        let layer = crate::layers::MetricsLayer::new(&client_type, classify);
        self.with_metrics_layer(move |svc| {
            ServiceBuilder::new()
                .layer(layer)
                .service(svc)
                .boxed_clone()
        })
    }

    /// Set the buffer capacity for concurrent request handling
    ///
    /// The HTTP client uses an internal buffer to allow concurrent requests
    /// without external locking. This sets the maximum number of requests
    /// that can be queued.
    ///
    /// **Note**: A capacity of 0 is invalid and will be clamped to 1.
    /// Tower's Buffer panics with capacity=0, so we enforce minimum of 1.
    #[must_use]
    pub fn buffer_capacity(mut self, capacity: usize) -> Self {
        // Clamp to at least 1 - tower::Buffer panics with capacity=0
        self.config.buffer_capacity = capacity.max(1);
        self
    }

    /// Set the maximum number of redirects to follow
    ///
    /// Set to `0` to disable redirect following (3xx responses pass through as-is).
    /// Default: 10
    #[must_use]
    pub fn max_redirects(mut self, max_redirects: usize) -> Self {
        self.config.redirect.max_redirects = max_redirects;
        self
    }

    /// Disable redirect following
    ///
    /// Equivalent to `.max_redirects(0)`. When disabled, 3xx responses are
    /// returned to the caller without following the `Location` header.
    #[must_use]
    pub fn no_redirects(mut self) -> Self {
        self.config.redirect = RedirectConfig::disabled();
        self
    }

    /// Set the redirect policy configuration
    ///
    /// Use this to configure redirect security settings:
    /// - `same_origin_only`: Only follow redirects to the same host
    /// - `strip_sensitive_headers`: Remove `Authorization`/`Cookie` on cross-origin
    /// - `allow_https_downgrade`: Allow HTTPS → HTTP redirects (not recommended)
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let client = HttpClient::builder()
    ///     .redirect(RedirectConfig::permissive()) // Allow all redirects with header stripping
    ///     .build()?;
    /// ```
    #[must_use]
    pub fn redirect(mut self, config: RedirectConfig) -> Self {
        self.config.redirect = config;
        self
    }

    /// Set the idle connection timeout for the connection pool
    ///
    /// Connections that remain idle for longer than this duration will be
    /// closed and removed from the pool. Default: 90 seconds.
    ///
    /// Set to `None` to disable idle timeout (connections kept indefinitely).
    #[must_use]
    pub fn pool_idle_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.config.pool_idle_timeout = timeout;
        self
    }

    /// Set the maximum number of idle connections per host
    ///
    /// Limits how many idle connections are kept in the pool for each host.
    /// Default: 32.
    ///
    /// - Setting to `0` disables connection reuse entirely
    /// - Setting too high may waste resources on rarely-used connections
    #[must_use]
    pub fn pool_max_idle_per_host(mut self, max: usize) -> Self {
        self.config.pool_max_idle_per_host = max;
        self
    }

    /// Bound each new connection: DNS, TCP connect (to the destination or
    /// the proxy), proxy `CONNECT` and TLS handshake together. A connect timeout
    /// surfaces as [`HttpError::Transport`] with an `io::ErrorKind::TimedOut`
    /// source.
    #[must_use]
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.config.connect_timeout = Some(timeout);
        self
    }

    /// Trust `certs` in addition to the roots selected by `tls_roots`.
    ///
    /// A certificate that is not a valid trust anchor fails
    /// [`build`](Self::build) with [`HttpError::Tls`].
    #[must_use]
    pub fn add_root_certificates(
        mut self,
        certs: impl IntoIterator<Item = CertificateDer<'static>>,
    ) -> Self {
        let mut all = self.config.extra_root_certs.to_vec();
        all.extend(certs);
        self.config.extra_root_certs = all.into();
        self
    }

    /// Trust every certificate in a PEM bundle in addition to the roots
    /// selected by `tls_roots`.
    ///
    /// # Errors
    ///
    /// [`HttpError::Tls`] when the bundle is not PEM or holds no
    /// certificate. A certificate whose DER is invalid fails
    /// [`build`](Self::build) instead.
    pub fn add_root_certificates_pem(self, pem: &[u8]) -> Result<Self, HttpError> {
        let certs = tls::load_pem_bundle(pem).map_err(|e| HttpError::Tls(Box::new(e)))?;
        Ok(self.add_root_certificates(certs))
    }

    /// Set the outbound (forward) proxy, e.g. `OutboundProxy::FromEnv` or an
    /// [`ExplicitProxy`](crate::ExplicitProxy). See [`OutboundProxy`].
    #[must_use]
    pub fn outbound_proxy(mut self, proxy: impl Into<OutboundProxy>) -> Self {
        self.config.outbound_proxy = proxy.into();
        self
    }

    /// Let `filter` decide which addresses the client may connect to. See
    /// [`ConnectFilter`](crate::ConnectFilter). [`build`](Self::build) fails
    /// when an outbound proxy is also set.
    #[must_use]
    pub fn connect_filter(mut self, filter: Arc<dyn crate::ConnectFilter>) -> Self {
        self.config.connect_filter = Some(filter);
        self
    }

    /// Build the HTTP client with all configured layers
    ///
    /// # Errors
    /// Returns an error if TLS initialization fails or configuration is invalid.
    ///
    /// Under `--features fips`, `TransportSecurity::AllowInsecureHttp` is accepted
    /// as an explicit opt-in (the default there is `TlsOnly`). The first such
    /// build in the process logs a warning, because requests over `http://`
    /// are not encrypted.
    pub fn build(self) -> Result<crate::HttpClient, HttpError> {
        #[cfg(feature = "fips")]
        if self.config.transport == TransportSecurity::AllowInsecureHttp {
            // Once per process: some callers build a client per operation.
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                tracing::warn!(
                    target: "toolkit_http::security",
                    user_agent = %self.config.user_agent,
                    allow_https_downgrade = self.config.redirect.allow_https_downgrade,
                    "plaintext http:// explicitly enabled (AllowInsecureHttp) in a FIPS build: \
                     requests over http:// are not encrypted (logged once per process)"
                );
            });
        }

        let timeout = self.config.request_timeout;
        let total_timeout = self.config.total_timeout;

        // Build the HTTPS connector (may fail for Native roots if no valid certs).
        // Only `AllowInsecureHttp` reaches arbitrary plaintext hosts, so only
        // it uses (and checks) an `http` proxy.
        let allow_http = self.config.transport == TransportSecurity::AllowInsecureHttp;
        let proxy_matcher = connector::build_matcher(&self.config.outbound_proxy, allow_http)?;
        let https = build_https_connector(&self.config, proxy_matcher.clone())?;

        // Create the base hyper client with HTTP/2 support and connection pool settings
        let mut client_builder = Client::builder(TokioExecutor::new());

        // Configure connection pool
        // CRITICAL: pool_timer is required for pool_idle_timeout to work!
        client_builder
            .pool_timer(TokioTimer::new())
            .pool_max_idle_per_host(self.config.pool_max_idle_per_host)
            .http2_only(false); // Allow both HTTP/1 and HTTP/2 via ALPN

        // Set idle timeout (None = no timeout, connections kept indefinitely)
        if let Some(idle_timeout) = self.config.pool_idle_timeout {
            client_builder.pool_idle_timeout(idle_timeout);
        }

        let hyper_client = client_builder.build::<_, Full<Bytes>>(https);

        // Parse user agent header (may fail)
        let ua_layer = UserAgentLayer::try_new(&self.config.user_agent)?;

        // =======================================================================
        // Tower Layer Stack (outer to inner)
        // =======================================================================
        //
        // Request flow (outer → inner):
        //   Buffer → OtelLayer → [MetricsLayer?] → LoadShed/Concurrency →
        //   RetryLayer → [AuthLayer?] → [AttemptLayer?] → ErrorMapping → Timeout → UserAgent →
        //   Decompression → FollowRedirect → hyper_client
        //
        // AuthLayer (if set via with_auth_layer) sits inside the retry
        // loop so each retry re-acquires credentials (e.g. refreshed
        // bearer token).
        //
        // MetricsLayer (if set via with_metrics_layer) sits outside the
        // retry loop so it observes one logical request, not per-attempt, and
        // outside the concurrency limiter so a load-shed rejection is still
        // counted (recorded with error.type = "overloaded").
        //
        // Response flow (inner → outer):
        //   hyper_client → FollowRedirect → Decompression → UserAgent →
        //   Timeout → ErrorMapping → [AttemptLayer?] → [AuthLayer?] → RetryLayer →
        //   LoadShed/Concurrency → [MetricsLayer?] → OtelLayer → Buffer
        //
        // Key semantics (reqwest-like):
        //  - send() returns Ok(Response) for ALL HTTP statuses (including 4xx/5xx)
        //  - send() returns Err only for transport/timeout/TLS errors
        //  - Non-2xx converted to error ONLY via error_for_status()
        //  - RetryLayer handles both Err (transport) and Ok(Response) (status)
        //     retries internally, draining body before retry for connection reuse
        //  - FollowRedirect handles 3xx responses internally with security protections:
        //     * Same-origin enforcement (default) - blocks SSRF attacks
        //     * Sensitive header stripping on cross-origin redirects
        //     * HTTPS downgrade protection
        //
        // =======================================================================
        //
        let redirect_policy = SecureRedirectPolicy::new(self.config.redirect.clone());

        // Build the service stack with secure redirect following
        let service = ServiceBuilder::new()
            .layer(TimeoutLayer::new(timeout))
            .layer(ua_layer)
            .layer(DecompressionLayer::new())
            .layer(FollowRedirectLayer::with_policy(redirect_policy))
            // Inside FollowRedirect so every hop is checked against the matcher.
            .map_request(move |req| add_forward_proxy_auth(proxy_matcher.as_deref(), req))
            .service(hyper_client);

        // Map the decompression body to our boxed ResponseBody type.
        // This converts Response<DecompressionBody<Incoming>> to Response<ResponseBody>.
        //
        // The decompression body's error type is tower_http::BoxError, which we convert
        // to our boxed error type for consistency with the ResponseBody definition.
        let service = service.map_response(map_decompression_response);

        // Map errors to HttpError with proper timeout duration
        let service = service.map_err(move |e: tower::BoxError| map_tower_error(e, timeout));

        // Box the service for type erasure
        let mut boxed_service = service.boxed_clone();

        // Attempt layer (e.g. a circuit breaker): inside auth, so a failure to
        // obtain credentials is not taken for a backend failure.
        if let Some(wrap) = self.attempt_layer {
            boxed_service = wrap(boxed_service);
        }

        // Apply auth layer (between timeout and retry).
        // Inside retry so each retry attempt re-acquires the token.
        if let Some(wrap) = self.auth_layer {
            boxed_service = wrap(boxed_service);
        }

        // Conditionally wrap with RetryLayer
        //
        // RetryLayer handles retries for both:
        // - Err(HttpError::Transport/Timeout) - transport-level failures
        // - Ok(Response) with retryable status codes (429, 5xx for GET, etc.)
        //
        // When retrying on status codes, RetryLayer drains the response body
        // (up to configured limit) to allow connection reuse.
        //
        // If total_timeout is set, the entire operation (including all retries)
        // must complete within that duration.
        if let Some(ref retry_config) = self.config.retry {
            let retry_layer = RetryLayer::with_total_timeout(retry_config.clone(), total_timeout);
            let retry_service = ServiceBuilder::new()
                .layer(retry_layer)
                .service(boxed_service);
            boxed_service = retry_service.boxed_clone();
        }

        // Conditionally wrap with concurrency limit + load shedding.
        // LoadShedLayer returns error immediately when ConcurrencyLimitLayer is
        // saturated instead of waiting indefinitely (Poll::Pending).
        //
        // Applied BEFORE the metrics layer (i.e. inner to it) on purpose: a shed
        // request then propagates back out through MetricsLayer and is recorded
        // in `http.client.request.duration` with `error.type = "overloaded"`,
        // rather than being rejected outside metrics and left invisible.
        if let Some(rate_limit) = self.config.rate_limit
            && rate_limit.max_concurrent_requests < usize::MAX
        {
            let limited_service = ServiceBuilder::new()
                .layer(LoadShedLayer::new())
                // `.max(1)`: a cap of 0 never grants a permit (sheds everything);
                // mirrors the `buffer_capacity` clamp below.
                .layer(ConcurrencyLimitLayer::new(
                    rate_limit.max_concurrent_requests.max(1),
                ))
                .service(boxed_service);
            // Map load shed errors to HttpError::Overloaded
            let limited_service = limited_service.map_err(map_load_shed_error);
            boxed_service = limited_service.boxed_clone();
        }

        // Apply metrics layer (outside both retry and the concurrency limiter).
        // Outside retry: observes one logical request, not per-attempt. Outside
        // the limiter: so load-shed rejections are counted (see above).
        if let Some(wrap) = self.metrics_layer {
            boxed_service = wrap(boxed_service);
        }

        // Conditionally wrap with OTEL tracing layer (outermost layer before buffer)
        // Applied last so it sees the final request after UserAgent and other modifications.
        // Creates spans, records status, and injects trace context headers.
        if self.config.otel {
            let otel_service = ServiceBuilder::new()
                .layer(OtelLayer::new())
                .service(boxed_service);
            boxed_service = otel_service.boxed_clone();
        }

        // Wrap in Buffer as the final step for true concurrent access
        // Buffer spawns a background task that processes requests from a channel,
        // providing Clone + Send + Sync without any mutex serialization.
        let buffer_capacity = self.config.buffer_capacity.max(1);
        let buffered_service: crate::client::BufferedService =
            Buffer::new(boxed_service, buffer_capacity);

        Ok(crate::HttpClient {
            service: buffered_service,
            max_body_size: self.config.max_body_size,
            transport_security: self.config.transport,
        })
    }
}

#[cfg(test)]
impl HttpClientBuilder {
    /// Build an `HttpClient` with a custom inner service replacing the
    /// hyper connector. The full middleware stack (Retry, Concurrency,
    /// Buffer, etc.) is applied on top.
    ///
    /// The inner service must handle `Request<Full<Bytes>>` and return
    /// `Response<ResponseBody>`. Use this to inject a fake slow service
    /// for cancellation testing without needing a real HTTP server.
    fn build_with_inner_service(self, inner: InnerService) -> crate::HttpClient {
        let mut boxed_service = inner;

        if let Some(ref retry_config) = self.config.retry {
            let retry_layer =
                RetryLayer::with_total_timeout(retry_config.clone(), self.config.total_timeout);
            let retry_service = ServiceBuilder::new()
                .layer(retry_layer)
                .service(boxed_service);
            boxed_service = retry_service.boxed_clone();
        }

        if let Some(rate_limit) = self.config.rate_limit
            && rate_limit.max_concurrent_requests < usize::MAX
        {
            let limited_service = ServiceBuilder::new()
                .layer(LoadShedLayer::new())
                .layer(ConcurrencyLimitLayer::new(
                    rate_limit.max_concurrent_requests.max(1),
                ))
                .service(boxed_service);
            let limited_service = limited_service.map_err(map_load_shed_error);
            boxed_service = limited_service.boxed_clone();
        }

        let buffer_capacity = self.config.buffer_capacity.max(1);
        let buffered_service: crate::client::BufferedService =
            Buffer::new(boxed_service, buffer_capacity);

        crate::HttpClient {
            service: buffered_service,
            max_body_size: self.config.max_body_size,
            transport_security: self.config.transport,
        }
    }
}

impl Default for HttpClientBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Map tower errors to `HttpError` with actual timeout duration
///
/// Attempts to extract existing `HttpError` from the boxed error before
/// wrapping as `Transport`. This preserves typed errors like `Overloaded`
/// and `ServiceClosed` that may have been boxed by tower middleware.
fn map_tower_error(err: tower::BoxError, timeout: Duration) -> HttpError {
    if err.is::<tower::timeout::error::Elapsed>() {
        return HttpError::Timeout(timeout);
    }

    // Try to extract existing HttpError before wrapping as Transport
    match err.downcast::<HttpError>() {
        Ok(http_err) => *http_err,
        Err(other) => find_connector_error(&*other).unwrap_or(HttpError::Transport(other)),
    }
}

/// Lift a failure raised by the connector (a proxy failure, or an address the
/// connect filter refused) out of hyper's connect error, so it is typed.
/// Whether a proxy failure is retried depends on its `ProxyErrorKind`; a
/// refused address is never retried.
fn find_connector_error(err: &(dyn std::error::Error + 'static)) -> Option<HttpError> {
    let mut source = Some(err);
    while let Some(e) = source {
        match e.downcast_ref::<HttpError>() {
            Some(HttpError::Proxy { kind, proxy }) => {
                return Some(HttpError::Proxy {
                    kind: *kind,
                    proxy: proxy.clone(),
                });
            }
            Some(HttpError::ConnectDenied { host, reason }) => {
                return Some(HttpError::ConnectDenied {
                    host: host.clone(),
                    reason: reason.clone(),
                });
            }
            _ => {}
        }
        source = e.source();
    }
    None
}

/// Map load shed errors to `HttpError::Overloaded`.
///
/// A shed request is observable via metrics: the concurrency limiter is inner to
/// [`MetricsLayer`](crate::layers::metrics), so the rejection is recorded in
/// `http.client.request.duration` with `error.type = "overloaded"`.
fn map_load_shed_error(err: tower::BoxError) -> HttpError {
    if err.is::<tower::load_shed::error::Overloaded>() {
        HttpError::Overloaded
    } else {
        // Pass through other HttpError types (from inner service)
        match err.downcast::<HttpError>() {
            Ok(http_err) => *http_err,
            Err(err) => HttpError::Transport(err),
        }
    }
}

/// Map the decompression response to our boxed response body type.
///
/// This converts `Response<DecompressionBody<Incoming>>` to `Response<ResponseBody>`
/// by boxing the body with appropriate error type mapping.
fn map_decompression_response<B>(response: Response<B>) -> Response<ResponseBody>
where
    B: hyper::body::Body<Data = Bytes> + Send + Sync + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let (parts, body) = response.into_parts();
    // Convert the decompression body errors to our boxed error type.
    // tower-http's DecompressionBody uses tower_http::BoxError which is
    // compatible with our Box<dyn Error + Send + Sync> via Into.
    let boxed_body: ResponseBody = body.map_err(Into::into).boxed();
    Response::from_parts(parts, boxed_body)
}

/// Add `Proxy-Authorization` to a plain-HTTP request that goes through a
/// forwarding proxy with credentials. A caller-set header is kept.
fn add_forward_proxy_auth(
    matcher: Option<&Matcher>,
    mut req: http::Request<Full<Bytes>>,
) -> http::Request<Full<Bytes>> {
    if let Some(auth) = matcher.and_then(|m| connector::forward_proxy_auth(m, req.uri())) {
        req.headers_mut()
            .entry(http::header::PROXY_AUTHORIZATION)
            .or_insert(auth);
    }
    req
}

/// Build the HTTPS connector: TLS roots plus extra roots, connect timeout and
/// outbound proxy routing.
///
/// HTTP/2 is enabled via `enable_all_versions()` which configures ALPN to
/// advertise both h2 and http/1.1. Protocol selection happens during TLS
/// handshake based on server support.
///
/// # Errors
///
/// Returns `HttpError::Tls` if no usable root store can be built (e.g.
/// `TlsRootConfig::Native` with an empty OS store and no extra roots, or an
/// invalid extra root).
fn build_https_connector(
    config: &HttpClientConfig,
    proxy_matcher: Option<Arc<Matcher>>,
) -> Result<ConnectTimeout<TlsConnector>, HttpError> {
    let tls_err = |e: tls::TlsConfigError| HttpError::Tls(Box::new(e));
    let bundle_ca = config.tls_bundle.as_ref().is_some_and(|b| b.has_ca());
    // The roots from `tls_roots` + `extra_root_certs`: for destinations unless
    // a bundle `ca` replaces them, and for an `https://` proxy. Not built when
    // nothing uses them, so a bundle `ca` works without a usable OS store.
    let static_roots = if bundle_ca && proxy_matcher.is_none() {
        None
    } else {
        Some(
            tls::root_store_with_extra(config.tls_roots, &config.extra_root_certs)
                .map_err(tls_err)?,
        )
    };

    let mut http = HttpConnector::new();
    // The HTTPS connector on top enforces the scheme.
    http.enforce_http(false);
    // Split across the resolved addresses; `ConnectTimeout` below bounds the
    // whole connect.
    http.set_connect_timeout(config.connect_timeout);
    let tcp = match (proxy_matcher, &static_roots) {
        // The proxy resolves and dials the destination, so the filter would
        // see only the proxy's address: refuse the combination.
        (Some(_), _) if config.connect_filter.is_some() => {
            return Err(HttpError::InvalidConfig(
                "connect_filter cannot be combined with an outbound proxy".to_owned(),
            ));
        }
        (Some(matcher), Some(roots)) => {
            // Same trust and TLS floor as the destination, but no client
            // certificate (see `ProxyConnector::with_proxy`) and HTTP/1.1 only:
            // `CONNECT` and forwarding are HTTP/1, so ALPN must not pick h2.
            let proxy_tls = TlsConfig {
                min_version: config.tls.min_version,
                client_auth: None,
            };
            let mut proxy_tls =
                tls::custom_roots_client_config(roots.clone(), &proxy_tls).map_err(tls_err)?;
            proxy_tls.alpn_protocols = vec![b"http/1.1".to_vec()];
            let agent = http::HeaderValue::from_str(&config.user_agent)?;
            ProxyConnector::with_proxy(http, matcher, proxy_tls, agent)
        }
        // The filter sits below TLS, so it holds for every `TlsConnector`:
        // a fixed config and each generation of a bundle.
        _ => ProxyConnector::direct(http, config.connect_filter.clone(), config.connect_timeout),
    };

    // The `ClientConfig` is built by `tls` (not `with_provider_and_webpki_roots`)
    // so FIPS hardening applies; see `tls::build_client_config_with`.
    let connector = if let Some(bundle) = &config.tls_bundle {
        if bundle.has_identity() && config.tls.client_auth.is_some() {
            return Err(HttpError::Tls(
                "both a TLS bundle with a certificate and `client_auth` are set; \
                 configure the client identity in one place"
                    .into(),
            ));
        }
        let fallback = if bundle_ca { None } else { static_roots };
        TlsConnector::for_bundle(
            tcp,
            Arc::clone(bundle),
            config.tls.min_version,
            fallback,
            config.transport,
        )?
    } else {
        let roots = static_roots.unwrap_or_else(rustls::RootCertStore::empty);
        let client_config = tls::custom_roots_client_config(roots, &config.tls).map_err(tls_err)?;
        TlsConnector::fixed(tcp, client_config, config.transport)
    };
    Ok(ConnectTimeout::new(connector, config.connect_timeout))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::config::DEFAULT_USER_AGENT;

    #[test]
    fn test_builder_default() {
        let builder = HttpClientBuilder::new();
        assert_eq!(builder.config.request_timeout, Duration::from_secs(30));
        assert_eq!(builder.config.user_agent, DEFAULT_USER_AGENT);
        assert!(builder.config.retry.is_some());
        assert_eq!(builder.config.buffer_capacity, 1024);
    }

    #[test]
    fn test_builder_with_config() {
        let config = HttpClientConfig::minimal();
        let builder = HttpClientBuilder::with_config(config);
        assert_eq!(builder.config.request_timeout, Duration::from_secs(10));
    }

    #[test]
    fn test_builder_timeout() {
        let builder = HttpClientBuilder::new().timeout(Duration::from_mins(1));
        assert_eq!(builder.config.request_timeout, Duration::from_mins(1));
    }

    #[test]
    fn test_builder_user_agent() {
        let builder = HttpClientBuilder::new().user_agent("custom/1.0");
        assert_eq!(builder.config.user_agent, "custom/1.0");
    }

    #[test]
    fn test_builder_retry() {
        let builder = HttpClientBuilder::new().retry(None);
        assert!(builder.config.retry.is_none());
    }

    #[test]
    fn test_builder_max_body_size() {
        let builder = HttpClientBuilder::new().max_body_size(1024);
        assert_eq!(builder.config.max_body_size, 1024);
    }

    #[test]
    fn test_builder_transport_security() {
        let builder = HttpClientBuilder::new().transport(TransportSecurity::TlsOnly);
        assert_eq!(builder.config.transport, TransportSecurity::TlsOnly);

        let builder = HttpClientBuilder::new().deny_insecure_http();
        assert_eq!(builder.config.transport, TransportSecurity::TlsOnly);

        let builder = HttpClientBuilder::new();
        #[cfg(not(feature = "fips"))]
        assert_eq!(
            builder.config.transport,
            TransportSecurity::AllowInsecureHttp
        );
        #[cfg(feature = "fips")]
        assert_eq!(builder.config.transport, TransportSecurity::TlsOnly);
    }

    #[test]
    fn test_builder_otel() {
        let builder = HttpClientBuilder::new().with_otel();
        assert!(builder.config.otel);
    }

    #[test]
    fn test_builder_buffer_capacity() {
        let builder = HttpClientBuilder::new().buffer_capacity(512);
        assert_eq!(builder.config.buffer_capacity, 512);
    }

    /// Test that `buffer_capacity=0` is clamped to 1 to prevent panic.
    ///
    /// Tower's Buffer panics with capacity=0, so we enforce minimum of 1.
    #[test]
    fn test_builder_buffer_capacity_zero_clamped() {
        let builder = HttpClientBuilder::new().buffer_capacity(0);
        assert_eq!(
            builder.config.buffer_capacity, 1,
            "buffer_capacity=0 should be clamped to 1"
        );
    }

    /// Test that `buffer_capacity=0` via config is clamped during `build()`.
    #[tokio::test]
    async fn test_builder_buffer_capacity_zero_in_config_clamped() {
        let config = HttpClientConfig {
            buffer_capacity: 0, // Invalid - should be clamped in build()
            ..Default::default()
        };
        let result = HttpClientBuilder::with_config(config).build();
        // Should succeed (clamped to 1), not panic
        assert!(
            result.is_ok(),
            "build() should succeed with capacity clamped to 1"
        );
    }

    #[test]
    fn test_builder_concurrency_limit() {
        let builder = HttpClientBuilder::new().concurrency_limit(Some(RateLimitConfig {
            max_concurrent_requests: 7,
        }));
        let rate_limit = builder.config.rate_limit.expect("rate_limit should be set");
        assert_eq!(rate_limit.max_concurrent_requests, 7);
    }

    #[test]
    fn test_builder_concurrency_limit_none_disables() {
        let builder = HttpClientBuilder::new().concurrency_limit(None);
        assert!(
            builder.config.rate_limit.is_none(),
            "None should disable the limiter"
        );
    }

    /// `max_concurrent_requests: usize::MAX` is treated as unlimited — the layer
    /// is skipped in `build()`. Building must still succeed.
    #[tokio::test]
    async fn test_builder_concurrency_limit_unlimited_builds() {
        let client = HttpClientBuilder::new()
            .concurrency_limit(Some(RateLimitConfig::unlimited()))
            .build();
        assert!(client.is_ok());
    }

    /// Smoke test: building with `max_concurrent_requests: 0` must not fail or
    /// panic. This does *not* prove the `0 → 1` clamp works (a dead 0-permit
    /// limiter also builds fine) — that is covered behaviourally in
    /// toolkit-contract's `concurrency_limit::cap_zero_is_clamped_and_still_serves`,
    /// which builds a cap-0 client and asserts a request is still served.
    #[tokio::test]
    async fn test_builder_concurrency_limit_zero_builds() {
        let client = HttpClientBuilder::new()
            .concurrency_limit(Some(RateLimitConfig {
                max_concurrent_requests: 0,
            }))
            .build();
        assert!(client.is_ok(), "build() should succeed with a 0 cap");
    }

    #[tokio::test]
    async fn test_builder_build_with_otel() {
        let client = HttpClientBuilder::new().with_otel().build();
        assert!(client.is_ok());
    }

    #[tokio::test]
    async fn test_builder_with_auth_layer() {
        let client = HttpClientBuilder::new()
            .with_auth_layer(|svc| svc) // identity transform
            .build();
        assert!(client.is_ok());
    }

    #[tokio::test]
    async fn test_builder_with_metrics_layer() {
        let client = HttpClientBuilder::new()
            .with_metrics_layer(|svc| svc) // identity transform
            .build();
        assert!(client.is_ok());
    }

    #[tokio::test]
    async fn test_builder_with_metrics_layer_second_call_replaces_first() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let call_count = Arc::new(AtomicUsize::new(0));
        let call_count2 = call_count.clone();

        // Second call should replace the first; only one layer is applied.
        let client = HttpClientBuilder::new()
            .with_metrics_layer(|_svc| {
                // This closure should NOT be called (replaced by the second).
                panic!("first metrics layer should have been replaced");
            })
            .with_metrics_layer(move |svc| {
                call_count2.fetch_add(1, Ordering::SeqCst);
                svc
            })
            .build();

        assert!(client.is_ok());
        assert_eq!(
            call_count.load(Ordering::SeqCst),
            1,
            "second metrics layer must be applied exactly once"
        );
    }

    #[tokio::test]
    async fn test_builder_build() {
        let client = HttpClientBuilder::new().build();
        assert!(client.is_ok());
    }

    #[tokio::test]
    async fn test_builder_build_with_deny_insecure_http() {
        let client = HttpClientBuilder::new().deny_insecure_http().build();
        assert!(client.is_ok());
    }

    #[tokio::test]
    async fn test_builder_build_with_sse_config() {
        use crate::config::HttpClientConfig;
        let config = HttpClientConfig::sse();
        let client = HttpClientBuilder::with_config(config).build();
        assert!(client.is_ok(), "SSE config should build successfully");
    }

    #[tokio::test]
    async fn test_builder_build_invalid_user_agent() {
        let client = HttpClientBuilder::new()
            .user_agent("invalid\x00agent")
            .build();
        assert!(client.is_err());
    }

    #[tokio::test]
    async fn test_builder_default_uses_webpki_roots() {
        let builder = HttpClientBuilder::new();
        assert_eq!(builder.config.tls_roots, TlsRootConfig::WebPki);
        // Build should succeed without OS native roots
        let client = builder.build();
        assert!(client.is_ok());
    }

    #[tokio::test]
    async fn test_builder_native_roots() {
        let config = HttpClientConfig {
            tls_roots: TlsRootConfig::Native,
            ..Default::default()
        };
        let result = HttpClientBuilder::with_config(config).build();

        // Native roots may succeed or fail depending on OS certificate availability.
        // On systems with certs: Ok(_)
        // On minimal containers without certs: Err(HttpError::Tls(_))
        match &result {
            Ok(_) => {
                // Success on systems with native certs
            }
            Err(HttpError::Tls(err)) => {
                // Expected failure on systems without native certs
                let msg = err.to_string();
                assert!(
                    msg.contains("native root") || msg.contains("certificate"),
                    "TLS error should mention certificates: {msg}"
                );
            }
            Err(other) => {
                panic!("Unexpected error type: {other:?}");
            }
        }
    }

    #[tokio::test]
    async fn test_builder_webpki_roots_https_only() {
        let config = HttpClientConfig {
            tls_roots: TlsRootConfig::WebPki,
            transport: TransportSecurity::TlsOnly,
            ..Default::default()
        };
        let client = HttpClientBuilder::with_config(config).build();
        assert!(client.is_ok());
    }

    /// Verify HTTP/2 is enabled for all TLS root configurations.
    ///
    /// HTTP/2 support is configured via `enable_all_versions()` on the connector,
    /// which sets up ALPN to negotiate h2 or http/1.1 during TLS handshake.
    /// The hyper client uses `http2_only(false)` to allow both protocols.
    ///
    #[tokio::test]
    async fn test_http2_enabled_for_all_configurations() {
        // Test WebPki with default transport (AllowInsecureHttp without fips, TlsOnly under fips)
        let client = HttpClientBuilder::new().build();
        assert!(
            client.is_ok(),
            "WebPki + default transport should build with HTTP/2 enabled"
        );

        // Test WebPki with TlsOnly (HTTPS only)
        let client = HttpClientBuilder::new()
            .transport(TransportSecurity::TlsOnly)
            .build();
        assert!(
            client.is_ok(),
            "WebPki + TlsOnly should build with HTTP/2 enabled"
        );

        // Test Native roots with AllowInsecureHttp
        let config = HttpClientConfig {
            tls_roots: TlsRootConfig::Native,
            transport: TransportSecurity::AllowInsecureHttp,
            ..Default::default()
        };
        let client = HttpClientBuilder::with_config(config).build();
        assert!(
            client.is_ok(),
            "Native + AllowInsecureHttp should build with HTTP/2 enabled"
        );

        // Test Native roots with TlsOnly (HTTPS only)
        let config = HttpClientConfig {
            tls_roots: TlsRootConfig::Native,
            transport: TransportSecurity::TlsOnly,
            ..Default::default()
        };
        let client = HttpClientBuilder::with_config(config).build();
        assert!(
            client.is_ok(),
            "Native + TlsOnly should build with HTTP/2 enabled"
        );
    }

    /// Test that concurrency limit uses fail-fast behavior (C2).
    ///
    /// `LoadShedLayer` + `ConcurrencyLimitLayer` combination returns Overloaded error
    /// immediately when capacity is exhausted, instead of blocking indefinitely.
    #[tokio::test]
    async fn test_load_shedding_returns_overloaded_error() {
        use bytes::Bytes;
        use http::{Request, Response};
        use http_body_util::Full;
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::{Context, Poll};
        use tower::Service;
        use tower::ServiceExt;

        // A service that holds a slot forever once called
        #[derive(Clone)]
        struct SlotHoldingService {
            active: Arc<AtomicUsize>,
        }

        impl Service<Request<Full<Bytes>>> for SlotHoldingService {
            type Response = Response<Full<Bytes>>;
            type Error = HttpError;
            type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

            fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Ok(()))
            }

            fn call(&mut self, _: Request<Full<Bytes>>) -> Self::Future {
                self.active.fetch_add(1, Ordering::SeqCst);
                // Never complete - holds the slot
                Box::pin(std::future::pending())
            }
        }

        let active = Arc::new(AtomicUsize::new(0));

        // Build a service with load shedding and concurrency limit of 1
        let service = tower::ServiceBuilder::new()
            .layer(LoadShedLayer::new())
            .layer(ConcurrencyLimitLayer::new(1))
            .service(SlotHoldingService {
                active: active.clone(),
            });

        let service = service.map_err(map_load_shed_error);

        // First request: will occupy the single slot
        let req1 = Request::builder()
            .uri("http://test")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let mut svc1 = service.clone();

        let svc1_ready = svc1.ready().await.unwrap();
        let _pending_fut = svc1_ready.call(req1);

        // Wait for the slot to be occupied
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(
            active.load(Ordering::SeqCst),
            1,
            "First request should be active"
        );

        // Second request: LoadShedLayer should reject because ConcurrencyLimit is at capacity
        let req2 = Request::builder()
            .uri("http://test")
            .body(Full::new(Bytes::new()))
            .unwrap();

        let mut svc2 = service.clone();

        // LoadShedLayer checks poll_ready and returns Overloaded if inner service is not ready
        let result = tokio::time::timeout(Duration::from_millis(100), async {
            // poll_ready should return quickly with error (not block)
            match svc2.ready().await {
                Ok(ready_svc) => ready_svc.call(req2).await,
                Err(e) => Err(e),
            }
        })
        .await;

        // Should complete within timeout (not hang) and return Overloaded
        assert!(result.is_ok(), "Request should not hang");
        let err = result.unwrap().unwrap_err();
        assert!(
            matches!(err, HttpError::Overloaded),
            "Expected Overloaded error, got: {err:?}"
        );
    }

    // ==========================================================================
    // map_tower_error Tests
    // ==========================================================================

    /// Test that `map_tower_error` preserves `HttpError::Overloaded` when wrapped in `BoxError`
    #[test]
    fn test_map_tower_error_preserves_overloaded() {
        let http_err = HttpError::Overloaded;
        let boxed: tower::BoxError = Box::new(http_err);
        let result = map_tower_error(boxed, Duration::from_secs(30));

        assert!(
            matches!(result, HttpError::Overloaded),
            "Should preserve HttpError::Overloaded, got: {result:?}"
        );
    }

    /// Test that `map_tower_error` preserves `HttpError::ServiceClosed` when wrapped in `BoxError`
    #[test]
    fn test_map_tower_error_preserves_service_closed() {
        let http_err = HttpError::ServiceClosed;
        let boxed: tower::BoxError = Box::new(http_err);
        let result = map_tower_error(boxed, Duration::from_secs(30));

        assert!(
            matches!(result, HttpError::ServiceClosed),
            "Should preserve HttpError::ServiceClosed, got: {result:?}"
        );
    }

    /// Test that `map_tower_error` preserves `HttpError::Timeout` with original duration
    #[test]
    fn test_map_tower_error_preserves_timeout_attempt() {
        let original_duration = Duration::from_secs(5);
        let http_err = HttpError::Timeout(original_duration);
        let boxed: tower::BoxError = Box::new(http_err);
        // Pass a different timeout to verify original is preserved
        let result = map_tower_error(boxed, Duration::from_secs(30));

        match result {
            HttpError::Timeout(d) => {
                assert_eq!(
                    d, original_duration,
                    "Should preserve original timeout duration"
                );
            }
            other => panic!("Should preserve HttpError::Timeout, got: {other:?}"),
        }
    }

    /// Test that `map_tower_error` wraps unknown errors as Transport
    #[test]
    fn test_map_tower_error_wraps_unknown_as_transport() {
        let other_err: tower::BoxError = Box::new(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "connection refused",
        ));
        let result = map_tower_error(other_err, Duration::from_secs(30));

        assert!(
            matches!(result, HttpError::Transport(_)),
            "Should wrap unknown errors as Transport, got: {result:?}"
        );
    }

    // ==========================================================================
    // Cancellation chain test
    //
    // Proves that dropping the response future from HttpClient cancels the
    // inner service future through the toolkit-http middleware stack
    // (Buffer → Concurrency → inner service). Retry is disabled to
    // isolate the cancellation path.
    //
    // Uses build_with_inner_service() to inject a fake slow service at the
    // bottom of the real tower stack - no HTTP server needed.
    // ==========================================================================

    /// Dropping the `HttpClient::send()` future must cancel the inner
    /// service future through the full middleware stack.
    ///
    /// Injects a fake service via `build_with_inner_service()` that
    /// blocks on a `Notify` (never completes) and signals a second
    /// `Notify` from its `Drop` impl. No sleeps - purely notification-based.
    #[tokio::test]
    async fn test_cancellation_propagates_through_full_stack() {
        use crate::response::ResponseBody;
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::task::{Context, Poll};
        use tower::Service;

        #[derive(Clone)]
        struct PendingService {
            completed: Arc<AtomicBool>,
            drop_notifier: Arc<tokio::sync::Notify>,
            started_notifier: Arc<tokio::sync::Notify>,
        }

        struct FutureGuard {
            completed: Arc<AtomicBool>,
            drop_notifier: Arc<tokio::sync::Notify>,
        }

        impl Drop for FutureGuard {
            fn drop(&mut self) {
                if !self.completed.load(Ordering::SeqCst) {
                    self.drop_notifier.notify_one();
                }
            }
        }

        impl Service<http::Request<Full<Bytes>>> for PendingService {
            type Response = http::Response<ResponseBody>;
            type Error = HttpError;
            type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

            fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Ok(()))
            }

            fn call(&mut self, _: http::Request<Full<Bytes>>) -> Self::Future {
                let completed = self.completed.clone();
                let drop_notifier = self.drop_notifier.clone();
                let started_notifier = self.started_notifier.clone();
                Box::pin(async move {
                    let _guard = FutureGuard {
                        completed: completed.clone(),
                        drop_notifier,
                    };
                    // Signal that the request reached the inner service
                    started_notifier.notify_one();
                    // Block forever - only completes via drop
                    std::future::pending::<()>().await;
                    completed.store(true, Ordering::SeqCst);
                    unreachable!()
                })
            }
        }

        let inner_completed = Arc::new(AtomicBool::new(false));
        let drop_notifier = Arc::new(tokio::sync::Notify::new());
        let started_notifier = Arc::new(tokio::sync::Notify::new());

        let inner = PendingService {
            completed: inner_completed.clone(),
            drop_notifier: drop_notifier.clone(),
            started_notifier: started_notifier.clone(),
        };

        // Build the real HttpClient stack with our fake service at the bottom.
        // Retry disabled to isolate cancellation. Tests: Buffer → Concurrency → PendingService
        let client = HttpClientBuilder::new()
            .timeout(Duration::from_secs(30))
            .retry(None)
            .build_with_inner_service(inner.boxed_clone());

        // Spawn the request so we can drop it explicitly.
        // URL uses https:// so the scheme validation in RequestBuilder passes
        // under both the non-fips default (AllowInsecureHttp) and the fips
        // default (TlsOnly); the connector here is the injected PendingService,
        // so no real TLS handshake happens.
        let send_handle = tokio::spawn({
            let client = client.clone();
            async move { client.get("https://fake/slow").send().await }
        });

        // Wait for the request to reach the inner service
        started_notifier.notified().await;

        // Drop the in-flight request by aborting the task
        send_handle.abort();

        // Wait for the drop notification - no sleep, pure notification
        tokio::time::timeout(Duration::from_secs(5), drop_notifier.notified())
            .await
            .expect(
                "Inner service future should have been dropped within 5s - \
                 the full toolkit-http stack must propagate cancellation",
            );

        assert!(
            !inner_completed.load(Ordering::SeqCst),
            "Inner service future should NOT have completed"
        );
    }

    /// A full buffer fails fast with `Overloaded` instead of waiting (#6701).
    ///
    /// `tower::buffer::Buffer` is a bounded channel in front of a worker task.
    /// The worker takes a request off the channel and only then polls the
    /// inner service; while that service is not ready, the worker holds the
    /// request and its channel slot is free again. So with capacity 1 the
    /// buffer is full once request 1 is held by the worker and request 2 sits
    /// in the channel, and request 3 must get `Overloaded`.
    ///
    /// The inner service is never ready and signals when the worker first
    /// polls it, so every step is driven by state, not by timing. The
    /// timeouts only stop a broken build from hanging.
    #[tokio::test]
    async fn test_buffer_overflow_returns_overloaded() {
        use crate::response::ResponseBody;
        use std::future::Future;
        use std::pin::Pin;
        use std::task::{Context, Poll};
        use tower::Service;

        /// Never ready; signals `polled` each time the buffer worker polls it.
        #[derive(Clone)]
        struct NeverReadyService {
            polled: Arc<tokio::sync::Notify>,
        }

        impl Service<http::Request<Full<Bytes>>> for NeverReadyService {
            type Response = http::Response<ResponseBody>;
            type Error = HttpError;
            type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

            fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
                self.polled.notify_one();
                Poll::Pending
            }

            fn call(&mut self, _: http::Request<Full<Bytes>>) -> Self::Future {
                unreachable!("the service never reports ready, so it is never called")
            }
        }

        let polled = Arc::new(tokio::sync::Notify::new());
        // No retry and no concurrency limit: `LoadShed` would otherwise answer
        // request 1 itself with `Overloaded` instead of letting it reach the
        // worker. The https:// URLs pass scheme validation with and without
        // `fips`; no connection is made.
        let client = HttpClientBuilder::new()
            .retry(None)
            .concurrency_limit(None)
            .buffer_capacity(1)
            .build_with_inner_service(
                NeverReadyService {
                    polled: Arc::clone(&polled),
                }
                .boxed_clone(),
            );

        // Request 1: the worker takes it and waits on the inner service.
        let first = tokio::spawn({
            let client = client.clone();
            async move { client.get("https://fake/first").send().await }
        });
        tokio::time::timeout(Duration::from_secs(5), polled.notified())
            .await
            .expect("the buffer worker should take request 1 and poll the inner service");

        // Request 2: one poll reserves the free channel slot and sends the
        // request into it, then waits for a response that never comes.
        let second = client.get("https://fake/second").send();
        tokio::pin!(second);
        tokio::select! {
            biased;
            result = &mut second => panic!("request 2 should wait in the buffer, got {result:?}"),
            () = std::future::ready(()) => {}
        }

        // Request 3: the buffer is full, so it must fail at once.
        let third = tokio::time::timeout(
            Duration::from_secs(5),
            client.get("https://fake/third").send(),
        )
        .await
        .expect("a request to a full buffer must not wait");
        assert!(
            matches!(third, Err(HttpError::Overloaded)),
            "expected Overloaded from a full buffer, got {third:?}"
        );

        first.abort();
    }
}
