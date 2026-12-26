//! Servers and clients for the tests of the REST clients.
#![allow(
    dead_code,
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "each test binary uses a part of it, and a failed step is a failed test"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::http::Response;
use identity_resolver_sdk::testing::{MockIdentityDirectory, MockIdentityResolver};
use identity_resolver_sdk::{
    GetDirectGroupIdsRequest, GetGroupStateRequest, GetGroupsRequest, GetUsersRequest,
    IdentityDirectoryApi, IdentityDirectoryApiRestClient, IdentityDirectoryApiRestResolvingClient,
    IdentityResolverApi, IdentityResolverApiRestClient, IdentityResolverApiRestResolvingClient,
    IsUserInTenantRequest, TenantId, UserGroupId, UserId, UserRef,
    register_identity_directory_api_rest_routes, register_identity_resolver_api_rest_routes,
};
use secrecy::SecretString;
use toolkit::api::OpenApiRegistryImpl;
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::config::{ClientConfig, CredentialState, InternalTokenProvider};
use toolkit_contract::runtime::resolving::{EndpointResolver, ResolveError};
use toolkit_contract::wiring::ClientTuning;
use toolkit_http_middleware::{internal_auth_middleware, security_context_middleware};
use toolkit_security::{
    AuthNError, BearerAuthenticator, PlatformSecurityContext, SecurityContext,
    SharedSecretInternalAuthenticator,
};
use uuid::Uuid;

pub const GEAR: &str = "identity-resolver";
pub const TOKEN: &str = "the-token-of-the-workload";
pub const TENANT: TenantId = TenantId(Uuid::from_u128(0x7e4a_0001));
pub const USER: UserId = UserId(Uuid::from_u128(0x000a_11ce_0001));
pub const GROUP: UserGroupId = UserGroupId(Uuid::from_u128(0x6e0_0001));

pub fn direct() -> GetDirectGroupIdsRequest {
    GetDirectGroupIdsRequest::new(UserRef::new(TENANT, USER))
}

pub fn group_state() -> GetGroupStateRequest {
    GetGroupStateRequest::new(TENANT, GROUP)
}

pub fn ctx() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

/// The bearer of the viewer of [`viewer`].
pub const BEARER: &str = "the-bearer-of-the-viewer";
pub const VIEWER: Uuid = Uuid::from_u128(0x51ee_0001);

/// Somebody of [`TENANT`] with the bearer `bearer`.
pub fn viewer_with(bearer: &str) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(VIEWER)
        .subject_tenant_id(TENANT.0)
        .bearer_token(bearer.to_owned())
        .build()
        .unwrap()
}

pub fn viewer() -> SecurityContext {
    viewer_with(BEARER)
}

pub fn users() -> GetUsersRequest {
    GetUsersRequest::new(TENANT, [USER])
}

pub fn groups() -> GetGroupsRequest {
    GetGroupsRequest::new(TENANT, [GROUP])
}

pub fn in_tenant() -> IsUserInTenantRequest {
    IsUserInTenantRequest::new(UserRef::new(TENANT, USER))
}

/// Knows [`BEARER`] and nothing else.
struct Bearers;

impl BearerAuthenticator for Bearers {
    async fn authenticate(&self, token: &str) -> Result<SecurityContext, AuthNError> {
        if token == BEARER {
            Ok(viewer())
        } else {
            Err(AuthNError::InvalidToken)
        }
    }
}

/// Serves `app` on a free port until the end of the test.
pub async fn listen(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// The routes of both contracts, each behind the check of its plane.
pub async fn both(
    service: &Arc<MockIdentityResolver>,
    viewed: &Arc<MockIdentityDirectory>,
) -> String {
    let directory = register_identity_directory_api_rest_routes(
        Router::new(),
        &OpenApiRegistryImpl::new(),
        Arc::clone(viewed) as Arc<dyn IdentityDirectoryApi>,
    )
    .layer(axum::middleware::from_fn_with_state(
        Arc::new(Bearers),
        security_context_middleware::<Bearers>,
    ));
    listen(resolver_routes(service).merge(directory)).await
}

/// The routes of the resolver over `service`, behind the token check of the platform.
pub async fn resolver(service: &Arc<MockIdentityResolver>) -> String {
    listen(resolver_routes(service)).await
}

fn resolver_routes(service: &Arc<MockIdentityResolver>) -> Router {
    let secret = SecretString::from(TOKEN.to_owned());
    let tokens = SharedSecretInternalAuthenticator::try_new(secret, "consumer".to_owned()).unwrap();
    register_identity_resolver_api_rest_routes(
        Router::new(),
        &OpenApiRegistryImpl::new(),
        Arc::clone(service) as Arc<dyn IdentityResolverApi>,
    )
    .layer(axum::middleware::from_fn_with_state(
        Arc::new(tokens),
        internal_auth_middleware::<SharedSecretInternalAuthenticator>,
    ))
}

/// A peer that gives one fixed answer on every path, and how often it was asked.
pub async fn peer(
    status: u16,
    headers: &'static [(&'static str, &'static str)],
    body: impl Into<String>,
) -> (String, Arc<AtomicUsize>) {
    let asked = Arc::new(AtomicUsize::new(0));
    let (counter, body) = (Arc::clone(&asked), body.into());
    let app = Router::new().fallback(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        let mut response = Response::builder().status(status);
        for (name, value) in headers {
            response = response.header(*name, *value);
        }
        let response = response.body(axum::body::Body::from(body.clone())).unwrap();
        async move { response }
    });
    (listen(app).await, asked)
}

