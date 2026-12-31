//! gRPC client transport configuration and connection utilities.
//!
//! This gear provides production-grade gRPC client configuration with:
//! - Configurable connect and RPC timeouts
//! - HTTP/2 keepalive settings for connection health
//! - Tracing spans around connection establishment
//!
//! **Note:** This gear handles both transport-level configuration and connection retries
//! ([`connect_with_retry`]). For RPC-level retry logic, see the [`crate::rpc_retry`] gear.
//!
//! # TLS between processes
//!
//! [`connect_with_stack`], [`connect_lazy`] and [`connect_with_retry`] do not
//! know the process TLS policy (`tls.between_processes`, `tls.secure_profile`;
//! ADR-0013 `cpt-cf-adr-encryption-between-processes`). They refuse `https`,
//! and they dial any `http` endpoint in plaintext, also under `native`: the
//! caller's credentials then cross the network unencrypted. A client built
//! with them is an independently constructed client in the sense of ADR-0013
//! "Secure installation profile", outside the guarantees given there. Between
//! processes use a generated contract client (`#[toolkit::consumes]`), or take
//! the connector from `ClientTlsContext::process_grpc_connector`
//! (`toolkit_contract::runtime::tls`) and pass it to
//! [`connect_lazy_with_connector`] or [`connect_with_connector`].

use std::time::Duration;

use tokio_retry::Retry;
use tokio_retry::strategy::{ExponentialBackoff, jitter};
use tonic::transport::{Channel, Endpoint};
use tracing::Instrument;

fn duration_to_i64_ms(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

/// Configuration for gRPC client transport stack.
///
/// This configuration controls transport-level settings such as timeouts and keepalive.
/// Retry-related fields (`max_retries`, `backoff_base_ms`, `backoff_factor`,
/// `max_backoff`) are stored here for convenience but are used by the
/// [`crate::rpc_retry`] gear, not by the transport layer.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct GrpcClientConfig {
    /// Timeout for establishing the initial connection.
    pub connect_timeout: Duration,

    /// Timeout for individual RPC calls (applied at transport level).
    pub rpc_timeout: Duration,

    /// Maximum number of retry attempts.
    ///
    /// Used by both [`connect_with_retry`] (connection retries) and
    /// [`crate::rpc_retry::call_with_retry`] (RPC-call retries).
    pub max_retries: u32,

    /// Base fed to `ExponentialBackoff::from_millis` — the growth ratio between
    /// attempts (delay sequence `backoff_base_ms^n * backoff_factor`).
    ///
    /// Used by both [`connect_with_retry`] and [`crate::rpc_retry::call_with_retry`].
    pub backoff_base_ms: u64,

    /// Multiplicative factor applied to every backoff delay. With the defaults
    /// (base `2`, factor `50`) the schedule is 100ms, 200ms, 400ms, ….
    ///
    /// Used by both [`connect_with_retry`] and [`crate::rpc_retry::call_with_retry`].
    pub backoff_factor: u64,

    /// Strict upper bound on backoff duration; each delay is capped here before
    /// full jitter (which only reduces it) is applied.
    ///
    /// Used by both [`connect_with_retry`] and [`crate::rpc_retry::call_with_retry`].
    pub max_backoff: Duration,

    /// Service name for metrics and tracing.
    pub service_name: &'static str,

    /// Enable Prometheus metrics collection.
    pub enable_metrics: bool,

    /// Enable OpenTelemetry tracing.
    pub enable_tracing: bool,
}

impl Default for GrpcClientConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            rpc_timeout: Duration::from_secs(30),
            max_retries: 3,
            backoff_base_ms: 2,
            backoff_factor: 50,
            max_backoff: Duration::from_secs(5),
            service_name: "grpc_client",
            enable_metrics: true,
            enable_tracing: true,
        }
    }
}

impl GrpcClientConfig {
    /// Create a new configuration with the given service name.
    pub fn new(service_name: &'static str) -> Self {
        Self {
            service_name,
            ..Default::default()
        }
    }

    /// Set the connect timeout.
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Set the RPC timeout.
    pub fn with_rpc_timeout(mut self, timeout: Duration) -> Self {
        self.rpc_timeout = timeout;
        self
    }

