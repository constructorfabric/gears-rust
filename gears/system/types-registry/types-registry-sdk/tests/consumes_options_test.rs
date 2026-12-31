#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! Client options of `#[toolkit::consumes]` (#6106, contract-binding ADR-0004
//! "SDK client options"): `gears.<consumer>.clients.consumes.types-registry.options`
//! configures the cache of that consumer's resolving clients. Two consumers of
//! one registry endpoint keep their own options, caches and credentials,
//! omitted options keep the defaults, and an invalid block fails boot naming
//! the gear, the dependency and the path, also when a co-located registry wins.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use secrecy::SecretString;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::ClientHub;
use toolkit::config::ConfigProvider;
use toolkit::contracts::Gear;
use toolkit::discovery::{ConsumerRegistration, EndpointResolver, ResolveError};
use toolkit::registry::RegistryBuilder;
use toolkit::runtime::{DbOptions, HostRuntime};
use toolkit_contract::runtime::client_options::ClientOptionsBlock;
use toolkit_contract::runtime::config::{CredentialState, InternalTokenProvider};
use toolkit_contract::wiring::ClientTuning;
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
macro_rules! consumer {
    ($module:ident, $gear:ident) => {
        mod $module {
            use std::sync::Arc;
            use std::sync::atomic::{AtomicBool, Ordering};

            #[toolkit::consumes(
                from = "types-registry",
                contract = [types_registry_sdk::PlatformTypesRegistryApi, types_registry_sdk::TypesRegistryApi]
            )]
            #[derive(Default)]
            pub struct $gear {
                /// Set by `post_init`, which runs after the clients are wired.
                pub wired: Arc<AtomicBool>,
            }

            #[async_trait::async_trait]
            impl toolkit::contracts::Gear for $gear {
                async fn init(&self, _ctx: &toolkit::GearCtx) -> anyhow::Result<()> {
                    Ok(())
                }

                async fn post_init(&self, _ctx: &toolkit::GearCtx) -> anyhow::Result<()> {
                    self.wired.store(true, Ordering::SeqCst);
                    Ok(())
                }
            }
        }
    };
}
consumer!(alpha, AlphaConsumer);
consumer!(beta, BetaConsumer);

use alpha::AlphaConsumer;
use beta::BetaConsumer;

/// A co-located registry: registers its local clients in `init`.
struct LocalRegistry;

#[async_trait]
impl Gear for LocalRegistry {
    async fn init(&self, ctx: &toolkit::GearCtx) -> anyhow::Result<()> {
        Arc::new(MockTypesRegistry::new()).install(&ctx.client_hub());
        Ok(())
    }
}

/// The credentials and the validator of one read the stub received.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Received {
    authorization: Option<String>,
    internal_token: Option<String>,
    if_none_match: Option<String>,
}

/// A registry stand-in answering every `batchGet` with one entity under one
/// `ETag`.
async fn stub_registry() -> (String, Arc<Mutex<Vec<Received>>>) {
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
            let header = |name: &str| {
                head.lines().find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.trim()
                        .eq_ignore_ascii_case(name)
                        .then(|| value.trim().to_owned())
                })
            };
            let len: usize = header("content-length").unwrap().parse().unwrap();
            let mut bytes = vec![0; len];
            stream.read_exact(&mut bytes).await.unwrap();
            let request: Value = serde_json::from_slice(&bytes).unwrap();
            log.lock().unwrap().push(Received {
                authorization: header("authorization"),
                internal_token: header("x-toolkit-internal-token"),
                if_none_match: request["items"][0]["if_none_match"]
                    .as_str()
                    .map(str::to_owned),
            });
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

/// The gear section whose `types-registry` client entry is `entry`.
fn section(entry: &Value) -> Value {
    json!({ "config": {}, "clients": { "consumes": { "types-registry": entry } } })
}

