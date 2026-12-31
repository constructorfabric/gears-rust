//! Client, retry, and credential configuration consumed by generated clients.
//!
//! [`ClientConfig`] is shared by both the generated REST client and the
//! generated gRPC client; [`InternalTokenProvider`] is the runtime source of the
//! platform-plane credential those clients attach on `PlatformSecurityContext`
//! methods.

use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use secrecy::SecretString;

/// Outcome of resolving the process's platform-plane credential on one outbound
/// call.
///
/// Three-state (rather than `Option<SecretString>`) so an attach site can tell
/// an intentionally unauthenticated deployment (Profile 1) apart from a broken
/// credential source — e.g. the projected token file is transiently empty.
/// Attach helpers stay silent on [`Self::NotConfigured`] and `warn!` on
/// [`Self::Unavailable`], never emitting the token.
#[derive(Debug)]
pub enum CredentialState {
    /// No credential configured (Profile 1 / `InternalCredential::None`). Attach
    /// nothing, silently — a legitimate deployment.
    NotConfigured,
    /// A credential is configured and currently available; attach it.
    Available(SecretString),
    /// Configured but currently unavailable (empty token file, or the background
    /// refresh has not run yet). Attach nothing but **warn** — a broken source,
    /// not an intentional opt-out. Carries the reason (never the token).
    Unavailable(Cow<'static, str>),
}

/// Source of the process's **platform-plane** internal credential.
///
/// Generated clients attach it — as the `X-ToolKit-Internal-Token` header /
/// metadata, **never** `Authorization` — on methods whose plane marker is
/// `PlatformSecurityContext` (`cpt-cf-adr-two-plane-auth`). The credential comes
/// from the runtime (the bootstrap-selected `InternalCredential`), never the
/// contract argument.
///
/// Invoked on every call so a rotating credential (e.g. a projected Kubernetes
/// `ServiceAccount` token) is always attached in its current form; it returns a
/// [`CredentialState`] to distinguish not-configured (silent) from unavailable
/// (warn). Because it runs per-request on an async path, the closure **must not
/// block, do I/O, or take a contended lock** (see [`InternalTokenProvider::new`]).
#[derive(Clone)]
pub struct InternalTokenProvider(Arc<dyn Fn() -> CredentialState + Send + Sync>);

impl InternalTokenProvider {
    /// Build a provider whose credential is resolved by `provider` on each call
    /// (supports rotation).
    ///
    /// The closure **must not block, do I/O, or take a contended lock** — it is
    /// called on every outbound platform-plane request from an async path. See
    /// [`InternalTokenProvider`] and use `ServiceAccountTokenReader::token_provider`
    /// as the reference pattern for a rotating credential.
    #[must_use]
    pub fn new(provider: impl Fn() -> CredentialState + Send + Sync + 'static) -> Self {
        Self(Arc::new(provider))
    }

    /// Build a provider that always yields the given static `token`.
    ///
    /// Suitable for a non-rotating credential (e.g. a shared secret); prefer
    /// [`InternalTokenProvider::new`] for rotating tokens.
    #[must_use]
    pub fn from_token(token: SecretString) -> Self {
        Self::new(move || CredentialState::Available(token.clone()))
    }

    /// Resolve the current credential state.
    #[must_use]
    pub fn current(&self) -> CredentialState {
        (self.0)()
    }

    /// Resolve the token to attach on an outbound platform-plane call, applying
    /// the shared attach policy so the REST and gRPC helpers behave identically:
    /// `None`/[`NotConfigured`](CredentialState::NotConfigured) → `None` (silent),
    /// [`Available`](CredentialState::Available) → `Some`, and
    /// [`Unavailable`](CredentialState::Unavailable) → `None` plus a `warn!`
    /// naming the plane and `rpc` (never the token).
    #[must_use]
    pub fn resolve_for_attach(provider: Option<&Self>, rpc: &str) -> Option<SecretString> {
        match provider.map(Self::current) {
            None | Some(CredentialState::NotConfigured) => None,
            Some(CredentialState::Available(token)) => Some(token),
            Some(CredentialState::Unavailable(reason)) => {
                tracing::warn!(
                    plane = "platform",
                    rpc,
                    reason = %reason,
                    "platform-plane credential configured but currently unavailable; \
                     sending request without the internal token",
                );
                None
            }
        }
    }
}

impl std::fmt::Debug for InternalTokenProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never render the credential (or even hint at its presence beyond the
        // opaque marker) so it cannot leak through a `{:?}` sink.
        f.write_str("InternalTokenProvider(<fn>)")
    }
}

