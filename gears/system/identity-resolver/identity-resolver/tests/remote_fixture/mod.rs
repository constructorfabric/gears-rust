//! The resolver on the out-of-process host of the platform, a directory in
//! memory, and consumers that find the resolver there. Nothing here waits for a
//! fixed time: a test waits for an event of the host.
#![allow(
    dead_code,
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "a test fixture: each test binary uses a part of it, and a failed step is a \
              failed test"
)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use identity_resolver::gear::IdentityResolver;
use identity_resolver_sdk::testing::{MockIdentityDirectory, MockIdentityResolver};
use identity_resolver_sdk::{
    IdentityDirectoryApi, IdentityDirectoryApiRestClient, IdentityDirectoryApiRestResolvingClient,
    IdentityDirectoryPluginBackend, IdentityDirectoryPluginSpecV1, IdentityResolverApi,
    IdentityResolverApiRestClient, IdentityResolverApiRestResolvingClient,
    IdentityResolverPluginBackend, IdentityResolverPluginSpecV1,
};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::{Value, json};
use tokio::sync::{Notify, Semaphore, watch};
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit::contracts::{Gear, RestApiCapability};
use toolkit::directory::{
    DirectoryClient, DirectoryNotFound, RegisterAck, RegisterInstanceInfo, RegistrationLease,
    ReportedState, ServiceEndpoint, ServiceInstanceInfo,
};
use toolkit::gts::PluginV1;
use toolkit::registry::RegistryBuilder;
use toolkit::runtime::{DbOptions, HostRuntime, OopServeOptions};
use toolkit::{ConfigProvider, GearCtx};
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::config::{ClientConfig, CredentialState, InternalTokenProvider};
use toolkit_contract::runtime::resolving::{EndpointResolver, ResolveError};
use toolkit_contract::wiring::ClientTuning;
use toolkit_security::{
    AuthNError, BearerAuthenticator, DynBearerAuthenticator, DynInternalAuthenticator,
    PlatformSecurityContext, SecurityContext, SharedSecretInternalAuthenticator,
};
use types_registry_sdk::testing_platform::MockTypesRegistry;
use types_registry_sdk::{
    BatchGetEntitiesRequest, BatchGetEntitiesResponse, DeleteEntitiesRequest, DeletionOperation,
    EntityIdentity, EntityKey, IdempotencyKey, ListEntitiesRequest, ListEntitiesResponse,
    Operation, PlatformTypesRegistryApi, RegisterEntitiesRequest, RegistrationOperation,
};
use uuid::Uuid;

/// The token that the host of the resolver accepts and the consumers present.
pub const TOKEN: &str = "identity-remote-fixture-token";
const GEAR: &str = "identity-resolver";

/// The tenant check of a host: it knows the bearer of each of these viewers.
#[derive(Clone)]
pub struct Viewers(pub Vec<SecurityContext>);

impl BearerAuthenticator for Viewers {
    async fn authenticate(&self, token: &str) -> Result<SecurityContext, AuthNError> {
        let known = self.0.iter().find(|ctx| {
            let bearer = ctx.bearer_token().expect("a viewer with a bearer");
            bearer.expose_secret() == token
        });
        known.cloned().ok_or(AuthNError::InvalidToken)
    }
}

/// Far more than any step needs. It only ends a test that hangs.
const HANGS: Duration = Duration::from_secs(30);

struct Config(HashMap<&'static str, Value>);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        self.0.get(gear)
    }
}

/// A types registry whose listing waits until the test opens it. The selection of
/// a plugin is the only caller of the listing.
pub struct GatedRegistry {
    inner: MockTypesRegistry,
    asked: Notify,
    gate: Semaphore,
}

impl GatedRegistry {
    /// Waits until the resolver asks for the plugins.
    pub async fn until_asked(&self) {
        tokio::time::timeout(HANGS, self.asked.notified())
            .await
            .expect("the resolver selects its plugin at start-up");
    }

    pub fn open(&self) {
        self.gate.add_permits(Semaphore::MAX_PERMITS);
    }
}

