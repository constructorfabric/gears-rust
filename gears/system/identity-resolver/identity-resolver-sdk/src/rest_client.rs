//! REST clients for both contracts (identity-resolver DESIGN 3.3).
//!
//! Whatever goes wrong between the caller and the resolver is an error. It is never
//! an empty set, an absent group or a missing record. [`transport`] turns each failure
//! into one of the documented categories with a fixed text, so nothing that a peer
//! sends gets to a caller.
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
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use transport::{Contract, Credential, Transport, internal, map_error};

use crate::contract::IdentityResolverApi;
use crate::directory::{
    GetGroupsRequest, GetGroupsResponse, GetUsersRequest, GetUsersResponse, IdentityDirectoryApi,
    IsUserInTenantRequest, IsUserInTenantResponse, require_viewer,
};
use crate::models::{
    GetDirectGroupIdsRequest, GetDirectGroupIdsResponse, GetGroupStateRequest,
    GetGroupStateResponse,
};

/// The shortest time between two warnings about an endpoint that is refused, or about a
/// credential that is not there: each call meets it again.
const WARNING_THROTTLE: Duration = Duration::from_secs(10);

/// The way to the resolver for one contract.
enum Connection {
    /// One endpoint from the configuration.
    Fixed(Arc<Transport>),
    /// The endpoint that the service directory names.
    Resolving(Box<DirectoryResolvingClient<Transport>>),
}

impl Connection {
    fn fixed(
        contract: &'static Contract,
        config: ClientConfig,
    ) -> Result<Self, toolkit_http::HttpError> {
        let no_credential = Arc::new(ThrottledLog::new(WARNING_THROTTLE));
        let transport = Transport::new(contract, config, no_credential)?;
        Ok(Self::Fixed(Arc::new(transport)))
    }

    fn resolving(
        contract: &'static Contract,
        resolver: Arc<dyn EndpointResolver>,
        from_gear: impl Into<String>,
        tuning: ClientTuning,
    ) -> Self {
        // One of each for all endpoints: the service directory can name another one with
        // each call.
        let warning = ThrottledLog::new(WARNING_THROTTLE);
        let no_credential = Arc::new(ThrottledLog::new(WARNING_THROTTLE));
        let connect = move |config| {
            Transport::new(contract, config, Arc::clone(&no_credential)).map_err(|err| {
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

    async fn get_direct_group_ids(
        &self,
        req: &GetDirectGroupIdsRequest,
    ) -> Result<GetDirectGroupIdsResponse, CanonicalError> {
        req.validate()?;
        let transport = self.transport().await?;
        let workload = transport.workload()?;
        let call = transport.call("get_direct_group_ids", workload, req);
        let answer: GetDirectGroupIdsResponse = call.await?;
        answer.check().map_err(|_| internal())?;
        Ok(answer)
    }

    async fn get_group_state(
        &self,
        req: &GetGroupStateRequest,
    ) -> Result<GetGroupStateResponse, CanonicalError> {
        req.validate()?;
        let transport = self.transport().await?;
        let workload = transport.workload()?;
        let call = transport.call("get_group_state", workload, req);
        let answer: GetGroupStateResponse = call.await?;
        answer.check().map_err(|_| internal())?;
        Ok(answer)
    }

    async fn get_users(
        &self,
        ctx: &SecurityContext,
        req: GetUsersRequest,
    ) -> Result<GetUsersResponse, CanonicalError> {
        require_viewer(ctx)?;
        req.validate()?;
        let (viewer, req) = (Credential::of_viewer(ctx)?, req.without_repeats());
        let transport = self.transport().await?;
        let answer: GetUsersResponse = transport.call("get_users", viewer, &req).await?;
        answer.check(&req).map_err(|_| internal())?;
        Ok(answer)
    }

    async fn get_groups(
        &self,
        ctx: &SecurityContext,
        req: GetGroupsRequest,
    ) -> Result<GetGroupsResponse, CanonicalError> {
        require_viewer(ctx)?;
        req.validate()?;
        let (viewer, req) = (Credential::of_viewer(ctx)?, req.without_repeats());
        let transport = self.transport().await?;
        let answer: GetGroupsResponse = transport.call("get_groups", viewer, &req).await?;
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
        let viewer = Credential::of_viewer(ctx)?;
        let transport = self.transport().await?;
        transport.call("is_user_in_tenant", viewer, req).await
    }
}

/// [`IdentityResolverApi`] over REST at a fixed endpoint.
///
/// The endpoint must be `https`, unless `ClientConfig::with_require_tls(false)`
/// allows plain text. Nothing is sent without the workload credential of the process: a
/// call is `Unauthenticated` when there is none, and `ServiceUnavailable` when there is
/// none now.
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
        let connection = Connection::fixed(&transport::RESOLVER, config)?;
        Ok(Self { connection })
    }
}

/// [`IdentityResolverApi`] over REST at the endpoint that the service directory
/// names for the resolver. `#[toolkit::consumes]` builds it for a consumer
/// without a resolver in its own process.
///
/// The endpoint must be `https`, unless `require_tls: false` in the settings of
/// the consumer allows plain text. Each call to a refused endpoint is
/// `ServiceUnavailable`, and a warning says why.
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
        let connection = Connection::resolving(&transport::RESOLVER, resolver, from_gear, tuning);
        Self { connection }
    }
}