/// [`ClientConfig::timeout`] when nothing sets it.
pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Base configuration for a generated REST client.
///
/// `#[non_exhaustive]`: construct via [`ClientConfig::new`] and the `with_*`
/// chain rather than a struct literal, so future transport knobs can be added
/// without a breaking change.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ClientConfig {
    /// Base URL prefix (e.g., `https://billing.internal`).
    /// Combined with the base path declared in the projection trait.
    pub base_url: String,
    /// Deadline applied to a **single** unary attempt — NOT to the whole logical
    /// call. A `#[retryable]` method may make up to `retry.max_attempts` attempts,
    /// so the worst-case wall-clock for a logical call is bounded by
    /// `max_attempts × (timeout + retry.max_delay)` (the per-retry backoff is
    /// itself clamped to [`RetryConfig::max_delay`], including a server-advised
    /// `Retry-After`). A directory-resolving client adds one endpoint lookup of
    /// at most `timeout` before the first attempt. There is deliberately no
    /// separate whole-call budget field.
    pub timeout: Duration,
    /// Per-**item** idle deadline for streams of any framing: the maximum gap
    /// between two received wire chunks before the stream is treated as timed
    /// out. A long-lived stream is NOT bounded by [`timeout`](Self::timeout)
    /// (which would kill a healthy slow stream); it is bounded by this larger
    /// idle deadline instead. Defaults to 60s (> the unary default).
    ///
    /// This is *idle*, not *quiet*: any wire chunk resets it, including ones
    /// that dispatch no item (an SSE keepalive comment, a multipart part header
    /// block arriving on its own).
    ///
    /// REST only for now: the generated gRPC client does not apply it.
    pub stream_idle_timeout: Duration,
    /// Retry policy applied to methods marked `#[retryable]`.
    pub retry: RetryConfig,
    /// Reconnect policy for streams of any framing. By default
    /// `max_attempts: 0` — stream failures bubble up unchanged. Set explicitly
    /// to opt into transparent re-open on a transient failure.
    ///
    /// REST only for now: a generated gRPC client never reconnects a stream,
    /// and wiring warns when this is set for one.
    ///
    /// Two limits are deliberate rather than accidental:
    ///
    /// - **It applies only to a method whose open is immediate**
    ///   (`#[streaming] fn`). A fallible open (`#[streaming] async fn`) carries
    ///   domain semantics the client must not blindly repeat — a re-open can
    ///   collide with an exclusion lease the first open acquired, and its
    ///   failure would land as a stream item, past the caller's open-time error
    ///   handling. Generated code therefore passes
    ///   [`ReconnectConfig::disabled`] for a fallible open regardless of this
    ///   value.
    /// - **Resume via `Last-Event-ID` is SSE-only.** A reconnected
    ///   `multipart/mixed` stream re-issues the original request with no resume
    ///   token, because the framing has none. The transport still reopens it,
    ///   but that is a blind restart, not a resume: the server replays the body
    ///   from its first part, so any items already delivered before the failure
    ///   are **delivered again** (at-least-once, with no marker for the
    ///   restart). Enable reconnect for a multipart stream only where the
    ///   consumer tolerates duplicates; one needing exactly-once must instead
    ///   leave reconnect disabled and run its own reopen loop with
    ///   application-level dedup.
    pub stream_reconnect: ReconnectConfig,
    /// When `true`, the generated client refuses plaintext `http://` and
    /// requires TLS (`toolkit_http::TransportSecurity::TlsOnly`) for every
    /// request — including the bearer-carrying `Authorization` header, which
    /// otherwise would ride whatever scheme `base_url` uses. Defaults to
    /// `false`, preserving the platform's existing in-mesh service-to-service
    /// convention where plaintext HTTP inside a secured network boundary is an
    /// accepted, deliberate choice (see
    /// [`build_default_http_client`](crate::runtime::client::build_default_http_client)).
    /// In a build where `toolkit-http/fips` is enabled the default is `true`
    /// (it follows `toolkit_http::TransportSecurity::default()`); there an
    /// explicit `false` is the opt-in to plaintext and a warning is logged
    /// when the client is built (by `toolkit-http` for REST, by the generated
    /// `connect` for gRPC).
    /// Set this when a resolved endpoint may cross an untrusted network. Read by
    /// both the REST and gRPC transports.
    pub require_tls: bool,
    // Why `require_tls` has its value: a client with a stricter default cannot
    // infer an explicit opt-out from the effective bool.
    tls_policy: TlsPolicy,
    /// Maximum *idle* keep-alive connections retained **per upstream host**
    /// (active in-flight requests are not capped). Defaults to 128; raise via
    /// [`ClientTuning`](crate::wiring::ClientTuning) for higher concurrency.
    /// **REST transport only.**
    ///
    /// Keep it at or above the expected per-upstream concurrency: below that,
    /// hyper closes excess connections as they idle and reopens them per
    /// request, producing a `connect(2)` storm that dominates CPU. The 128
    /// default clears the ~100-concurrent gear-to-gear traffic that motivated it
    /// (the old `toolkit-http` default of 32 did not).
    pub pool_max_idle_per_host: usize,
    /// How long an idle keep-alive connection is retained before it is closed —
    /// the companion of [`pool_max_idle_per_host`](Self::pool_max_idle_per_host)
    /// (which bounds *how many*). Keep it above the gap between bursts to an
    /// upstream so connections stay warm. Defaults to 90s. **REST transport only.**
    ///
    /// `None` does **not** mean "kept indefinitely": it leaves the hyper-util
    /// setter unset, so hyper-util's own default (~90s) applies. The default is
    /// an explicit `Some(90s)` for that reason.
    pub pool_idle_timeout: Option<Duration>,
    /// Maximum in-flight requests through this client at once (across all
    /// upstream hosts). `None` disables the limiter; `Some(n)` caps at `n`, with
    /// `Some(0)` clamped to 1 by the transport so the client can't wedge
    /// shedding everything. Defaults to `Some(128)`, aligned with
    /// [`pool_max_idle_per_host`](Self::pool_max_idle_per_host) so the idle pool
    /// is fully reusable before load is shed. **REST transport only.**
    ///
    /// The cap bounds requests *waiting on response headers* — the tower permit
    /// is released once headers arrive, so a long-lived SSE/multipart body holds
    /// no slot while it streams; size it against in-flight requests, not open
    /// streams. A shed request surfaces as
    /// [`TransportError::Overloaded`](crate::runtime::transport_error::TransportError::Overloaded),
    /// which is **not** transient, so a saturated client fails fast rather than
    /// retrying into its own overload.
    pub max_concurrent_requests: Option<usize>,
    /// Source of the platform-plane internal credential attached to methods
    /// whose plane marker is `PlatformSecurityContext` (carried as
    /// `X-ToolKit-Internal-Token`). `None` (the default) attaches nothing —
    /// legitimate for Profile 1 / in-process (`InternalCredential::None`);
    /// the requirement is enforced server-side. The bootstrap layer populates
    /// this from the process's selected `InternalCredential`. Tenant-plane
    /// methods (`SecurityContext`) never consult it; they forward the caller's
    /// bearer token from the argument.
    pub internal_token_provider: Option<InternalTokenProvider>,

    /// Circuit breaker guarding every attempt this client sends. `None` (the
    /// default for [`ClientConfig::new`]) sends every attempt. The wiring
    /// paths attach one per endpoint from `ClientTuning::circuit_breaker`; see
    /// [`crate::runtime::breaker`].
    pub circuit_breaker: Option<Arc<toolkit_resilience::circuit_breaker::CircuitBreaker>>,

    /// Runs after an attempt the breaker classified as a backend failure.
    pub on_endpoint_failure: Option<crate::runtime::breaker::EndpointFailureHook>,

    /// TLS bundle (ADR-0013): its `ca` replaces the default roots and its
    /// certificate is presented when the server asks for one; each new
    /// connection uses the bundle's current material. `None` keeps
    /// `toolkit-http`'s defaults (`WebPKI` roots, no client certificate). REST
    /// and gRPC (`https` endpoints) alike.
    pub tls_bundle: Option<Arc<toolkit_security::tls::TlsBundle>>,

    /// With [`require_tls`](Self::require_tls), still allow plaintext to a
    /// local endpoint: a loopback IP literal or a UDS, never a
    /// host name (`localhost` included). Set under
    /// `tls.between_processes: native` (ADR-0013 "Exemptions") only while
    /// `require_tls` is unset and the build default does not require TLS. An
    /// explicit `require_tls: true`, the FIPS-build default or the client's own
    /// default ([`Self::with_tls_required_by_default`]) refuses every plaintext
    /// endpoint, loopback included, in every mode.
    pub allow_local_plaintext: bool,

    /// Dial only a local endpoint (a loopback IP literal or a UDS);
    /// any other endpoint is refused. A host rule on top of
    /// [`Self::require_tls`]: plaintext stays refused when that is set. Set
    /// under the secure profile with `tls.between_processes: none` (ADR-0013
    /// "Secure installation profile").
    pub local_only: bool,

    /// A TLS setting that could not be resolved (an undefined bundle name).
    /// Building the client fails with it instead of running without the
    /// bundle.
    tls_error: Option<String>,
}

