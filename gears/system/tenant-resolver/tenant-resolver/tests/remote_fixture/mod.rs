//! The production `OoP` host serves an inventory-discovered resolver over TCP with
//! shared-secret authentication. Only advertised instances appear in the in-memory
//! directory under `tenant-resolver`.
//!
//! `MockTypesRegistry` admits one `acme` plugin backed by [`TenantTree`] or a test
//! double. Consumers use `#[toolkit::consumes]` without a local resolver, or a fixed or
//! directory-resolved client.
#![allow(
    dead_code,
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "a shared test fixture: each test binary uses part of it, and a failed step is a test failure"
)]

// Links the resolver gear's inventory registration, as a host binary does.
use tenant_resolver as _;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use secrecy::SecretString;
use serde_json::{Value, json};
use tenant_resolver_sdk::testing::TenantTree;
use tenant_resolver_sdk::{
    PlatformTenantResolverApi, PlatformTenantResolverApiRestClient,
    PlatformTenantResolverApiRestResolvingClient, TenantId, TenantInfo,
    TenantResolverPluginBackend, TenantResolverPluginSpecV1, TenantStatus,
};
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit::contracts::{Gear, RestApiCapability};
use toolkit::directory::{
    DirectoryClient, DirectoryNotFound, RegisterInstanceInfo, ServiceEndpoint, ServiceInstanceInfo,
};
use toolkit::gts::PluginV1;
use toolkit::registry::{GearRegistry, RegistryBuilder, RestApiCap};
use toolkit::runtime::{DbOptions, DependencyChecker, HostRuntime, OopServeOptions};
use toolkit::{ConfigProvider, GearCtx};
use toolkit_contract::runtime::config::{ClientConfig, CredentialState, InternalTokenProvider};
use toolkit_contract::runtime::resolving::{EndpointResolver, ResolveError};
use toolkit_contract::wiring::ClientTuning;
use toolkit_security::{DynInternalAuthenticator, SharedSecretInternalAuthenticator};
use types_registry_sdk::testing_platform::MockTypesRegistry;
use uuid::Uuid;

/// The internal token every provider listener validates and every consumer presents.
pub const INTERNAL_TOKEN: &str = "tr-remote-fixture-internal-token";
/// The gear name consumers resolve.
pub const GEAR: &str = "tenant-resolver";
/// The REST base path.
pub const BASE: &str = "/tenant-resolver/v1/platform";
/// The kebab case of [`ConsumesFixture`], the name `#[toolkit::consumes]` derives.
const CONSUMER: &str = "consumes-fixture";

pub fn tid(n: u128) -> TenantId {
    TenantId(Uuid::from_u128(n))
}

/// `root(base) -> a(base+1) -> b(base+2)`, plus a suspended `c(base+3)` under
/// the root. Different `base`s give trees with no tenant in common.
pub fn tree(base: u128) -> TenantTree {
    TenantTree::new([
        TenantInfo::new(tid(base), "root", TenantStatus::Active),
        TenantInfo::new(tid(base + 1), "a", TenantStatus::Active).with_parent_id(tid(base)),
        TenantInfo::new(tid(base + 2), "b", TenantStatus::Active).with_parent_id(tid(base + 1)),
        TenantInfo::new(tid(base + 3), "c", TenantStatus::Suspended).with_parent_id(tid(base)),
    ])
}

/// A plugin backend registered under the fixture's plugin instance.
pub type Backend = Arc<dyn TenantResolverPluginBackend>;

/// A Hub holding the types registry and one bound plugin of vendor `acme`.
fn platform(backend: Backend) -> Arc<ClientHub> {
    let hub = Arc::new(ClientHub::new());
    let registry = Arc::new(MockTypesRegistry::new());
    registry.install(&hub);
    let (id, content) = PluginV1::<TenantResolverPluginSpecV1>::build_registration(
        "cf.test.remote_fixture.plugin.v1",
        "acme",
        0,
    )
    .expect("a plugin registration");
    registry.seed(id.as_ref(), content);
    hub.register_scoped::<dyn TenantResolverPluginBackend>(
        ClientScope::gts_id(id.as_ref()),
        backend,
    );
    hub
}

