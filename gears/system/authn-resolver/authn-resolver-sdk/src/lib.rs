//! `AuthN` resolver SDK.
//!
//! The public contract of the `authn-resolver` gear:
//!
//! - [`AuthNResolverApi`] — what consumers call: validate a bearer token
//!   ([`authenticate`](AuthNResolverApi::authenticate)) and exchange `OAuth2`
//!   client credentials
//!   ([`exchange_client_credentials`](AuthNResolverApi::exchange_client_credentials)).
//!   A rejected token or rejected credentials are an outcome
//!   (`Ok(…::Rejected)`), never an error.
//! - [`AuthNResolverPluginBackend`] — what `AuthN` plugins implement.
//! - [`ServiceCredentials`] — a gear acting as itself (S2S).
//! - [`AuthNResolverBearerAuthenticator`] — the tenant-plane
//!   `BearerAuthenticator` over the contract.
//! - [`AuthNResolverPluginSpecV1`] — GTS schema for plugin discovery.
//! - `testing::MockAuthNResolver` (feature `test-util`) — the test double.
//!
//! ```ignore
//! use authn_resolver_sdk::{AuthNResolverApi, AuthenticationOutcome, AuthenticationRequest};
//! use toolkit_security::PlatformSecurityContext;
//!
//! let authn = hub.get::<dyn AuthNResolverApi>()?;
//! match authn
//!     .authenticate(PlatformSecurityContext::outbound_marker(), AuthenticationRequest::new(token))
//!     .await?
//! {
//!     AuthenticationOutcome::Authenticated(result) => { /* result.security_context(&token)? */ }
//!     AuthenticationOutcome::Rejected(rejection) => { /* 401 */ }
//!     _ => { /* a newer outcome: treat as a failure */ }
//! }
//! ```

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

// `authn-resolver` publishes this crate's GTS declarations itself when configured to; see `gts`.
toolkit_gts::declare_gts_inventory!();

pub mod bearer;
#[cfg(feature = "rest-client")]
pub mod cache;
pub mod client_id;
pub mod contract;
pub mod error;
pub mod gts;
pub mod models;
pub mod options;
mod rest;
#[cfg(feature = "rest-client")]
mod rest_client;
pub mod scopes;
pub mod service_credentials;

#[cfg(any(test, feature = "test-util"))]
#[cfg_attr(coverage_nightly, coverage(off))]
pub mod testing;

pub use bearer::{
    AuthNResolverBearerAuthenticator, publish_bearer_authenticator,
    publish_bearer_authenticator_from,
};
pub use contract::{
    AuthNResolverApi, AuthNResolverPluginBackend, auth_n_resolver_api_ir,
    auth_n_resolver_plugin_backend_ir,
};
pub use error::{Rejection, RejectionReason};
pub use gts::AuthNResolverPluginSpecV1;
pub use models::{
    AUTHENTICATION_REQUEST_ENVELOPE_BYTES, AuthenticationOutcome, AuthenticationRequest,
    AuthenticationResult, CachePolicy, ClientCredentialsOutcome, ClientCredentialsRequest,
    ClientCredentialsResult, MAX_AUTHENTICATION_REQUEST_BYTES, MAX_PRESENTED_TOKEN_BYTES,
    TokenSha256, WireCachePolicy, WireSecret, WireSecurityContext,
};
// REST projection: the HTTP binding (always), route registration
// (`rest-server`) and the sanitised clients (`rest-client`).
pub use options::{
    AuthNClientOptions, AuthNClientOptionsError, CacheSettings, InboundCacheSettings,
    S2sCacheSettings,
};
pub use rest::{AuthNResolverApiRest, auth_n_resolver_api_rest_http_binding};
#[cfg(feature = "rest-server")]
pub use rest::{
    register_auth_n_resolver_api_rest_routes, register_auth_n_resolver_api_rest_routes_with,
};
#[cfg(feature = "rest-client")]
pub use rest_client::{AuthNResolverApiRestClient, AuthNResolverApiRestResolvingClient};
pub use scopes::{ScopeSet, ScopeSetError};
pub use service_credentials::{
    ClientCredentialsConfig, ClientCredentialsConfigError, ServiceCredentials,
    ServiceCredentialsError,
};