/// What the caller and the client itself decided about plaintext.
#[derive(Clone, Copy, Debug, Default)]
struct TlsPolicy {
    /// The caller explicitly opted into plaintext (`require_tls: false`).
    plaintext_opt_in: bool,
    /// The client requires TLS on its own, whatever the build and the mode.
    required_by_client: bool,
}

impl ClientConfig {
    /// Create a new config with sensible defaults.
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            timeout: DEFAULT_TIMEOUT,
            stream_idle_timeout: Duration::from_mins(1),
            retry: RetryConfig::default(),
            stream_reconnect: ReconnectConfig::default(),
            require_tls: default_require_tls(),
            tls_policy: TlsPolicy::default(),
            // `build_default_http_client` always sets these on the builder, so
            // toolkit-http's own defaults (32/90s/100) never apply here.
            pool_max_idle_per_host: 128,
            pool_idle_timeout: Some(Duration::from_secs(90)),
            max_concurrent_requests: Some(128),
            internal_token_provider: None,
            circuit_breaker: None,
            on_endpoint_failure: None,
            tls_bundle: None,
            allow_local_plaintext: false,
            local_only: false,
            tls_error: None,
        }
    }

    /// Use `bundle` for TLS. See [`Self::tls_bundle`].
    #[must_use]
    pub fn with_tls_bundle(
        mut self,
        bundle: impl Into<Option<Arc<toolkit_security::tls::TlsBundle>>>,
    ) -> Self {
        self.tls_bundle = bundle.into();
        self
    }

    /// Allow plaintext to local endpoints although TLS is required. See
    /// [`Self::allow_local_plaintext`]. A client that requires TLS on its own
    /// ([`Self::with_tls_required_by_default`]) does not get this exemption.
    #[must_use]
    pub fn with_local_plaintext(mut self, allow: bool) -> Self {
        self.allow_local_plaintext = allow;
        self.keep_client_tls_default()
    }

    /// Allow only local endpoints. See [`Self::local_only`].
    #[must_use]
    pub fn with_local_only(mut self, local_only: bool) -> Self {
        self.local_only = local_only;
        self
    }

    /// Make building this client fail with `error`: a TLS setting could not
    /// be resolved, and running without it would silently drop the trust or
    /// the identity it asked for.
    #[must_use]
    pub(crate) fn with_tls_error(mut self, error: String) -> Self {
        self.tls_error = Some(error);
        self
    }

    /// The unresolved TLS setting, if any. Transports refuse to build with it.
    #[must_use]
    pub fn tls_error(&self) -> Option<&str> {
        self.tls_error.as_deref()
    }

    /// Override the per-call (unary) timeout.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Override the per-item stream idle deadline (max gap between wire
    /// chunks). See [`Self::stream_idle_timeout`].
    #[must_use]
    pub fn with_stream_idle_timeout(mut self, idle: Duration) -> Self {
        self.stream_idle_timeout = idle;
        self
    }

    /// Override the retry policy.
    #[must_use]
    pub fn with_retry(mut self, retry: RetryConfig) -> Self {
        self.retry = retry;
        self
    }

    /// Override the stream reconnect policy. Use
    /// [`ReconnectConfig::disabled()`] to disable (the default) or
    /// [`ReconnectConfig::enabled()`] to opt in. See
    /// [`Self::stream_reconnect`] for what it does and does not govern.
    #[must_use]
    pub fn with_stream_reconnect(mut self, stream_reconnect: ReconnectConfig) -> Self {
        self.stream_reconnect = stream_reconnect;
        self
    }

    /// Require TLS (reject plaintext `http://`) for this client. See
    /// [`Self::require_tls`].
    #[must_use]
    pub fn with_require_tls(mut self, require_tls: bool) -> Self {
        self.require_tls = require_tls;
        self.tls_policy.plaintext_opt_in = !require_tls;
        self.keep_client_tls_default()
    }

    /// Set [`Self::require_tls`] to `effective`, the value a client tuning
    /// resolved from its `explicit` key, the TLS mode and the build default.
    /// Only an explicit `false` that stands counts as the plaintext opt-out
    /// that [`Self::with_tls_required_by_default`] keeps; an unset key does not,
    /// and neither does one inherited from `clients.defaults`, which the tuning
    /// passes as `None`.
    #[must_use]
    pub(crate) fn with_resolved_require_tls(
        mut self,
        effective: bool,
        explicit: Option<bool>,
    ) -> Self {
        self.require_tls = effective;
        self.tls_policy.plaintext_opt_in = !effective && explicit == Some(false);
        self.keep_client_tls_default()
    }

    /// Require TLS for this client unless the caller explicitly opted into
    /// HTTP with `with_require_tls(false)` or the equivalent wiring setting.
    /// Assigning the public `require_tls` field alone cannot express that opt-out.
    ///
    /// Without that opt-out the requirement holds for every endpoint: it also
    /// drops the local exemption of `native`
    /// ([`Self::allow_local_plaintext`]; ADR-0013 "Exemptions"). The order of
    /// this call and the other setters does not matter.
    #[must_use]
    pub fn with_tls_required_by_default(mut self) -> Self {
        self.tls_policy.required_by_client = true;
        self.keep_client_tls_default()
    }

    /// Re-apply [`Self::with_tls_required_by_default`] after a setter changed
    /// one of the values it governs.
    fn keep_client_tls_default(mut self) -> Self {
        if self.tls_policy.required_by_client && !self.tls_policy.plaintext_opt_in {
            self.require_tls = true;
            self.allow_local_plaintext = false;
        }
        self
    }

    /// Error message when [`Self::require_tls`] is set but `base_url` is not
    /// `https://`. Transports call this when the client is constructed, so a
    /// plaintext endpoint fails once there instead of on every call. It shows
    /// the endpoint redacted ([`toolkit_security::tls::redact_endpoint`]).
    #[must_use]
    pub(crate) fn tls_scheme_violation(&self) -> Option<String> {
        self.tls_scheme_violation_reason().map(|reason| {
            let shown = toolkit_security::tls::redact_endpoint(&self.base_url);
            format!("{reason}: {shown}")
        })
    }

    /// [`Self::tls_scheme_violation`] without the endpoint.
    #[must_use]
    pub(crate) fn tls_scheme_violation_reason(&self) -> Option<String> {
        if self.local_only && !toolkit_security::tls::is_local_endpoint(&self.base_url) {
            return Some(
                "the secure profile (tls.secure_profile) with tls.between_processes none allows \
                 only an inter-process endpoint at a loopback IP literal or a UDS \
                 (a host name, localhost included, gets no exemption)"
                    .to_owned(),
            );
        }
        if !self.require_tls || is_https(&self.base_url) {
            return None;
        }
        if self.allow_local_plaintext {
            if toolkit_security::tls::is_local_endpoint(&self.base_url) {
                return None;
            }
            return Some(
                "tls.between_processes is native: an inter-process endpoint must be https, \
                 or plaintext to a loopback IP literal or a UDS (a host name, \
                 localhost included, gets no exemption)"
                    .to_owned(),
            );
        }
        let why = if self.tls_policy.required_by_client && !self.tls_policy.plaintext_opt_in {
            "this client requires TLS by default for every endpoint, loopback included \
             (only `require_tls: false` in the client's own entry, not in `clients.defaults`, \
             allows plaintext, and `tls.between_processes: native` refuses that setting)"
        } else if default_require_tls() {
            "require_tls is on (the default in FIPS builds); set `require_tls: false` \
             to opt in to plaintext"
        } else {
            "require_tls is set"
        };
        Some(format!("{why}, but the endpoint scheme is not https"))
    }

    /// Check `base_url` against [`Self::require_tls`], for a transport that
    /// does not go through `toolkit-http` (the generated gRPC `connect`).
    ///
    /// In a FIPS build, a plaintext endpoint allowed by `require_tls: false`
    /// passes, and the first one in the process is logged as a warning.
    ///
    /// # Errors
    /// TLS is required and the endpoint is not `https://`; the message says why.
    pub fn check_tls_scheme(&self) -> Result<(), String> {
        if let Some(reason) = self.tls_scheme_violation() {
            return Err(reason);
        }
        if default_require_tls() && !self.require_tls && !is_https(&self.base_url) {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                tracing::warn!(
                    target: "toolkit_http::security",
                    endpoint = %toolkit_security::tls::redact_endpoint(&self.base_url),
                    "plaintext endpoint used in a FIPS build (require_tls: false): \
                     requests to it are not encrypted (logged once per process)"
                );
            });
        }
        Ok(())
    }

    /// Override the max idle keep-alive connections per upstream host. See
    /// [`Self::pool_max_idle_per_host`].
    #[must_use]
    pub fn with_pool_max_idle_per_host(mut self, max: usize) -> Self {
        self.pool_max_idle_per_host = max;
        self
    }

    /// Override how long idle keep-alive connections are retained (`None` uses
    /// hyper-util's default). See [`Self::pool_idle_timeout`].
    #[must_use]
    pub fn with_pool_idle_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.pool_idle_timeout = timeout;
        self
    }

    /// Override the max concurrent in-flight requests (`None` disables the
    /// limiter). See [`Self::max_concurrent_requests`].
    #[must_use]
    pub fn with_max_concurrent_requests(mut self, max: Option<usize>) -> Self {
        self.max_concurrent_requests = max;
        self
    }

    /// Guard this client's attempts with `breaker`. See [`Self::circuit_breaker`].
    #[must_use]
    pub fn with_circuit_breaker(
        mut self,
        breaker: impl Into<Option<Arc<toolkit_resilience::circuit_breaker::CircuitBreaker>>>,
    ) -> Self {
        self.circuit_breaker = breaker.into();
        self
    }

    /// Run `hook` after each attempt the breaker classified as a backend
    /// failure. See [`Self::on_endpoint_failure`].
    #[must_use]
    pub fn with_on_endpoint_failure(
        mut self,
        hook: impl Into<Option<crate::runtime::breaker::EndpointFailureHook>>,
    ) -> Self {
        self.on_endpoint_failure = hook.into();
        self
    }

    /// Set (or clear) the platform-plane internal-credential provider. See
    /// [`Self::internal_token_provider`]. Accepts either an
    /// [`InternalTokenProvider`] or an `Option<InternalTokenProvider>`, so the
    /// bootstrap layer can pass through whatever the process selected without a
    /// branch.
    #[must_use]
    pub fn with_internal_token_provider(
        mut self,
        provider: impl Into<Option<InternalTokenProvider>>,
    ) -> Self {
        self.internal_token_provider = provider.into();
        self
    }
}