/// A new resolver gear, from inventory as the host binary gets it.
fn resolver_gear() -> (Arc<dyn Gear>, Arc<dyn RestApiCapability>) {
    let discovered = GearRegistry::discover_and_build().expect("gear discovery");
    let entry = discovered
        .gears()
        .iter()
        .find(|gear| gear.name() == GEAR)
        .expect("the resolver gear is linked");
    let rest = entry
        .caps()
        .query::<RestApiCap>()
        .expect("the resolver has the rest capability");
    let core = discovered.get_gear(GEAR).expect("the resolver gear");
    (core, rest)
}

/// A resolver served by the production `OoP` host (`HostRuntime::run_oop_serving`): the
/// composed router, its auth stack and canonical errors, `OpenAPI`, probes and the
/// presence registration in the directory. Stopped when dropped.
pub struct Resolver {
    /// The listener's URL, read from the directory: only a listed resolver has one.
    base_url: Option<String>,
    pub instance_id: String,
    cancel: CancellationToken,
    hub: Arc<ClientHub>,
}

impl Resolver {
    /// The URL of a listed (dedicated) resolver.
    pub fn base_url(&self) -> &str {
        self.base_url
            .as_deref()
            .expect("only a listed resolver has a URL")
    }

    /// The resolver's in-process client, as a host with a local resolver gets it.
    pub fn local(&self) -> Arc<dyn PlatformTenantResolverApi> {
        self.hub
            .get::<dyn PlatformTenantResolverApi>()
            .expect("the resolver registers its local client")
    }
}

impl Drop for Resolver {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// The dedicated remote role: `rest.enabled: true`, listed once it serves.
pub async fn dedicated(backend: Backend, directory: &Arc<Directory>) -> Resolver {
    dedicated_for_vendor(backend, directory, "acme").await
}

pub async fn dedicated_for_vendor(
    backend: Backend,
    directory: &Arc<Directory>,
    vendor: &str,
) -> Resolver {
    let mut resolver = serve(
        backend,
        directory,
        &json!({ "vendor": vendor, "rest": { "enabled": true } }),
    )
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let base_url = loop {
        if let Some(uri) = directory.endpoint_of(&resolver.instance_id) {
            // The host's rewrite of the `:0` URL renders it with a trailing `/`.
            break uri.trim_end_matches('/').to_owned();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the dedicated resolver registers itself in the directory"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(
        !base_url.ends_with(":0"),
        "the advertised URL carries the bound port"
    );
    let ready = http_client()
        .get(&format!("{base_url}/readyz"))
        .send()
        .await
        .expect("the host answers");
    assert_eq!(ready.status().as_u16(), 200, "the registered host is ready");
    resolver.base_url = Some(base_url);
    resolver
}

/// An embedded resolver (`rest.enabled` left at its default, `false`), the host's
/// root gear all the same. It has no URL: it is never listed, which is the point.
pub async fn embedded(backend: Backend, directory: &Arc<Directory>) -> Resolver {
    serve(backend, directory, &json!({ "vendor": "acme" })).await
}

/// Start the root gear on port `0`. Wait for route attachment and the directory
/// registration decision. The host advertises the bound port under its instance id. Early
/// shutdown fails the test with the host's error.
async fn serve(backend: Backend, directory: &Arc<Directory>, config: &Value) -> Resolver {
    let hub = platform(backend);
    let (core, rest) = resolver_gear();
    let mut builder = RegistryBuilder::default();
    builder.register_core_with_meta(GEAR, &[], core);
    builder.register_rest_with_meta(GEAR, rest);
    let registry = builder.build_topo_sorted().expect("registry");

    let instance_id = Uuid::new_v4().to_string();
    let internal = SharedSecretInternalAuthenticator::try_new(
        SecretString::from(INTERNAL_TOKEN.to_owned()),
        "tr-remote-fixture".to_owned(),
    )
    .expect("a usable shared secret");
    let options = OopServeOptions::new(
        GEAR.to_owned(),
        instance_id.clone(),
        "http://127.0.0.1:0".to_owned(),
        "127.0.0.1:0".parse().expect("an address"),
        Arc::clone(directory) as Arc<dyn DirectoryClient>,
    )
    .with_internal_authenticator(Some(DynInternalAuthenticator::new(internal)))
    .with_drain_timeout(Duration::from_secs(1));
    let cancel = CancellationToken::new();
    let runtime = HostRuntime::new(
        registry,
        Arc::new(HostConfig(HashMap::from([(
            GEAR.to_owned(),
            json!({ "config": config }),
        )]))),
        DbOptions::None,
        Arc::clone(&hub),
        cancel.clone(),
        Uuid::new_v4(),
        None,
    );
    let readiness = hub
        .get::<DependencyChecker>()
        .expect("the host registers its readiness");
    let mut host = tokio::spawn(runtime.run_oop_serving(options));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !readiness.is_ready() {
        if host.is_finished() {
            let outcome = (&mut host).await.expect("the host task");
            panic!("the resolver host stopped before it was ready: {outcome:?}");
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the resolver host becomes ready"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Resolver {
        base_url: None,
        instance_id,
        cancel,
        hub,
    }
}

/// An in-memory directory recording what hosts register, as the platform directory does.
#[derive(Default)]
pub struct Directory(Mutex<Vec<(String, String, String)>>);

impl Directory {
    /// Lists `uri` under the resolver's gear without a resolver behind it: an endpoint
    /// nothing serves, or a listener the test controls.
    pub fn list(&self, uri: &str) {
        self.0
            .lock()
            .unwrap()
            .push((GEAR.to_owned(), format!("listed {uri}"), uri.to_owned()));
    }

    /// The REST endpoints registered under `tenant-resolver`.
    pub fn listed(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|(gear, _, _)| gear == GEAR)
            .map(|(_, _, uri)| uri.clone())
            .collect()
    }

    /// Every registration, of any gear.
    pub fn everything(&self) -> Vec<(String, String)> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|(gear, _, uri)| (gear.clone(), uri.clone()))
            .collect()
    }