#[async_trait]
impl PlatformTypesRegistryApi for GatedRegistry {
    async fn batch_get_entities(
        &self,
        ctx: &PlatformSecurityContext,
        request: BatchGetEntitiesRequest,
    ) -> Result<BatchGetEntitiesResponse, CanonicalError> {
        PlatformTypesRegistryApi::batch_get_entities(&self.inner, ctx, request).await
    }

    async fn list_entities(
        &self,
        ctx: &PlatformSecurityContext,
        request: ListEntitiesRequest,
    ) -> Result<ListEntitiesResponse, CanonicalError> {
        self.asked.notify_one();
        let _open = self.gate.acquire().await.expect("the gate stays");
        PlatformTypesRegistryApi::list_entities(&self.inner, ctx, request).await
    }

    async fn register_entities(
        &self,
        ctx: &PlatformSecurityContext,
        key: IdempotencyKey,
        request: RegisterEntitiesRequest,
    ) -> Result<RegistrationOperation, CanonicalError> {
        PlatformTypesRegistryApi::register_entities(&self.inner, ctx, key, request).await
    }

    async fn delete_entities(
        &self,
        ctx: &PlatformSecurityContext,
        key: IdempotencyKey,
        request: DeleteEntitiesRequest,
    ) -> Result<DeletionOperation, CanonicalError> {
        PlatformTypesRegistryApi::delete_entities(&self.inner, ctx, key, request).await
    }

    async fn get_operation(
        &self,
        ctx: &PlatformSecurityContext,
        operation_id: Uuid,
    ) -> Result<Operation, CanonicalError> {
        PlatformTypesRegistryApi::get_operation(&self.inner, ctx, operation_id).await
    }

    async fn batch_resolve_identities(
        &self,
        ctx: &PlatformSecurityContext,
        keys: Vec<EntityKey>,
    ) -> Result<HashMap<EntityKey, Option<EntityIdentity>>, CanonicalError> {
        PlatformTypesRegistryApi::batch_resolve_identities(&self.inner, ctx, keys).await
    }
}

/// The gear of a service that owns users and groups, with the resolver as a guest.
struct Provider;

/// The name of [`Provider`].
pub const PROVIDER: &str = "identity-provider";

#[async_trait]
impl Gear for Provider {
    async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

/// What runs on a [`Host`].
pub struct Setup<'a> {
    /// The root gear: the resolver, or [`PROVIDER`] with the resolver as a guest.
    pub root: &'static str,
    /// The only plugin for the complete facts, of vendor `acme`. With one the resolver has
    /// `rest.enabled`.
    pub plugin: Option<&'a Arc<MockIdentityResolver>>,
    /// The vendor in the settings of the resolver.
    pub vendor: &'a str,
    /// The only plugin for the identity directory, of vendor `acme`. With one the resolver has
    /// `rest.directory_enabled`.
    pub records: Option<&'a Arc<MockIdentityDirectory>>,
    /// The tenant check of the host.
    pub viewers: Option<Viewers>,
    /// `oop_http.auth_disabled` of the host, for development.
    pub auth_disabled: bool,
}

/// A resolver that serves on a host, as its root gear or beside
/// another one. It stops with the value.
pub struct Host {
    pub base_url: String,
    pub registry: Arc<GatedRegistry>,
    hub: Arc<ClientHub>,
    cancel: CancellationToken,
    run: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
}

/// Publishes and binds `plugin` for the complete facts, of vendor `acme`.
fn add_plugin(registry: &MockTypesRegistry, hub: &ClientHub, plugin: &Arc<MockIdentityResolver>) {
    let (id, content) = PluginV1::<IdentityResolverPluginSpecV1>::build_registration(
        "cf.test.remote_identity.plugin.v1",
        "acme",
        0,
    )
    .expect("a plugin instance");
    registry.seed(id.as_ref(), content);
    hub.register_scoped::<dyn IdentityResolverPluginBackend>(
        ClientScope::gts_id(id.as_ref()),
        Arc::clone(plugin) as Arc<dyn IdentityResolverPluginBackend>,
    );
}

