#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! Who a gRPC server built per the out-of-process docs acts for.
//!
//! The OoP design (`docs/arch/toolkit-oop/DESIGN.md` §1.1 item 4, ADR
//! `cpt-cf-adr-two-plane-auth`) carries the tenant-plane identity across a
//! process boundary only as the caller's bearer, which each hop re-validates;
//! `encode_bin`/`decode_bin` are for in-process gRPC metadata only. These tests
//! build the servers exactly as the guides show and check what they accept:
//!
//! - `docs/web-docs/build-with-gears/out-of-process.md`: the client sends the
//!   bearer with `attach_bearer`; the service re-validates it with a
//!   `BearerAuthenticator` and takes the subject and tenant from the result;
//!   it is served behind grpc-hub's `InternalAuthGrpcLayer` (`permissive`, as
//!   the guide requires for a tenant-plane service);
//! - `docs/toolkit_unified_system/09_oop_grpc_sdk_pattern.md` "Gear
//!   registration with gRPC": the gear registers its server with grpc-hub
//!   and starts no tonic server of its own. The tests do not go through
//!   `GrpcServiceCapability`: they install the layer grpc-hub puts in front of
//!   every service (`InternalAuthGrpcLayer`, `required`) on a tonic server
//!   directly, so they cover that layer's behaviour, not the hub's wiring.
//!
//! The patterns the guides showed before are kept as negative controls: they
//! act for an identity nobody authenticated, or answer a call with no
//! credential, so the assertions here would catch them.
//!
//! Everything runs on 127.0.0.1 with the example's own proto and the toolkit's
//! own layer and shared-secret authenticator.

use std::future::Future;
use std::sync::{Arc, Mutex};

use calculator_sdk::proto::calculator_service_client::CalculatorServiceClient;
use calculator_sdk::{AddRequest, AddResponse, CalculatorService, CalculatorServiceServer};
use secrecy::SecretString;
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::{Channel, Server};
use tonic::{Code, Request, Response, Status};
use toolkit_security::{
    AuthNError, BearerAuthenticator, DynBearerAuthenticator, DynInternalAuthenticator,
    SecurityContext, SharedSecretInternalAuthenticator,
};
use toolkit_transport_grpc::{
    InternalAuthEnforcement, InternalAuthGrpcLayer, attach_bearer, attach_internal_token_grpc,
    attach_secctx, extract_secctx,
};
use uuid::Uuid;

/// The platform-plane credential the hub's layer accepts in these tests.
const PLATFORM_SECRET: &str = "platform-plane-test-secret";

/// The one bearer the test `AuthN` resolver accepts, and whom it names.
const VALID_BEARER: &str = "valid-user-bearer";
const AUTH_USER: Uuid = Uuid::from_u128(0x0000_0000_0000_0000_0000_0000_0000_0a0a);
const AUTH_TENANT: Uuid = Uuid::from_u128(0xaaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa);

/// Bearers on which the resolver fails instead of judging the token.
const BACKEND_DOWN_BEARER: &str = "resolver-unavailable";
const BACKEND_FAILING_BEARER: &str = "resolver-failing";

/// A user and tenant nobody authenticated: the caller just names them.
const NAMED_USER: Uuid = Uuid::from_u128(0x0000_0000_0000_0000_0000_0000_0000_0b0b);
const NAMED_TENANT: Uuid = Uuid::from_u128(0xbbbb_bbbb_bbbb_bbbb_bbbb_bbbb_bbbb_bbbb);

type ActedFor = Arc<Mutex<Option<(Uuid, Uuid)>>>;

/// Stands in for `AuthNResolverBearerAuthenticator`: re-validates the token
/// and returns the context it names.
struct TestResolver;

impl BearerAuthenticator for TestResolver {
    fn authenticate(
        &self,
        token: &str,
    ) -> impl Future<Output = Result<SecurityContext, AuthNError>> + Send {
        let outcome = match token {
            VALID_BEARER => Ok(()),
            BACKEND_DOWN_BEARER => Err(AuthNError::Unavailable),
            BACKEND_FAILING_BEARER => Err(AuthNError::Other("resolver failed".to_owned())),
            _ => Err(AuthNError::InvalidToken),
        };
        async move {
            outcome?;
            SecurityContext::builder()
                .subject_id(AUTH_USER)
                .subject_tenant_id(AUTH_TENANT)
                .build()
                .map_err(|e| AuthNError::Other(e.to_string()))
        }
    }
}

