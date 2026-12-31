//! The worker's service identity: each configured tenant's client signs in
//! at the identity provider, and the authentication resolver says who the token names.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use authn_resolver_sdk::{AuthNResolverApi, AuthNResolverBearerAuthenticator};
use event_broker_sdk::EventBrokerApi;
use event_broker_sdk::EventBrokerError;
use event_broker_sdk::rest::{RestBroker, RestTls};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::{self, PemObject};
use secrecy::ExposeSecret;
use toolkit_auth::{
    ClientCredentials, OAuthClientConfig, SecretString, TokenEndpoint, TokenError, TokenProvider,
};
use toolkit_http::HttpClientConfig;
use toolkit_security::tls::pem_error_text;
use toolkit_security::{AuthNError, BearerAuthenticator, SecurityContext};
use url::Url;
use uuid::Uuid;

use crate::config::{WorkerTenant, WorkerTokenIssuer};

/// Where the worker's clients get their tokens: the issuer, whose discovery
/// document names the token endpoint, and the CA certificates that verify it.
struct TokenIssuer {
    url: Url,
    ca_certificates: Arc<[CertificateDer<'static>]>,
}

impl TokenIssuer {
    /// Reads every CA bundle once; the first unreadable one fails, naming its path.
    fn load(issuer: &WorkerTokenIssuer) -> Result<Self, WorkerSignInSetupError> {
        let mut ca_certificates = Vec::new();
        for path in issuer.ca_certificate_paths() {
            ca_certificates.extend(Self::read_bundle(path)?);
        }
        Ok(Self {
            url: issuer.url().clone(),
            ca_certificates: ca_certificates.into(),
        })
    }

    fn read_bundle(path: &Path) -> Result<Vec<CertificateDer<'static>>, WorkerSignInSetupError> {
        let unreadable = |err: pem::Error| WorkerSignInSetupError::UnreadableCa {
            path: path.to_owned(),
            reason: pem_error_text(&err),
        };
        let certificates = CertificateDer::pem_file_iter(path)
            .map_err(unreadable)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(unreadable)?;
        if certificates.is_empty() {
            return Err(WorkerSignInSetupError::EmptyCa {
                path: path.to_owned(),
            });
        }
        Ok(certificates)
    }

    /// The token provider settings of one tenant's client.
    fn client_config(&self, tenant: &WorkerTenant) -> OAuthClientConfig {
        // A request waits at most 5 s for the identity provider; the token
        // endpoint preset retries a transport error or a timeout 3 times.
        let mut http = HttpClientConfig::token_endpoint();
        http.request_timeout = Duration::from_secs(5);
        http.extra_root_certs = Arc::clone(&self.ca_certificates);
        OAuthClientConfig {
            // A token is refreshed 120 s before it expires, up to 10 s
            // earlier at random so the tenants' clients do not refresh together.
            refresh_offset: Duration::from_secs(120),
            jitter_max: Duration::from_secs(10),
            http_config: Some(http),
            ..OAuthClientConfig::new(
                TokenEndpoint::Issuer(self.url.clone()),
                tenant.client_id(),
                ClientCredentials::SecretBasic(SecretString::new(
                    tenant.client_secret().expose_secret(),
                )),
            )
        }
    }
}

/// Signs each configured tenant's worker client in at the identity provider
/// and checks who it is.
pub struct WorkerSignIn {
    issuer: TokenIssuer,
    broker_url: String,
    /// The TLS policy of every tenant's broker client.
    broker_tls: RestTls,
    authn: AuthNResolverBearerAuthenticator,
}

impl fmt::Debug for WorkerSignIn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerSignIn")
            .field("issuer", &self.issuer.url.as_str())
            .field("broker_url", &self.broker_url)
            .field("broker_tls", &self.broker_tls)
            .finish_non_exhaustive()
    }
}

