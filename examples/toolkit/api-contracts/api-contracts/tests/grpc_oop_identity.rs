//! Whom a gRPC provider built as the out-of-process guides show acts for
//! (#6424).
//!
//! The server is set up the way `docs/toolkit_unified_system/09_oop_grpc_sdk_pattern.md`
//! and `docs/web-docs/build-with-gears/out-of-process.md` teach it, and the way
//! `api-contracts` serves `PaymentApi` (`src/grpc_gear.rs`):
//!
//! - grpc-hub's platform-plane layer in front of the service, built the way the
//!   hub builds it from `internal_auth` and `internal_auth_enforcement`
//!   (`InternalAuthGrpcLayer::new(..).with_enforcement(..)`);
//! - the tenant-plane service re-validates the caller's bearer with
//!   `AuthNResolverBearerAuthenticator` over the `AuthN` resolver.
//!
//! The tenant identity crosses a process only as `Authorization: Bearer`
//! (`docs/arch/toolkit-oop/ADR/0008-cpt-cf-adr-two-plane-auth.md`). An
//! `x-secctx-bin` value (`attach_secctx`) is unsigned and carries no bearer, so
//! the provider must not act on it, whoever sends it.
//!
//! `required` is the hub default. With `internal_auth` set, it is the only
//! mode the hub accepts off loopback, unless `allow_unauthenticated_tcp` is set
//! (development only, never production). `permissive` is the mode a loopback hub serving tenant-plane
//! services runs today (`config/oop-api-contracts.yaml`).
//!
//! `hub_layer` mirrors grpc-hub's private `assemble_auth_layer`
//! (`gears/system/grpc-hub/src/gear.rs`) for a hub with `internal_auth` set.
//! Calling it directly would need a new public item on the published
//! `cf-gears-grpc-hub` crate. Without `internal_auth` the hub builds a
//! pass-through layer instead, whatever the enforcement.

#![cfg(feature = "grpc-client")]
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use api_contracts_sdk::contract::PaymentApi;
use api_contracts_sdk::grpc::PaymentApiGrpcClient;
use api_contracts_sdk::grpc::stubs;
use api_contracts_sdk::grpc::stubs::payment_api_client::PaymentApiClient;
use api_contracts_sdk::models::{ChargeRequest, ListPaymentsFilter};
use async_trait::async_trait;
use authn_resolver_sdk::{
    AuthNResolverBearerAuthenticator, AuthNResolverClient, AuthNResolverError,
    AuthenticationResult, ClientCredentialsRequest,
};
use cf_api_contracts::api::grpc::PaymentApiGrpcService;
use cf_api_contracts::domain::service::PaymentDomainService;
use futures_util::StreamExt as _;
use secrecy::SecretString;
use tonic::Code;
use tonic::metadata::MetadataMap;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;
use toolkit_contract::runtime::config::{ClientConfig, RetryConfig};
use toolkit_security::constants::INTERNAL_TOKEN_HEADER;
use toolkit_security::{
    DynBearerAuthenticator, DynInternalAuthenticator, SecurityContext,
    SharedSecretInternalAuthenticator,
};
use toolkit_transport_grpc::{
    DEFAULT_EXEMPT_PREFIXES, InternalAuthEnforcement, InternalAuthGrpcLayer, SECCTX_METADATA_KEY,
    attach_internal_token_grpc, attach_secctx,
};
use uuid::Uuid;

/// The platform-plane credential the hub's layer accepts.
const PLATFORM_SECRET: &str = "platform-plane-test-secret";

const TENANT_A: Uuid = Uuid::from_u128(0xa);
const TENANT_B: Uuid = Uuid::from_u128(0xb);

/// A user the caller names in `x-secctx-bin`; nobody authenticated it.
const NAMED_USER: Uuid = Uuid::from_u128(0x0b0b);

/// The `AuthN` resolver the provider process links: `tenant-a` and `tenant-b`
/// are users of that tenant, any other token is invalid.
struct StaticResolver;