/// Bounded exponential-backoff retry policy with full jitter.
#[derive(Debug, Clone)]
pub struct RetryConfig {
    /// Maximum number of attempts (must be at least 1).
    pub max_attempts: u32,
    /// Base delay before the first retry.
    pub base_delay: Duration,
    /// Hard cap on the delay between retries.
    pub max_delay: Duration,
    /// Multiplier applied between consecutive retries.
    pub multiplier: f64,
}

impl RetryConfig {
    /// Disable retries entirely (single attempt).
    #[must_use]
    pub const fn off() -> Self {
        Self {
            max_attempts: 1,
            base_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
            multiplier: 1.0,
        }
    }
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_secs(2),
            multiplier: 2.0,
        }
    }
}

/// SSE reconnect policy. The streaming client tracks the latest `id:`
/// field seen on the wire and, on transient stream failures, re-issues
/// the request with a `Last-Event-ID: <stored>` header so the server can
/// resume the event sequence (per HTML5 `EventSource` spec).
///
/// Default is **opt-in disabled** (`max_attempts: 0`) so existing SDKs see
/// no behaviour change.
#[derive(Debug, Clone)]
pub struct ReconnectConfig {
    /// Maximum number of *consecutive* reconnect attempts with no healthy
    /// connection in between (the burst budget). `0` (default) disables
    /// reconnect entirely — stream errors bubble up. The budget is reset by a
    /// connection that both delivers an item and stays up at least
    /// [`min_healthy_uptime`](Self::min_healthy_uptime).
    pub max_attempts: u32,
    /// Initial delay before the first reconnect attempt.
    pub base_delay: Duration,
    /// Hard cap on delay between reconnect attempts.
    pub max_delay: Duration,
    /// Minimum time a connection must stay up — *in addition to* delivering at
    /// least one item — before its end resets the burst budget. Delivering a
    /// single item is too weak a health signal on its own: a peer that emits
    /// one item and immediately drops would reset the budget on every cycle and
    /// reopen forever, re-sending the auth token each time (#4740). A connection
    /// shorter than this counts against `max_attempts` like any other failed
    /// attempt.
    pub min_healthy_uptime: Duration,
    /// Absolute lifetime ceiling on reopens, independent of budget resets. It
    /// bounds the pathological peer that stays up *just past*
    /// `min_healthy_uptime`, delivers an item, and drops on a loop — which would
    /// otherwise reset the burst budget indefinitely. Set high enough that a
    /// genuinely healthy long-lived subscription (which reconnects rarely) never
    /// approaches it; `0` refuses reopen outright.
    pub max_total_reopens: u32,
}

