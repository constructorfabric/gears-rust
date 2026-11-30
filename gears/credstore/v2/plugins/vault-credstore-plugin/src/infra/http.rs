// Created: 2026-10-03 by Constructor Tech
// Updated: 2026-10-06 by Constructor Tech
//! `toolkit-http`-backed implementation of [`VaultTransport`].
//!
//! All `toolkit-http` imports of the plugin are confined to this file. It owns
//! the HTTP client (timeout, response-size limit, TLS settings, no redirects)
//! and attaches the `X-Vault-Token` header, and `X-Vault-Namespace` when
//! configured, to every outbound request. The token lives in a [`TokenStore`]
//! (never `Debug` printed or logged; the config holds it as a
//! `SecretString`). The transport hands it to a small tower layer
//! through a request extension, and the layer sets the header with the
//! sensitive flag, which `toolkit-http` itself offers only for `Authorization`.
//!
//! Retries are `toolkit-http`'s, configured from the plugin's `retry` block
//! (see [`retry_config`]), while the domain decides what may be repeated:
//! every [`VaultRequest`] says whether it is
//! [`idempotent`](VaultRequest::idempotent). `toolkit-http` decides by HTTP
//! method, which alone does not fit Vault (a version write is a `POST` and
//! must not be repeated, while `POST destroy` is idempotent), so a `POST`
//! that may be repeated carries an `Idempotency-Key` header (one random value
//! for all attempts of the call), and a `POST` without it is never repeated.
//! `429` is moved from the always-retry triggers to the idempotent ones, so
//! that it does not repeat a write either.
//!
//! `Retry-After` is honoured between attempts, but `toolkit-http` caps it at
//! the backoff ceiling (two seconds, [`MAX_RETRY_DELAY_MS`]), so a large value
//! from Vault's rate-limit quota cannot carry one call past the time bounds of
//! the plugin. The last response's `Retry-After` is also passed on: the
//! domain hands it (capped at five minutes) to the gear in the `Unavailable`
//! error. The token layer sits inside the retry layer, so every attempt
//! carries the token.
//!
//! Known limit: `toolkit-http` repeats only up to the response headers. The
//! body is read after the last attempt, so a failure while reading it (a
//! dropped connection, a timeout) is not repeated and becomes `Unavailable`.
//!
//! `http://` is allowed only for a loopback address (the configuration check
//! enforces it too); any other address is `https://`. No proxy is used: the
//! `HTTP(S)_PROXY` variables are not read.
//!
//! When Vault answers `403` the transport re-reads the token source once and,
//! if the token changed (a Vault Agent sidecar rotated the file), sends the
//! same request once more with the new token. A second `403`, or an unchanged
//! token, is returned to the caller as an ordinary response.
use std::fmt;
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::Context as _;
use async_trait::async_trait;
use http::{HeaderName, HeaderValue, Request};
use rand::RngExt;
use toolkit_http::{
    ClientAuthConfig, ExponentialBackoff, HttpClient, HttpError, RequestBuilder, RetryTrigger,
    TlsRootConfig, TransportSecurity, parse_retry_after,
};
use tower::{Layer, Service, ServiceBuilder, ServiceExt};
use tracing::warn;

use super::token::{TokenSource, TokenStore};
use crate::config::{
    MAX_RETRY_DELAY_MS, RetryConfig, VaultCredStorePluginConfig, is_loopback_address,
};
use crate::domain::transport::{
    HttpMethod, TransportError, VaultRequest, VaultResponse, VaultTransport,
};

/// The largest `Retry-After` the plugin passes on, in seconds.
const MAX_RETRY_AFTER_SECS: u64 = 300;

/// The largest response body accepted from Vault, in bytes. It equals the
/// `toolkit-http` default and is set explicitly so that a hostile or broken
/// server cannot make the plugin buffer an unbounded body.
const MAX_RESPONSE_BYTES: usize = 10 * 1024 * 1024;

/// Name of the header that makes `toolkit-http` repeat a `POST`.
const IDEMPOTENCY_KEY_HEADER: &str = "Idempotency-Key";

/// Name of the header that carries the Vault token.
const TOKEN_HEADER: HeaderName = HeaderName::from_static("x-vault-token");

/// The token as a request extension: a header value that is already marked
/// sensitive, behind a `Debug` that never shows it.
#[derive(Clone)]
struct TokenExtension(HeaderValue);

impl fmt::Debug for TokenExtension {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TokenExtension(<redacted>)")
    }
}

/// Tower layer that moves the [`TokenExtension`] of a request into its
/// `X-Vault-Token` header.
#[derive(Clone, Copy, Debug, Default)]
struct TokenHeaderLayer;

impl<S> Layer<S> for TokenHeaderLayer {
    type Service = TokenHeaderService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        TokenHeaderService { inner }
    }
}

#[derive(Clone, Debug)]
struct TokenHeaderService<S> {
    inner: S,
}