impl WorkerSignIn {
    /// Reads the issuer's CA files once; `authn` is the authentication resolver's
    /// client from the `ClientHub`. The broker clients keep the `toolkit-http`
    /// TLS defaults until [`with_broker_tls`](Self::with_broker_tls) names a policy.
    ///
    /// # Errors
    ///
    /// [`WorkerSignInSetupError`] when a CA file cannot be read, is not PEM or
    /// holds no certificate; it names the file's path.
    pub fn new(
        issuer: &WorkerTokenIssuer,
        broker_url: &Url,
        authn: Arc<dyn AuthNResolverApi>,
    ) -> Result<Self, WorkerSignInSetupError> {
        Ok(Self {
            issuer: TokenIssuer::load(issuer)?,
            broker_url: broker_url.as_str().to_owned(),
            broker_tls: RestTls::default(),
            authn: AuthNResolverBearerAuthenticator::new(authn),
        })
    }

    /// Builds every tenant's broker client under `tls`, the process's
    /// inter-process TLS settings in the gear. The broker URL is checked
    /// against the policy once here, so a URL it refuses stops start-up
    /// instead of failing each sign-in. Builds one client, so it needs a
    /// Tokio runtime.
    ///
    /// # Errors
    ///
    /// [`WorkerSignInSetupError::BrokerRefused`] when `tls` refuses the broker
    /// URL or the client cannot be built under it.
    pub fn with_broker_tls(mut self, tls: RestTls) -> Result<Self, WorkerSignInSetupError> {
        RestBroker::new(self.broker_url.as_str())
            .and_then(|broker| broker.with_tls(tls.clone()))
            .map_err(|source| WorkerSignInSetupError::BrokerRefused { source })?;
        self.broker_tls = tls;
        Ok(self)
    }

    /// Signs `tenant`'s client in: its token provider gets the first token,
    /// the authentication resolver validates it, the context must name a caller in
    /// `tenant`, and the broker client sends the provider's tokens.
    ///
    /// # Errors
    ///
    /// [`WorkerIdentityError`] with the tenant, the client id and the kind of
    /// failure. The token provider is shut down before the error returns.
    pub async fn sign_in(
        &self,
        tenant: &WorkerTenant,
    ) -> Result<WorkerIdentity, WorkerIdentityError> {
        let tokens = TokenProvider::new(self.issuer.client_config(tenant))
            .map_err(|error| WorkerIdentityError::of(tenant, error.into()))?;
        match self.identify(tenant.tenant_id(), &tokens).await {
            Ok((context, broker)) => Ok(WorkerIdentity {
                tenant_id: tenant.tenant_id(),
                context,
                broker,
                tokens,
            }),
            Err(kind) => {
                tokens.shutdown().await;
                Err(WorkerIdentityError::of(tenant, kind))
            }
        }
    }

    /// The first token's context, checked, and the broker client that sends
    /// the provider's tokens. One token serves both.
    async fn identify(
        &self,
        tenant_id: Uuid,
        tokens: &TokenProvider,
    ) -> Result<(SecurityContext, Arc<dyn EventBrokerApi>), SignInFailure> {
        let token = tokens.get().await?;
        let context = self.authn.authenticate(token.expose()).await?;
        Self::check_identity(&context, tenant_id)?;
        let broker = RestBroker::new(self.broker_url.as_str())?
            .with_tls(self.broker_tls.clone())?
            .with_token_provider(tokens.clone())?;
        Ok((context, Arc::new(broker)))
    }

    /// A context is the tenant's worker only when it names a caller and a
    /// tenant, neither the nil UUID, and that tenant is the configured one.
    fn check_identity(context: &SecurityContext, tenant_id: Uuid) -> Result<(), SignInFailure> {
        if context.is_anonymous() || context.subject_tenant_id() != tenant_id {
            return Err(SignInFailure::NotAccepted);
        }
        Ok(())
    }
}

/// One tenant's signed-in worker client: its context, its broker client, and
/// the token provider both use.
pub struct WorkerIdentity {
    /// The configured tenant, the one the context names.
    pub tenant_id: Uuid,
    /// The context the authentication resolver returned for the first token. Its own
    /// token is never sent: `broker` sends the provider's current one.
    pub context: SecurityContext,
    /// Sends the provider's current token on every request.
    pub broker: Arc<dyn EventBrokerApi>,
    tokens: TokenProvider,
}

