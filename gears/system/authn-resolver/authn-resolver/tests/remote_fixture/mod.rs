//! Remote resolver fixture with an in-memory directory. Only advertised
//! resolvers appear under `authn-resolver`.
//!
//! - Serve REST over TCP with `OoP` shared-secret authentication and request
//!   counting. `MockTypesRegistry` admits the selected plugin for vendor `cf`.
//! - Choose the static plugin, OIDC with a counting mock `IdP` ([`idp`]),
//!   `MockAuthNResolver` or a slow [`Delayed`] handler.
//! - Use a separate consumer hub with `#[toolkit::consumes]` and no local
//!   resolver, or build a resolving or fixed-endpoint client directly.
#![allow(
    dead_code,
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "a shared test fixture: each test binary uses part of it, and a failed step is a test failure"
)]

pub mod idp;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use authn_resolver::gear::AuthNResolver;
use authn_resolver_sdk::{
    AuthNClientOptions, AuthNResolverApi, AuthNResolverApiRestClient,
    AuthNResolverApiRestResolvingClient, AuthNResolverPluginBackend, AuthNResolverPluginSpecV1,
    AuthenticationOutcome, AuthenticationRequest, ClientCredentialsOutcome,
    ClientCredentialsRequest,
};
use secrecy::SecretString;
use serde_json::{Value, json};
use static_authn_plugin::StaticAuthNPlugin;
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit::contracts::{Gear, RestApiCapability};
use toolkit::directory::{
    DirectoryClient, DirectoryNotFound, RegisterInstanceInfo, ServiceEndpoint, ServiceInstanceInfo,
};
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationCapability as _;
use toolkit::registry::RegistryBuilder;
use toolkit::runtime::{DbOptions, HostRuntime, OopServeOptions};
use toolkit::{ConfigProvider, GearCtx};
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::config::{ClientConfig, CredentialState, InternalTokenProvider};
use toolkit_contract::runtime::resolving::{EndpointResolver, ResolveError};
use toolkit_contract::wiring::ClientTuning;
use toolkit_security::{
    DynInternalAuthenticator, PlatformSecurityContext, SharedSecretInternalAuthenticator,
};
use types_registry_sdk::testing_platform::MockTypesRegistry;
use uuid::Uuid;

/// The internal token every provider listener validates and every consumer presents.
pub const INTERNAL_TOKEN: &str = "authn-remote-fixture-internal-token";
/// The gear name consumers resolve.
pub const GEAR: &str = "authn-resolver";
/// The kebab case of [`ConsumesFixture`], the name `#[toolkit::consumes]` derives.
const CONSUMER: &str = "consumes-fixture";
/// The static backend's user token and S2S client.
pub const STATIC_USER_TOKEN: &str = "remote-user-token";
pub const STATIC_CLIENT_ID: &str = "svc";
pub const STATIC_CLIENT_SECRET: &str = "svc-secret";
pub const STATIC_S2S_TOKEN: &str = "svc-access-token";

struct FixedConfig(Value);

impl ConfigProvider for FixedConfig {
    fn get_gear_config(&self, _gear: &str) -> Option<&Value> {
        Some(&self.0)
    }
}

fn ctx(gear: &str, config: &Value, hub: &Arc<ClientHub>) -> GearCtx {
    GearCtx::new(
        gear,
        Uuid::new_v4(),
        Arc::new(FixedConfig(json!({ "config": config }))),
        Arc::clone(hub),
        CancellationToken::new(),
    )
}

/// The backend a provider resolver selects.
pub enum Backend {
    /// The static plugin gear: one user token, one S2S client (see the `STATIC_*` consts).
    Static,
    /// The OIDC plugin (see [`idp::MockIdp::plugin`]).
    Oidc(Arc<oidc_authn_plugin::authenticate::OidcAuthNPlugin>),
    /// Any backend, e.g. `MockAuthNResolver` or [`Delayed`].
    Double(Arc<dyn AuthNResolverPluginBackend>),
}