    /// Set the maximum number of retries.
    ///
    /// This value is used by [`crate::rpc_retry::call_with_retry`].
    pub fn with_max_retries(mut self, retries: u32) -> Self {
        self.max_retries = retries;
        self
    }

    /// Set the [`ExponentialBackoff`](tokio_retry::strategy::ExponentialBackoff)
    /// base (growth ratio between delays).
    pub fn with_backoff_base_ms(mut self, base_ms: u64) -> Self {
        self.backoff_base_ms = base_ms;
        self
    }

    /// Set the multiplicative factor applied to every backoff delay.
    pub fn with_backoff_factor(mut self, factor: u64) -> Self {
        self.backoff_factor = factor;
        self
    }

    /// Set the strict upper bound on any single backoff delay.
    pub fn with_max_backoff(mut self, duration: Duration) -> Self {
        self.max_backoff = duration;
        self
    }

    /// Disable metrics collection.
    pub fn without_metrics(mut self) -> Self {
        self.enable_metrics = false;
        self
    }

    /// Disable tracing.
    pub fn without_tracing(mut self) -> Self {
        self.enable_tracing = false;
        self
    }
}

/// Build a tonic `Endpoint` with timeouts and keepalive settings.
///
/// Configures:
/// - Connect timeout
/// - Per-RPC timeout
/// - TCP keepalive (30 seconds)
/// - HTTP/2 keepalive interval (30 seconds)
/// - Keepalive timeout (10 seconds)
/// - Keep alive while idle
fn build_endpoint(
    uri: String,
    cfg: &GrpcClientConfig,
) -> Result<Endpoint, tonic::transport::Error> {
    let endpoint = Endpoint::from_shared(uri)?
        .connect_timeout(cfg.connect_timeout)
        .timeout(cfg.rpc_timeout)
        .tcp_keepalive(Some(Duration::from_secs(30)))
        .http2_keep_alive_interval(Duration::from_secs(30))
        .keep_alive_timeout(Duration::from_secs(10))
        .keep_alive_while_idle(true);

    Ok(endpoint)
}

/// Refuse an `https` URI for a channel built without a TLS connector.
///
/// tonic is built without its TLS features (ADR-0013); its own connector
/// dials an `https` URI in plaintext h2c, so the request headers, bearer and
/// platform credentials included, would leave in cleartext before the server
/// refused the handshake. The error shows only scheme, host and port of `uri`.
/// TLS goes through [`connect_lazy_with_connector`] /
/// [`connect_with_connector`] with `toolkit_http::H2TlsConnector`.
///
/// # Errors
/// `uri` has the `https` scheme (case-insensitive, surrounding whitespace
/// ignored).
pub fn refuse_https_without_tls(uri: &str) -> anyhow::Result<()> {
    let scheme = uri.trim().split_once("://").map(|(scheme, _)| scheme);
    if scheme.is_some_and(|scheme| scheme.eq_ignore_ascii_case("https")) {
        anyhow::bail!(
            "gRPC client: `{}` is https, and this channel has no TLS connector; refusing it \
             rather than sending h2c in cleartext (connect through a TLS connector)",
            toolkit_security::tls::redact_endpoint(uri.trim())
        );
    }
    Ok(())
}

