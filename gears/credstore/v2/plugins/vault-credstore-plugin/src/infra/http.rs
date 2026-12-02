// Created: 2026-10-03 by Constructor Tech
// Updated: 2026-10-06 by Constructor Tech
//! `toolkit-http`-backed implementation of [`VaultTransport`].
//!
//! All `toolkit-http` imports of the plugin are confined to this file. It owns
//! the HTTP client (timeout, response-size limit, TLS settings, no redirects)
//! and attaches the `X-Vault-Token` header, and `X-Vault-Namespace` when
//! configured, to every outbound request.
//!
//! The token comes from the `token` key of the configuration and nowhere
//! else. It is turned into one header value when the transport is built, with
//! the sensitive flag set (which `toolkit-http` itself offers only for
//! `Authorization`), and a small tower layer puts that value into every
//! request. The token is never re-read, replaced or logged; a new token is
//! deployed by replacing the secret and restarting the process.
//!
//! There are no retries: the client is built with retries off, so every call
//! makes one attempt and its outcome, a response or a failure, is classified
//! as it is. The only repeat left is `hyper`'s own: a request that never left
//! over a pooled connection that turned out to be closed is sent again on a
//! fresh connection (`retry_canceled_requests`). That is client behaviour of
//! `toolkit-http` and not something the plugin controls.
//!
//! A `3xx` answer (a standby node without request forwarding answers `307`)
//! is never followed (`no_redirects`), so neither the token nor a write body
//! is replayed at another address; it comes back as an ordinary response.
//!
//! The body of a response is read within `timeout_secs`; a failure while
//! reading it (a dropped connection, a timeout) is a failed exchange.
//!
//! `http://` is allowed only for a loopback address (the configuration check
//! enforces it too); any other address is `https://`. No proxy is used: the
//! `HTTP(S)_PROXY` variables are not read.
use std::fmt;
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::Context as _;
use async_trait::async_trait;
use http::{HeaderName, HeaderValue, Request};
use secrecy::ExposeSecret as _;
use toolkit_http::{
    ClientAuthConfig, HttpClient, HttpError, RequestBuilder, TlsRootConfig, TransportSecurity,
};
use tower::{Layer, Service, ServiceBuilder, ServiceExt};

use crate::config::{VaultCredStorePluginConfig, is_loopback_address};
use crate::domain::transport::{
    HttpMethod, TransportError, VaultRequest, VaultResponse, VaultTransport,
};

/// The largest response body accepted from Vault, in bytes. It equals the
/// `toolkit-http` default and is set explicitly so that a hostile or broken
/// server cannot make the plugin buffer an unbounded body.
const MAX_RESPONSE_BYTES: usize = 10 * 1024 * 1024;

/// Name of the header that carries the Vault token.
const TOKEN_HEADER: HeaderName = HeaderName::from_static("x-vault-token");

/// Tower layer that sets the `X-Vault-Token` header of every request to the
/// configured token. The value is already marked sensitive; the layer's
/// `Debug` never shows it.
#[derive(Clone)]
struct TokenHeaderLayer {
    token: HeaderValue,
}

impl fmt::Debug for TokenHeaderLayer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TokenHeaderLayer(<redacted>)")
    }
}

impl<S> Layer<S> for TokenHeaderLayer {
    type Service = TokenHeaderService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        TokenHeaderService {
            inner,
            token: self.token.clone(),
        }
    }
}

#[derive(Clone)]
struct TokenHeaderService<S> {
    inner: S,
    token: HeaderValue,
}

impl<S: fmt::Debug> fmt::Debug for TokenHeaderService<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenHeaderService")
            .field("inner", &self.inner)
            .field("token", &"<redacted>")
            .finish()
    }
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
        req.headers_mut().insert(TOKEN_HEADER, self.token.clone());
        self.inner.call(req)
    }
}

/// HTTP transport to a Vault / `OpenBao` server.
pub struct HttpTransport {
    http: HttpClient,
    namespace: Option<String>,
    timeout: Duration,
}