impl Default for ReconnectConfig {
    fn default() -> Self {
        Self {
            max_attempts: 0,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(10),
            min_healthy_uptime: Duration::from_secs(5),
            max_total_reopens: 10_000,
        }
    }
}

impl ReconnectConfig {
    /// Build a reconnect policy with up to `max_attempts` retries and the
    /// supplied initial delay (capped by `max_delay`, default 10s).
    #[must_use]
    pub fn enabled(max_attempts: u32, base_delay: Duration) -> Self {
        Self {
            max_attempts,
            base_delay,
            ..Self::default()
        }
    }

    /// A policy that never reconnects: the stream's first transport failure
    /// ends it.
    ///
    /// The counterpart to [`ReconnectConfig::enabled`]. [`Default`] already
    /// yields `max_attempts: 0`, so this is behaviourally the same value — it
    /// exists so a call site that *must* not reconnect reads as a deliberate
    /// choice rather than an accepted default.
    ///
    /// Generated clients pass this for a method whose open is fallible
    /// (`#[streaming] async fn`). Such an open carries domain semantics the
    /// client must not blindly repeat: any exclusion lease it acquired is owned
    /// by the returned stream's lifetime, resume may be specified through the
    /// contract's own cursor rather than `Last-Event-ID`, and a reconnect-time
    /// failure would arrive as a stream *item* — past the caller's open-time
    /// error handling, which is the whole reason the fallible shape exists.
    #[must_use]
    pub const fn disabled() -> Self {
        // Every field is named explicitly (rather than `..Self::default()`) so a
        // future field with an *enabling* default can't silently leak into a
        // constructor documented as never reconnecting — matching
        // [`RetryConfig::off`]. These are the same values as [`Default`].
        Self {
            max_attempts: 0,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(10),
            min_healthy_uptime: Duration::from_secs(5),
            max_total_reopens: 10_000,
        }
    }

