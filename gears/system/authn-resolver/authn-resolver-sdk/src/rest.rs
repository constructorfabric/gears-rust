//! REST projection of [`AuthNResolverApi`] (authn-resolver DESIGN §3.3).
//!
//! `#[toolkit::rest_contract]` emits, behind `rest-client`, the generated
//! fixed-endpoint and directory-resolving clients, and behind `rest-server`
//! the route registration. This module is private: the crate root exports the
//! HTTP binding, the route registration and sanitised wrappers under the
//! conventional client names ([`crate::AuthNResolverApiRestClient`]), which
//! normalise every error before a caller sees it.
//!
//! Both routes are **internal** and on the platform plane: the generated
//! client attaches the process's internal token (`X-ToolKit-Internal-Token`)
//! and `internal_auth_middleware` validates it. The token or credentials being
//! checked travel only in the body, never in the URL or the `Authorization`
//! header. Neither route is retryable: the SDK makes one attempt per call. The
//! generated client follows same-origin redirects (the `ToolKit` default), so a
//! `307`/`308` from something in front of the resolver can repeat the POST;
//! the resolver itself never answers `3xx`.

use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

use crate::contract::AuthNResolverApi;
use crate::models::{
    AuthenticationOutcome, AuthenticationRequest, ClientCredentialsOutcome,
    ClientCredentialsRequest,
};

/// HTTP projection of [`AuthNResolverApi`].
#[toolkit::rest_contract(base_path = "/authn-resolver/v1")]
pub trait AuthNResolverApiRest: AuthNResolverApi {
    /// `POST /authn-resolver/v1/authenticate`: validate a bearer token.
    #[post("/authenticate")]
    async fn authenticate(
        &self,
        ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError>;

    /// `POST /authn-resolver/v1/exchange-client-credentials`: exchange
    /// `OAuth2` client credentials.
    #[post("/exchange-client-credentials")]
    async fn exchange_client_credentials(
        &self,
        ctx: PlatformSecurityContext,
        req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError>;
}
