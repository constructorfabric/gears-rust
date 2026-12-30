//! Client implementation for the synthetic `AuthN` resolver plugin.

use async_trait::async_trait;
use authn_resolver_sdk::{
    AuthNResolverPluginBackend, AuthenticationOutcome, AuthenticationRequest,
    ClientCredentialsOutcome, ClientCredentialsRequest, Rejection, RejectionReason,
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

    /// This plugin knows no clients, so it issues nothing.
    async fn exchange_client_credentials(
        &self,
        _ctx: PlatformSecurityContext,
        _req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError> {
        Ok(ClientCredentialsOutcome::Rejected(Rejection::new(
            RejectionReason::InvalidClient,
        )))
    }
}