    /// Override the maximum delay between reconnect attempts.
    #[must_use]
    pub fn with_max_delay(mut self, max_delay: Duration) -> Self {
        self.max_delay = max_delay;
        self
    }

    /// Override the minimum healthy connection uptime that resets the burst
    /// budget. See [`min_healthy_uptime`](Self::min_healthy_uptime).
    #[must_use]
    pub fn with_min_healthy_uptime(mut self, min_healthy_uptime: Duration) -> Self {
        self.min_healthy_uptime = min_healthy_uptime;
        self
    }

    /// Override the absolute lifetime cap on reopens. See
    /// [`max_total_reopens`](Self::max_total_reopens).
    #[must_use]
    pub fn with_max_total_reopens(mut self, max_total_reopens: u32) -> Self {
        self.max_total_reopens = max_total_reopens;
        self
    }
}

/// `true` when `toolkit-http` defaults to `TlsOnly`, i.e. under its `fips`
/// feature. Read from `toolkit-http` rather than a feature of this crate so it
/// follows Cargo feature unification.
pub(crate) fn default_require_tls() -> bool {
    toolkit_http::TransportSecurity::default() == toolkit_http::TransportSecurity::TlsOnly
}

/// `url` has an `https` scheme (case-insensitive, leading whitespace ignored).
pub(crate) fn is_https(url: &str) -> bool {
    url.trim_start()
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    /// Run with `--features fips` in `make test-fips`. The default follows
    /// `toolkit-http`'s transport default, which feature unification can turn
    /// to `TlsOnly` without this crate's `fips` feature; this crate's `fips`
    /// always turns it on.
    #[test]
    fn require_tls_defaults_to_true_only_in_fips_builds() {
        let require_tls = ClientConfig::new("http://svc").require_tls;
        assert_eq!(
            require_tls,
            toolkit_http::TransportSecurity::default() == toolkit_http::TransportSecurity::TlsOnly
        );
        if cfg!(feature = "fips") {
            assert!(
                require_tls,
                "require_tls must default to true in a FIPS build"
            );
        }
    }

    #[test]
    fn stricter_tls_default_preserves_an_explicit_opt_out() {
        let config = ClientConfig::new("http://svc");
        assert!(config.clone().with_tls_required_by_default().require_tls);
        let allowed = config
            .with_require_tls(false)
            .with_tls_required_by_default();
        assert!(!allowed.require_tls);
        assert!(
            allowed
                .with_require_tls(true)
                .with_tls_required_by_default()
                .require_tls
        );
    }

    #[test]
    fn tls_scheme_violation_only_for_required_tls_over_plaintext() {
        let plain = ClientConfig::new("http://svc:8080");
        assert!(
            plain
                .clone()
                .with_require_tls(false)
                .tls_scheme_violation()
                .is_none()
        );
        let message = plain
            .with_require_tls(true)
            .tls_scheme_violation()
            .expect("require_tls over http:// must be reported");
        assert!(message.contains("http://svc:8080"), "{message}");
        if cfg!(feature = "fips") {
            assert!(message.contains("require_tls: false"), "{message}");
        }

        for url in ["https://svc", "HTTPS://svc", " https://svc"] {
            let tls = ClientConfig::new(url).with_require_tls(true);
            assert!(tls.tls_scheme_violation().is_none(), "{url}");
        }
    }

    /// The refusal names the client's own default, not a setting the operator
    /// never made; the opt-out restores the ordinary messages.
    #[test]
    fn a_client_default_is_named_as_the_reason_of_the_refusal() {
        let client = ClientConfig::new("http://127.0.0.1:8080").with_tls_required_by_default();
        let message = client.tls_scheme_violation().expect("refused");
        assert_eq!(
            message,
            "this client requires TLS by default for every endpoint, loopback included (only \
             `require_tls: false` in the client's own entry, not in `clients.defaults`, allows \
             plaintext, and `tls.between_processes: native` refuses that setting), but the endpoint scheme is not https: http://127.0.0.1:8080"
        );
        let reason = client.tls_scheme_violation_reason().expect("refused");
        assert!(!reason.contains("127.0.0.1"), "{reason}");

        let ordinary = ClientConfig::new("http://127.0.0.1:8080").with_require_tls(true);
        let message = ordinary.tls_scheme_violation().expect("refused");
        let why = if default_require_tls() {
            "require_tls is on (the default in FIPS builds)"
        } else {
            "require_tls is set"
        };
        assert!(message.starts_with(why), "{message}");
    }

    #[test]
    fn check_tls_scheme_fails_only_on_violation() {
        for (url, require_tls) in [
            ("http://svc", false),
            ("http://svc", true),
            ("https://svc", false),
            ("https://svc", true),
        ] {
            let config = ClientConfig::new(url).with_require_tls(require_tls);
            assert_eq!(
                config.check_tls_scheme().err(),
                config.tls_scheme_violation(),
                "{url} require_tls={require_tls}"
            );
        }
    }

    #[test]
    fn default_retry_has_three_attempts() {
        let r = RetryConfig::default();
        assert_eq!(r.max_attempts, 3);
        assert!(r.base_delay > Duration::ZERO);
    }

    #[test]
    fn off_yields_single_attempt() {
        let r = RetryConfig::off();
        assert_eq!(r.max_attempts, 1);
    }

    // The "never a second attempt" guarantee that `disabled()` carries is
    // pinned behaviourally by `reconnect_is_derived_from_the_open_shape_not_from_client_config`
    // (tests/rest_client_codegen.rs), which counts real server connections on
    // the fallible-open path and asserts exactly one. A unit test that merely
    // read back `disabled()`'s fields couldn't fail unless struct construction
    // itself broke, so it isn't restated here.

    #[test]
    fn client_config_chains_overrides() {
        let cfg = ClientConfig::new("https://x.example")
            .with_timeout(Duration::from_secs(5))
            .with_retry(RetryConfig::off());
        assert_eq!(cfg.base_url, "https://x.example");
        assert_eq!(cfg.timeout, Duration::from_secs(5));
        assert_eq!(cfg.retry.max_attempts, 1);
    }
}
