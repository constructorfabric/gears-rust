#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! Who a gRPC server built per the out-of-process docs acts for.
//!
//! The OoP design (`docs/arch/toolkit-oop/DESIGN.md` §1.1 item 4, ADR two-plane
//! auth) carries the tenant-plane identity across a process boundary only as
//! the caller's bearer, which each hop re-validates; `encode_bin`/`decode_bin`
//! are for in-process gRPC metadata only. These tests follow the docs that
//! teach otherwise and check what the server accepts:
//!
//! - `docs/web-docs/build-with-gears/out-of-process.md` (this example): the SDK
//!   client attaches the `SecurityContext` with `attach_secctx`, and the gear
//!   "extracts the `SecurityContext` from metadata and calls the domain"
//!   (`extract_secctx`), served through grpc-hub, which installs
//!   `InternalAuthGrpcLayer` (enforcement `required` on a networked hub);
//! - `docs/toolkit_unified_system/09_oop_grpc_sdk_pattern.md` "Gear registration
//!   with gRPC": the gear starts its own `tonic::transport::Server::builder()`
//!   with no layer.
//!
//! Everything runs on 127.0.0.1 with the example's own proto and the toolkit's
//! own layer and shared-secret authenticator.

use std::sync::{Arc, Mutex};

use calculator_sdk::proto::calculator_service_client::CalculatorServiceClient;
use calculator_sdk::{AddRequest, AddResponse, CalculatorService, CalculatorServiceServer};
use secrecy::SecretString;
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::{Channel, Server};
use tonic::{Code, Request, Response, Status};
use toolkit_security::{
    DynInternalAuthenticator, SecurityContext, SharedSecretInternalAuthenticator,
};
use toolkit_transport_grpc::{
    InternalAuthEnforcement, InternalAuthGrpcLayer, attach_internal_token_grpc, attach_secctx,
    extract_secctx,
};
use uuid::Uuid;

/// The platform-plane credential the hub's layer accepts in these tests.
const PLATFORM_SECRET: &str = "platform-plane-test-secret";

/// A user and tenant nobody authenticated: the caller just names them.
const NAMED_USER: Uuid = Uuid::from_u128(0x0000_0000_0000_0000_0000_0000_0000_0b0b);
const NAMED_TENANT: Uuid = Uuid::from_u128(0xbbbb_bbbb_bbbb_bbbb_bbbb_bbbb_bbbb_bbbb);

/// The server as the tutorial describes it: extract the `SecurityContext`
/// from metadata and call the domain for it. It records whom it acted for.
#[derive(Clone, Default)]
struct TutorialServer {
    acted_for: Arc<Mutex<Option<(Uuid, Uuid)>>>,
}

#[tonic::async_trait]
impl CalculatorService for TutorialServer {
    async fn add(&self, request: Request<AddRequest>) -> Result<Response<AddResponse>, Status> {
        let ctx = extract_secctx(request.metadata())?;
        *self.acted_for.lock().unwrap() = Some((ctx.subject_id(), ctx.subject_tenant_id()));
        let req = request.into_inner();
        Ok(Response::new(AddResponse { sum: req.a + req.b }))
    }
}

/// The tutorial server with the one change the design requires: the
/// caller's bearer must be present (and would then be re-validated through
/// the AuthN resolver) before the server acts for anyone.
#[derive(Clone, Default)]
struct BearerCheckingServer {
    inner: TutorialServer,
}

#[tonic::async_trait]
impl CalculatorService for BearerCheckingServer {
    async fn add(&self, request: Request<AddRequest>) -> Result<Response<AddResponse>, Status> {
        if request.metadata().get("authorization").is_none() {
            return Err(Status::unauthenticated("no bearer to re-validate"));
        }
        self.inner.add(request).await
    }
}

/// Guide 09's server: no `SecurityContext` in the API, no layer.
#[derive(Clone, Default)]
struct Guide09Server;

#[tonic::async_trait]
impl CalculatorService for Guide09Server {
    async fn add(&self, request: Request<AddRequest>) -> Result<Response<AddResponse>, Status> {
        let req = request.into_inner();
        Ok(Response::new(AddResponse { sum: req.a + req.b }))
    }
}

