#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![warn(warnings)]

//! HTTP client infrastructure for `ToolKit`
//!
//! This crate provides a hyper-based HTTP client with:
//! - Automatic TLS via rustls; transport security is configurable via
//!   [`TransportSecurity`] — defaults to
//!   `TlsOnly` (HTTPS-only) under `--features fips`, `AllowInsecureHttp` otherwise;
//!   under `fips`, plaintext is an explicit opt-in that logs a warning
//! - Connection pooling
//! - Configurable timeouts
//! - Automatic retries with exponential backoff
//! - User-Agent header injection
//! - Concurrency limiting
//! - **Transparent response decompression** (gzip, brotli, deflate)
//! - Optional OpenTelemetry tracing (feature-gated)
//!
//! # Transparent Decompression
//!
//! The client automatically:
//! - Sends `Accept-Encoding: gzip, br, deflate` header on all requests
//! - Decompresses response bodies based on `Content-Encoding` header
//! - Applies body size limits to **decompressed** bytes (protecting against zip bombs)
//!
//! No configuration is required; decompression is always enabled.
//!
//! # Example
//!
//! ```ignore
//! use toolkit_http::{HttpClient, HttpClientBuilder};
//! use std::time::Duration;
//!
//! let client = HttpClient::builder()
//!     .timeout(Duration::from_secs(10))
//!     .user_agent("my-app/1.0")
//!     .build()?;
//!
//! // reqwest-like API: response has body-reading methods
//! // Compressed responses are automatically decompressed
//! let data: MyData = client
//!     .get("https://example.com/api")
//!     .send()
//!     .await?
//!     .json()
//!     .await?;
//! ```

/// Builder for configuring and constructing the HTTP client.
mod builder;
/// The HTTP client implementation.
mod client;
/// Client configuration types.
mod config;
mod connector;
/// Error types returned by the HTTP client.
mod error;
mod h2_tls_connector;
mod layers;
pub mod otel;
/// Request builder types.
mod request;
/// Response types with body-size-limited readers.
mod response;
pub mod security;
mod tls;
mod tls_connector;

pub use builder::HttpClientBuilder;
pub use client::HttpClient;
/// TLS building blocks shared with other transport crates (e.g. the upstream
/// proxy engine) so every outbound `ClientConfig` goes through the same
/// provider selection and FIPS hardening.
pub use config::{ClientAuthConfig, TlsConfig, TlsVersion};
pub use config::{
    ConnectFilter, DEFAULT_USER_AGENT, ExplicitProxy, ExponentialBackoff, HttpClientConfig,
    IDEMPOTENCY_KEY_HEADER, OutboundProxy, RateLimitConfig, RedirectConfig, RetryConfig,
    RetryTrigger, TlsRootConfig, TransportSecurity, is_idempotent_method,
};
pub use error::{HttpError, InvalidUriKind, ProxyErrorKind};
/// TLS connector for gRPC channels (ADR-0013): `https` and ALPN `h2` only, on
/// the same rustls config funnel and TLS bundles as the REST client.
pub use h2_tls_connector::H2TlsConnector;
#[cfg(feature = "otel")]
pub use layers::{ClassifyFn, MetricsLayer, MetricsService, default_classify};
pub use layers::{
    OtelLayer, OtelService, RETRY_ATTEMPT_HEADER, RetryLayer, RetryService, SecureRedirectPolicy,
    UserAgentLayer, UserAgentService,
};
pub use request::{RequestBuilder, RequestType};
pub use response::{HttpResponse, LimitedBody, ResponseBody};
pub use security::{attach_bearer_http, attach_internal_token_http};
pub use tls::TlsConfigError;
pub use tls::{custom_roots_client_config, native_roots_client_config, webpki_roots_client_config};