#[async_trait]
impl AuthNResolverClient for StaticResolver {
    async fn authenticate(
        &self,
        bearer_token: &str,
    ) -> Result<AuthenticationResult, AuthNResolverError> {
        let tenant = match bearer_token {
            "tenant-a" => TENANT_A,
            "tenant-b" => TENANT_B,
            _ => return Err(AuthNResolverError::Unauthorized("invalid token".to_owned())),
        };
        let security_context = SecurityContext::builder()
            .subject_id(Uuid::new_v4())
            .subject_tenant_id(tenant)
            .bearer_token(bearer_token.to_owned())
            .build()
            .unwrap();
        Ok(AuthenticationResult { security_context })
    }

    async fn exchange_client_credentials(
        &self,
        _request: &ClientCredentialsRequest,
    ) -> Result<AuthenticationResult, AuthNResolverError> {
        Err(AuthNResolverError::NoPluginAvailable)
    }
}

/// The hub's layer as `assemble_auth_layer` in grpc-hub builds it from
/// `internal_auth: { provider: shared_secret }` and `enforcement`.
fn hub_layer(
    enforcement: InternalAuthEnforcement,
    exempt: Option<Vec<String>>,
) -> InternalAuthGrpcLayer {
    let authenticator = SharedSecretInternalAuthenticator::try_new(
        SecretString::from(PLATFORM_SECRET),
        "platform-peer".to_owned(),
    )
    .unwrap();
    let layer = InternalAuthGrpcLayer::new(DynInternalAuthenticator::new(authenticator))
        .with_enforcement(enforcement);
    match exempt {
        Some(prefixes) => layer.with_exempt_prefixes(prefixes),
        None => layer,
    }
}

/// The metadata of every request that reached the service.
type Seen = Arc<Mutex<Vec<MetadataMap>>>;

/// Serve `PaymentApi` behind `layer`, with the bearer authenticator the guides
/// show. Returns the address and the domain store, to see whose data a call
/// touched.
async fn serve(layer: InternalAuthGrpcLayer) -> (SocketAddr, Arc<PaymentDomainService>) {
    let (addr, domain, _seen) = serve_recording(layer).await;
    (addr, domain)
}

/// [`serve`], also recording the metadata of each request that passes the
/// hub's layer.
async fn serve_recording(
    layer: InternalAuthGrpcLayer,
) -> (SocketAddr, Arc<PaymentDomainService>, Seen) {
    let seen: Seen = Arc::default();
    let record = Arc::clone(&seen);
    let domain = Arc::new(PaymentDomainService::new());
    let authn: Arc<dyn AuthNResolverClient> = Arc::new(StaticResolver);
    let svc = PaymentApiGrpcService::new(Arc::clone(&domain))
        .with_authenticator(DynBearerAuthenticator::new(
            AuthNResolverBearerAuthenticator::new(authn),
        ))
        .into_server();
    let svc = InterceptedService::new(svc, move |request: tonic::Request<()>| {
        record.lock().unwrap().push(request.metadata().clone());
        Ok(request)
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
        drop(
            tonic::transport::Server::builder()
                .layer(layer)
                .add_service(svc)
                .serve_with_incoming(incoming)
                .await,
        );
    });
    (addr, domain, seen)
}

/// What a caller puts on the wire.
#[derive(Default)]
struct Credentials<'a> {
    platform_token: bool,
    bearer: Option<&'a str>,
    /// An `x-secctx-bin` context naming this tenant (`attach_secctx`).
    secctx_tenant: Option<Uuid>,
}

/// A `Charge` through the tonic stub, so the test controls every credential.
async fn charge(addr: SocketAddr, creds: Credentials<'_>) -> Result<(), tonic::Status> {
    let mut request = tonic::Request::new(stubs::ChargeRequest::from(ChargeRequest::new(
        100,
        "USD",
        "identity test",
    )));
    let meta = request.metadata_mut();
    if let Some(tenant) = creds.secctx_tenant {
        let named = SecurityContext::builder()
            .subject_id(NAMED_USER)
            .subject_tenant_id(tenant)
            .build()
            .unwrap();
        attach_secctx(meta, &named).unwrap();
    }
    if creds.platform_token {
        attach_internal_token_grpc(meta, &SecretString::from(PLATFORM_SECRET)).unwrap();
    }
    if let Some(token) = creds.bearer {
        meta.insert("authorization", format!("Bearer {token}").parse().unwrap());
    }
    let mut client: PaymentApiClient<Channel> = PaymentApiClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    client.charge(request).await.map(drop)
}