/// Connect to a gRPC service with the configured transport stack.
///
/// This function establishes a connection with:
/// - Configurable connect and RPC timeouts
/// - HTTP/2 keepalive for connection health
/// - A tracing span around the connection attempt
///
/// **Note:** This function does **not** perform retries or backoff at the transport level.
/// For RPC-level retry logic, use [`crate::rpc_retry::call_with_retry`] after obtaining
/// a client from this function.
///
/// **Not covered by the process TLS policy**: plaintext only, in every
/// `tls.between_processes` mode; see the [module docs](self#tls-between-processes).
///
/// # Example
///
/// ```ignore
/// use toolkit_transport_grpc::client::{connect_with_stack, GrpcClientConfig};
/// use toolkit_transport_grpc::rpc_retry::{call_with_retry, RpcRetryConfig};
/// use std::sync::Arc;
///
/// let config = GrpcClientConfig::new("my_service");
/// let client: MyServiceClient<Channel> = connect_with_stack(
///     "http://localhost:50051",
///     &config
/// ).await?;
///
/// // For retries, use the rpc_retry gear:
/// let retry_cfg = Arc::new(RpcRetryConfig::from(&config));
/// let response = call_with_retry(
///     &mut client,
///     retry_cfg,
///     request,
///     |c, r| async move { c.my_method(r).await.map(|r| r.into_inner()) },
///     "my_service.my_method",
/// ).await?;
/// ```
///
/// # Errors
/// Returns an error if the connection cannot be established, or for an
/// `https` URI ([`refuse_https_without_tls`]).
pub async fn connect_with_stack<TClient>(
    uri: impl Into<String>,
    cfg: &GrpcClientConfig,
) -> anyhow::Result<TClient>
where
    TClient: From<Channel>,
{
    let uri_string = uri.into();
    refuse_https_without_tls(&uri_string)?;
    let span = tracing::debug_span!(
        "grpc_connect",
        service = cfg.service_name,
        uri = %toolkit_security::tls::redact_endpoint(&uri_string)
    );

    async move {
        let endpoint = build_endpoint(uri_string, cfg)?;
        let channel = endpoint.connect().await?;

        if cfg.enable_tracing {
            let connect_timeout_ms = duration_to_i64_ms(cfg.connect_timeout);
            let rpc_timeout_ms = duration_to_i64_ms(cfg.rpc_timeout);
            tracing::info!(
                service_name = cfg.service_name,
                connect_timeout_ms,
                rpc_timeout_ms,
                "gRPC client connected"
            );
        }

        Ok(TClient::from(channel))
    }
    .instrument(span)
    .await
}

/// Build a **lazily-connecting** gRPC client channel.
///
/// Unlike [`connect_with_stack`] and [`connect_with_retry`], this performs **no**
/// eager TCP/HTTP2 connection: it validates the URI, builds the transport stack,
/// and returns immediately with a `Channel` that establishes (and transparently
/// re-establishes) the connection on first use.
///
/// This is the eventual-readiness entry point (`cpt-cf-adr-eventual-readiness`):
/// a process can start before its dependency is reachable. The first RPC absorbs
/// the startup window (pair it with a caller-side retry loop), and tonic
/// reconnects automatically after transient failures.
///
/// **Not covered by the process TLS policy**: plaintext only, in every
/// `tls.between_processes` mode; see the [module docs](self#tls-between-processes).
///
/// # Runtime context
/// Must be called from within a Tokio runtime context (building the lazy
/// `Channel` initialises the hyper reactor); this is enforced with a runtime
/// check that returns `Err` rather than panicking when no runtime is active.
///
/// # Errors
/// Returns an error if called outside a Tokio runtime context, or if `uri` is
/// not a valid endpoint (parse failure), or for an `https` URI
/// ([`refuse_https_without_tls`]). It never errors for an unreachable peer —
/// that is deferred to the first RPC.
pub fn connect_lazy<TClient>(
    uri: impl Into<String>,
    cfg: &GrpcClientConfig,
) -> anyhow::Result<TClient>
where
    TClient: From<Channel>,
{
    // Building the lazy `Channel` initialises the hyper reactor, which panics
    // outside a runtime; return an error instead.
    if tokio::runtime::Handle::try_current().is_err() {
        anyhow::bail!(
            "connect_lazy for '{}' must be called within a Tokio runtime context",
            cfg.service_name
        );
    }

    let uri_string = uri.into();
    refuse_https_without_tls(&uri_string)?;
    let endpoint = build_endpoint(uri_string, cfg)?;
    let channel = endpoint.connect_lazy();

    if cfg.enable_tracing {
        // Logged at `info!` to match `connect_with_stack`: lazy creation is
        // significant because connectivity was not verified at startup.
        let connect_timeout_ms = duration_to_i64_ms(cfg.connect_timeout);
        let rpc_timeout_ms = duration_to_i64_ms(cfg.rpc_timeout);
        tracing::info!(
            service_name = cfg.service_name,
            connect_timeout_ms,
            rpc_timeout_ms,
            "gRPC client created (lazy connect; connects on first use)"
        );
    }

    Ok(TClient::from(channel))
}

