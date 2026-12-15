#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! Client options of `#[toolkit::consumes]` (#6106, contract-binding ADR-0004
//! "Client entries"): `gears.<consumer>.clients.consumes.types-registry.options`
//! configures the cache of that consumer's resolving clients. Two consumers of
//! the remote registry get different caches, omitted options keep the
//! defaults, and an invalid block fails boot naming the gear, the dependency
//! and the config path, also when a co-located registry wins.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::sync::CancellationToken;
use toolkit::GearCtx;
use toolkit::client_hub::ClientHub;
use toolkit::config::ConfigProvider;
use toolkit::contracts::Gear;
use toolkit::directory::{
    DirectoryClient, DirectoryNotFound, RegisterInstanceInfo, ServiceEndpoint, ServiceInstanceInfo,
};
use toolkit::registry::RegistryBuilder;
use toolkit::runtime::{DbOptions, HostRuntime};
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use types_registry_sdk::testing_platform::MockTypesRegistry;
use types_registry_sdk::{
    EntityField, FieldSelection, GtsTypeId, PlatformTypesRegistryApi, PlatformTypesRegistryApiExt,
    ReadOptions, TypesRegistryApi, TypesRegistryApiExt,
};

const STUB_TYPE: &str = "gts.cf.core.example.options_stub.v1~";
const ALPHA: &str = "alpha-consumer";
const BETA: &str = "beta-consumer";

// The generated wire fns are named after the contract and the provider, so
// each consumer of the same contracts lives in its own module.
mod alpha {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use async_trait::async_trait;
    use toolkit::GearCtx;
    use toolkit::contracts::Gear;

    #[toolkit::consumes(
        from = "types-registry",
        contract = [types_registry_sdk::PlatformTypesRegistryApi, types_registry_sdk::TypesRegistryApi]
    )]
    #[derive(Default)]
    pub struct AlphaConsumer {
        /// Set by `init`, which runs after the gear's clients are wired.
        pub initialized: Arc<AtomicBool>,
    }

    #[async_trait]
    impl Gear for AlphaConsumer {
        async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
            self.initialized.store(true, Ordering::SeqCst);
            Ok(())
        }
    }
}

mod beta {
    use async_trait::async_trait;
    use toolkit::GearCtx;
    use toolkit::contracts::Gear;

    #[toolkit::consumes(
        from = "types-registry",
        contract = [types_registry_sdk::PlatformTypesRegistryApi, types_registry_sdk::TypesRegistryApi]
    )]
    pub struct BetaConsumer;

    #[async_trait]
    impl Gear for BetaConsumer {
        async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
            Ok(())
        }
    }
}

use alpha::AlphaConsumer;
use beta::BetaConsumer;

/// A co-located registry: registers its local clients in `init`.
struct LocalRegistry;

#[async_trait]
impl Gear for LocalRegistry {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        Arc::new(MockTypesRegistry::new()).install(&ctx.client_hub());
        Ok(())
    }
}

/// A directory that names the stub registry.
struct StubDirectory(String);

#[async_trait]
impl DirectoryClient for StubDirectory {
    async fn resolve_grpc_service(&self, name: &str) -> anyhow::Result<ServiceEndpoint> {
        Err(DirectoryNotFound::new(format!("service {name}")).into())
    }

    async fn resolve_rest_service(&self, gear: &str) -> anyhow::Result<ServiceEndpoint> {
        match gear {
            "types-registry" => Ok(ServiceEndpoint::new(self.0.clone())),
            _ => Err(DirectoryNotFound::new(format!("gear {gear}")).into()),
        }
    }

    async fn list_instances(&self, _gear: &str) -> anyhow::Result<Vec<ServiceInstanceInfo>> {
        Ok(Vec::new())
    }

    async fn list_all_instances(&self) -> anyhow::Result<Vec<ServiceInstanceInfo>> {
        Ok(Vec::new())
    }

    async fn register_instance(&self, _info: RegisterInstanceInfo) -> anyhow::Result<()> {
        Ok(())
    }