/// A backend that answers like `inner` after `delay`.
pub struct Delayed {
    pub delay: Duration,
    pub inner: Arc<dyn AuthNResolverPluginBackend>,
}

#[async_trait]
impl AuthNResolverPluginBackend for Delayed {
    async fn authenticate(
        &self,
        ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError> {
        tokio::time::sleep(self.delay).await;
        self.inner.authenticate(ctx, req).await
    }

    async fn exchange_client_credentials(
        &self,
        ctx: PlatformSecurityContext,
        req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError> {
        tokio::time::sleep(self.delay).await;
        self.inner.exchange_client_credentials(ctx, req).await
    }
}

/// A backend that counts the calls it forwards to `inner`: the resolver does not cache, so
/// each is one request it served.
pub struct Counting {
    pub inner: Arc<dyn AuthNResolverPluginBackend>,
    authenticate: std::sync::atomic::AtomicUsize,
    exchange: std::sync::atomic::AtomicUsize,
    /// The exchange count, announced as each call arrives.
    exchanged: tokio::sync::watch::Sender<usize>,
}

impl Counting {
    pub fn new(inner: Arc<dyn AuthNResolverPluginBackend>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            authenticate: std::sync::atomic::AtomicUsize::new(0),
            exchange: std::sync::atomic::AtomicUsize::new(0),
            exchanged: tokio::sync::watch::channel(0).0,
        })
    }