/// The generated client, as a `#[toolkit::consumes(.., transport = grpc)]`
/// consumer gets it: it sends only the caller's bearer.
fn generated_client(addr: SocketAddr) -> PaymentApiGrpcClient {
    let config = ClientConfig::new(format!("http://{addr}"))
        .with_timeout(Duration::from_secs(2))
        .with_retry(RetryConfig::off());
    PaymentApiGrpcClient::connect_lazy(config).unwrap()
}

/// The consumer's context: the subject and tenant set here never travel.
fn caller(token: &str) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::new_v4())
        .subject_tenant_id(TENANT_B)
        .bearer_token(token.to_owned())
        .build()
        .unwrap()
}

/// How many payments the domain holds for `tenant`.
async fn payments_of(domain: &Arc<PaymentDomainService>, tenant: Uuid) -> usize {
    let ctx = SecurityContext::builder()
        .subject_id(Uuid::new_v4())
        .subject_tenant_id(tenant)
        .build()
        .unwrap();
    domain
        .list_payments(&ctx, &ListPaymentsFilter::default())
        .count()
        .await
}

/// The `reason` of the Problem the service attaches to a refusal. The hub's
/// layer refuses before the service runs and attaches none.
fn reason(status: &tonic::Status) -> Option<String> {
    toolkit_transport_grpc::extract_problem::<serde_json::Value>(status.metadata())
        .unwrap()
        .and_then(|p| p["context"]["reason"].as_str().map(str::to_owned))
}

fn assert_unauthenticated(outcome: Result<(), tonic::Status>, what: &str) -> tonic::Status {
    let status = outcome.expect_err(what);
    assert_eq!(status.code(), Code::Unauthenticated, "{what}: {status:?}");
    status
}

// ---- `required`: the hub default, and the only mode allowed off loopback ----

#[tokio::test]
async fn required_hub_refuses_a_call_without_any_credential() {
    let (addr, domain) = serve(hub_layer(InternalAuthEnforcement::Required, None)).await;

    let status = assert_unauthenticated(
        charge(addr, Credentials::default()).await,
        "a call with no credential",
    );

    assert_eq!(status.message(), "missing internal token");
    assert_eq!(payments_of(&domain, TENANT_A).await, 0);
}

/// A caller holding only a platform-plane credential (any workload of the
/// installation) names a user and a tenant in `x-secctx-bin`. The layer lets
/// the platform caller in; the service still finds no bearer and refuses.
#[tokio::test]
async fn required_hub_does_not_act_for_an_x_secctx_identity_from_a_platform_caller() {
    let (addr, domain) = serve(hub_layer(InternalAuthEnforcement::Required, None)).await;

    let status = assert_unauthenticated(
        charge(
            addr,
            Credentials {
                platform_token: true,
                secctx_tenant: Some(TENANT_B),
                ..Credentials::default()
            },
        )
        .await,
        "an identity carried only in x-secctx-bin",
    );

    assert_eq!(reason(&status).as_deref(), Some("MISSING_BEARER"));
    assert_eq!(payments_of(&domain, TENANT_B).await, 0);
}