/// Connect to a gRPC service with retry logic using exponential backoff and jitter.
///
/// This function attempts to establish a connection and retries on failure
/// using the retry parameters from [`GrpcClientConfig`]:
/// - `max_retries`: Maximum number of retry attempts
/// - `backoff_base_ms` / `backoff_factor`: `ExponentialBackoff` base and factor
///   (defaults `2`/`50` → 100ms, 200ms, 400ms, …)
/// - `max_backoff`: Strict upper bound on backoff duration (each delay is capped here)
///
/// Full jitter is then applied to each delay to spread out concurrent retries.
///
/// **Not covered by the process TLS policy**: plaintext only, in every
/// `tls.between_processes` mode; see the [module docs](self#tls-between-processes).
///
/// # Example
///
/// ```ignore
/// use toolkit_transport_grpc::client::{connect_with_retry, GrpcClientConfig};
///
/// let config = GrpcClientConfig::new("my_service")
///     .with_max_retries(5);
///
/// let client: MyServiceClient<Channel> = connect_with_retry(
///     "http://localhost:50051",
///     &config
/// ).await?;
/// ```
///
/// # Errors
/// Returns an error if the connection fails after all retry attempts, or at
/// once for an `https` URI ([`refuse_https_without_tls`]).
pub async fn connect_with_retry<TClient>(
    uri: impl Into<String>,
    cfg: &GrpcClientConfig,
) -> anyhow::Result<TClient>
where
    TClient: From<Channel>,
{
    use anyhow::Context as _;

    let uri_string = uri.into();
    refuse_https_without_tls(&uri_string)?;
    let uri_ref: &str = uri_string.as_str();
    let mut attempt: u32 = 0;
    let action = || {
        attempt += 1;
        let this_attempt = attempt;
        async move {
            let res = connect_with_stack::<TClient>(uri_ref, cfg).await;
            // A failure that still has retries left mirrors the previous
            // per-attempt WARN; the final failure is logged once after the loop.
            if let Err(ref e) = res
                && this_attempt <= cfg.max_retries
            {
                tracing::warn!(
                    service = cfg.service_name,
                    attempt = this_attempt,
                    max_retries = cfg.max_retries,
                    error = %e,
                    "gRPC connection failed, retrying..."
                );
            }
            res
        }
    };

    // Exponential backoff capped at `max_backoff`, with full jitter, over
    // `max_retries` retries — the config fields map straight onto the strategy.
    //
    // BEHAVIORAL CHANGE: `jitter` is tokio-retry's *full* jitter — delay is
    // `computed * U(0, 1)`, so a wait can drop close to 0. The pre-tokio-retry
    // code used *additive* jitter (`computed * (1 + U(0, 0.25))`), which only
    // ever increased the delay above the computed backoff. Full jitter is the
    // generally recommended policy (better de-correlation of concurrent
    // retries), but it is a real change in retry timing, not a pure refactor.
    let strategy = ExponentialBackoff::from_millis(cfg.backoff_base_ms)
        .factor(cfg.backoff_factor)
        .max_delay(cfg.max_backoff)
        .map(jitter)
        .take(cfg.max_retries as usize);
    let result = Retry::start(strategy, action).await;

    match &result {
        Ok(_) if attempt > 1 => {
            tracing::info!(
                service = cfg.service_name,
                attempt,
                "gRPC connection established after retries"
            );
        }
        Err(e) => {
            tracing::error!(
                service = cfg.service_name,
                attempt,
                error = %e,
                "gRPC connection failed after all retries"
            );
        }
        Ok(_) => {}
    }

    result.with_context(|| {
        format!(
            "Failed to connect to {} after {} attempts",
            cfg.service_name, attempt
        )
    })
}