/// Publishes and binds `records` for the identity directory, of vendor `acme`.
fn add_records(
    registry: &MockTypesRegistry,
    hub: &ClientHub,
    records: &Arc<MockIdentityDirectory>,
) {
    let (id, content) = PluginV1::<IdentityDirectoryPluginSpecV1>::build_registration(
        "cf.test.remote_records.plugin.v1",
        "acme",
        0,
    )
    .expect("a plugin instance");
    registry.seed(id.as_ref(), content);
    hub.register_scoped::<dyn IdentityDirectoryPluginBackend>(
        ClientScope::gts_id(id.as_ref()),
        Arc::clone(records) as Arc<dyn IdentityDirectoryPluginBackend>,
    );
}

impl Host {
    /// Starts the host with `plugin`, of vendor `acme`, as the only plugin, and
    /// with a closed registry.
    pub fn start(
        plugin: &Arc<MockIdentityResolver>,
        vendor: &str,
        directory: &Arc<Directory>,
    ) -> Self {
        let setup = Setup {
            root: GEAR,
            plugin: Some(plugin),
            vendor,
            records: None,
            viewers: None,
            auth_disabled: false,
        };
        Self::start_with(&setup, directory)
    }

    /// The resolver with both plugins as the root gear, listed, for `viewers`.
    pub async fn with_directory(
        plugin: &Arc<MockIdentityResolver>,
        records: &Arc<MockIdentityDirectory>,
        viewers: &Viewers,
        directory: &Arc<Directory>,
    ) -> Self {
        let setup = Setup {
            root: GEAR,
            plugin: Some(plugin),
            vendor: "acme",
            records: Some(records),
            viewers: Some(viewers.clone()),
            auth_disabled: false,
        };
        let host = Self::start_with(&setup, directory);
        host.open(directory).await;
        host
    }

    /// Starts `setup` with a closed registry.
    pub fn start_with(setup: &Setup<'_>, directory: &Arc<Directory>) -> Self {
        let Setup {
            root,
            plugin,
            vendor,
            records,
            viewers,
            auth_disabled,
        } = setup;
        let inner = MockTypesRegistry::new();
        let hub = Arc::new(ClientHub::new());
        if let Some(plugin) = plugin {
            add_plugin(&inner, &hub, plugin);
        }
        if let Some(records) = records {
            add_records(&inner, &hub, records);
        }
        let registry = Arc::new(GatedRegistry {
            inner,
            asked: Notify::new(),
            gate: Semaphore::new(0),
        });
        hub.register::<dyn PlatformTypesRegistryApi>(
            Arc::clone(&registry) as Arc<dyn PlatformTypesRegistryApi>
        );

        let gear = Arc::new(IdentityResolver::default());
        let mut gears = RegistryBuilder::default();
        gears.register_core_with_meta(GEAR, &[], Arc::clone(&gear) as Arc<dyn Gear>);
        gears.register_rest_with_meta(GEAR, gear as Arc<dyn RestApiCapability>);
        if *root == PROVIDER {
            gears.register_core_with_meta(PROVIDER, &[], Arc::new(Provider) as Arc<dyn Gear>);
        }
        let gears = gears.build_topo_sorted().expect("gears");

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
        let addr = listener.local_addr().expect("an address");
        let base_url = format!("http://{addr}");
        let tokens = SharedSecretInternalAuthenticator::try_new(
            SecretString::from(TOKEN.to_owned()),
            "identity-remote-fixture".to_owned(),
        )
        .expect("a secret");
        let options = OopServeOptions::new(
            (*root).to_owned(),
            Uuid::new_v4().to_string(),
            base_url.clone(),
            addr,
            Arc::clone(directory) as Arc<dyn DirectoryClient>,
        )
        .with_listener(listener)
        .with_internal_authenticator(Some(DynInternalAuthenticator::new(tokens)))
        .with_bearer_authenticator(viewers.clone().map(DynBearerAuthenticator::new))
        .with_auth_disabled(*auth_disabled)
        .with_drain_timeout(Duration::from_secs(1));
        let rest = json!({
            "enabled": plugin.is_some(), "directory_enabled": records.is_some(),
        });
        let config = json!({ "config": { "vendor": vendor, "rest": rest } });
        let cancel = CancellationToken::new();
        let runtime = HostRuntime::new(
            gears,
            Arc::new(Config(HashMap::from([(GEAR, config)]))),
            DbOptions::None,
            Arc::clone(&hub),
            cancel.clone(),
            Uuid::new_v4(),
            None,
        );
        Self {
            base_url,
            registry,
            hub,
            cancel,
            run: Some(tokio::spawn(runtime.run_oop_serving(options))),
        }
    }

