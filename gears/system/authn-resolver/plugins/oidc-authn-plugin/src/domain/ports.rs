//! Domain ports implemented by infrastructure adapters.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use authn_resolver_sdk::{ClientCredentialsRequest, RejectionReason};
use jsonwebtoken::jwk::JwkSet;
use secrecy::SecretString;
use toolkit_macros::domain_model;
use url::Url;

use crate::config::IssuerTrustConfig;
use crate::domain::error::AuthNError;

/// Provides signing keys for a trusted issuer.
#[async_trait]
pub trait JwksProvider: Send + Sync {
    /// Return the JWKS for `issuer`, using `discovery_base` to resolve metadata
    /// when the backing implementation needs remote discovery.
    async fn get_jwks(&self, issuer: &str, discovery_base: &Url)
    -> Result<Arc<JwkSet>, AuthNError>;

    /// Refresh issuer keys after a key miss.
    async fn force_refresh(
        &self,
        issuer: &str,
        discovery_base: &Url,
    ) -> Result<Arc<JwkSet>, AuthNError>;
}

/// A token the token endpoint issued, before validation. `Debug` omits the token.
#[domain_model]
pub struct IssuedAccessToken {
    /// The access token (a JWT, validated by the caller).
    pub access_token: SecretString,
    /// The OAuth `expires_in`, if the endpoint sent one.
    pub expires_in: Option<Duration>,
    /// When the request was sent: `expires_in` counts from here.
    pub requested_at: Instant,
}

impl std::fmt::Debug for IssuedAccessToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedAccessToken")
            .field("expires_in", &self.expires_in)
            .finish_non_exhaustive()
    }
}

/// The token endpoint's answer to one `client_credentials` request.
#[domain_model]
#[derive(Debug)]
pub enum TokenEndpointAnswer {
    /// A token was issued.
    Issued(IssuedAccessToken),
    /// The endpoint refused the credentials (RFC 6749 §5.2).
    Rejected(RejectionReason),
}

/// Requests a token at the `IdP` token endpoint. One call sends at most one
/// request that may have reached the endpoint; nothing is cached here.
#[async_trait]
pub trait ClientCredentialsExchanger: Send + Sync {
    /// Perform one `client_credentials` grant.
    async fn exchange(
        &self,
        request: &ClientCredentialsRequest,
        issuer_trust: &IssuerTrustConfig,
    ) -> Result<TokenEndpointAnswer, AuthNError>;
}