    /// The endpoint instance `instance_id` registered, under any gear.
    pub fn endpoint_of(&self, instance_id: &str) -> Option<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .find(|(_, registered, _)| registered == instance_id)
            .map(|(_, _, uri)| uri.clone())
    }

    fn first(&self, gear: &str) -> Option<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .find(|(registered, _, _)| registered == gear)
            .map(|(_, _, uri)| uri.clone())
    }

    fn instances(&self, gear: Option<&str>) -> Vec<ServiceInstanceInfo> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|(registered, _, _)| gear.is_none_or(|gear| registered == gear))
            .map(|(registered, instance_id, uri)| {
                let mut info = ServiceInstanceInfo::default();
                info.gear.clone_from(registered);
                info.instance_id.clone_from(instance_id);
                info.rest_endpoint = Some(ServiceEndpoint::new(uri.clone()));
                info
            })
            .collect()
    }
}

#[async_trait]
impl DirectoryClient for Directory {
    async fn resolve_grpc_service(&self, name: &str) -> anyhow::Result<ServiceEndpoint> {
        Err(DirectoryNotFound::new(format!("service {name}")).into())
    }

    async fn resolve_rest_service(&self, gear: &str) -> anyhow::Result<ServiceEndpoint> {
        self.first(gear)
            .map(ServiceEndpoint::new)
            .ok_or_else(|| DirectoryNotFound::new(format!("gear {gear}")).into())
    }

    async fn list_instances(&self, gear: &str) -> anyhow::Result<Vec<ServiceInstanceInfo>> {
        Ok(self.instances(Some(gear)))
    }

    async fn list_all_instances(&self) -> anyhow::Result<Vec<ServiceInstanceInfo>> {
        Ok(self.instances(None))
    }

    async fn register_with_lease(
        &self,
        info: RegisterInstanceInfo,
    ) -> anyhow::Result<toolkit::directory::RegisterAck> {
        let session_id = info.session_id;
        if let Some(endpoint) = info.rest_endpoint {
            let mut registered = self.0.lock().unwrap();
            registered.retain(|(_, instance_id, _)| *instance_id != info.instance_id);
            registered.push((info.gear, info.instance_id, endpoint.uri));
        }
        Ok(toolkit::directory::RegisterAck {
            lease: toolkit::directory::RegistrationLease {
                session_id,
                generation: 1,
                lease_id: session_id,
            },
            lease_ttl: None,
        })
    }

    async fn deregister_instance(
        &self,
        _gear: &str,
        instance_id: &str,
        _lease: toolkit::directory::RegistrationLease,
    ) -> anyhow::Result<()> {
        self.0
            .lock()
            .unwrap()
            .retain(|(_, registered, _)| registered != instance_id);
        Ok(())
    }