    /// Starts the host with an open registry and waits until it is listed.
    pub async fn listed(plugin: &Arc<MockIdentityResolver>, directory: &Arc<Directory>) -> Self {
        let host = Self::start(plugin, "acme", directory);
        host.open(directory).await;
        host
    }

    /// Starts the resolver in the service of the provider, whose gear is the root
    /// gear, and waits until that one is listed: then the routes are there.
    pub async fn in_the_service_of_the_provider(
        plugin: &Arc<MockIdentityResolver>,
        directory: &Arc<Directory>,
    ) -> Self {
        let setup = Setup {
            root: PROVIDER,
            plugin: Some(plugin),
            vendor: "acme",
            records: None,
            viewers: None,
            auth_disabled: false,
        };
        let host = Self::start_with(&setup, directory);
        host.open(directory).await;
        host
    }

    /// Opens the registry and waits until the host is listed.
    pub async fn open(&self, directory: &Directory) {
        self.registry.open();
        directory.until_listed(&self.base_url).await;
    }

    /// The client of the gears in the process of the resolver.
    pub fn local(&self) -> Arc<dyn IdentityResolverApi> {
        self.hub.get::<dyn IdentityResolverApi>().expect("local")
    }

    /// The client of the identity directory, for the gears in the process of the resolver.
    pub fn local_identity_directory(&self) -> Arc<dyn IdentityDirectoryApi> {
        self.hub.get::<dyn IdentityDirectoryApi>().expect("local")
    }

    /// How the host ended, for a start-up that fails.
    pub async fn ended(mut self) -> anyhow::Result<()> {
        let run = self.run.take().expect("the host ends once");
        tokio::time::timeout(HANGS, run)
            .await
            .expect("the host ends")
            .expect("the host does not panic")
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Clone)]
struct Listed {
    gear: String,
    instance_id: String,
    uri: String,
}

/// A service directory in memory.
pub struct Directory(watch::Sender<Vec<Listed>>);

impl Directory {
    pub fn new() -> Arc<Self> {
        Arc::new(Self(watch::channel(Vec::new()).0))
    }

    /// The names of the listed gears.
    pub fn gears(&self) -> Vec<String> {
        self.0.borrow().iter().map(|l| l.gear.clone()).collect()
    }

    async fn until_listed(&self, uri: &str) {
        let mut listed = self.0.subscribe();
        let there = listed.wait_for(|all| all.iter().any(|l| l.uri == uri));
        tokio::time::timeout(HANGS, there)
            .await
            .expect("the resolver is listed")
            .expect("the directory stays");
    }

    fn endpoint(&self, gear: &str) -> Option<String> {
        let all = self.0.borrow();
        all.iter().find(|l| l.gear == gear).map(|l| l.uri.clone())
    }