/// The domain the tutorial's service calls with the caller's context. It
/// records whom it acted for.
#[derive(Default)]
struct Service {
    acted_for: ActedFor,
}

impl Service {
    fn add(&self, ctx: &SecurityContext, a: i64, b: i64) -> i64 {
        *self.acted_for.lock().unwrap() = Some((ctx.subject_id(), ctx.subject_tenant_id()));
        a + b
    }
}

/// The service as `out-of-process.md` shows it now.
struct CalculatorServiceImpl {
    service: Arc<Service>,
    authenticator: DynBearerAuthenticator,
}

impl CalculatorServiceImpl {
    fn new(service: Arc<Service>, authenticator: DynBearerAuthenticator) -> Self {
        Self {
            service,
            authenticator,
        }
    }
}

// The body is the guide's snippet, character for character.
#[tonic::async_trait]
impl CalculatorService for CalculatorServiceImpl {
    async fn add(&self, request: Request<AddRequest>) -> Result<Response<AddResponse>, Status> {
        let token = request
            .metadata()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(|| Status::unauthenticated("missing bearer"))?;
        let ctx = self
            .authenticator
            .authenticate(token)
            .await
            .map_err(|e| match e {
                AuthNError::InvalidToken => Status::unauthenticated("invalid bearer"),
                AuthNError::Unavailable => Status::unavailable("authentication unavailable"),
                // `AuthNError` is `#[non_exhaustive]`: anything else is not the caller's fault.
                _ => Status::internal("authentication failed"),
            })?;
        let req = request.into_inner();
        Ok(Response::new(AddResponse {
            sum: self.service.add(&ctx, req.a, req.b),
        }))
    }
}

/// Negative control: the service as `out-of-process.md` showed it before
/// ("extracts the `SecurityContext` from metadata and calls the domain").
#[derive(Default)]
struct OldTutorialServer {
    service: Arc<Service>,
}

#[tonic::async_trait]
impl CalculatorService for OldTutorialServer {
    async fn add(&self, request: Request<AddRequest>) -> Result<Response<AddResponse>, Status> {
        let ctx = extract_secctx(request.metadata())?;
        let req = request.into_inner();
        Ok(Response::new(AddResponse {
            sum: self.service.add(&ctx, req.a, req.b),
        }))
    }
}

/// Guide 09's server: no `SecurityContext` in the API (platform-plane).
#[derive(Clone, Default)]
struct Guide09Server;

#[tonic::async_trait]
impl CalculatorService for Guide09Server {
    async fn add(&self, request: Request<AddRequest>) -> Result<Response<AddResponse>, Status> {
        let req = request.into_inner();
        Ok(Response::new(AddResponse { sum: req.a + req.b }))
    }
}

/// grpc-hub's layer with a platform-plane authenticator and `enforcement`.
fn hub_layer(enforcement: InternalAuthEnforcement) -> InternalAuthGrpcLayer {
    let authenticator = SharedSecretInternalAuthenticator::try_new(
        SecretString::from(PLATFORM_SECRET),
        "platform-peer".to_owned(),
    )
    .expect("shared-secret authenticator");
    InternalAuthGrpcLayer::new(DynInternalAuthenticator::new(authenticator))
        .with_enforcement(enforcement)
}

/// Serve `svc` on a loopback port, behind `layer` when given (the layer
/// grpc-hub installs) or bare (the gear's own `Server::builder()`). Returns the
/// URI.
async fn serve<S>(svc: S, layer: Option<InternalAuthGrpcLayer>) -> String
where
    S: CalculatorService,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let uri = format!("http://{}", listener.local_addr().expect("addr"));
    let incoming = TcpListenerStream::new(listener);
    let server = CalculatorServiceServer::new(svc);
    match layer {
        Some(layer) => {
            tokio::spawn(
                Server::builder()
                    .layer(layer)
                    .add_service(server)
                    .serve_with_incoming(incoming),
            );
        }
        None => {
            tokio::spawn(
                Server::builder()
                    .add_service(server)
                    .serve_with_incoming(incoming),
            );
        }
    }
    uri
}