    async fn heartbeat(
        &self,
        _gear: &str,
        _instance_id: &str,
        _lease: toolkit::directory::RegistrationLease,
        _reported: Option<toolkit::directory::ReportedState>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

#[async_trait]
impl EndpointResolver for Directory {
    async fn resolve_endpoint(&self, gear: &str) -> Result<Option<String>, ResolveError> {
        Ok(self.first(gear))
    }
}

fn http_client() -> toolkit_http::HttpClient {
    toolkit_http::HttpClientBuilder::new()
        .retry(None)
        .build()
        .expect("an HTTP client")
}

fn internal_token() -> InternalTokenProvider {
    InternalTokenProvider::new(|| {
        CredentialState::Available(SecretString::from(INTERNAL_TOKEN.to_owned()))
    })
}

/// A resolving client through `directory`, presenting the fixture's workload credential.
pub fn resolving(directory: &Arc<Directory>) -> Arc<dyn PlatformTenantResolverApi> {
    let resolver = Arc::clone(directory) as Arc<dyn EndpointResolver>;
    let tuning = ClientTuning::default().with_internal_token_provider(Some(internal_token()));
    Arc::new(PlatformTenantResolverApiRestResolvingClient::new(
        resolver, GEAR, tuning,
    ))
}

/// The fixed-endpoint client on `base_url`.
pub fn fixed(base_url: &str) -> Arc<dyn PlatformTenantResolverApi> {
    let config = ClientConfig::new(base_url).with_internal_token_provider(Some(internal_token()));
    Arc::new(PlatformTenantResolverApiRestClient::new(config).expect("a client"))
}

#[toolkit::consumes(contract = tenant_resolver_sdk::PlatformTenantResolverApi, from = "tenant-resolver")]
#[derive(Default)]
struct ConsumesFixture {
    api: OnceLock<Arc<dyn PlatformTenantResolverApi>>,
}

#[async_trait]
impl Gear for ConsumesFixture {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        self.api
            .set(ctx.client_hub().bind::<dyn PlatformTenantResolverApi>()?)
            .map_err(|_| anyhow::anyhow!("consumer initialized twice"))
    }
}

struct HostConfig(HashMap<String, Value>);

impl ConfigProvider for HostConfig {
    fn get_gear_config(&self, gear_name: &str) -> Option<&Value> {
        self.0.get(gear_name)
    }
}

/// A consumer host: no local resolver, the stock `#[consumes]` proxy wiring, its own Hub.
pub struct Consumer {
    pub api: Arc<dyn PlatformTenantResolverApi>,
    cancel: CancellationToken,
}

impl Drop for Consumer {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Boot a consumer host resolving `tenant-resolver` through `directory`.
pub async fn consumer(directory: &Arc<Directory>) -> Consumer {
    let mut builder = RegistryBuilder::default();
    let consumer = Arc::new(ConsumesFixture::default());
    builder.register_core_with_meta(CONSUMER, &[], consumer.clone() as Arc<dyn Gear>);
    let registry = builder.build_topo_sorted().expect("registry");
    assert!(
        registry.gears().iter().all(|gear| gear.name() != GEAR),
        "the consumer host has no resolver gear"
    );
    let hub = Arc::new(ClientHub::default());
    hub.register::<dyn DirectoryClient>(Arc::clone(directory) as Arc<dyn DirectoryClient>);
    let cancel = CancellationToken::new();
    let runtime = HostRuntime::new(
        registry,
        Arc::new(HostConfig(HashMap::from([(
            CONSUMER.to_owned(),
            json!({ "config": {} }),
        )]))),
        DbOptions::None,
        Arc::clone(&hub),
        cancel.clone(),
        Uuid::new_v4(),
        None,
    )
    .with_internal_token_provider(Some(internal_token()));
    tokio::spawn(runtime.run_gear_phases());

    let hub = hub.for_gear(CONSUMER);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !hub.has_remote_proxy::<dyn PlatformTenantResolverApi>() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the proxy wiring registers the resolving client"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        hub.try_get_local::<dyn PlatformTenantResolverApi>()
            .is_none()
    );
    Consumer {
        api: Arc::clone(
            consumer
                .api
                .get()
                .expect("consumer bound the resolver in init"),
        ),
        cancel,
    }
}

/// The credentials one raw request presents. No `Debug`: a failure message names the
/// case ([`Credentials::name`]), never a credential.
#[derive(Clone, Copy)]
pub enum Credentials {
    None,
    Token(&'static str),
    Bearer(&'static str),
    Both(&'static str, &'static str),
}

impl Credentials {
    /// A fixed name for failure messages.
    pub fn name(self) -> &'static str {
        match self {
            Self::None => "no credentials",
            Self::Token(INTERNAL_TOKEN) => "the internal token",
            Self::Token(token) if token.trim().is_empty() => "a malformed internal token",
            Self::Token(_) => "an invalid internal token",
            Self::Bearer(_) => "a bearer only",
            Self::Both(..) => "both credentials",
        }
    }
}

/// One answer: the status, the media type, `Cache-Control`, and the body when it
/// parses as JSON.
pub struct Reply {
    pub status: u16,
    pub content_type: Option<String>,
    pub cache_control: Option<String>,
    pub body: Option<Value>,
}

impl Reply {
    /// Whether the body is the canonical Problem for `status`: the media type, the
    /// `status` and the category's `type`.
    pub fn is_problem(&self, status: u16) -> bool {
        let category = match status {
            400 | 413 | 415 | 422 => "invalid_argument",
            401 => "unauthenticated",
            404 => "not_found",
            500 => "internal",
            503 => "service_unavailable",
            _ => return false,
        };
        let kind = format!("gts://gts.cf.core.errors.err.v1~cf.core.err.{category}.v1~");
        self.status == status
            && self.content_type.as_deref() == Some("application/problem+json")
            && self.body.as_ref().is_some_and(|body| {
                body.get("status").and_then(Value::as_u64) == Some(u64::from(status))
                    && body.get("type").and_then(Value::as_str) == Some(kind.as_str())
            })
    }