    async fn deregister_instance(&self, _gear: &str, _instance_id: &str) -> anyhow::Result<()> {
        Ok(())
    }

    async fn send_heartbeat(&self, _gear: &str, _instance_id: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

/// A registry stand-in answering every `batchGet` with one entity under one
/// `ETag`. Records the `if_none_match` of each request: `None` for an
/// unconditional read, `Some` for a revalidation.
async fn stub_registry() -> (String, Arc<Mutex<Vec<Option<String>>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let received = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&received);
    let batch = json!({"items": [{
        "entity_key": STUB_TYPE,
        "status": "found",
        "etag": "\"t1\"",
        "entity": {
            "gts_id": STUB_TYPE,
            "gts_uuid": uuid::Uuid::from_u128(7),
            "kind": "type_schema",
            "lifecycle_status": "active",
            "ownership": "global",
            "content": {"title": "stub"},
        },
    }]})
    .to_string();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            let mut byte = [0_u8; 1];
            while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).await.unwrap_or(0) == 1 {
                head.push(byte[0]);
            }
            let head = String::from_utf8_lossy(&head).into_owned();
            assert!(head.starts_with("POST "), "only batch reads: {head}");
            let len: usize = head
                .lines()
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap();
            let mut bytes = vec![0; len];
            stream.read_exact(&mut bytes).await.unwrap();
            let request: Value = serde_json::from_slice(&bytes).unwrap();
            log.lock().unwrap().push(
                request["items"][0]["if_none_match"]
                    .as_str()
                    .map(str::to_owned),
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{batch}",
                batch.len()
            );
            drop(stream.write_all(response.as_bytes()).await);
        }
    });
    (format!("http://{addr}"), received)
}

struct Config(HashMap<String, Value>);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear_name: &str) -> Option<&Value> {
        self.0.get(gear_name)
    }
}

fn options_entry(options: &Value) -> Value {
    json!({
        "config": {},
        "clients": { "consumes": { "types-registry": { "options": options } } },
    })
}