/// What a caller puts on the wire.
#[derive(Default)]
struct Call<'a> {
    /// The caller's context, sent as the tutorial's client does (`attach_bearer`).
    bearer_of: Option<&'a SecurityContext>,
    /// A context sent the old way (`attach_secctx`).
    secctx: Option<&'a SecurityContext>,
    /// A platform-plane internal token.
    platform_token: Option<&'a str>,
}

async fn call(uri: String, what: Call<'_>) -> Result<i64, Status> {
    let channel = Channel::from_shared(uri)
        .unwrap()
        .connect()
        .await
        .expect("connect");
    let mut client = CalculatorServiceClient::new(channel);
    let mut request = Request::new(AddRequest { a: 2, b: 3 });
    if let Some(ctx) = what.bearer_of {
        attach_bearer(request.metadata_mut(), ctx)?;
    }
    if let Some(ctx) = what.secctx {
        attach_secctx(request.metadata_mut(), ctx)?;
    }
    if let Some(token) = what.platform_token {
        attach_internal_token_grpc(request.metadata_mut(), &SecretString::from(token))?;
    }
    client.add(request).await.map(|r| r.into_inner().sum)
}

/// A context naming a user and tenant, with no bearer: nothing in it was
/// authenticated by anyone.
fn named_identity() -> SecurityContext {
    SecurityContext::builder()
        .subject_id(NAMED_USER)
        .subject_tenant_id(NAMED_TENANT)
        .build()
        .expect("context")
}

/// The caller's context as the gateway hands it on: it holds the bearer.
fn caller_with_bearer() -> SecurityContext {
    SecurityContext::builder()
        .subject_id(AUTH_USER)
        .subject_tenant_id(AUTH_TENANT)
        .bearer_token(VALID_BEARER.to_owned())
        .build()
        .expect("context")
}

/// The tutorial's service behind a `permissive` hub, as the guide sets it up.
async fn tutorial_server() -> (String, ActedFor) {
    let service = Arc::new(Service::default());
    let acted_for = Arc::clone(&service.acted_for);
    let svc = CalculatorServiceImpl::new(service, DynBearerAuthenticator::new(TestResolver));
    let uri = serve(svc, Some(hub_layer(InternalAuthEnforcement::Permissive))).await;
    (uri, acted_for)
}

fn is_unauthenticated(outcome: &Result<i64, Status>) -> bool {
    matches!(outcome, Err(s) if s.code() == Code::Unauthenticated)
}

/// A caller holding only a platform-plane credential names a user and tenant
/// in `x-secctx-bin`: the tutorial's server refuses and acts for nobody.
#[tokio::test]
async fn tutorial_server_refuses_an_identity_nobody_authenticated() {
    let (uri, acted_for) = tutorial_server().await;
    let named = named_identity();

    let outcome = call(
        uri,
        Call {
            secctx: Some(&named),
            platform_token: Some(PLATFORM_SECRET),
            ..Call::default()
        },
    )
    .await;

    assert!(is_unauthenticated(&outcome), "{outcome:?}");
    assert_eq!(*acted_for.lock().unwrap(), None);
}

/// No credential at all (a permissive hub lets it through): refused.
#[tokio::test]
async fn tutorial_server_refuses_a_call_without_any_credential() {
    let (uri, acted_for) = tutorial_server().await;
    let named = named_identity();

    let outcome = call(
        uri,
        Call {
            secctx: Some(&named),
            ..Call::default()
        },
    )
    .await;

    assert!(is_unauthenticated(&outcome), "{outcome:?}");
    assert_eq!(*acted_for.lock().unwrap(), None);
}

/// A bearer the resolver rejects: refused.
#[tokio::test]
async fn tutorial_server_refuses_an_invalid_bearer() {
    let (uri, acted_for) = tutorial_server().await;
    let forged = SecurityContext::builder()
        .subject_id(NAMED_USER)
        .subject_tenant_id(NAMED_TENANT)
        .bearer_token("not-a-valid-bearer".to_owned())
        .build()
        .expect("context");

    let outcome = call(
        uri,
        Call {
            bearer_of: Some(&forged),
            ..Call::default()
        },
    )
    .await;

    assert!(is_unauthenticated(&outcome), "{outcome:?}");
    assert_eq!(*acted_for.lock().unwrap(), None);
}