    pub fn exchanges(&self) -> usize {
        self.exchange.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Wait until `n` exchanges have reached the backend, as each announces its arrival.
    pub async fn until_exchanges(&self, n: usize) {
        let mut exchanged = self.exchanged.subscribe();
        tokio::time::timeout(
            Duration::from_secs(10),
            exchanged.wait_for(|count| *count >= n),
        )
        .await
        .expect("the exchange reaches the backend")
        .expect("the counter is alive");
    }

    pub fn authentications(&self) -> usize {
        self.authenticate.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait]
impl AuthNResolverPluginBackend for Counting {
    async fn authenticate(
        &self,
        ctx: PlatformSecurityContext,
        req: AuthenticationRequest,
    ) -> Result<AuthenticationOutcome, CanonicalError> {
        self.authenticate
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.authenticate(ctx, req).await
    }

    async fn exchange_client_credentials(
        &self,
        ctx: PlatformSecurityContext,
        req: ClientCredentialsRequest,
    ) -> Result<ClientCredentialsOutcome, CanonicalError> {
        let n = self
            .exchange
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        self.exchanged.send_modify(|count| *count = (*count).max(n));
        self.inner.exchange_client_credentials(ctx, req).await
    }
}

/// The static plugin config of [`Backend::Static`].
fn static_config() -> Value {
    let service = json!({
        "subject_id": Uuid::from_u128(21),
        "subject_tenant_id": Uuid::from_u128(22),
    });
    json!({
        "vendor": "cf",
        "priority": 1,
        "mode": "static_tokens",
        "tokens": [{
            "token": STATIC_USER_TOKEN,
            "identity": {
                "subject_id": Uuid::from_u128(11),
                "subject_tenant_id": Uuid::from_u128(12),
                "token_scopes": ["read"],
            }
        }, {
            "token": STATIC_S2S_TOKEN,
            "identity": service,
        }],
        "s2s_credentials": [{
            "client_id": STATIC_CLIENT_ID,
            "client_secret": STATIC_CLIENT_SECRET,
            "bearer_token": STATIC_S2S_TOKEN,
            "identity": service
        }]
    })
}

/// A Hub with the types registry fake and `backend` admitted and published for vendor `cf`.
async fn platform(backend: Backend) -> Arc<ClientHub> {
    let hub = Arc::new(ClientHub::new());
    let registry = Arc::new(MockTypesRegistry::new());
    registry.install(&hub);
    let scoped = match backend {
        Backend::Static => {
            let config = static_config();
            let manifest = StaticAuthNPlugin::default()
                .descriptor()
                .build_gts_manifest(&FixedConfig(json!({ "config": config.clone() })))
                .expect("manifest");
            for (id, content) in manifest.documents() {
                registry.seed(id.id(), content.clone());
            }
            let plugin_ctx = ctx("static-authn-plugin", &config, &hub)
                .with_gts_publication_manifest_for_test(Arc::new(manifest));
            StaticAuthNPlugin::default()
                .init(&plugin_ctx)
                .await
                .expect("static plugin init");
            None
        }
        Backend::Oidc(plugin) => Some(plugin as Arc<dyn AuthNResolverPluginBackend>),
        Backend::Double(plugin) => Some(plugin),
    };
    if let Some(plugin) = scoped {
        let (id, content) = PluginV1::<AuthNResolverPluginSpecV1>::build_registration(
            "cf.builtin.remote_fixture.plugin.v1",
            "cf",
            0,
        )
        .expect("a plugin registration");
        registry.seed(id.as_ref(), content);
        hub.register_scoped::<dyn AuthNResolverPluginBackend>(
            ClientScope::gts_id(id.as_ref()),
            plugin,
        );
    }
    hub
}

/// A resolver served by the production `OoP` host (`HostRuntime::run_oop_serving`): the
/// composed router, its auth stack and canonical errors, `OpenAPI`, probes and the presence
/// registration in the directory. Stopped when dropped.
pub struct Resolver {
    pub base_url: String,
    cancel: CancellationToken,
    hub: Arc<ClientHub>,
}

impl Resolver {
    /// The resolver's in-process client, as a host with a local resolver gets it.
    pub fn local(&self) -> Arc<dyn AuthNResolverApi> {
        self.hub
            .get::<dyn AuthNResolverApi>()
            .expect("the resolver registers its local client")
    }
}

impl Drop for Resolver {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// The dedicated remote `AuthN` role: `rest.enabled: true`.
pub async fn dedicated(backend: Backend, directory: &Arc<Directory>) -> Resolver {
    dedicated_for_vendor(backend, directory, "cf").await
}

/// Enable REST with a resolver vendor independent of the plugin's vendor.
pub async fn dedicated_for_vendor(
    backend: Backend,
    directory: &Arc<Directory>,
    vendor: &str,
) -> Resolver {
    let resolver = serve(
        backend,
        directory,
        json!({ "vendor": vendor, "rest": { "enabled": true } }),
    )
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !directory.listed().contains(&resolver.base_url) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the dedicated resolver registers itself in the directory"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    resolver
}

/// An embedded resolver (`rest.enabled` left at its default, `false`), hosted all the same.
pub async fn embedded(backend: Backend, directory: &Arc<Directory>) -> Resolver {
    serve(backend, directory, json!({ "vendor": "cf" })).await
}

async fn serve(backend: Backend, directory: &Arc<Directory>, config: Value) -> Resolver {
    let hub = platform(backend).await;
    let gear = Arc::new(AuthNResolver::default());
    let mut builder = RegistryBuilder::default();
    builder.register_core_with_meta(GEAR, &[], Arc::clone(&gear) as Arc<dyn Gear>);
    builder.register_rest_with_meta(GEAR, gear as Arc<dyn RestApiCapability>);
    let registry = builder.build_topo_sorted().expect("registry");

    // The host serves this listener: the port is held from here on, never
    // released for another test to take before the host binds it.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
    let addr = listener.local_addr().expect("a bound address");
    let base_url = format!("http://{addr}");
    let internal = SharedSecretInternalAuthenticator::try_new(
        SecretString::from(INTERNAL_TOKEN.to_owned()),
        "authn-remote-fixture".to_owned(),
    )
    .expect("a usable shared secret");
    let options = OopServeOptions::new(
        GEAR.to_owned(),
        Uuid::new_v4().to_string(),
        base_url.clone(),
        addr,
        Arc::clone(directory) as Arc<dyn DirectoryClient>,
    )
    .with_listener(listener)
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
    tokio::spawn(async move {
        if let Err(error) = runtime.run_oop_serving(options).await {
            tracing::error!(error = %error, "the resolver host failed");
        }
    });

    let http = http_client();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let ready = match http.get(&format!("{base_url}/readyz")).send().await {
            Ok(response) => response.status().as_u16() == 200,
            Err(_) => false,
        };
        if ready {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the resolver host becomes ready"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Resolver {
        base_url,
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

    /// The REST endpoints registered under `authn-resolver`.
    pub fn listed(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|(gear, _, _)| gear == GEAR)
            .map(|(_, _, uri)| uri.clone())
            .collect()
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

/// The loopback resolver fixture serves HTTP.
pub fn loopback_tuning() -> ClientTuning {
    ClientTuning {
        require_tls: Some(false),
        ..ClientTuning::default()
    }
}

/// A resolving client of its own (its own SDK cache) through `directory`: defaults, or
/// `options`.
pub fn resolving(
    directory: &Arc<Directory>,
    options: Option<&AuthNClientOptions>,
) -> Arc<dyn AuthNResolverApi> {
    resolving_tuned(directory, loopback_tuning(), options)
}

/// A resolving client with transport `tuning` (the fixture's workload credential added)
/// and cache `options`.
pub fn resolving_tuned(
    directory: &Arc<Directory>,
    tuning: ClientTuning,
    options: Option<&AuthNClientOptions>,
) -> Arc<dyn AuthNResolverApi> {
    let resolver = Arc::clone(directory) as Arc<dyn EndpointResolver>;
    let tuning = tuning.with_internal_token_provider(Some(internal_token()));
    match options {
        None => Arc::new(AuthNResolverApiRestResolvingClient::new(
            resolver, GEAR, tuning,
        )),
        Some(options) => Arc::new(
            AuthNResolverApiRestResolvingClient::with_options(resolver, GEAR, tuning, options)
                .expect("valid options"),
        ),
    }
}

/// A resolving client with default options and a per-call transport `timeout`.
pub fn resolving_with_timeout(
    directory: &Arc<Directory>,
    timeout: Duration,
) -> Arc<dyn AuthNResolverApi> {
    let tuning = ClientTuning {
        timeout: Some(timeout),
        ..loopback_tuning()
    };
    resolving_tuned(directory, tuning, None)
}

/// A resolving client whose SDK cache reads its clocks `time` ahead of real time.
pub fn resolving_at(
    directory: &Arc<Directory>,
    options: &AuthNClientOptions,
    time: &authn_resolver_sdk::cache::CacheTime,
) -> Arc<dyn AuthNResolverApi> {
    resolving_tuned_at(directory, loopback_tuning(), options, time)
}

/// [`resolving_at`] with transport `tuning` (the fixture's workload credential added).
pub fn resolving_tuned_at(
    directory: &Arc<Directory>,
    tuning: ClientTuning,
    options: &AuthNClientOptions,
    time: &authn_resolver_sdk::cache::CacheTime,
) -> Arc<dyn AuthNResolverApi> {
    let resolver = Arc::clone(directory) as Arc<dyn EndpointResolver>;
    let tuning = tuning.with_internal_token_provider(Some(internal_token()));
    Arc::new(
        AuthNResolverApiRestResolvingClient::with_options_and_time(
            resolver, GEAR, tuning, options, time,
        )
        .expect("valid options"),
    )
}

/// The fixed-endpoint (uncached) client on `base_url`.
pub fn fixed(base_url: &str) -> Arc<dyn AuthNResolverApi> {
    let config = ClientConfig::new(base_url)
        .with_require_tls(false)
        .with_internal_token_provider(Some(internal_token()));
    Arc::new(AuthNResolverApiRestClient::new(config).expect("a client"))
}

#[toolkit::consumes(contract = authn_resolver_sdk::AuthNResolverApi, from = "authn-resolver")]
struct ConsumesFixture;

#[async_trait]
impl Gear for ConsumesFixture {
    async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        Ok(())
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
    pub api: Arc<dyn AuthNResolverApi>,
    cancel: CancellationToken,
}

impl Drop for Consumer {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// A consumer host whose `clients` section is `clients`, with its Hub and
/// the token that stops it. The caller runs its phases.
pub fn consumer_host(
    directory: &Arc<Directory>,
    clients: &Value,
) -> (HostRuntime, Arc<ClientHub>, CancellationToken) {
    let mut builder = RegistryBuilder::default();
    builder.register_core_with_meta(CONSUMER, &[], Arc::new(ConsumesFixture) as Arc<dyn Gear>);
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
            json!({
                "config": {},
                "clients": clients
            }),
        )]))),
        DbOptions::None,
        Arc::clone(&hub),
        cancel.clone(),
        Uuid::new_v4(),
        None,
    )
    .with_internal_token_provider(Some(internal_token()));
    (runtime, hub, cancel)
}

