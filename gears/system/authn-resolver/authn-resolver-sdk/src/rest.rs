//! REST projection of [`AuthNResolverApi`] (authn-resolver DESIGN §3.3).
//!
//! `rest-server` exposes route registration. `rest-client` exposes sanitised
//! wrappers such as [`crate::AuthNResolverApiRestClient`] so the generated
//! fixed-endpoint and resolving clients stay private.
//!
//! Both routes are internal. `internal_auth_middleware` checks the process's
//! `X-ToolKit-Internal-Token` on the platform plane. Credentials to validate
//! travel only in the body. The SDK makes one attempt, but a proxy's same-origin
//! `307` or `308` can repeat the POST. The resolver never redirects.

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
