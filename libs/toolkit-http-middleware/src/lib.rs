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
//!   responses and RFC 6750 `WWW-Authenticate` challenges on tenant bearer
//!   refusals.
//! - [`security`] — the supporting extractors that pull the tenant-plane bearer
//!   token and the platform-plane internal token out of inbound request headers.
//! - [`request_id`], [`access_log`], [`http_metrics`] — request id propagation,
//!   the structured access log and the `OTel` HTTP server metrics.
//! - [`throttling`], [`scope_enforcement`], [`mime_validation`],
//!   [`license_validation`] — per-route request policy. They take neutral
//!   inputs (route templates, zones, rules); the host projects its operation
//!   specs and configuration into them.
//! - [`client_ip`], [`common`], [`errors`] — client address resolution, shared
//!   helpers and the canonical error scopes the layers above render with.
//!
//! Keeping these out of `toolkit-http` (the outbound HTTP client) keeps the
//! client crate free of `axum` and the canonical-error stack, and gives every
//! gear a single place to depend on for server-side HTTP middleware. The crate
//! does not depend on `toolkit` (which depends on it): operation specs and
//! host configuration enter only through the neutral inputs above.

pub mod access_log;
pub mod auth;
pub mod client_ip;
pub mod common;
pub mod errors;
pub mod http_metrics;
pub mod license_validation;
pub mod mime_validation;
pub mod observability;
pub mod request_id;
pub mod scope_enforcement;
pub mod security;
pub mod throttling;

pub use auth::{
    AnonymousRoute, MixedCredentials, PlatformAdmitted, PlatformRefusal, RouteAuth,
    RouteAuthPolicy, TenantBearerRefusal, TenantPlane, admit_platform, admit_platform_request,
    adopt_credential_header, authenticate_tenant_bearer, internal_auth_middleware,
    layer_route_auth, layer_route_auth_with, platform_route_middleware, retain_route_plane,
    route_auth_middleware, security_context_middleware,
};
pub use common::{BearerChallenge, append_bearer_challenge};
pub use observability::ObservabilityLayers;
pub use security::{
    InternalTokenHttpError, SecurityContextHttpError, extract_bearer_http,
    extract_internal_token_http,
};