/// [`IdentityDirectoryApi`] over REST at a fixed endpoint.
///
/// It sends the bearer of the viewer and never the credential of the process. A
/// context without a bearer is `Unauthenticated`, and nothing is sent. The endpoint
/// must be `https`, as for [`IdentityResolverApiRestClient`].
pub struct IdentityDirectoryApiRestClient {
    connection: Connection,
}

impl IdentityDirectoryApiRestClient {
    /// A client for the endpoint in `config`.
    ///
    /// # Errors
    ///
    /// As [`IdentityResolverApiRestClient::new`].
    pub fn new(config: ClientConfig) -> Result<Self, toolkit_http::HttpError> {
        let connection = Connection::fixed(&transport::DIRECTORY, config)?;
        Ok(Self { connection })
    }
}

/// [`IdentityDirectoryApi`] over REST at the endpoint that the service directory
/// names for the resolver, as [`IdentityResolverApiRestResolvingClient`]. The
/// credential is that of [`IdentityDirectoryApiRestClient`].
pub struct IdentityDirectoryApiRestResolvingClient {
    connection: Connection,
}

impl IdentityDirectoryApiRestResolvingClient {
    /// A client that finds `from_gear` through `resolver`.
    #[must_use]
    pub fn new(
        resolver: Arc<dyn EndpointResolver>,
        from_gear: impl Into<String>,
        tuning: ClientTuning,
    ) -> Self {
        let connection = Connection::resolving(&transport::DIRECTORY, resolver, from_gear, tuning);
        Self { connection }
    }
}

/// Implements [`IdentityResolverApi`] for a client over its [`Connection`].
macro_rules! resolver_client {
    ($client:ty) => {
        #[async_trait]
        impl IdentityResolverApi for $client {
            async fn get_direct_group_ids(
                &self,
                _ctx: PlatformSecurityContext,
                req: GetDirectGroupIdsRequest,
            ) -> Result<GetDirectGroupIdsResponse, CanonicalError> {
                self.connection.get_direct_group_ids(&req).await
            }

            async fn get_group_state(
                &self,
                _ctx: PlatformSecurityContext,
                req: GetGroupStateRequest,
            ) -> Result<GetGroupStateResponse, CanonicalError> {
                self.connection.get_group_state(&req).await
            }
        }
    };
}

resolver_client!(IdentityResolverApiRestClient);
resolver_client!(IdentityResolverApiRestResolvingClient);

/// Implements [`IdentityDirectoryApi`] for a client over its [`Connection`].
macro_rules! directory_client {
    ($client:ty) => {
        #[async_trait]
        impl IdentityDirectoryApi for $client {
            async fn get_users(
                &self,
                ctx: SecurityContext,
                req: GetUsersRequest,
            ) -> Result<GetUsersResponse, CanonicalError> {
                self.connection.get_users(&ctx, req).await
            }

            async fn get_groups(
                &self,
                ctx: SecurityContext,
                req: GetGroupsRequest,
            ) -> Result<GetGroupsResponse, CanonicalError> {
                self.connection.get_groups(&ctx, req).await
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

directory_client!(IdentityDirectoryApiRestClient);
directory_client!(IdentityDirectoryApiRestResolvingClient);