/// [`connect_lazy`] through `connector` instead of tonic's TCP connector:
/// the endpoint settings of `cfg` (timeouts, keepalive) and a channel that
/// connects on first use. For a TLS connector such as `toolkit-http`'s
/// `H2TlsConnector` (ADR-0013); tonic's own TLS features stay off. Not for
/// `unix:` endpoints, which tonic's own connector handles.
///
/// # Errors
/// Outside a Tokio runtime, or for an invalid `uri`; never for an
/// unreachable peer.
pub fn connect_lazy_with_connector<C>(
    uri: impl Into<String>,
    cfg: &GrpcClientConfig,
    connector: C,
) -> anyhow::Result<Channel>
where
    C: tower::Service<http::Uri> + Send + 'static,
    C::Response: hyper::rt::Read + hyper::rt::Write + Send + Unpin,
    C::Future: Send,
    tonic::codegen::StdError: From<C::Error> + Send,
{
    if tokio::runtime::Handle::try_current().is_err() {
        anyhow::bail!(
            "connect_lazy_with_connector for '{}' must be called within a Tokio runtime context",
            cfg.service_name
        );
    }
    let endpoint = build_endpoint(uri.into(), cfg)?;
    Ok(endpoint.connect_with_connector_lazy(connector))
}

/// One eager connection attempt through `connector`, with the endpoint
/// settings of `cfg`. See [`connect_lazy_with_connector`].
///
/// # Errors
/// An invalid `uri`, or the connection (including the TLS handshake) fails.
pub async fn connect_with_connector<C>(
    uri: impl Into<String>,
    cfg: &GrpcClientConfig,
    connector: C,
) -> anyhow::Result<Channel>
where
    C: tower::Service<http::Uri> + Send + 'static,
    C::Response: hyper::rt::Read + hyper::rt::Write + Send + Unpin,
    C::Future: Send,
    tonic::codegen::StdError: From<C::Error> + Send,
{
    let endpoint = build_endpoint(uri.into(), cfg)?;
    Ok(endpoint.connect_with_connector(connector).await?)
}

