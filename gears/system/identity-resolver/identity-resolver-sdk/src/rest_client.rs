//! REST clients of the contract (identity-resolver DESIGN 3.3).
//!
//! Whatever goes wrong between the caller and the resolver is an error. It is never
//! an empty answer or a missing record. [`transport`] turns each failure into one of
//! the documented categories with a fixed text, so nothing that a peer sends gets to a
//! caller.
//!
//! Each call is one attempt. A caller that wants another one makes another call.

mod transport;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use toolkit::telemetry::ThrottledLog;
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_contract::runtime::resolving::{DirectoryResolvingClient, EndpointResolver};
use toolkit_contract::runtime::transport_error::TransportError;
use toolkit_contract::wiring::ClientTuning;
use toolkit_security::SecurityContext;
use transport::{Transport, bearer_of, internal, map_error};

use crate::contract::IdentityResolverApi;
use crate::models::{
    GetUsersRequest, GetUsersResponse, IsUserInTenantRequest, IsUserInTenantResponse,
};
use crate::viewer::require_viewer;

/// The shortest time between two warnings about an endpoint that is refused: each call
/// meets it again.
const WARNING_THROTTLE: Duration = Duration::from_secs(10);

/// The way to the resolver.
enum Connection {
    /// One endpoint from the configuration.
    Fixed(Arc<Transport>),
    /// The endpoint that the service directory names.
    Resolving(Box<DirectoryResolvingClient<Transport>>),
}

impl Connection {
    fn fixed(config: ClientConfig) -> Result<Self, toolkit_http::HttpError> {
        Ok(Self::Fixed(Arc::new(Transport::new(config)?)))
    }

    fn resolving(
        resolver: Arc<dyn EndpointResolver>,
        from_gear: impl Into<String>,
        tuning: ClientTuning,
    ) -> Self {
        // One for all endpoints: the service directory can name another one with each
        // call.
        let warning = ThrottledLog::new(WARNING_THROTTLE);
        let connect = move |config| {
            Transport::new(config).map_err(|err| {
                let refused = matches!(err, toolkit_http::HttpError::InvalidScheme { .. });
                if refused && warning.should_log() {
                    tracing::warn!(
                        "the endpoint of the identity resolver is not https: no call is sent; use \
                         https, or allow plain text with `require_tls: false`"
                    );
                }
                TransportError::network(err)
            })
        };
        let client = DirectoryResolvingClient::new(resolver, from_gear, tuning, connect);
        Self::Resolving(Box::new(client))
    }

    async fn transport(&self) -> Result<Arc<Transport>, CanonicalError> {
        match self {
            Self::Fixed(transport) => Ok(Arc::clone(transport)),
            Self::Resolving(client) => client.resolved().await.map_err(map_error),
        }
    }

    async fn get_users(
        &self,
        ctx: &SecurityContext,
        req: GetUsersRequest,
    ) -> Result<GetUsersResponse, CanonicalError> {
        require_viewer(ctx)?;
        req.validate()?;
        let (bearer, req) = (bearer_of(ctx)?, req.without_repeats());
        let transport = self.transport().await?;
        let answer: GetUsersResponse = transport.call("get_users", bearer, &req).await?;
        answer.check(&req).map_err(|_| internal())?;
        Ok(answer)
    }

    async fn is_user_in_tenant(
        &self,
        ctx: &SecurityContext,
        req: &IsUserInTenantRequest,
    ) -> Result<IsUserInTenantResponse, CanonicalError> {
        require_viewer(ctx)?;
        req.validate()?;
        let bearer = bearer_of(ctx)?;
        let transport = self.transport().await?;
        transport.call("is_user_in_tenant", bearer, req).await
    }
}

/// [`IdentityResolverApi`] over REST at a fixed endpoint.
///
/// It sends the bearer of the viewer and never a credential of the process. A context
/// without a bearer is `Unauthenticated` (`IDENTITY_RESOLVER_NO_BEARER`), and nothing is
/// sent. The endpoint must be
/// `https`, unless `ClientConfig::with_require_tls(false)` allows plain text.
pub struct IdentityResolverApiRestClient {
    connection: Connection,
}

impl IdentityResolverApiRestClient {
    /// A client for the endpoint in `config`.
    ///
    /// # Errors
    ///
    /// `HttpError::InvalidScheme` for a plain text endpoint that `config` does
    /// not allow. Any other error comes from building the HTTP client.
    pub fn new(config: ClientConfig) -> Result<Self, toolkit_http::HttpError> {
        let connection = Connection::fixed(config)?;
        Ok(Self { connection })
    }
}

/// [`IdentityResolverApi`] over REST at the endpoint that the service directory
/// names for the resolver. `#[toolkit::consumes]` builds it for a consumer
/// without a resolver in its own process.
///
/// The credential is that of [`IdentityResolverApiRestClient`]. The endpoint must be
/// `https`, unless `require_tls: false` in the settings of the consumer allows plain
/// text. Each call to a refused endpoint is `ServiceUnavailable`, and a warning says
/// why.
pub struct IdentityResolverApiRestResolvingClient {
    connection: Connection,
}

impl IdentityResolverApiRestResolvingClient {
    /// A client that finds `from_gear` through `resolver`.
    #[must_use]
    pub fn new(
        resolver: Arc<dyn EndpointResolver>,
        from_gear: impl Into<String>,
        tuning: ClientTuning,
    ) -> Self {
        let connection = Connection::resolving(resolver, from_gear, tuning);
        Self { connection }
    }
}

/// Implements [`IdentityResolverApi`] for a client over its [`Connection`].
macro_rules! client {
    ($client:ty) => {
        #[async_trait]
        impl IdentityResolverApi for $client {
            async fn get_users(
                &self,
                ctx: SecurityContext,
                req: GetUsersRequest,
            ) -> Result<GetUsersResponse, CanonicalError> {
                self.connection.get_users(&ctx, req).await
            }

            async fn is_user_in_tenant(
                &self,
                ctx: SecurityContext,
                req: IsUserInTenantRequest,
            ) -> Result<IsUserInTenantResponse, CanonicalError> {
                self.connection.is_user_in_tenant(&ctx, &req).await
            }
        }
    };
}

client!(IdentityResolverApiRestClient);
client!(IdentityResolverApiRestResolvingClient);