impl fmt::Debug for WorkerIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerIdentity")
            .field("tenant_id", &self.tenant_id)
            .field("context", &self.context)
            .finish_non_exhaustive()
    }
}

impl WorkerIdentity {
    /// Stops the token provider this identity and its broker client share.
    pub async fn shutdown(&self) {
        self.tokens.shutdown().await;
    }
}

/// Why one tenant's sign-in failed. Safe to log: it holds no secret and none
/// of the identity provider's text.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("worker sign-in for tenant {tenant_id} as client {client_id} failed: {kind}")]
pub struct WorkerIdentityError {
    /// The tenant the client signs in for.
    pub tenant_id: Uuid,
    /// The client the token was asked for.
    pub client_id: String,
    /// What went wrong.
    pub kind: SignInFailure,
}

impl WorkerIdentityError {
    fn of(tenant: &WorkerTenant, kind: SignInFailure) -> Self {
        Self {
            tenant_id: tenant.tenant_id(),
            client_id: tenant.client_id().to_owned(),
            kind,
        }
    }
}

/// The kind of a failed sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SignInFailure {
    /// The identity provider answered the discovery or token request with this
    /// HTTP status, for example 401 for a refused client or a wrong secret.
    #[error("refused (HTTP {status})")]
    Refused { status: u16 },
    /// The discovery or token request got no HTTP answer: no connection, a TLS
    /// failure or a timeout.
    #[error("unreachable")]
    Unreachable,
    /// The identity provider's answer was not a usable token, or the token
    /// provider or the broker client could not be built from the configuration.
    #[error("invalid-response")]
    InvalidResponse,
    /// The authentication resolver refused the token, or the token names no caller or
    /// another tenant than the configured one.
    #[error("not-accepted")]
    NotAccepted,
    /// Discovery is pending, the resolver is unavailable or the call timed out.
    #[error("authn-unavailable")]
    AuthnUnavailable,
    /// The resolver call failed or produced an unusable response.
    #[error("authn-failed")]
    AuthnFailed,
}

impl From<AuthNError> for SignInFailure {
    fn from(error: AuthNError) -> Self {
        match error {
            AuthNError::InvalidToken => Self::NotAccepted,
            AuthNError::Unavailable => Self::AuthnUnavailable,
            _ => Self::AuthnFailed,
        }
    }
}

impl From<TokenError> for SignInFailure {
    fn from(error: TokenError) -> Self {
        match error {
            TokenError::HttpStatus { status, .. } => Self::Refused {
                status: status.as_u16(),
            },
            TokenError::Http(_) => Self::Unreachable,
            _ => Self::InvalidResponse,
        }
    }
}

/// `RestBroker::new`, `with_tls` and `with_token_provider` do no I/O: they fail
/// only when the local HTTP client cannot be built, reported as an invalid
/// response. The TLS policy refused no broker URL here: `with_broker_tls`
/// checked it at start-up.
impl From<EventBrokerError> for SignInFailure {
    fn from(_: EventBrokerError) -> Self {
        Self::InvalidResponse
    }
}

/// A token issuer the worker cannot sign in with, found at start-up.
#[derive(Debug, thiserror::Error)]
pub enum WorkerSignInSetupError {
    #[error(
        "worker_token_issuer.ca_certificate_paths: {} cannot be read as PEM: {reason}",
        .path.display()
    )]
    UnreadableCa {
        path: PathBuf,
        /// What is wrong with the file. The parse error itself is dropped: it
        /// repeats the offending line, which is key material when the path
        /// names a key file by mistake.
        reason: String,
    },
    #[error(
        "worker_token_issuer.ca_certificate_paths: {} holds no certificate",
        .path.display()
    )]
    EmptyCa { path: PathBuf },
    /// The TLS policy refuses `broker_url`, or no broker client can be built
    /// under it. The reason never quotes the URL.
    #[error("broker_url: the broker client cannot be built under the TLS settings: {source}")]
    BrokerRefused {
        #[source]
        source: EventBrokerError,
    },
}

#[cfg(test)]
#[path = "identity_tests.rs"]
mod identity_tests;