/// Boot a consumer host resolving `authn-resolver` through `directory`.
pub async fn consumer(directory: &Arc<Directory>) -> Consumer {
    let (runtime, hub, cancel) = consumer_host(
        directory,
        &json!({ "consumes": { (GEAR): { "require_tls": false } } }),
    );
    tokio::spawn(runtime.run_gear_phases());

    let hub = hub.for_gear(CONSUMER);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !hub.has_remote_proxy::<dyn AuthNResolverApi>() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the proxy wiring registers the resolving client"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(hub.try_get_local::<dyn AuthNResolverApi>().is_none());
    Consumer {
        api: hub
            .get::<dyn AuthNResolverApi>()
            .expect("the resolving client"),
        cancel,
    }
}

/// The platform caller every consumer-side call runs as.
pub fn marker() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

/// The credentials one raw request presents. No `Debug`: a failure message names the case
/// ([`Credentials::name`]), never a credential.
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

/// One answer, read without ever printing it: the status, the media type, `Cache-Control`,
/// and the body when it parses as JSON.
pub struct Reply {
    pub status: u16,
    pub content_type: Option<String>,
    pub cache_control: Option<String>,
    pub body: Option<Value>,
}

impl Reply {
    /// Whether the body is the canonical Problem authn-resolver DESIGN §3.3 gives `status`: the
    /// media type, the `status` and exactly the category's `type`. A status outside that table
    /// never matches.
    pub fn is_problem(&self, status: u16) -> bool {
        let category = match status {
            400 | 413 | 415 | 422 => "invalid_argument",
            401 => "unauthenticated",
            500 => "internal",
            501 => "unimplemented",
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

    /// Whether the raw body contains `text` (checked on the JSON form only).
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

/// POST `body` as JSON to `path` on `base_url` with `credentials`.
pub async fn post(base_url: &str, path: &str, credentials: Credentials, body: &Value) -> Reply {
    let bytes = serde_json::to_vec(body).expect("a JSON body");
    post_raw(base_url, path, credentials, "application/json", bytes).await
}

/// POST raw `bytes` with `content_type` to `path` on `base_url` with `credentials`.
pub async fn post_raw(
    base_url: &str,
    path: &str,
    credentials: Credentials,
    content_type: &str,
    bytes: Vec<u8>,
) -> Reply {
    let builder = http_client()
        .post(&format!("{base_url}{path}"))
        .header("content-type", content_type)
        .body_bytes(axum::body::Bytes::from(bytes));
    let response = with(builder, credentials).send().await.expect("a response");
    read(response).await
}

/// Requests per path, announced as each request arrives.
type Counts = Arc<tokio::sync::watch::Sender<HashMap<String, usize>>>;

/// A plaintext HTTP proxy in front of a resolver that counts the requests it forwards, per
/// path: the consumer-to-resolver hop observed apart from the backend's own count.
pub struct CountingProxy {
    pub base_url: String,
    requests: Counts,
    /// A status to answer as a gateway would, without forwarding; `0` forwards.
    failing: Arc<std::sync::atomic::AtomicU16>,
    cancel: CancellationToken,
}

impl CountingProxy {
    /// From now on answer every request with a plaintext `status` (a gateway that cannot
    /// reach the resolver or gave up on it), still counting it; `None` forwards again.
    pub fn fail_with(&self, status: Option<u16>) {
        self.failing
            .store(status.unwrap_or(0), std::sync::atomic::Ordering::SeqCst);
    }

    /// Requests forwarded to `path`.
    pub fn requests(&self, path: &str) -> usize {
        self.requests.borrow().get(path).copied().unwrap_or(0)
    }

    /// Wait until `n` requests to `path` have arrived, as the proxy announces each.
    pub async fn until_requests(&self, path: &str, n: usize) {
        let mut arrived = self.requests.subscribe();
        tokio::time::timeout(
            Duration::from_secs(10),
            arrived.wait_for(|counts| counts.get(path).copied().unwrap_or(0) >= n),
        )
        .await
        .expect("the request reaches the proxy")
        .expect("the proxy is running");
    }
}

impl Drop for CountingProxy {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Start a [`CountingProxy`] that forwards POSTs to `target` (a resolver's base URL).
pub async fn counting_proxy(target: &str) -> CountingProxy {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a free port");
    let base_url = format!("http://{}", listener.local_addr().expect("an address"));
    let requests: Counts = Arc::new(tokio::sync::watch::channel(HashMap::new()).0);
    let failing = Arc::new(std::sync::atomic::AtomicU16::new(0));
    let state = (
        target.to_owned(),
        Arc::clone(&requests),
        Arc::clone(&failing),
    );
    let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
        let state = state.clone();
        async move { forward(state, request).await }
    });
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(stop.cancelled_owned())
            .await
    });
    CountingProxy {
        base_url,
        requests,
        failing,
        cancel,
    }
}

async fn forward(
    (target, requests, failing): (String, Counts, Arc<std::sync::atomic::AtomicU16>),
    request: axum::extract::Request,
) -> axum::response::Response {
    let (parts, body) = request.into_parts();
    requests.send_modify(|counts| *counts.entry(parts.uri.path().to_owned()).or_default() += 1);
    let failing = failing.load(std::sync::atomic::Ordering::SeqCst);
    if failing != 0 {
        return axum::response::Response::builder()
            .status(failing)
            .header("content-type", "text/html")
            .body(axum::body::Body::from("<html>gateway error</html>"))
            .expect("a response");
    }
    let bytes = axum::body::to_bytes(body, usize::MAX)
        .await
        .expect("a request body");
    let mut builder = http_client()
        .post(&format!("{target}{}", parts.uri.path()))
        .body_bytes(bytes);
    for (name, value) in &parts.headers {
        if name != "host" && name != "content-length" {
            builder = builder.header(name.as_str(), value.to_str().expect("an ASCII header"));
        }
    }
    let response = builder.send().await.expect("a resolver response");
    let mut answer = axum::response::Response::builder().status(response.status().as_u16());
    for (name, value) in response.headers() {
        answer = answer.header(name.as_str(), value.as_bytes());
    }
    let body = response.bytes().await.expect("a resolver body");
    answer
        .body(axum::body::Body::from(body))
        .expect("a response")
}

/// GET `path` on `base_url`.
pub async fn get(base_url: &str, path: &str) -> Reply {
    let response = http_client()
        .get(&format!("{base_url}{path}"))
        .send()
        .await
        .expect("a response");
    read(response).await
}
