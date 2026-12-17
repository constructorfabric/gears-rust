//! [`AuthNResolverApi`] serves both `ClientHub` and directory-resolved REST
//! callers. The resolver selects an in-process [`AuthNResolverPluginBackend`]
//! by vendor.
//!
//! Both contracts use `ctx` as a platform-plane marker (`cpt-cf-adr-two-plane-auth`).
//! Use [`PlatformSecurityContext::outbound_marker`] if needed. Credentials
//! in the request identify the subject being checked, independently of the caller.
//!
//! Adding a method breaks all implementations because `#[toolkit::contract]`
//! generates no default bodies.

use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

use crate::models::{
    AuthenticationOutcome, AuthenticationRequest, ClientCredentialsOutcome,
    ClientCredentialsRequest,
};

/// Consumer API for bearer validation and client credentials.
///
/// Rejected credentials return `Ok(…::Rejected)`. `CanonicalError` means the call failed.
#[toolkit::contract(gear = "authn-resolver", version = "v1")]
pub trait AuthNResolverApi: Send + Sync {
    /// Validate a bearer token. `req.fresh` bypasses SDK and plugin result
    /// caches but does not guarantee an online revocation check.
    ///
    /// # Errors
    ///
    /// Call failures return `CanonicalError`. Token rejections return
    /// `Ok(AuthenticationOutcome::Rejected)`.
    #[idempotency(SafeRead)]
    async fn authenticate(
        &self,
        ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError>;

    /// Exchange `OAuth2` client credentials for a token and security context.
    /// The SDK never retries automatically because the `IdP` may issue a token.
    ///
    /// Set [`ClientCredentialsRequest::fresh`] without a replacement digest
    /// to bypass every token cache in the SDK, resolver and vendor plugin.
    /// No previous token is required. S2S backoff still applies. The call
    /// may join an issuance in progress and the `IdP` may return the same token.
    /// [`ClientCredentialsRequest::replace_if_token_sha256`] takes precedence
    /// when supplied and permits reuse of a different cached token.
    ///
    /// Gears acting as themselves should use [`ServiceCredentials`](crate::ServiceCredentials).
    /// See [`service_credentials`](crate::service_credentials) for reuse and the
    /// single retry after a downstream `401`.
    ///
    /// # Errors
    ///
    /// Call failures return `CanonicalError` (`Unimplemented` for unsupported
    /// exchange). Rejected credentials return `Ok(ClientCredentialsOutcome::Rejected)`.
    #[idempotency(NonIdempotentWrite)]
    async fn exchange_client_credentials(
        &self,
        ctx: PlatformSecurityContext,
        req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError>;
}

/// Plugins implement [`AuthNResolverApi`] semantics, set the reuse limit
/// ([`CachePolicy`](crate::CachePolicy)) and cache expensive operations locally.
/// Register in `ClientHub` under the GTS instance scope for `try_get_scoped`.
#[toolkit::contract(gear = "authn-resolver", version = "v1")]
pub trait AuthNResolverPluginBackend: Send + Sync {
    /// Validate a bearer token. See [`AuthNResolverApi::authenticate`].
    ///
    /// # Errors
    ///
    /// A `CanonicalError` when the check could not be made.
    #[idempotency(SafeRead)]
    async fn authenticate(
        &self,
        ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError>;

    /// Exchange client credentials. See
    /// [`AuthNResolverApi::exchange_client_credentials`].
    ///
    /// When [`ClientCredentialsRequest::fresh`] is true and no replacement
    /// digest is supplied, the plugin must bypass all stored token results,
    /// including any cached by its provider client. It may share an issuance
    /// in progress. If issuance fails, it must never fall back to a cached token.
    ///
    /// # Errors
    ///
    /// A `CanonicalError` when the exchange could not be made;
    /// `Unimplemented` when the plugin does not support it.
    #[idempotency(NonIdempotentWrite)]
    async fn exchange_client_credentials(
        &self,
        ctx: PlatformSecurityContext,
        req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError>;
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "contract_tests.rs"]
mod contract_tests;