/// A tenant-plane call carries one plane: the bearer alone. A `required` hub
/// refuses it for the missing platform token, which is why a tenant-plane gRPC
/// service cannot sit behind a `required` hub until grpc-hub selects the plane
/// per method (#5927).
#[tokio::test]
async fn required_hub_refuses_a_bearer_only_tenant_call() {
    let (addr, domain) = serve(hub_layer(InternalAuthEnforcement::Required, None)).await;

    let err = PaymentApi::charge(
        &generated_client(addr),
        caller("tenant-a"),
        ChargeRequest::new(100, "USD", "identity test"),
    )
    .await
    .unwrap_err();

    assert!(
        matches!(
            err,
            toolkit_canonical_errors::CanonicalError::Unauthenticated { .. }
        ),
        "{err:?}"
    );
    // The hub's layer refused it, not the service.
    assert!(
        format!("{err:?}").contains("missing internal token"),
        "{err:?}"
    );
    assert_eq!(payments_of(&domain, TENANT_A).await, 0);
}

/// Control, not a supported call shape (ADR-0008 allows one plane per request
/// and no generated client sends both): with the platform token and a valid
/// bearer, the service acts for the bearer's tenant and ignores the tenant
/// named in `x-secctx-bin`.
#[tokio::test]
async fn required_hub_with_token_and_bearer_acts_for_the_bearers_tenant() {
    let (addr, domain) = serve(hub_layer(InternalAuthEnforcement::Required, None)).await;

    charge(
        addr,
        Credentials {
            platform_token: true,
            bearer: Some("tenant-a"),
            secctx_tenant: Some(TENANT_B),
        },
    )
    .await
    .expect("platform token plus a valid bearer");

    assert_eq!(payments_of(&domain, TENANT_A).await, 1);
    assert_eq!(payments_of(&domain, TENANT_B).await, 0);
}

// ---- `permissive`: a loopback hub serving tenant-plane services today ----

#[tokio::test]
async fn permissive_hub_refuses_a_call_without_any_credential() {
    let (addr, domain) = serve(hub_layer(InternalAuthEnforcement::Permissive, None)).await;

    let status = assert_unauthenticated(
        charge(addr, Credentials::default()).await,
        "a call with no credential",
    );

    assert_eq!(reason(&status).as_deref(), Some("MISSING_BEARER"));
    assert_eq!(payments_of(&domain, TENANT_A).await, 0);
}

#[tokio::test]
async fn permissive_hub_does_not_act_for_an_x_secctx_identity_from_a_platform_caller() {
    let (addr, domain) = serve(hub_layer(InternalAuthEnforcement::Permissive, None)).await;

    for platform_token in [true, false] {
        let status = assert_unauthenticated(
            charge(
                addr,
                Credentials {
                    platform_token,
                    secctx_tenant: Some(TENANT_B),
                    ..Credentials::default()
                },
            )
            .await,
            "an identity carried only in x-secctx-bin",
        );
        assert_eq!(reason(&status).as_deref(), Some("MISSING_BEARER"));
    }
    assert_eq!(payments_of(&domain, TENANT_B).await, 0);
}

#[tokio::test]
async fn permissive_hub_refuses_an_invalid_bearer() {
    let (addr, _domain) = serve(hub_layer(InternalAuthEnforcement::Permissive, None)).await;

    let status = assert_unauthenticated(
        charge(
            addr,
            Credentials {
                bearer: Some("stolen"),
                ..Credentials::default()
            },
        )
        .await,
        "an invalid bearer",
    );

    assert_eq!(reason(&status).as_deref(), Some("AUTHN_FAILED"));
}

/// The generated client sends the bearer only; the provider re-validates it
/// and acts for the bearer's tenant, not for the tenant in the consumer's
/// context.
#[tokio::test]
async fn permissive_hub_accepts_a_valid_bearer_from_the_generated_client() {
    let (addr, domain, seen) =
        serve_recording(hub_layer(InternalAuthEnforcement::Permissive, None)).await;

    PaymentApi::charge(
        &generated_client(addr),
        caller("tenant-a"),
        ChargeRequest::new(100, "USD", "identity test"),
    )
    .await
    .expect("a valid bearer");

    assert_eq!(payments_of(&domain, TENANT_A).await, 1);
    assert_eq!(payments_of(&domain, TENANT_B).await, 0);

    // On the wire: the bearer, and neither an `x-secctx-bin` context nor a
    // platform token.
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let meta = &seen[0];
    assert_eq!(
        meta.get("authorization").and_then(|v| v.to_str().ok()),
        Some("Bearer tenant-a")
    );
    assert!(meta.get_bin(SECCTX_METADATA_KEY).is_none(), "{meta:?}");
    assert!(meta.get(INTERNAL_TOKEN_HEADER).is_none(), "{meta:?}");
}