/// Simple connection helper without custom configuration.
///
/// Uses default configuration with the provided service name.
/// This only sets up the transport connection; retries and backoff
/// for RPC calls should be handled using [`crate::rpc_retry::call_with_retry`].
///
/// # Errors
/// Returns an error if the connection cannot be established.
pub async fn connect<TClient>(
    uri: impl Into<String>,
    service_name: &'static str,
) -> anyhow::Result<TClient>
where
    TClient: From<Channel>,
{
    let cfg = GrpcClientConfig::new(service_name);
    connect_with_stack(uri, &cfg).await
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    /// The connector-less paths refuse `https` before any connection; plain
    /// `http` still builds.
    #[tokio::test]
    async fn https_without_a_tls_connector_is_refused() {
        let cfg = GrpcClientConfig::new("test").with_max_retries(3);
        for uri in ["https://127.0.0.1:1", " HTTPS://svc:50051"] {
            assert!(refuse_https_without_tls(uri).is_err(), "{uri}");
            let lazy = connect_lazy::<Channel>(uri, &cfg).unwrap_err().to_string();
            assert!(lazy.contains("no TLS connector"), "{lazy}");
            let eager = connect_with_stack::<Channel>(uri, &cfg).await.unwrap_err();
            assert!(eager.to_string().contains("no TLS connector"), "{eager}");
            let started = std::time::Instant::now();
            let retried = connect_with_retry::<Channel>(uri, &cfg).await.unwrap_err();
            assert!(
                format!("{retried:#}").contains("no TLS connector"),
                "{retried:#}"
            );
            assert!(started.elapsed() < Duration::from_millis(50), "not retried");
        }
        let uri = "https://user:s3cret@svc:50051/s3cret?token=s3cret";
        for err in [
            refuse_https_without_tls(uri).unwrap_err(),
            connect_lazy::<Channel>(uri, &cfg).unwrap_err(),
            connect_with_stack::<Channel>(uri, &cfg).await.unwrap_err(),
            connect_with_retry::<Channel>(uri, &cfg).await.unwrap_err(),
        ] {
            let err = format!("{err:#}");
            assert!(err.contains("`https://svc:50051` is https"), "{err}");
            assert!(!err.contains("s3cret"), "{err}");
        }
        assert!(refuse_https_without_tls("http://127.0.0.1:1").is_ok());
        assert!(refuse_https_without_tls("unix:///run/hub.sock").is_ok());
        assert!(connect_lazy::<Channel>("http://127.0.0.1:1", &cfg).is_ok());
    }

    #[test]
    fn test_default_config() {
        let cfg = GrpcClientConfig::default();
        assert_eq!(cfg.connect_timeout, Duration::from_secs(10));
        assert_eq!(cfg.rpc_timeout, Duration::from_secs(30));
        assert_eq!(cfg.max_retries, 3);
        assert!(cfg.enable_metrics);
        assert!(cfg.enable_tracing);
    }

    #[test]
    fn test_config_builder() {
        let cfg = GrpcClientConfig::new("test_service")
            .with_connect_timeout(Duration::from_secs(5))
            .with_rpc_timeout(Duration::from_secs(15))
            .with_max_retries(5)
            .without_metrics()
            .without_tracing();

        assert_eq!(cfg.service_name, "test_service");
        assert_eq!(cfg.connect_timeout, Duration::from_secs(5));
        assert_eq!(cfg.rpc_timeout, Duration::from_secs(15));
        assert_eq!(cfg.max_retries, 5);
        assert!(!cfg.enable_metrics);
        assert!(!cfg.enable_tracing);
    }

    #[test]
    fn test_build_endpoint_succeeds() {
        let cfg = GrpcClientConfig::default();
        let result = build_endpoint("http://localhost:50051".to_owned(), &cfg);
        assert!(
            result.is_ok(),
            "build_endpoint should succeed with valid URI"
        );
    }

    #[test]
    fn test_build_endpoint_empty_uri() {
        let cfg = GrpcClientConfig::default();
        let result = build_endpoint(String::new(), &cfg);
        assert!(result.is_err(), "build_endpoint should fail with empty URI");
    }

    #[tokio::test]
    async fn test_connect_lazy_does_not_connect_eagerly() {
        // A lazy channel must succeed even against an address nothing is
        // listening on: no eager TCP connect happens, so an unreachable peer
        // cannot fail bootstrap (`cpt-cf-adr-eventual-readiness`). The connect
        // is deferred to the first RPC. (`connect_lazy` still needs a Tokio
        // runtime context for the hyper reactor, which OoP bootstrap always
        // has.)
        let cfg = GrpcClientConfig::default();
        let result: anyhow::Result<Channel> = connect_lazy("http://127.0.0.1:1", &cfg);
        assert!(
            result.is_ok(),
            "connect_lazy must return Ok for an unreachable peer (no eager connect)"
        );
    }

    #[test]
    fn test_connect_lazy_outside_runtime_errors() {
        // A plain `#[test]` has no runtime active, so the guard returns `Err`
        // instead of panicking on the hyper reactor init.
        let cfg = GrpcClientConfig::default();
        let result: anyhow::Result<Channel> = connect_lazy("http://127.0.0.1:1", &cfg);
        assert!(
            result.is_err(),
            "connect_lazy must return Err when called outside a Tokio runtime"
        );
    }

    #[tokio::test]
    async fn test_connect_lazy_rpc_to_unreachable_peer_errors() {
        use tower::ServiceExt as _;

        // A lazy channel builds fine, but the first RPC against an unreachable
        // peer must error rather than hang. Short connect timeout keeps it
        // fast; the outer timeout proves non-hang.
        let cfg = GrpcClientConfig::default().with_connect_timeout(Duration::from_millis(200));
        let channel: Channel = connect_lazy("http://127.0.0.1:1", &cfg).expect("lazy build ok");

        let req = http::Request::builder()
            .method(http::Method::POST)
            .uri("http://127.0.0.1:1/test.Service/Method")
            .header("content-type", "application/grpc")
            .body(tonic::body::Body::empty())
            .expect("request builds");

        let outcome = tokio::time::timeout(Duration::from_secs(5), channel.oneshot(req)).await;
        assert!(
            outcome.is_ok(),
            "RPC through a lazy channel must not hang against an unreachable peer"
        );
        assert!(
            outcome.unwrap().is_err(),
            "RPC to an unreachable peer must surface a transport error"
        );
    }

    #[tokio::test]
    async fn test_connect_lazy_rejects_malformed_uri() {
        // The only failure mode of a lazy connect is a malformed endpoint,
        // which is a static config error worth failing fast on.
        let cfg = GrpcClientConfig::default();
        let result: anyhow::Result<Channel> = connect_lazy(String::new(), &cfg);
        assert!(
            result.is_err(),
            "connect_lazy should fail fast on a malformed URI"
        );
    }
}