/// grpc-hub's layer as a networked hub must run it: a platform-plane
/// authenticator with enforcement `required`.
fn hub_layer() -> InternalAuthGrpcLayer {
    let authenticator = SharedSecretInternalAuthenticator::try_new(
        SecretString::from(PLATFORM_SECRET),
        "platform-peer".to_owned(),
    )
    .expect("shared-secret authenticator");
    InternalAuthGrpcLayer::new(DynInternalAuthenticator::new(authenticator))
        .with_enforcement(InternalAuthEnforcement::Required)
}

/// Serve `svc` on a loopback port, behind `layer` when given (grpc-hub) or
/// bare (guide 09). Returns the URI.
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
            tokio::spawn(Server::builder().add_service(server).serve_with_incoming(incoming));
        }
    }
    uri
}

/// The SDK client's call (`calculator-sdk/src/client.rs`, the tutorial's
/// snippet): the context goes on the wire with `attach_secctx`. A platform
/// token is added when the caller holds one.
async fn call(uri: String, ctx: Option<&SecurityContext>, platform_token: Option<&str>) -> Result<i64, Status> {
    let channel = Channel::from_shared(uri).unwrap().connect().await.expect("connect");
    let mut client = CalculatorServiceClient::new(channel);
    let mut request = Request::new(AddRequest { a: 2, b: 3 });
    if let Some(ctx) = ctx {
        attach_secctx(request.metadata_mut(), ctx)?;
    }
    if let Some(token) = platform_token {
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

/// A caller that holds only a platform-plane credential (any infra service of
/// the deployment) must not get the server to act as a tenant user it names.
#[tokio::test]
async fn tutorial_server_does_not_act_for_an_identity_nobody_authenticated() {
    let server = TutorialServer::default();
    let acted_for = Arc::clone(&server.acted_for);
    let uri = serve(server, Some(hub_layer())).await;

    let outcome = call(uri, Some(&named_identity()), Some(PLATFORM_SECRET)).await;

    assert!(
        matches!(&outcome, Err(s) if s.code() == Code::Unauthenticated),
        "the server built per out-of-process.md accepted an identity carried only in x-secctx-bin \
         (no bearer, nothing re-validated): outcome {outcome:?}, acted for (user, tenant) = {:?}",
        acted_for.lock().unwrap()
    );
}

/// A server reachable over the network must refuse a caller with no credential.
#[tokio::test]
async fn guide09_server_refuses_a_call_without_any_credential() {
    let uri = serve(Guide09Server, None).await;

    let outcome = call(uri, None, None).await;

    assert!(
        matches!(&outcome, Err(s) if s.code() == Code::Unauthenticated),
        "the server started per 09_oop_grpc_sdk_pattern.md (own Server::builder(), no layer) \
         answered a call that carried no credential at all: {outcome:?}"
    );
}

/// Control: grpc-hub's layer refuses a call without the platform token.
#[tokio::test]
async fn hub_layer_refuses_a_call_without_a_platform_token() {
    let uri = serve(TutorialServer::default(), Some(hub_layer())).await;

    let outcome = call(uri, Some(&named_identity()), None).await;

    assert!(
        matches!(&outcome, Err(s) if s.code() == Code::Unauthenticated),
        "{outcome:?}"
    );
}

/// Control: a platform caller reaches a method that takes no user identity
/// (the layer is a platform-plane credential check, nothing more).
#[tokio::test]
async fn hub_layer_admits_a_platform_caller() {
    let uri = serve(Guide09Server, Some(hub_layer())).await;

    let outcome = call(uri, None, Some(PLATFORM_SECRET)).await;

    assert_eq!(outcome.expect("platform caller admitted"), 5);
}

/// Causality control: the tutorial server changed only to require the
/// caller's bearer refuses the same call.
#[tokio::test]
async fn bearer_checking_server_refuses_an_identity_nobody_authenticated() {
    let server = BearerCheckingServer::default();
    let acted_for = Arc::clone(&server.inner.acted_for);
    let uri = serve(server, Some(hub_layer())).await;

    let outcome = call(uri, Some(&named_identity()), Some(PLATFORM_SECRET)).await;

    assert!(
        matches!(&outcome, Err(s) if s.code() == Code::Unauthenticated),
        "{outcome:?}"
    );
    assert_eq!(*acted_for.lock().unwrap(), None);
}
