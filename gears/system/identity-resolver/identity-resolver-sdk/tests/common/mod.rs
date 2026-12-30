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
use identity_resolver_sdk::testing::MockIdentityResolver;
use identity_resolver_sdk::{
    GetUsersRequest, IdentityResolverApi, IdentityResolverApiRestClient,
    IdentityResolverApiRestResolvingClient, IsUserInTenantRequest, TenantId, UserId,
    register_identity_resolver_api_rest_routes,
};
use secrecy::SecretString;
use toolkit::api::OpenApiRegistryImpl;
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::config::{ClientConfig, CredentialState, InternalTokenProvider};
use toolkit_contract::runtime::resolving::{EndpointResolver, ResolveError};
use toolkit_contract::wiring::ClientTuning;
use toolkit_http_middleware::security_context_middleware;
use toolkit_security::{AuthNError, BearerAuthenticator, SecurityContext};
use uuid::Uuid;

pub const GEAR: &str = "identity-resolver";
/// The credential of the process of the clients. No call presents it.
pub const TOKEN: &str = "the-token-of-the-workload";
pub const TENANT: TenantId = TenantId(Uuid::from_u128(0x7e4a_0001));
pub const USER: UserId = UserId(Uuid::from_u128(0x000a_11ce_0001));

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

pub fn in_tenant() -> IsUserInTenantRequest {
    IsUserInTenantRequest::new(TENANT, USER)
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

/// The routes of the contract over `service`, behind the check of the bearer.
pub async fn serve(service: &Arc<MockIdentityResolver>) -> String {
    let routes = register_identity_resolver_api_rest_routes(
        Router::new(),
        &OpenApiRegistryImpl::new(),
        Arc::clone(service) as Arc<dyn IdentityResolverApi>,
    )
    .layer(axum::middleware::from_fn_with_state(
        Arc::new(Bearers),
        security_context_middleware::<Bearers>,
    ));
    listen(routes).await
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

/// A service directory with one fixed endpoint.
pub struct Fixed(pub String);

#[async_trait]
impl EndpointResolver for Fixed {
    async fn resolve_endpoint(&self, _gear: &str) -> Result<Option<String>, ResolveError> {
        Ok(Some(self.0.clone()))
    }
}

pub type Client = Arc<dyn IdentityResolverApi>;

/// Where the credential of the process comes from: always [`TOKEN`].
pub fn workload() -> InternalTokenProvider {
    InternalTokenProvider::new(|| CredentialState::Available(SecretString::from(TOKEN.to_owned())))
}

/// A resolving client over `directory`, without TLS. It could present the credential
/// of the process too.
pub fn resolving(directory: Arc<dyn EndpointResolver>, timeout: Option<Duration>) -> Client {
    let tuning = ClientTuning {
        require_tls: Some(false),
        timeout,
        ..ClientTuning::default()
    };
    Arc::new(IdentityResolverApiRestResolvingClient::new(
        directory,
        GEAR,
        tuning.with_internal_token_provider(Some(workload())),
    ))
}

/// Both clients on `endpoint`. Each could present the credential of the process too.
pub fn clients(endpoint: &str) -> [(&'static str, Client); 2] {
    let config = ClientConfig::new(endpoint)
        .with_require_tls(false)
        .with_internal_token_provider(Some(workload()));
    [
        (
            "fixed",
            Arc::new(IdentityResolverApiRestClient::new(config).unwrap()),
        ),
        (
            "resolving",
            resolving(Arc::new(Fixed(endpoint.to_owned())), None),
        ),
    ]
}

/// The errors of both operations of `client` for `ctx`. An answer fails the test:
/// whatever the test does to the peer, it must never look like one.
pub async fn errors(client: &Client, ctx: &SecurityContext, case: &str) -> [CanonicalError; 2] {
    let found = client.get_users(ctx.clone(), users()).await;
    let verified = client.is_user_in_tenant(ctx.clone(), in_tenant()).await;
    match (found, verified) {
        (Err(found), Err(verified)) => [found, verified],
        (found, verified) => panic!("{case}: an answer: {found:?}, {verified:?}"),
    }
}
