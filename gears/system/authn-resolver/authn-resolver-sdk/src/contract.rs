//! The `AuthN` resolver contracts.
//!
//! [`AuthNResolverApi`] is what consumers call, in process (`LocalClient`
//! through `ClientHub`) or out of process (the REST resolving client) without
//! branching on the binding. [`AuthNResolverPluginBackend`] is what plugins
//! implement; the resolver selects one per vendor and delegates to it. Plugins
//! always run in the resolver's process.
//!
//! Both are platform-plane contracts (`cpt-cf-adr-two-plane-auth`): `ctx` is a
//! plane marker. Callers without one pass
//! [`PlatformSecurityContext::outbound_marker`]. The token or credentials being
//! checked are data in the request, not the caller's identity.
//!
//! Adding a method later breaks every implementation: `#[toolkit::contract]`
//! does not emit default bodies.

use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

use crate::models::{
    AuthenticationOutcome, AuthenticationRequest, ClientCredentialsOutcome,
    ClientCredentialsRequest,
};

/// The `AuthN` resolver, as consumers see it.
///
/// A "no" is a result: a rejected token or rejected client credentials come
/// back as `Ok(…::Rejected)`. `CanonicalError` means only that the call failed
/// (no plugin, plugin or `IdP` unavailable, transport failure, …).
#[toolkit::contract(gear = "authn-resolver", version = "v1")]
pub trait AuthNResolverApi: Send + Sync {
    /// Validate a bearer token.
    ///
    /// `req.fresh` re-runs the validation, bypassing result reuse in the SDK
    /// and the plugin; it is not an online revocation check.
    ///
    /// # Errors
    ///
    /// A `CanonicalError` when the call fails; a rejected token is
    /// `Ok(AuthenticationOutcome::Rejected)`.
    #[idempotency(SafeRead)]
    async fn authenticate(
        &self,
        ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError>;

    /// Exchange `OAuth2` client credentials for an access token and its
    /// security context. Issues a token at the `IdP`, so it is never retried
    /// automatically.
    ///
    /// A gear acting as itself calls this every time it needs a context and
    /// keeps neither the token nor the context: reuse is the job of the SDK
    /// cache (remote) and the plugin's token cache (in process); see
    /// [`ServiceCredentials`](crate::ServiceCredentials). After a downstream
    /// `401` attributable to the bearer sent on that hop, retry the failed call
    /// **once**, within its original deadline, with a context from
    /// [`ServiceCredentials::refreshed_security_context`](crate::ServiceCredentials::refreshed_security_context)
    /// (compare-and-refresh), check its subject and tenant, then return the
    /// error — never loop. The SDK never replays a call itself.
    ///
    /// # Errors
    ///
    /// A `CanonicalError` when the call fails (`Unimplemented` when the plugin
    /// does not support the exchange); rejected credentials are
    /// `Ok(ClientCredentialsOutcome::Rejected)`.
    #[idempotency(NonIdempotentWrite)]
    async fn exchange_client_credentials(
        &self,
        ctx: PlatformSecurityContext,
        req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError>;
}

/// What an `AuthN` plugin implements.
///
/// The plugin registers it in `ClientHub` under its GTS instance scope; the
/// resolver looks it up with `try_get_scoped`. Same semantics as
/// [`AuthNResolverApi`]; in addition the plugin decides how long a result may
/// be reused ([`CachePolicy`](crate::CachePolicy)) and caches expensive
/// operations itself.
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