    /// The Problem's `context.reason`, if any.
    pub fn reason(&self) -> Option<&str> {
        self.body
            .as_ref()?
            .pointer("/context/reason")
            .and_then(Value::as_str)
    }

    /// Whether the JSON body contains `text`.
    pub fn mentions(&self, text: &str) -> bool {
        self.body
            .as_ref()
            .is_some_and(|body| body.to_string().contains(text))
    }
}

async fn read(response: toolkit_http::HttpResponse) -> Reply {
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    let status = response.status().as_u16();
    let content_type = header("content-type");
    let cache_control = header("cache-control");
    let body = response
        .bytes()
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    Reply {
        status,
        content_type,
        cache_control,
        body,
    }
}

fn with(
    builder: toolkit_http::RequestBuilder,
    credentials: Credentials,
) -> toolkit_http::RequestBuilder {
    let token_header = toolkit_security::constants::INTERNAL_TOKEN_HEADER;
    match credentials {
        Credentials::None => builder,
        Credentials::Token(token) => builder.header(token_header, token),
        Credentials::Bearer(bearer) => builder.bearer_auth(bearer),
        Credentials::Both(token, bearer) => builder.header(token_header, token).bearer_auth(bearer),
    }
}

/// GET `path` (under [`BASE`]) on `base_url` with `credentials`.
pub async fn get(base_url: &str, path: &str, credentials: Credentials) -> Reply {
    let request = with(
        http_client().get(&format!("{base_url}{BASE}{path}")),
        credentials,
    );
    read(request.send().await.expect("a response")).await
}

/// POST `body` as JSON to `path` (under [`BASE`]) on `base_url` with `credentials`.
pub async fn post(base_url: &str, path: &str, credentials: Credentials, body: &Value) -> Reply {
    let bytes = serde_json::to_vec(body).expect("a JSON body");
    let request = with(
        http_client()
            .post(&format!("{base_url}{BASE}{path}"))
            .header("content-type", "application/json")
            .body_bytes(bytes.into()),
        credentials,
    );
    read(request.send().await.expect("a response")).await
}

/// A listener answering every request with a bare `404`: a reachable endpoint that is
/// not the resolver (a stale directory entry, a proxy without the route).
pub async fn generic_404() -> String {
    let app = axum::Router::new().fallback(|| async { axum::http::StatusCode::NOT_FOUND });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    format!("http://{addr}")
}