/// A runtime over `gears` (name, gear) with `config`, its hub and its stop
/// token. `directory` is registered when given.
fn runtime(
    gears: Vec<(&'static str, Arc<dyn Gear>)>,
    config: HashMap<String, Value>,
    directory: Option<String>,
) -> (HostRuntime, Arc<ClientHub>, CancellationToken) {
    let mut builder = RegistryBuilder::default();
    for (name, gear) in gears {
        builder.register_core_with_meta(name, &[], gear);
    }
    let registry = builder.build_topo_sorted().expect("registry");
    let hub = Arc::new(ClientHub::default());
    if let Some(uri) = directory {
        hub.register::<dyn DirectoryClient>(
            Arc::new(StubDirectory(uri)) as Arc<dyn DirectoryClient>
        );
    }
    let cancel = CancellationToken::new();
    let runtime = HostRuntime::new(
        registry,
        Arc::new(Config(config)),
        DbOptions::None,
        Arc::clone(&hub),
        cancel.clone(),
        uuid::Uuid::new_v4(),
        None,
    );
    (runtime, hub, cancel)
}

/// Wait until `owner`'s view holds both resolving clients.
async fn wired(hub: &ClientHub, owner: &str) -> Arc<ClientHub> {
    let view = hub.for_gear(owner);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !(view.has_remote_proxy::<dyn PlatformTypesRegistryApi>()
        && view.has_remote_proxy::<dyn TypesRegistryApi>())
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{owner}: proxy wiring registers both resolving clients"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    view
}

/// Which client of a consumer reads.
#[derive(Clone, Copy)]
enum Plane {
    Platform,
    Tenant,
}

/// A tenant caller; the stub ignores its bearer.
fn caller() -> SecurityContext {
    SecurityContext::builder()
        .subject_id(uuid::Uuid::from_u128(1))
        .subject_tenant_id(uuid::Uuid::from_u128(2))
        .bearer_token("options-bearer".to_owned())
        .build()
        .expect("a tenant context")
}

/// Two exact reads through `view`'s client of `plane`; the validators sent.
async fn two_reads(
    view: &ClientHub,
    plane: Plane,
    received: &Mutex<Vec<Option<String>>>,
) -> Vec<Option<String>> {
    received.lock().unwrap().clear();
    let id = GtsTypeId::try_new(STUB_TYPE).unwrap();
    for _ in 0..2 {
        let options =
            ReadOptions::new().with_projection(FieldSelection::with(&[EntityField::Content]));
        let schema = match plane {
            Plane::Platform => {
                view.get::<dyn PlatformTypesRegistryApi>()
                    .unwrap()
                    .get_type_schema(&PlatformSecurityContext::outbound_marker(), &id, options)
                    .await
            }
            Plane::Tenant => {
                view.get::<dyn TypesRegistryApi>()
                    .unwrap()
                    .get_type_schema(&caller(), &id, options)
                    .await
            }
        }
        .expect("the stub answers");
        assert_eq!(schema.content, Some(json!({"title": "stub"})));
    }
    received.lock().unwrap().clone()
}

#[tokio::test]
async fn two_consumers_of_the_remote_registry_get_their_own_options() {
    let (uri, received) = stub_registry().await;
    let (runtime, hub, cancel) = runtime(
        vec![
            (ALPHA, Arc::new(AlphaConsumer::default()) as Arc<dyn Gear>),
            (BETA, Arc::new(BetaConsumer) as Arc<dyn Gear>),
        ],
        HashMap::from([
            // Alpha revalidates every read; beta sets no options.
            (
                ALPHA.to_owned(),
                options_entry(&json!({ "cache": { "freshness_window": "0s" } })),
            ),
            (BETA.to_owned(), json!({ "config": {} })),
        ]),
        Some(uri),
    );
    let host = tokio::spawn(runtime.run_gear_phases());

    let alpha = wired(&hub, ALPHA).await;
    let beta = wired(&hub, BETA).await;
    // One block configures both clients of a consumer, each with its own cache.
    for plane in [Plane::Platform, Plane::Tenant] {
        assert_eq!(
            two_reads(&alpha, plane, &received).await,
            [None, Some("\"t1\"".to_owned())],
            "a zero freshness window revalidates the cached snapshot"
        );
        assert_eq!(
            two_reads(&beta, plane, &received).await,
            [None],
            "omitted options keep the default window: the second read is a cache hit"
        );
    }

    cancel.cancel();
    host.await.expect("host task").expect("a clean shutdown");
}

/// Boot `gears` with `config` and return the rendered error chain.
async fn boot_error(
    gears: Vec<(&'static str, Arc<dyn Gear>)>,
    config: HashMap<String, Value>,
) -> String {
    let (runtime, _hub, cancel) = runtime(gears, config, None);
    let result = tokio::time::timeout(Duration::from_secs(30), runtime.run_gear_phases())
        .await
        .expect("boot fails without waiting");
    cancel.cancel();
    format!("{:#}", result.expect_err("invalid options fail boot"))
}

fn assert_names_the_entry(error: &str, key: &str) {
    for needle in [
        ALPHA,
        "types-registry",
        "gears.alpha-consumer.clients.consumes.types-registry.options",
        key,
    ] {
        assert!(error.contains(needle), "`{needle}` missing from: {error}");
    }
}

#[tokio::test]
async fn invalid_options_fail_wiring_with_gear_dependency_and_path() {
    let error = boot_error(
        vec![(ALPHA, Arc::new(AlphaConsumer::default()) as Arc<dyn Gear>)],
        HashMap::from([(
            ALPHA.to_owned(),
            options_entry(&json!({ "cache": { "max_entires": 10 } })),
        )]),
    )
    .await;
    assert_names_the_entry(&error, "max_entires");
}

#[tokio::test]
async fn a_co_located_registry_still_validates_the_options() {
    let gears = |alpha: AlphaConsumer| {
        vec![
            ("types-registry", Arc::new(LocalRegistry) as Arc<dyn Gear>),
            (ALPHA, Arc::new(alpha) as Arc<dyn Gear>),
        ]
    };
    let error = boot_error(
        gears(AlphaConsumer::default()),
        HashMap::from([(
            ALPHA.to_owned(),
            options_entry(&json!({ "cache": { "freshness_window": 5 } })),
        )]),
    )
    .await;
    assert_names_the_entry(&error, "invalid type");

    // Valid options with a co-located registry: the consumer gets the local
    // client and builds no resolving client of its own, and one warning says
    // the block is not applied.
    let logs = Captured::default();
    let writer = logs.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish(),
    );
    let initialized = Arc::new(AtomicBool::new(false));
    let (runtime, hub, cancel) = runtime(
        gears(AlphaConsumer {
            initialized: Arc::clone(&initialized),
        }),
        HashMap::from([(
            ALPHA.to_owned(),
            options_entry(&json!({ "cache": { "max_entries": 1 } })),
        )]),
        None,
    );
    let host = tokio::spawn(runtime.run_gear_phases());
    let view = hub.for_gear(ALPHA);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !initialized.load(Ordering::SeqCst) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the consumer starts"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(view.try_get_local::<dyn TypesRegistryApi>().is_some());
    assert!(!view.has_remote_proxy::<dyn PlatformTypesRegistryApi>());
    assert!(!view.has_remote_proxy::<dyn TypesRegistryApi>());
    cancel.cancel();
    host.await.expect("host task").expect("a clean shutdown");

    let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert_eq!(
        logs.matches("the client options are valid but not applied")
            .count(),
        1,
        "one warning for the entry, though both clients parse it: {logs}"
    );
    assert!(
        logs.contains("gears.alpha-consumer.clients.consumes.types-registry.options"),
        "{logs}"
    );
    assert!(
        !logs.contains("is not read by any client"),
        "the registry's clients read the block: {logs}"
    );
}

/// Resolves nothing: the shared-proxy test only builds clients.
struct NoEndpoint;

#[async_trait]
impl toolkit::discovery::EndpointResolver for NoEndpoint {
    async fn resolve_endpoint(
        &self,
        _gear: &str,
    ) -> Result<Option<String>, toolkit::discovery::ResolveError> {
        Ok(None)
    }
}

/// Run `owner`'s generated wire fns for the registry on `hub` with `options`.
fn wire_directly(hub: &ClientHub, owner: &str, options: &Value) {
    let path = format!("gears.{owner}.clients.consumes.types-registry");
    let mut wired = 0;
    for registration in toolkit::inventory::iter::<toolkit::discovery::ConsumerRegistration> {
        if registration.owner_gear != owner || registration.dep_gear != "types-registry" {
            continue;
        }
        let input = toolkit::discovery::WireInput::new(
            Arc::new(NoEndpoint),
            toolkit_contract::wiring::ClientTuning::default(),
        )
        .with_options(options.clone())
        .with_config_path(path.clone());
        (registration.wire)(hub, input).expect("valid options wire");
        wired += 1;
    }
    assert_eq!(wired, 2, "{owner} consumes both contracts");
}

/// A hub without an owning gear keeps one process-wide proxy per contract: a
/// second consumer reuses the first one's client, and a warning says its own
/// non-empty options are ignored. Empty options are not warned about.
#[test]
fn a_shared_proxy_warns_that_a_later_consumers_options_are_ignored() {
    let logs = Captured::default();
    let writer = logs.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish(),
    );
    let hub = ClientHub::new();
    assert!(hub.owner().is_none());
    wire_directly(&hub, ALPHA, &json!({ "cache": { "max_entries": 1 } }));
    wire_directly(&hub, BETA, &json!({ "cache": {} }));
    wire_directly(&hub, BETA, &json!({ "cache": { "max_size_bytes": "1MB" } }));

    let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert_eq!(
        logs.matches("the client options are ignored").count(),
        2,
        "one warning per contract, for the non-empty block only: {logs}"
    );
    assert!(
        logs.contains("gears.beta-consumer.clients.consumes.types-registry.options"),
        "{logs}"
    );
    assert!(!logs.contains("gears.alpha-consumer"), "{logs}");
}

/// Collects formatted log lines.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
