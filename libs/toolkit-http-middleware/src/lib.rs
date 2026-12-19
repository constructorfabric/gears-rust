#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![warn(warnings)]

//! Server-side HTTP middleware for `ToolKit`.
//!
//! This crate provides the inbound request-handling layers a gear's HTTP server
//! installs at its edge. It does **not** run an HTTP server itself — the server
//! is owned by the `OoP` bootstrap (`toolkit::bootstrap::oop`) and by the
//! `api-gateway` gear's `rest_host`, which install these layers onto their
//! router.
//!
//! - [`auth`] — Axum middleware for two-plane authentication. It turns
//!   inbound credentials into a [`toolkit_security::SecurityContext`] (tenant
//!   plane) or a [`toolkit_security::PlatformSecurityContext`] (platform plane),
//!   rejecting invalid credentials with canonical RFC 9457 `problem+json`
//!   responses.
//! - [`security`] — the supporting extractors that pull the tenant-plane bearer
//!   token and the platform-plane internal token out of inbound request headers.
//! - [`observability`] — the ingress observability stack: [`request_id`]
//!   (set, propagate and scope `x-request-id`), [`access_log`] (one structured
//!   record per request) and [`http_metrics`] (`OTel` HTTP server metrics,
//!   behind the `otel` feature). The `api-gateway` gear and the `OoP` server
//!   install the same stack, so both paths emit the same metric and log fields.
//!
//! Keeping these out of `toolkit-http` (the outbound HTTP client) keeps the
//! client crate free of `axum` and the canonical-error stack, and gives every
//! gear a single place to depend on for the server-side auth planes.

pub mod access_log;
pub mod auth;
pub mod http_metrics;
pub mod observability;
pub mod request_id;
pub mod security;

pub use auth::{
    AnonymousRoute, MixedCredentials, PlatformRefusal, RouteAuth, RouteAuthPolicy, TenantPlane,
    admit_platform, internal_auth_middleware, layer_route_auth, layer_route_auth_with,
    platform_route_middleware, retain_route_plane, route_auth_middleware,
    security_context_middleware,
};
#[cfg(feature = "otel")]
pub use http_metrics::HttpMetrics;
pub use observability::ObservabilityLayers;
pub use request_id::XRequestId;
pub use security::{
    InternalTokenHttpError, SecurityContextHttpError, extract_bearer_http,
    extract_internal_token_http,
};