impl<S, B> Service<Request<B>> for TokenHeaderService<S>
where
    S: Service<Request<B>>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request<B>) -> Self::Future {
        if let Some(TokenExtension(token)) = req.extensions_mut().remove::<TokenExtension>() {
            req.headers_mut().insert(TOKEN_HEADER, token);
        }
        self.inner.call(req)
    }
}

/// HTTP transport to a Vault / `OpenBao` server.
pub struct HttpTransport {
    http: HttpClient,
    tokens: TokenStore,
    namespace: Option<String>,
    timeout: Duration,
}

impl HttpTransport {
    /// Builds a transport from plugin configuration.
    ///
    /// Performs no network I/O. An inline token is resolved here; a
    /// `token_file` is read on the first request. The PEM files of the `tls`
    /// section are read here.
    ///
    /// # Errors
    /// The token source is not unique, or an inline token is empty or
    /// malformed, or a `tls` file cannot be read or parsed, or the
    /// underlying HTTP client fails to build.
    pub fn from_config(cfg: &VaultCredStorePluginConfig) -> anyhow::Result<Self> {
        Self::with_body_limit(cfg, MAX_RESPONSE_BYTES)
    }

    fn with_body_limit(
        cfg: &VaultCredStorePluginConfig,
        max_body_bytes: usize,
    ) -> anyhow::Result<Self> {
        let tokens = TokenStore::new(TokenSource::from_config(cfg)?)?;
        let timeout = Duration::from_secs(cfg.timeout_secs);
        let mut builder = HttpClient::builder()
            .timeout(timeout)
            // The token and a write body (the encoded secret) must never be
            // replayed at another address, so a 3xx (a standby node's redirect
            // to the active one included) surfaces as an unexpected status.
            .no_redirects()
            // Retries by `toolkit-http`, see the module docs.
            .retry(Some(retry_config(&cfg.retry)))
            .max_body_size(max_body_bytes)
            // The plugin does not bound the number of concurrent calls, as
            // its previous client did not. The `toolkit-http` cap is off
            // because it sheds a call over the cap at once (`Overloaded`, no
            // retry), which would turn a burst into `Unavailable` even for
            // idempotent calls.
            .concurrency_limit(None)
            // The platform trust roots, as the plugin always used.
            .tls_roots(TlsRootConfig::Native)
            .with_otel()
            .with_auth_layer(|svc| {
                ServiceBuilder::new()
                    .layer(TokenHeaderLayer)
                    .service(svc)
                    .boxed_clone()
            });
        builder = if is_loopback_address(&cfg.address) {
            builder.transport(TransportSecurity::AllowInsecureHttp)
        } else {
            builder.deny_insecure_http()
        };
        if let Some(tls) = &cfg.tls {
            if let Some(path) = &tls.ca_file {
                let pem = std::fs::read(path)
                    .with_context(|| format!("cannot read `tls.ca_file` {path:?}"))?;
                builder = builder
                    .add_root_certificates_pem(&pem)
                    .with_context(|| format!("cannot use `tls.ca_file` {path:?}"))?;
            }
            if let (Some(cert), Some(key)) = (&tls.client_cert_file, &tls.client_key_file) {
                builder = builder.client_auth(ClientAuthConfig::new(cert, key));
            }
        }
        let http = builder
            .build()
            .context("cannot build the HTTP client of the Vault transport")?;
        Ok(Self {
            http,
            tokens,
            namespace: cfg.namespace.clone(),
            timeout,
        })
    }

    /// Name of the configuration key the token comes from, for logging.
    #[must_use]
    pub fn token_source(&self) -> &'static str {
        self.tokens.source().kind()
    }

    /// Sends `request` (once from this method's view; `toolkit-http` may
    /// repeat it), authenticating with `token`. `idempotency_key` is the
    /// value of the `Idempotency-Key` header, or `None` for a call that has
    /// none.
    async fn send_once(
        &self,
        request: &VaultRequest,
        token: &str,
        idempotency_key: Option<&str>,
    ) -> Result<VaultResponse, TransportError> {
        // The layer sets the header from this extension; see `TokenExtension`.
        let mut token_value =
            HeaderValue::from_str(token).map_err(|_| TransportError::Credentials)?;
        token_value.set_sensitive(true);
        let mut builder: RequestBuilder = match request.method {
            HttpMethod::Get => self.http.get(&request.url),
            HttpMethod::Post => self.http.post(&request.url),
            HttpMethod::Delete => self.http.delete(&request.url),
        }
        .extension(TokenExtension(token_value));
        if let Some(ns) = &self.namespace {
            builder = builder.header("X-Vault-Namespace", ns);
        }
        if let Some(key) = idempotency_key {
            builder = builder.header(IDEMPOTENCY_KEY_HEADER, key);
        }
        if let Some(body) = &request.json_body {
            builder = builder
                .header("Content-Type", "application/json")
                .body_string(body.clone());
        }

        // `toolkit-http` bounds the wait for the response headers of every
        // attempt (and spaces the attempts). The body is read after the last
        // attempt only, so its own `timeout_secs` starts once the response
        // is there and never cuts the attempts short.
        let response = builder.send().await.map_err(|e| classify_error(&e))?;
        let status = response.status().as_u16();
        let retry_after = parse_retry_after(response.headers())
            .map(|d| d.min(Duration::from_secs(MAX_RETRY_AFTER_SECS)));
        // A body that cannot be read is a failed exchange, not an empty one.
        // `bytes` (not `text`) so that a non-2xx status stays a response.
        let bytes = tokio::time::timeout(self.timeout, response.bytes())
            .await
            .map_err(|_| TransportError::Timeout)?
            .map_err(|e| classify_error(&e))?;
        Ok(VaultResponse {
            status,
            body: String::from_utf8_lossy(&bytes).into_owned(),
            retry_after,
        })
    }
}