/// A directory with one fixed endpoint.
pub struct Fixed(pub String);

#[async_trait]
impl EndpointResolver for Fixed {
    async fn resolve_endpoint(&self, _gear: &str) -> Result<Option<String>, ResolveError> {
        Ok(Some(self.0.clone()))
    }
}

pub type Client = Arc<dyn IdentityResolverApi>;
pub type Directory = Arc<dyn IdentityDirectoryApi>;

pub fn provider(token: &'static str) -> InternalTokenProvider {
    InternalTokenProvider::new(move || {
        CredentialState::Available(SecretString::from(token.to_owned()))
    })
}

fn tuning(token: &'static str, timeout: Option<Duration>) -> ClientTuning {
    ClientTuning {
        require_tls: Some(false),
        timeout,
        ..ClientTuning::default()
    }
    .with_internal_token_provider(Some(provider(token)))
}

/// A resolving client over `directory`, without TLS.
pub fn resolving(directory: Arc<dyn EndpointResolver>, timeout: Option<Duration>) -> Client {
    Arc::new(IdentityResolverApiRestResolvingClient::new(
        directory,
        GEAR,
        tuning(TOKEN, timeout),
    ))
}

/// The same for the directory. It could present the workload credential too.
pub fn directory_resolving(
    directory: Arc<dyn EndpointResolver>,
    timeout: Option<Duration>,
) -> Directory {
    Arc::new(IdentityDirectoryApiRestResolvingClient::new(
        directory,
        GEAR,
        tuning(TOKEN, timeout),
    ))
}

/// Both clients of the directory on `endpoint`. Each could present the workload
/// credential too.
pub fn directories(endpoint: &str) -> [(&'static str, Directory); 2] {
    let config = ClientConfig::new(endpoint)
        .with_require_tls(false)
        .with_internal_token_provider(Some(provider(TOKEN)));
    [
        (
            "directory, fixed",
            Arc::new(IdentityDirectoryApiRestClient::new(config).unwrap()),
        ),
        (
            "directory, resolving",
            directory_resolving(Arc::new(Fixed(endpoint.to_owned())), None),
        ),
    ]
}

/// The errors of all three operations of `client` for `ctx`. An answer fails the
/// test.
pub async fn directory_errors(
    client: &Directory,
    ctx: &SecurityContext,
    case: &str,
) -> [CanonicalError; 3] {
    let found_users = client.get_users(ctx.clone(), users()).await;
    let found_groups = client.get_groups(ctx.clone(), groups()).await;
    let verified = client.is_user_in_tenant(ctx.clone(), in_tenant()).await;
    match (found_users, found_groups, verified) {
        (Err(users), Err(groups), Err(verified)) => [users, groups, verified],
        (users, groups, verified) => {
            panic!("{case}: an answer: {users:?}, {groups:?}, {verified:?}")
        }
    }
}

/// The clients of the complete facts for `endpoint` with this source of the workload
/// credential.
pub fn clients_with_provider(
    endpoint: &str,
    provider: Option<InternalTokenProvider>,
) -> [(&'static str, Client); 2] {
    let config = ClientConfig::new(endpoint)
        .with_require_tls(false)
        .with_internal_token_provider(provider.clone());
    let fixed = IdentityResolverApiRestClient::new(config).expect("a client");
    let tuning = ClientTuning {
        require_tls: Some(false),
        ..ClientTuning::default()
    };
    let resolving = IdentityResolverApiRestResolvingClient::new(
        Arc::new(Fixed(endpoint.to_owned())),
        GEAR,
        tuning.with_internal_token_provider(provider),
    );
    [
        ("fixed", Arc::new(fixed)),
        ("resolving", Arc::new(resolving)),
    ]
}

/// The clients of the complete facts for `endpoint` with this workload credential.
pub fn clients_with(endpoint: &str, token: &'static str) -> [(&'static str, Client); 2] {
    clients_with_provider(endpoint, Some(provider(token)))
}

/// Both clients on `endpoint`, with the right token.
pub fn clients(endpoint: &str) -> [(&'static str, Client); 2] {
    clients_with(endpoint, TOKEN)
}

/// The errors of both operations of `client`. An answer fails the test: whatever
/// the test does to the peer, it must never look like one.
#[track_caller]
pub fn errors(client: &Client, case: &str) -> impl Future<Output = [CanonicalError; 2]> + use<> {
    let (client, case) = (Arc::clone(client), case.to_owned());
    async move {
        let groups = client.get_direct_group_ids(ctx(), direct()).await;
        let state = client.get_group_state(ctx(), group_state()).await;
        match (groups, state) {
            (Err(groups), Err(state)) => [groups, state],
            (groups, state) => panic!("{case}: an answer: {groups:?}, {state:?}"),
        }
    }
}