    fn instances(&self, gear: Option<&str>) -> Vec<ServiceInstanceInfo> {
        let all = self.0.borrow();
        all.iter()
            .filter(|l| gear.is_none_or(|gear| l.gear == gear))
            .map(|l| {
                let mut info = ServiceInstanceInfo::default();
                info.gear.clone_from(&l.gear);
                info.instance_id.clone_from(&l.instance_id);
                info.rest_endpoint = Some(ServiceEndpoint::new(l.uri.clone()));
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
        let endpoint = self.endpoint(gear).map(ServiceEndpoint::new);
        endpoint.ok_or_else(|| DirectoryNotFound::new(format!("gear {gear}")).into())
    }

    async fn list_instances(&self, gear: &str) -> anyhow::Result<Vec<ServiceInstanceInfo>> {
        Ok(self.instances(Some(gear)))
    }

    async fn list_all_instances(&self) -> anyhow::Result<Vec<ServiceInstanceInfo>> {
        Ok(self.instances(None))
    }

    async fn register_with_lease(&self, info: RegisterInstanceInfo) -> anyhow::Result<RegisterAck> {
        let session_id = info.session_id;
        if let Some(endpoint) = info.rest_endpoint {
            self.0.send_modify(|all| {
                all.retain(|l| l.instance_id != info.instance_id);
                all.push(Listed {
                    gear: info.gear,
                    instance_id: info.instance_id,
                    uri: endpoint.uri,
                });
            });
        }
        Ok(RegisterAck {
            lease: RegistrationLease {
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
        _lease: RegistrationLease,
    ) -> anyhow::Result<()> {
        self.0
            .send_modify(|all| all.retain(|l| l.instance_id != instance_id));
        Ok(())
    }

    async fn heartbeat(
        &self,
        _gear: &str,
        _instance_id: &str,
        _lease: RegistrationLease,
        _reported: Option<ReportedState>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

#[async_trait]
impl EndpointResolver for Directory {
    async fn resolve_endpoint(&self, gear: &str) -> Result<Option<String>, ResolveError> {
        Ok(self.endpoint(gear))
    }
}

fn token_provider() -> InternalTokenProvider {
    InternalTokenProvider::new(|| CredentialState::Available(SecretString::from(TOKEN.to_owned())))
}

fn config(base_url: &str) -> ClientConfig {
    ClientConfig::new(base_url)
        .with_require_tls(false)
        .with_internal_token_provider(Some(token_provider()))
}

fn tuning() -> ClientTuning {
    ClientTuning {
        require_tls: Some(false),
        ..ClientTuning::default()
    }
    .with_internal_token_provider(Some(token_provider()))
}

/// The client of a fixed endpoint.
pub fn fixed(base_url: &str) -> Arc<dyn IdentityResolverApi> {
    Arc::new(IdentityResolverApiRestClient::new(config(base_url)).expect("a client"))
}

/// The client that asks `directory`.
pub fn resolving(directory: &Arc<Directory>) -> Arc<dyn IdentityResolverApi> {
    let directory = Arc::clone(directory) as Arc<dyn EndpointResolver>;
    Arc::new(IdentityResolverApiRestResolvingClient::new(
        directory,
        GEAR,
        tuning(),
    ))
}

/// The two clients of the identity directory. Each could present the token of a workload too.
pub fn remote_identity_directories(
    base_url: &str,
    directory: &Arc<Directory>,
) -> [(&'static str, Arc<dyn IdentityDirectoryApi>); 2] {
    let fixed = IdentityDirectoryApiRestClient::new(config(base_url)).expect("a client");
    let directory = Arc::clone(directory) as Arc<dyn EndpointResolver>;
    let resolving = IdentityDirectoryApiRestResolvingClient::new(directory, GEAR, tuning());
    [
        ("fixed", Arc::new(fixed)),
        ("resolving", Arc::new(resolving)),
    ]
}

type Found = (Arc<dyn IdentityResolverApi>, Arc<dyn IdentityDirectoryApi>);
type FoundClient = tokio::sync::oneshot::Sender<Found>;

/// A gear that consumes both contracts. It hands the clients that it finds in
/// `post_init` to the test.
#[toolkit::consumes(contract = identity_resolver_sdk::IdentityResolverApi, from = "identity-resolver")]
#[toolkit::consumes(contract = identity_resolver_sdk::IdentityDirectoryApi, from = "identity-resolver")]
struct RemoteConsumer {
    found: Mutex<Option<FoundClient>>,
}

/// The name that `#[toolkit::consumes]` derives from [`RemoteConsumer`].
const CONSUMER: &str = "remote-consumer";

#[async_trait]
impl Gear for RemoteConsumer {
    async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        Ok(())
    }

    async fn post_init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let hub = ctx.client_hub();
        let clients = (
            hub.get::<dyn IdentityResolverApi>()?,
            hub.get::<dyn IdentityDirectoryApi>()?,
        );
        let found = self.found.lock().unwrap().take().expect("one start-up");
        assert!(
            found.send(clients).is_ok(),
            "the test waits for the clients"
        );
        Ok(())
    }
}

/// A process with one consumer, and no resolver or an embedded one.
pub struct ConsumerHost {
    pub api: Arc<dyn IdentityResolverApi>,
    pub records: Arc<dyn IdentityDirectoryApi>,
    cancel: CancellationToken,
}

impl ConsumerHost {
    /// Starts the consumer. It asks `directory` for the resolver, or calls
    /// `endpoint` if there is one in its configuration.
    pub async fn start(directory: &Arc<Directory>, endpoint: Option<&str>) -> Self {
        let gears = RegistryBuilder::default();
        let hub = Arc::new(ClientHub::new());
        Self::run(gears, hub, HashMap::new(), directory, endpoint).await
    }

    /// Starts the consumer beside a resolver with `plugin` for the complete facts. This
    /// resolver takes the identity directory from the one at `records_from`.
    pub async fn with_embedded_resolver(
        plugin: &Arc<MockIdentityResolver>,
        records_from: &str,
        directory: &Arc<Directory>,
    ) -> Self {
        let mut gears = RegistryBuilder::default();
        let resolver = Arc::new(IdentityResolver::default());
        gears.register_core_with_meta(GEAR, &[], resolver as Arc<dyn Gear>);
        let hub = Arc::new(ClientHub::new());
        let registry = Arc::new(MockTypesRegistry::new());
        registry.install(&hub);
        add_plugin(&registry, &hub, plugin);
        let wiring = json!({
            "transport": "rest", "endpoint": records_from, "require_tls": false,
        });
        let config = json!({
            "config": { "vendor": "acme" },
            "clients": { "provides": { "identity_directory_api": wiring } },
        });
        let config = HashMap::from([(GEAR, config)]);
        Self::run(gears, hub, config, directory, None).await
    }

    async fn run(
        mut gears: RegistryBuilder,
        hub: Arc<ClientHub>,
        mut settings: HashMap<&'static str, Value>,
        directory: &Arc<Directory>,
        endpoint: Option<&str>,
    ) -> Self {
        let (found, client) = tokio::sync::oneshot::channel();
        let gear = RemoteConsumer {
            found: Mutex::new(Some(found)),
        };
        gears.register_core_with_meta(CONSUMER, &[], Arc::new(gear) as Arc<dyn Gear>);
        hub.register::<dyn DirectoryClient>(Arc::clone(directory) as Arc<dyn DirectoryClient>);
        let mut client_settings = json!({ "require_tls": false });
        if let Some(endpoint) = endpoint {
            client_settings["endpoint"] = json!(endpoint);
        }
        let config = json!({
            "config": {},
            "clients": { "consumes": { (GEAR): client_settings } }
        });
        settings.insert(CONSUMER, config);
        let cancel = CancellationToken::new();
        let runtime = HostRuntime::new(
            gears.build_topo_sorted().expect("gears"),
            Arc::new(Config(settings)),
            DbOptions::None,
            hub,
            cancel.clone(),
            Uuid::new_v4(),
            None,
        )
        .with_internal_token_provider(Some(token_provider()));
        tokio::spawn(runtime.run_gear_phases());
        let (api, records) = tokio::time::timeout(HANGS, client)
            .await
            .expect("the consumer starts")
            .expect("the consumer finds its clients");
        Self {
            api,
            records,
            cancel,
        }
    }
}

impl Drop for ConsumerHost {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Posts `body` to `path` with the credentials `headers`: the status and the body.
pub async fn post(
    base_url: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &Value,
) -> (u16, Value) {
    let (status, _, body) = post_raw(base_url, path, headers, body).await;
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

/// As [`post`]: the status, the headers and the bytes of the answer. The headers that
/// change with each answer are left out.
pub async fn post_raw(
    base_url: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &Value,
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let http = toolkit_http::HttpClientBuilder::new().retry(None).build();
    let mut request = http
        .expect("a client")
        .post(&format!("{base_url}/identity-resolver/v1{path}"))
        .header("content-type", "application/json")
        .body_bytes(serde_json::to_vec(body).expect("a body").into());
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let response = request.send().await.expect("a response");
    let status = response.status().as_u16();
    let headers = response.headers().iter();
    let headers = headers.filter(|(name, _)| !["date", "x-request-id"].contains(&name.as_str()));
    let headers = headers.map(|(name, value)| (name.to_string(), format!("{value:?}")));
    let headers = headers.collect();
    let body = response.bytes().await.expect("a body");
    (status, headers, body.to_vec())
}