#[async_trait]
impl VaultTransport for HttpTransport {
    async fn send(&self, request: VaultRequest) -> Result<VaultResponse, TransportError> {
        let token = self.tokens.current().await.map_err(|error| {
            warn!(
                source = self.tokens.source().kind(),
                %error,
                "vault credstore plugin: the Vault token is not available"
            );
            TransportError::Credentials
        })?;
        // `toolkit-http` ignores a repeatable `GET` or `DELETE` flagged
        // `idempotent: false`, so that flag is meaningful for `POST` only.
        debug_assert!(
            request.idempotent || request.method == HttpMethod::Post,
            "only a POST can be marked as not repeatable"
        );
        // One key for the whole logical call: all attempts, and the re-send
        // after a token rotation, share it.
        let key =
            (request.idempotent && request.method == HttpMethod::Post).then(new_idempotency_key);
        let response = self.send_once(&request, &token, key.as_deref()).await?;
        if response.status != 403 {
            return Ok(response);
        }
        match self.tokens.refreshed_after_rejection(&token).await {
            Some(fresh) => self.send_once(&request, &fresh, key.as_deref()).await,
            None => Ok(response),
        }
    }
}

/// A random `Idempotency-Key` value: 128 bits in hex.
fn new_idempotency_key() -> String {
    format!("{:032x}", rand::rng().random::<u128>())
}

/// The `toolkit-http` retry settings for the plugin's `retry` block.
///
/// `max_attempts` counts the first attempt, `toolkit-http` counts retries, so
/// `max_attempts = 1` means no retries at all. The backoff doubles from
/// `base_delay_ms` up to [`MAX_RETRY_DELAY_MS`], with the jitter of
/// `toolkit-http` (0 to 25 % added to a pause, the result still capped). No
/// trigger repeats every method: `429` joins the idempotent triggers, so a
/// `POST` without an `Idempotency-Key` (a write) is never repeated. A
/// `Retry-After` from Vault sets the pause instead of the backoff, up to the
/// same two-second cap (see the module docs). The body of a response that is
/// about to be repeated is not read (`skip_drain_on_retry`): the per-attempt
/// timeout covers the response headers only, so draining a body that the
/// server never finishes would hang the call, and a connection that just
/// answered with an error is not worth an unbounded wait. No `total_timeout`:
/// the call is bounded by the attempts times `timeout_secs` plus the pauses.
fn retry_config(retry: &RetryConfig) -> toolkit_http::RetryConfig {
    let defaults = toolkit_http::RetryConfig::default();
    let mut idempotent_retry = defaults.idempotent_retry;
    idempotent_retry.insert(RetryTrigger::TOO_MANY_REQUESTS);
    let max_delay = Duration::from_millis(MAX_RETRY_DELAY_MS);
    let initial = Duration::from_millis(retry.base_delay_ms).min(max_delay);
    toolkit_http::RetryConfig {
        max_retries: usize::try_from(retry.max_attempts.saturating_sub(1)).unwrap_or(usize::MAX),
        backoff: ExponentialBackoff {
            initial,
            max: max_delay,
            multiplier: 2.0,
            jitter: true,
        },
        always_retry: std::collections::HashSet::new(),
        idempotent_retry,
        skip_drain_on_retry: true,
        ..defaults
    }
}

/// Maps a `toolkit-http` failure (connect refused, timeout, DNS, TLS, a
/// broken or oversized body) to the domain's coarse [`TransportError`].
/// Deliberately never carries the error's `Display` text, which can embed the
/// request URL; the vendor/priority/address are not secret, but there is no
/// value in taking on that leak surface for a diagnostic string.
fn classify_error(err: &HttpError) -> TransportError {
    match err {
        HttpError::Timeout(_) | HttpError::DeadlineExceeded(_) => TransportError::Timeout,
        HttpError::Transport(_) | HttpError::Tls(_) => TransportError::Connect,
        // `HttpError::Overloaded` is `Other` as well. It is not a concurrency
        // cap here (that is off, see the client build), but `toolkit-http`
        // also returns it when its request buffer (1024 requests) is full.
        _ => TransportError::Other,
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "http_tests.rs"]
mod http_tests;