fn runtime(
    gears: Vec<(&'static str, Arc<dyn Gear>)>,
    config: HashMap<String, Value>,
) -> (HostRuntime, Arc<ClientHub>, CancellationToken) {
    let mut builder = RegistryBuilder::default();
    for (name, gear) in gears {
        builder.register_core_with_meta(name, &[], gear);
    }
    let hub = Arc::new(ClientHub::default());
    let cancel = CancellationToken::new();
    let runtime = HostRuntime::new(
        builder.build_topo_sorted().expect("registry"),
        Arc::new(Config(config)),
        DbOptions::None,
        Arc::clone(&hub),
        cancel.clone(),
        uuid::Uuid::new_v4(),
        None,
    );
    (runtime, hub, cancel)
}

async fn until(what: &str, flag: &AtomicBool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !flag.load(Ordering::SeqCst) {
        assert!(tokio::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// A caller of tenant `tenant` with its own bearer.
fn caller(tenant: u128, bearer: &str) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(uuid::Uuid::from_u128(tenant))
        .subject_tenant_id(uuid::Uuid::from_u128(tenant))
        .bearer_token(bearer.to_owned())
        .build()
        .expect("a tenant context")
}

/// Two exact reads through `view`'s platform client, or its tenant one with a
/// caller. What the stub received.
async fn two_reads(
    view: &ClientHub,
    caller: Option<&SecurityContext>,
    received: &Mutex<Vec<Received>>,
) -> Vec<Received> {
    received.lock().unwrap().clear();
    let id = GtsTypeId::try_new(STUB_TYPE).unwrap();
    for _ in 0..2 {
        let options =
            ReadOptions::new().with_projection(FieldSelection::with(&[EntityField::Content]));
        let schema = if let Some(caller) = caller {
            let client = view.get::<dyn TypesRegistryApi>().unwrap();
            client.get_type_schema(caller, &id, options).await
        } else {
            let client = view.get::<dyn PlatformTypesRegistryApi>().unwrap();
            let marker = PlatformSecurityContext::outbound_marker();
            client.get_type_schema(&marker, &id, options).await
        }
        .expect("the stub answers");
        assert_eq!(schema.content, Some(json!({"title": "stub"})));
    }
    received.lock().unwrap().clone()
}

/// The validators and the one credential of `reads`.
fn validators(reads: &[Received], credential: fn(&Received) -> &Option<String>) -> Validators {
    let credentials: Vec<_> = reads.iter().map(|r| credential(r).clone()).collect();
    assert!(
        credentials.iter().all(|c| *c == credentials[0]),
        "{credentials:?}"
    );
    (
        credentials[0].clone().unwrap_or_default(),
        reads.iter().map(|r| r.if_none_match.clone()).collect(),
    )
}
type Validators = (String, Vec<Option<String>>);

/// Reads of a zero freshness window: the second revalidates the snapshot.
fn revalidated() -> Vec<Option<String>> {
    vec![None, Some("\"t1\"".to_owned())]
}

/// Reads of the default window: the second is a cache hit.
fn cached() -> Vec<Option<String>> {
    vec![None]
}

/// Through the whole runtime: alpha revalidates every read, beta sets no
/// options. Each call carries the bearer of its own consumer's caller, and no
/// consumer is served from the other's cache.
#[tokio::test]
async fn two_consumers_of_one_endpoint_get_their_own_options() {
    let (uri, received) = stub_registry().await;
    let (alpha, beta) = (AlphaConsumer::default(), BetaConsumer::default());
    let wired = [Arc::clone(&alpha.wired), Arc::clone(&beta.wired)];
    let (runtime, hub, cancel) = runtime(
        vec![
            (ALPHA, Arc::new(alpha) as Arc<dyn Gear>),
            (BETA, Arc::new(beta) as Arc<dyn Gear>),
        ],
        HashMap::from([
            (
                ALPHA.to_owned(),
                section(&json!({
                    "endpoint": uri,
                    "options": { "cache": { "freshness_window": "0s" } }
                })),
            ),
            (BETA.to_owned(), section(&json!({ "endpoint": uri }))),
        ]),
    );
    let host = tokio::spawn(runtime.run_gear_phases());
    for flag in &wired {
        until("the consumers' clients are wired", flag).await;
    }
    let (alpha, beta) = (hub.for_gear(ALPHA), hub.for_gear(BETA));

    // One block configures both clients of a consumer.
    let platform = |reads: Vec<Received>| validators(&reads, |r| &r.internal_token).1;
    assert_eq!(
        platform(two_reads(&alpha, None, &received).await),
        revalidated()
    );
    assert_eq!(platform(two_reads(&beta, None, &received).await), cached());

    let tenant = |reads: Vec<Received>| validators(&reads, |r| &r.authorization);
    let (a, b) = (caller(1, "alpha-bearer"), caller(2, "beta-bearer"));
    assert_eq!(
        tenant(two_reads(&alpha, Some(&a), &received).await),
        ("Bearer alpha-bearer".to_owned(), revalidated())
    );
    assert_eq!(
        tenant(two_reads(&beta, Some(&b), &received).await),
        ("Bearer beta-bearer".to_owned(), cached())
    );

    cancel.cancel();
    host.await.expect("host task").expect("a clean shutdown");
}

/// One shared resolver, as the runtime gives every consumer.
struct Shared(String);

#[async_trait]
impl EndpointResolver for Shared {
    async fn resolve_endpoint(&self, _gear: &str) -> Result<Option<String>, ResolveError> {
        Ok(Some(self.0.clone()))
    }
}

/// Run `owner`'s generated wire fns for the registry on `hub`.
fn wire(
    hub: &ClientHub,
    owner: &str,
    resolver: &Arc<dyn EndpointResolver>,
    token: &str,
    options: Value,
) {
    let token = SecretString::from(token.to_owned());
    let tuning = ClientTuning::default().with_internal_token_provider(Some(
        InternalTokenProvider::new(move || CredentialState::Available(token.clone())),
    ));
    let hub = hub.with_client_options(Some(ClientOptionsBlock::new(options)));
    let mut wired = 0;
    for registration in toolkit::inventory::iter::<ConsumerRegistration> {
        if registration.owner_gear == owner {
            (registration.wire)(&hub, Arc::clone(resolver), tuning.clone()).expect("wired");
            wired += 1;
        }
    }
    assert_eq!(wired, 2, "{owner} consumes both contracts");
}

/// Two consumers behind one resolver, each with its own platform credential:
/// options and credentials stay with their consumer, in either wiring order.
#[tokio::test]
async fn options_and_platform_credentials_stay_with_their_consumer() {
    let consumers = [
        (
            ALPHA,
            "alpha-token",
            json!({ "cache": { "freshness_window": "0s" } }),
        ),
        (BETA, "beta-token", json!({})),
    ];
    for order in [[0, 1], [1, 0]] {
        let (uri, received) = stub_registry().await;
        let resolver: Arc<dyn EndpointResolver> = Arc::new(Shared(uri));
        let hub = ClientHub::new();
        for index in order {
            let (owner, token, options) = &consumers[index];
            wire(
                &hub.for_gear(*owner),
                owner,
                &resolver,
                token,
                options.clone(),
            );
        }
        let token = |reads: Vec<Received>| validators(&reads, |r| &r.internal_token);
        assert_eq!(
            token(two_reads(&hub.for_gear(ALPHA), None, &received).await),
            ("alpha-token".to_owned(), revalidated())
        );
        assert_eq!(
            token(two_reads(&hub.for_gear(BETA), None, &received).await),
            ("beta-token".to_owned(), cached())
        );
    }
}

/// Boot `gears` with alpha's `options` and return the rendered error chain.
async fn boot_error(gears: Vec<(&'static str, Arc<dyn Gear>)>, options: &Value) -> String {
    let config = HashMap::from([(ALPHA.to_owned(), section(&json!({ "options": options })))]);
    let (runtime, _hub, _cancel) = runtime(gears, config);
    let result = tokio::time::timeout(Duration::from_secs(30), runtime.run_gear_phases())
        .await
        .expect("boot fails without waiting");
    format!("{:#}", result.expect_err("invalid options fail boot"))
}

/// The consumer, and the co-located registry when `local`.
fn gears(local: bool, alpha: AlphaConsumer) -> Vec<(&'static str, Arc<dyn Gear>)> {
    let mut gears = vec![(ALPHA, Arc::new(alpha) as Arc<dyn Gear>)];
    if local {
        gears.push(("types-registry", Arc::new(LocalRegistry)));
    }
    gears
}

#[tokio::test]
async fn invalid_options_fail_boot_with_gear_dependency_and_path() {
    for local in [false, true] {
        for (options, problem) in [
            (
                json!({ "cache": { "max_entires": 10 } }),
                "`cache`: unknown field `max_entires`",
            ),
            (
                json!({ "cache": { "freshness_window": "hunter2" } }),
                "`cache.freshness_window`: invalid value: string, expected a duration",
            ),
        ] {
            let error = boot_error(gears(local, AlphaConsumer::default()), &options).await;
            for part in [
                "gear `alpha-consumer`",
                "from `types-registry`",
                "`gears.alpha-consumer.clients.consumes.types-registry.options`",
                problem,
            ] {
                assert!(error.contains(part), "`{part}` missing from: {error}");
            }
            assert!(!error.contains("hunter2"), "{error}");
        }
    }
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

/// Valid options with a co-located registry: the consumer gets the local
/// client, builds none of its own, and one warning says the block is not
/// applied.
#[tokio::test]
async fn a_co_located_registry_leaves_valid_options_unapplied_and_says_so() {
    let logs = Captured::default();
    let writer = logs.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish(),
    );
    let alpha = AlphaConsumer::default();
    let wired = Arc::clone(&alpha.wired);
    let config = HashMap::from([(
        ALPHA.to_owned(),
        section(&json!({ "options": { "cache": { "max_entries": 1 } } })),
    )]);
    let (runtime, hub, cancel) = runtime(gears(true, alpha), config);
    let host = tokio::spawn(runtime.run_gear_phases());
    until("the consumer starts", &wired).await;

    let view = hub.for_gear(ALPHA);
    assert!(
        view.try_get_local::<dyn PlatformTypesRegistryApi>()
            .is_some()
    );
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
    assert!(!logs.contains("not read by any client"), "{logs}");
}
