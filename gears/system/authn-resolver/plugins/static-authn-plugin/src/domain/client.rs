// Updated: 2026-04-07 by Constructor Tech
//! Client implementation for the static `AuthN` resolver plugin.
//!
//! Implements `AuthNResolverPluginBackend` using the domain service.

use async_trait::async_trait;
use authn_resolver_sdk::{
    AuthNResolverPluginBackend, AuthenticationOutcome, AuthenticationRequest,
    ClientCredentialsOutcome, ClientCredentialsRequest,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

use super::service::Service;

#[async_trait]
impl AuthNResolverPluginBackend for Service {
    async fn authenticate(
        &self,
        _ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError> {
        Ok(Service::authenticate(
            self,
            req.bearer_token.expose_secret(),
        ))
    }

    async fn exchange_client_credentials(
        &self,
        _ctx: PlatformSecurityContext,
        req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError> {
        Ok(Service::exchange_client_credentials(self, &req))
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "client_tests.rs"]
mod client_tests;