/// `permissive` lets only an absent platform token through: a present but
/// invalid one is refused by the layer, even next to a valid bearer.
#[tokio::test]
async fn permissive_hub_refuses_an_invalid_platform_token_next_to_a_valid_bearer() {
    let (addr, domain) = serve(hub_layer(InternalAuthEnforcement::Permissive, None)).await;

    let mut request = tonic::Request::new(stubs::ChargeRequest::from(ChargeRequest::new(
        100,
        "USD",
        "identity test",
    )));
    let meta = request.metadata_mut();
    attach_internal_token_grpc(meta, &SecretString::from("not-the-platform-secret")).unwrap();
    meta.insert("authorization", "Bearer tenant-a".parse().unwrap());
    let mut client: PaymentApiClient<Channel> = PaymentApiClient::connect(format!("http://{addr}"))
        .await
        .unwrap();

    let status = assert_unauthenticated(
        client.charge(request).await.map(drop),
        "an invalid platform token",
    );

    assert_eq!(status.message(), "invalid internal token");
    assert_eq!(reason(&status), None);
    assert_eq!(payments_of(&domain, TENANT_A).await, 0);
}

/// A valid bearer plus a forged `x-secctx-bin`: the forged tenant is ignored.
#[tokio::test]
async fn permissive_hub_ignores_x_secctx_next_to_a_valid_bearer() {
    let (addr, domain) = serve(hub_layer(InternalAuthEnforcement::Permissive, None)).await;

    charge(
        addr,
        Credentials {
            bearer: Some("tenant-a"),
            secctx_tenant: Some(TENANT_B),
            ..Credentials::default()
        },
    )
    .await
    .expect("a valid bearer");

    assert_eq!(payments_of(&domain, TENANT_A).await, 1);
    assert_eq!(payments_of(&domain, TENANT_B).await, 0);
}

// ---- Candidate interim, not taught by the guides ----

/// `required` with the tenant-plane service listed in
/// `internal_auth_exempt_methods` (next to the default health and reflection
/// prefixes, which a custom list replaces): the layer skips the platform check
/// for that service only, and the service authenticates the bearer. Recorded
/// as evidence for the #5927 interim; no owning decision adopts it yet.
#[tokio::test]
async fn required_hub_with_the_tenant_service_exempt_admits_only_a_valid_bearer() {
    let mut exempt: Vec<String> = DEFAULT_EXEMPT_PREFIXES
        .iter()
        .map(|p| (*p).to_owned())
        .collect();
    exempt.push(format!("/{}/", api_contracts_sdk::PAYMENT_API_GRPC_SERVICE));
    let (addr, domain) = serve(hub_layer(InternalAuthEnforcement::Required, Some(exempt))).await;

    let status = assert_unauthenticated(
        charge(addr, Credentials::default()).await,
        "a call with no credential",
    );
    assert_eq!(reason(&status).as_deref(), Some("MISSING_BEARER"));

    let status = assert_unauthenticated(
        charge(
            addr,
            Credentials {
                platform_token: true,
                secctx_tenant: Some(TENANT_B),
                ..Credentials::default()
            },
        )
        .await,
        "an identity carried only in x-secctx-bin",
    );
    assert_eq!(reason(&status).as_deref(), Some("MISSING_BEARER"));

    PaymentApi::charge(
        &generated_client(addr),
        caller("tenant-a"),
        ChargeRequest::new(100, "USD", "identity test"),
    )
    .await
    .expect("a valid bearer, no platform token");

    assert_eq!(payments_of(&domain, TENANT_A).await, 1);
    assert_eq!(payments_of(&domain, TENANT_B).await, 0);
}