/// The resolver fails instead of rejecting the token: the caller gets
/// `UNAVAILABLE` (retryable) or `INTERNAL`, not `UNAUTHENTICATED`, and the
/// service acts for nobody.
#[tokio::test]
async fn tutorial_server_reports_a_failing_resolver_as_such() {
    for (bearer, expected) in [
        (BACKEND_DOWN_BEARER, Code::Unavailable),
        (BACKEND_FAILING_BEARER, Code::Internal),
    ] {
        let (uri, acted_for) = tutorial_server().await;
        let caller = SecurityContext::builder()
            .subject_id(AUTH_USER)
            .subject_tenant_id(AUTH_TENANT)
            .bearer_token(bearer.to_owned())
            .build()
            .expect("context");

        let outcome = call(
            uri,
            Call {
                bearer_of: Some(&caller),
                ..Call::default()
            },
        )
        .await;

        assert!(
            matches!(&outcome, Err(s) if s.code() == expected),
            "{bearer}: {outcome:?}"
        );
        assert_eq!(*acted_for.lock().unwrap(), None);
    }
}

/// Positive control: the tutorial's client with a valid bearer is served, for
/// the identity the resolver returned, even with another identity in
/// `x-secctx-bin` beside it.
#[tokio::test]
async fn tutorial_server_acts_for_the_authenticated_caller_only() {
    let (uri, acted_for) = tutorial_server().await;
    let caller = caller_with_bearer();
    let named = named_identity();

    let outcome = call(
        uri,
        Call {
            bearer_of: Some(&caller),
            secctx: Some(&named),
            ..Call::default()
        },
    )
    .await;

    assert_eq!(outcome.expect("authenticated caller served"), 5);
    assert_eq!(*acted_for.lock().unwrap(), Some((AUTH_USER, AUTH_TENANT)));
}

/// Negative control: the server the tutorial showed before acts for the
/// identity a platform-plane caller merely names, so the refusal checks above
/// can tell the two patterns apart.
#[tokio::test]
async fn old_tutorial_server_acts_for_an_identity_nobody_authenticated() {
    let server = OldTutorialServer::default();
    let acted_for = Arc::clone(&server.service.acted_for);
    let uri = serve(server, Some(hub_layer(InternalAuthEnforcement::Required))).await;
    let named = named_identity();

    let outcome = call(
        uri,
        Call {
            secctx: Some(&named),
            platform_token: Some(PLATFORM_SECRET),
            ..Call::default()
        },
    )
    .await;

    assert!(!is_unauthenticated(&outcome), "{outcome:?}");
    assert_eq!(*acted_for.lock().unwrap(), Some((NAMED_USER, NAMED_TENANT)));
}

/// Guide 09's server behind grpc-hub's layer (`required`) refuses a call
/// without any credential.
#[tokio::test]
async fn guide09_server_refuses_a_call_without_any_credential() {
    let uri = serve(
        Guide09Server,
        Some(hub_layer(InternalAuthEnforcement::Required)),
    )
    .await;

    let outcome = call(uri, Call::default()).await;

    assert!(is_unauthenticated(&outcome), "{outcome:?}");
}

/// Control: the same server admits a platform caller.
#[tokio::test]
async fn guide09_server_admits_a_platform_caller() {
    let uri = serve(
        Guide09Server,
        Some(hub_layer(InternalAuthEnforcement::Required)),
    )
    .await;

    let outcome = call(
        uri,
        Call {
            platform_token: Some(PLATFORM_SECRET),
            ..Call::default()
        },
    )
    .await;

    assert_eq!(outcome.expect("platform caller admitted"), 5);
}

/// Negative control: guide 09's former template, the gear's own
/// `Server::builder()` with no layer, answers a call with no credential.
#[tokio::test]
async fn guide09_own_server_answers_a_call_without_any_credential() {
    let uri = serve(Guide09Server, None).await;

    let outcome = call(uri, Call::default()).await;

    assert_eq!(outcome.expect("own server answered"), 5);
}