impl HttpTransport {
    /// Builds a transport from plugin configuration.
    ///
    /// Performs no network I/O. The token is turned into its header value
    /// here, and the PEM files of the `tls` section are read here.
    ///
    /// # Errors
    /// The token is missing, empty or holds characters that cannot be sent
    /// in a header (the message never contains it), or a `tls` file cannot be
    /// read or parsed, or the underlying HTTP client fails to build.
    pub fn from_config(cfg: &VaultCredStorePluginConfig) -> anyhow::Result<Self> {
        Self::with_body_limit(cfg, MAX_RESPONSE_BYTES)
    }

    fn with_body_limit(
        cfg: &VaultCredStorePluginConfig,
        max_body_bytes: usize,
    ) -> anyhow::Result<Self> {
        let token = token_header_value(cfg)?;
        let timeout = Duration::from_secs(cfg.timeout_secs);
        let mut builder = HttpClient::builder()
            .timeout(timeout)
            // The token and a write body (the encoded secret) must never be
            // replayed at another address, so a 3xx (a standby node's redirect
            // to the active one included) surfaces as an unexpected status.
            .no_redirects()
            // One attempt per call, see the module docs.
            .retry(None)
            .max_body_size(max_body_bytes)
            // The plugin does not bound the number of concurrent calls, as
            // its previous client did not. The `toolkit-http` cap is off
            // because it sheds a call over the cap at once (`Overloaded`),
            // which would turn a burst into `Unavailable`.
            .concurrency_limit(None)
            // The platform trust roots, as the plugin always used.
            .tls_roots(TlsRootConfig::Native)
            .with_otel()
            .with_auth_layer(move |svc| {
                ServiceBuilder::new()
                    .layer(TokenHeaderLayer { token })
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
            namespace: cfg.namespace.clone(),
            timeout,
        })
    }

    /// Sends `request`: one call, one response.
    async fn send_request(&self, request: &VaultRequest) -> Result<VaultResponse, TransportError> {
        let mut builder: RequestBuilder = match request.method {
            HttpMethod::Get => self.http.get(&request.url),
            HttpMethod::Post => self.http.post(&request.url),
            HttpMethod::Delete => self.http.delete(&request.url),
        };
        if let Some(ns) = &self.namespace {
            builder = builder.header("X-Vault-Namespace", ns);
        }
        if let Some(body) = &request.json_body {
            builder = builder
                .header("Content-Type", "application/json")
                .body_string(body.clone());
        }

        // `toolkit-http` bounds the wait for the response headers; the body
        // has its own `timeout_secs`, which starts once the response is there.
        let response = builder.send().await.map_err(|e| classify_error(&e))?;
        let status = response.status().as_u16();
        // A body that cannot be read is a failed exchange, not an empty one.
        // `bytes` (not `text`) so that a non-2xx status stays a response.
        let bytes = tokio::time::timeout(self.timeout, response.bytes())
            .await
            .map_err(|_| TransportError::Timeout)?
            .map_err(|e| classify_error(&e))?;
        Ok(VaultResponse {
            status,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        })
    }
}

/// The configured token as a sensitive header value.
///
/// # Errors
/// The token is missing, empty or holds characters that are not allowed in a
/// header. The message never contains the token.
fn token_header_value(cfg: &VaultCredStorePluginConfig) -> anyhow::Result<HeaderValue> {
    let token = cfg
        .token
        .as_ref()
        .map(|t| t.expose_secret().trim())
        .filter(|t| !t.is_empty())
        .context("`token` must be set and not empty")?;
    let mut value = HeaderValue::from_str(token)
        .map_err(|_| anyhow::anyhow!("`token` contains characters not allowed in a header"))?;
    value.set_sensitive(true);
    Ok(value)
}

#[async_trait]
impl VaultTransport for HttpTransport {
    async fn send(&self, request: VaultRequest) -> Result<VaultResponse, TransportError> {
        self.send_request(&request).await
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

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "http_tls_tests.rs"]
mod http_tls_tests;
