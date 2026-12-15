//! `clients.consumes.<dep>.transport` and the endpoint rules of client entries
//! (contract-binding ADR-0004, "Client entries", #5752): the entry picks among
//! the transports a wire fn compiled in, readiness follows the pick, a
//! co-located provider still wins, and a transport no registration of the
//! dependency compiled in fails start-up with the entry's path.

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::host_runtime_wiring_tests::{Journal, Spec, config, hub_with, registry};
use super::{DbOptions, HostRuntime};
use crate::client_hub::ClientHub;
use crate::config::ConfigProvider;
use crate::discovery::{
    ConsumerRegistration, EndpointResolver, RemoteTransport, WireInput, WireOutcome,
};
use crate::registry::{RegistryBuilder, RegistryError};
use crate::runtime::PREPARATION_GATE;

const PARCEL_GRPC: &str = "parcel.v1.ParcelApi";

/// The consumed contract: its client records what it was built from.
trait Parcel: Send + Sync {
    fn client(&self) -> &ParcelClient;
}

#[derive(Default)]
struct ParcelClient {
    transport: Option<RemoteTransport>,
    resolver: Option<Arc<dyn EndpointResolver>>,
    timeout: Option<Duration>,
    require_tls: Option<bool>,
    /// The `endpoint` of a provider's `clients.provides` entry.
    endpoint: Option<String>,
}

impl Parcel for ParcelClient {
    fn client(&self) -> &ParcelClient {
        self
    }
}

/// The body `#[toolkit::consumes]` emits for a contract that compiled in
/// `compiled`, defaulting to `default`.
fn wire_parcel(
    hub: &ClientHub,
    input: WireInput,
    compiled: &[RemoteTransport],
    default: RemoteTransport,
) -> anyhow::Result<WireOutcome> {
    let transport = input.select_transport(compiled, default);
    if hub.try_get_local::<dyn Parcel>().is_some() {
        return Ok(WireOutcome::Local);
    }
    if hub.has_provided_proxy::<dyn Parcel>() {
        return Ok(WireOutcome::Provided);
    }
    if hub.has_remote_proxy::<dyn Parcel>() {
        anyhow::bail!("consumed twice");
    }
    hub.register_remote_proxy::<dyn Parcel>(Arc::new(ParcelClient {
        transport: Some(transport),
        timeout: input.tuning.timeout,
        require_tls: input.tuning.require_tls,
        resolver: Some(input.resolver),
        endpoint: None,
    }));
    Ok(match transport {
        RemoteTransport::Rest => WireOutcome::Remote,
        RemoteTransport::Grpc => WireOutcome::RemoteGrpc {
            service: PARCEL_GRPC,
        },
    })
}

/// `transports = [rest, grpc]`, REST by default.
fn wire_both(hub: &ClientHub, input: WireInput) -> anyhow::Result<WireOutcome> {
    wire_parcel(
        hub,
        input,
        &[RemoteTransport::Rest, RemoteTransport::Grpc],
        RemoteTransport::Rest,
    )
}

/// REST only, as without `transports`.
fn wire_rest_only(hub: &ClientHub, input: WireInput) -> anyhow::Result<WireOutcome> {
    wire_parcel(hub, input, &[RemoteTransport::Rest], RemoteTransport::Rest)
}

/// A second contract of the same dependency, REST only. The test client type
/// is shared, so it goes into another view to get past the duplicate check.
fn wire_other_rest_only(hub: &ClientHub, input: WireInput) -> anyhow::Result<WireOutcome> {
    let view = hub.for_gear(format!("{}-other", hub.owner().unwrap_or("sdk")));
    wire_rest_only(&view, input)
}

static A_BOTH: ConsumerRegistration = ConsumerRegistration {
    owner_gear: "a",
    dep_gear: "parcel",
    wire: wire_both,
};

static B_BOTH: ConsumerRegistration = ConsumerRegistration {
    owner_gear: "b",
    dep_gear: "parcel",
    wire: wire_both,
};

static A_REST_ONLY: ConsumerRegistration = ConsumerRegistration {
    owner_gear: "a",
    dep_gear: "parcel",
    wire: wire_rest_only,
};

static A_OTHER_REST_ONLY: ConsumerRegistration = ConsumerRegistration {
    owner_gear: "a",
    dep_gear: "parcel",
    wire: wire_other_rest_only,
};

/// A runtime hosting consumer gears `a` and `b`; `parcel` is remote.
fn runtime(cfg: Arc<dyn ConfigProvider>) -> HostRuntime {
    let journal = Arc::new(Journal::default());
    HostRuntime::new(
        registry(&[Spec::app("a"), Spec::app("b")], &[], &journal),
        cfg,
        DbOptions::None,
        hub_with(&journal),
        CancellationToken::new(),
        Uuid::new_v4(),
        None,
    )
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "callers build the entries inline"
)]
fn entries(a: serde_json::Value, b: serde_json::Value) -> Arc<dyn ConfigProvider> {
    config(serde_json::json!({
        "a": { "clients": { "consumes": { "parcel": a } } },
        "b": { "clients": { "consumes": { "parcel": b } } },
    }))
}

fn client_of(runtime: &HostRuntime, gear: &str) -> Arc<dyn Parcel> {
    runtime
        .client_hub
        .for_gear(gear)
        .get::<dyn Parcel>()
        .unwrap()
}

fn parcel_unresolved(runtime: &HostRuntime) -> bool {
    runtime
        .dep_checker
        .unresolved_deps()
        .contains(&"parcel".to_owned())
}

/// Collects formatted log lines.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    /// Run `f` with WARN logs captured, and return them.
    fn warnings(f: impl FnOnce()) -> String {
        let captured = Self::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        crate::test_tracing::keep_interest_shared();
        tracing::subscriber::with_default(subscriber, f);
        String::from_utf8(captured.0.lock().clone()).unwrap()
    }
}

/// Without an entry `transport` the code's default applies; with one, each
/// value builds that transport's client, and readiness probes its target.
#[tokio::test]
async fn the_entry_picks_the_transport_and_readiness_follows() {
    let runtime = runtime(entries(
        serde_json::json!({ "transport": "grpc" }),
        serde_json::json!({ "timeout": "1s" }),
    ));
    let outcomes = runtime
        .wire_consumer_registrations(&[&A_BOTH, &B_BOTH])
        .unwrap();

    assert_eq!(
        outcomes,
        [
            WireOutcome::RemoteGrpc {
                service: PARCEL_GRPC
            },
            WireOutcome::Remote
        ]
    );
    assert_eq!(
        client_of(&runtime, "a").client().transport,
        Some(RemoteTransport::Grpc)
    );
    assert_eq!(
        client_of(&runtime, "b").client().transport,
        Some(RemoteTransport::Rest),
        "no entry transport keeps the code's default"
    );
    runtime.check_client_transports().unwrap();
}

/// Two consumers of one provider with different transports get different
/// clients, whichever wires first, and the dep waits for both targets.
#[tokio::test]
async fn two_consumers_of_one_provider_pick_their_own_transports() {
    let (runtime, gears) = {
        let runtime = runtime(entries(
            serde_json::json!({ "transport": "grpc" }),
            serde_json::json!({ "transport": "rest" }),
        ));
        let gears = Arc::new(crate::runtime::GearManager::new());
        runtime
            .client_hub
            .register::<dyn crate::DirectoryClient>(Arc::new(
                crate::directory::test_support::ManagerDirectoryClient::new(Arc::clone(&gears)),
            ));
        (runtime, gears)
    };
    runtime
        .wire_consumer_registrations(&[&B_BOTH, &A_BOTH])
        .unwrap();
    let (a, b) = (client_of(&runtime, "a"), client_of(&runtime, "b"));
    assert!(!Arc::ptr_eq(&a, &b));
    assert_eq!(a.client().transport, Some(RemoteTransport::Grpc));
    assert_eq!(b.client().transport, Some(RemoteTransport::Rest));

    // The gRPC service alone does not satisfy the REST consumer.
    gears
        .register_instance(Arc::new(
            crate::runtime::GearInstance::new("parcel", Uuid::new_v4())
                .with_grpc_service(PARCEL_GRPC, crate::runtime::Endpoint::http("parcel", 50051)),
        ))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(parcel_unresolved(&runtime), "the REST consumer still waits");

    gears
        .register_instance(Arc::new(
            crate::runtime::GearInstance::new("parcel", Uuid::new_v4())
                .with_rest_endpoint(crate::runtime::Endpoint::http("parcel", 8080)),
        ))
        .unwrap();
    super::host_runtime_wiring_tests::until("both targets resolved", || {
        runtime.dep_checker.unresolved_deps() == [PREPARATION_GATE]
    })
    .await;
    runtime.cancel.cancel();
}

/// `endpoint` is the address of the transport in use, also one picked in
/// config: a gRPC client gets it and the dep needs no probe.
#[tokio::test]
async fn endpoint_is_the_address_of_the_picked_transport() {
    let runtime = runtime(entries(
        serde_json::json!({ "transport": "grpc", "endpoint": "http://parcel:50051" }),
        serde_json::json!({}),
    ));
    runtime.wire_consumer_registrations(&[&A_BOTH]).unwrap();

    assert!(
        !parcel_unresolved(&runtime),
        "a static endpoint needs no probe"
    );
    let a = client_of(&runtime, "a");
    let resolver = a.client().resolver.as_ref().unwrap();
    assert_eq!(
        resolver
            .resolve_grpc_endpoint(PARCEL_GRPC)
            .await
            .unwrap()
            .as_deref(),
        Some("http://parcel:50051")
    );
}

/// A transport the contract did not compile in fails start-up with the
/// entry's path.
#[tokio::test]
async fn a_transport_not_compiled_in_is_an_error_naming_the_entry() {
    let runtime = runtime(entries(
        serde_json::json!({ "transport": "grpc" }),
        serde_json::json!({}),
    ));
    let outcomes = runtime
        .wire_consumer_registrations(&[&A_REST_ONLY])
        .unwrap();
    assert_eq!(outcomes, [WireOutcome::Remote], "the contract keeps REST");

    let err = runtime.check_client_transports().unwrap_err();
    assert!(
        matches!(err, RegistryError::ProxyWiring { gear: "a", .. }),
        "{err:?}"
    );
    let msg = format!("{:#}", anyhow::Error::from(err));
    assert!(
        msg.contains("gears.a.clients.consumes.parcel.transport: `grpc` is not compiled in"),
        "{msg}"
    );
}

/// A gear that consumes one dep over a REST-only contract and a contract
/// compiled for both: the entry's `grpc` applies to the second, the first
/// keeps REST, and start-up goes on.
#[tokio::test]
async fn the_entry_applies_to_the_contracts_that_compiled_it_in() {
    let runtime = runtime(entries(
        serde_json::json!({ "transport": "grpc", "grpc_endpoint": "http://parcel:50051" }),
        serde_json::json!({}),
    ));
    let outcomes = runtime
        .wire_consumer_registrations(&[&A_OTHER_REST_ONLY, &A_BOTH])
        .unwrap();

    assert_eq!(
        outcomes,
        [
            WireOutcome::Remote,
            WireOutcome::RemoteGrpc {
                service: PARCEL_GRPC
            }
        ]
    );
    runtime.check_client_transports().unwrap();
}

/// A co-located provider wins over an explicit transport and endpoint, which
/// are reported as having no effect; the transport is still checked.
#[tokio::test]
async fn a_local_provider_wins_over_an_explicit_transport() {
    let runtime = runtime(entries(
        serde_json::json!({ "transport": "grpc", "endpoint": "http://parcel:50051" }),
        serde_json::json!({}),
    ));
    runtime
        .client_hub
        .register::<dyn Parcel>(Arc::new(ParcelClient::default()));

    let logs = Captured::warnings(|| {
        let outcomes = runtime.wire_consumer_registrations(&[&A_BOTH]).unwrap();
        assert_eq!(outcomes, [WireOutcome::Local]);
    });

    assert!(!parcel_unresolved(&runtime));
    assert_eq!(client_of(&runtime, "a").client().transport, None);
    assert!(
        logs.contains(
            "gears.a.clients.consumes.parcel: `parcel` is in this process and its local client \
             is used; the entry's keys have no effect: endpoint, transport"
        ),
        "{logs}"
    );
    runtime.check_client_transports().unwrap();

    // Not compiled in is an error also when the local client wins.
    let runtime = self::runtime(entries(
        serde_json::json!({ "transport": "grpc" }),
        serde_json::json!({}),
    ));
    runtime
        .client_hub
        .register::<dyn Parcel>(Arc::new(ParcelClient::default()));
    runtime
        .wire_consumer_registrations(&[&A_REST_ONLY])
        .unwrap();
    assert!(runtime.check_client_transports().is_err());
}

/// The co-located provider set `clients.provides.<contract>.transport`: every
/// consumer gets its one process-wide client, builds none, and the dep is
/// resolved (the client has a static endpoint).
#[tokio::test]
async fn consumers_use_the_client_of_a_provides_entry() {
    let runtime = runtime(entries(
        serde_json::json!({ "transport": "grpc" }),
        serde_json::json!({}),
    ));
    let provided: Arc<dyn Parcel> = Arc::new(ParcelClient::default());
    runtime
        .client_hub
        .for_gear("parcel")
        .register_provided_proxy::<dyn Parcel>(Arc::clone(&provided));

    let logs = Captured::warnings(|| {
        let outcomes = runtime
            .wire_consumer_registrations(&[&A_BOTH, &B_BOTH])
            .unwrap();
        assert_eq!(outcomes, [WireOutcome::Provided, WireOutcome::Provided]);
    });

    assert!(!parcel_unresolved(&runtime));
    for gear in ["a", "b"] {
        assert!(Arc::ptr_eq(&client_of(&runtime, gear), &provided), "{gear}");
        assert!(
            !runtime
                .client_hub
                .for_gear(gear)
                .has_remote_proxy::<dyn Parcel>()
        );
    }
    assert!(
        logs.contains("gears.a.clients.consumes.parcel: `parcel` is in this process and the client of its `clients.provides` entry is used"),
        "{logs}"
    );
    assert!(!logs.contains("gears.b.clients.consumes.parcel"), "{logs}");
}

/// `grpc_endpoint` next to `endpoint` is reported as deprecated after the
/// last wiring, once per entry also when its contracts are wired in two
/// batches; either key alone is not.
#[tokio::test]
async fn grpc_endpoint_next_to_endpoint_is_deprecated() {
    let runtime = runtime(entries(
        serde_json::json!({
            "endpoint": "http://parcel:8080",
            "grpc_endpoint": "http://parcel:50051"
        }),
        serde_json::json!({ "grpc_endpoint": "http://parcel:50051" }),
    ));
    let logs = Captured::warnings(|| {
        runtime
            .wire_consumer_registrations(&[&A_OTHER_REST_ONLY, &B_BOTH])
            .unwrap();
        runtime.wire_consumer_registrations(&[&A_BOTH]).unwrap();
        runtime.check_client_entries().unwrap();
    });

    let line = "gears.a.clients.consumes.parcel.grpc_endpoint is deprecated";
    assert_eq!(logs.matches(line).count(), 1, "{logs}");
    assert!(
        !logs.contains("gears.b.clients.consumes.parcel.grpc_endpoint"),
        "{logs}"
    );
}

/// The check runs at start-up, after every registration is wired: the
/// process fails to start, naming the entry.
#[tokio::test]
async fn start_up_fails_for_a_transport_not_compiled_in() {
    static CONSUMER_REST_ONLY: ConsumerRegistration = ConsumerRegistration {
        owner_gear: "consumer",
        dep_gear: "parcel",
        wire: wire_rest_only,
    };
    let journal = Arc::new(Journal::default());
    let regs = vec![&CONSUMER_REST_ONLY];
    let runtime = HostRuntime::new(
        registry(&[Spec::app("consumer")], &regs, &journal),
        config(serde_json::json!({
            "consumer": { "clients": { "consumes": { "parcel": { "transport": "grpc" } } } }
        })),
        DbOptions::None,
        hub_with(&journal),
        CancellationToken::new(),
        Uuid::new_v4(),
        None,
    )
    .with_shutdown_deadline(Duration::from_secs(2))
    .with_consumer_registrations(regs);

    let err = tokio::time::timeout(Duration::from_secs(10), runtime.run_gear_phases())
        .await
        .expect("start-up must fail, not hang")
        .expect_err("start-up must fail");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("gears.consumer.clients.consumes.parcel.transport"),
        "{msg}"
    );
}

/// The no-effect warning covers the entry's own tuning knobs and a non-empty
/// `options` block, not `clients.defaults` and not an empty block.
#[tokio::test]
async fn a_local_provider_makes_the_entrys_knobs_and_options_ineffective() {
    let cfg = config(serde_json::json!({
        "a": { "clients": {
            "defaults": { "timeout": "9s" },
            "consumes": { "parcel": {
                "timeout": "1s",
                "require_tls": false,
                "options": { "cache": { "max_entries": 8 } }
            } }
        } },
        "b": { "clients": {
            "defaults": { "timeout": "9s" },
            "consumes": { "parcel": { "options": {} } }
        } },
    }));
    let runtime = runtime(cfg);
    runtime
        .client_hub
        .register::<dyn Parcel>(Arc::new(ParcelClient::default()));

    let logs = Captured::warnings(|| {
        runtime
            .wire_consumer_registrations(&[&A_BOTH, &B_BOTH])
            .unwrap();
    });

    assert!(
        logs.contains("the entry's keys have no effect: options, require_tls, timeout"),
        "{logs}"
    );
    assert!(!logs.contains("gears.b.clients.consumes.parcel"), "{logs}");
}

/// Two consumers of one provider on different transports keep their own
/// tuning, whichever wires first.
#[tokio::test]
async fn two_consumers_keep_their_own_tuning_across_transports() {
    let runtime = runtime(entries(
        serde_json::json!({ "transport": "grpc", "timeout": "1s", "require_tls": false }),
        serde_json::json!({ "transport": "rest", "timeout": "10s", "require_tls": true }),
    ));
    runtime
        .wire_consumer_registrations(&[&B_BOTH, &A_BOTH])
        .unwrap();

    let (a, b) = (client_of(&runtime, "a"), client_of(&runtime, "b"));
    assert_eq!(
        (
            a.client().transport,
            a.client().timeout,
            a.client().require_tls
        ),
        (
            Some(RemoteTransport::Grpc),
            Some(Duration::from_secs(1)),
            Some(false)
        )
    );
    assert_eq!(
        (
            b.client().transport,
            b.client().timeout,
            b.client().require_tls
        ),
        (
            Some(RemoteTransport::Rest),
            Some(Duration::from_secs(10)),
            Some(true)
        )
    );
}

/// A gear that wired the dep over REST and gRPC needs both endpoints: no
/// deprecation warning for it.
#[tokio::test]
async fn both_endpoints_are_not_deprecated_for_a_gear_on_both_transports() {
    let runtime = runtime(entries(
        serde_json::json!({
            "transport": "grpc",
            "endpoint": "http://parcel:8080",
            "grpc_endpoint": "http://parcel:50051"
        }),
        serde_json::json!({}),
    ));
    let logs = Captured::warnings(|| {
        let outcomes = runtime
            .wire_consumer_registrations(&[&A_OTHER_REST_ONLY, &A_BOTH])
            .unwrap();
        assert_eq!(
            outcomes,
            [
                WireOutcome::Remote,
                WireOutcome::RemoteGrpc {
                    service: PARCEL_GRPC
                }
            ]
        );
        runtime.check_client_entries().unwrap();
    });
    assert!(!logs.contains("grpc_endpoint is deprecated"), "{logs}");
}

/// gRPC only, as `#[toolkit::consumes(transport = grpc)]`.
fn wire_grpc_only(hub: &ClientHub, input: WireInput) -> anyhow::Result<WireOutcome> {
    wire_parcel(hub, input, &[RemoteTransport::Grpc], RemoteTransport::Grpc)
}

static A_GRPC_ONLY: ConsumerRegistration = ConsumerRegistration {
    owner_gear: "a",
    dep_gear: "parcel",
    wire: wire_grpc_only,
};

/// One pair wired in two batches, as an application gear's gRPC client of a
/// system provider (after the system group) and its REST GTS publication
/// (before its `init`): the pair is judged on both batches.
#[tokio::test]
async fn a_pair_wired_in_two_batches_is_checked_on_both() {
    // `endpoint` alone cannot serve the gRPC client of the first batch and
    // the REST client of the second.
    let runtime = runtime(entries(
        serde_json::json!({ "endpoint": "http://parcel:8080" }),
        serde_json::json!({}),
    ));
    runtime
        .wire_consumer_registrations(&[&A_GRPC_ONLY])
        .unwrap();
    let err = runtime
        .wire_untracked(&[&A_OTHER_REST_ONLY])
        .expect_err("one endpoint for both transports across batches must fail");
    assert!(
        matches!(err, RegistryError::ProxyWiring { gear: "a", .. }),
        "{err:?}"
    );
    let msg = format!("{:#}", anyhow::Error::from(err));
    assert!(
        msg.contains("consumes 'parcel' over both REST and gRPC"),
        "{msg}"
    );

    // With the pair the gear needs, `grpc_endpoint` is not reported as
    // deprecated, though each batch saw one transport.
    let runtime = self::runtime(entries(
        serde_json::json!({
            "endpoint": "http://parcel:8080",
            "grpc_endpoint": "http://parcel:50051"
        }),
        serde_json::json!({}),
    ));
    let logs = Captured::warnings(|| {
        runtime
            .wire_consumer_registrations(&[&A_GRPC_ONLY])
            .unwrap();
        runtime.wire_untracked(&[&A_OTHER_REST_ONLY]).unwrap();
        runtime.check_client_entries().unwrap();
    });
    assert!(!logs.contains("grpc_endpoint is deprecated"), "{logs}");
}

/// The no-effect warning of an entry is logged once, also when the pair's
/// contracts are wired in two batches.
#[tokio::test]
async fn a_local_provider_is_reported_once_per_entry_across_batches() {
    let runtime = runtime(entries(
        serde_json::json!({ "timeout": "1s" }),
        serde_json::json!({}),
    ));
    runtime
        .client_hub
        .register::<dyn Parcel>(Arc::new(ParcelClient::default()));
    let logs = Captured::warnings(|| {
        runtime.wire_consumer_registrations(&[&A_BOTH]).unwrap();
        runtime.wire_untracked(&[&A_BOTH]).unwrap();
    });
    assert_eq!(
        logs.matches("gears.a.clients.consumes.parcel: `parcel` is in this process")
            .count(),
        1,
        "{logs}"
    );
}

/// An entry `transport` of a dependency the gear wires no registration of
/// picks nothing: a warning names it, once; a wired one is not reported.
#[tokio::test]
async fn a_transport_of_a_dependency_never_wired_is_reported() {
    let runtime = runtime(entries(
        serde_json::json!({ "transport": "grpc" }),
        serde_json::json!({ "transport": "grpc" }),
    ));
    let logs = Captured::warnings(|| {
        runtime.wire_consumer_registrations(&[&A_BOTH]).unwrap();
        runtime.check_client_entries().unwrap();
    });
    let line = "gears.b.clients.consumes.parcel.transport has no effect: the gear consumes no \
                contract from `parcel`";
    assert_eq!(logs.matches(line).count(), 1, "{logs}");
    assert!(
        !logs.contains("gears.a.clients.consumes.parcel.transport has no effect"),
        "{logs}"
    );
}

/// A provider gear whose `init` does what `#[toolkit::provides]` generates:
/// read `clients.provides.parcel_api` and register the local client, or a
/// remote one as the contract's process-wide proxy.
struct ParcelProvider;

#[async_trait::async_trait]
impl crate::contracts::Gear for ParcelProvider {
    async fn init(&self, ctx: &crate::context::GearCtx) -> anyhow::Result<()> {
        use toolkit_contract::wiring::ClientWiring;
        match crate::wiring::read_wiring(ctx, "parcel_api")? {
            ClientWiring::Local => ctx
                .client_hub()
                .register::<dyn Parcel>(Arc::new(ParcelClient::default())),
            ClientWiring::Rest { endpoint, .. } | ClientWiring::Grpc { endpoint, .. } => ctx
                .client_hub()
                .register_provided_proxy::<dyn Parcel>(Arc::new(ParcelClient {
                    endpoint: Some(endpoint),
                    ..ParcelClient::default()
                })),
        }
        Ok(())
    }
}

/// A gear that only consumes.
struct Consumer;

#[async_trait::async_trait]
impl crate::contracts::Gear for Consumer {
    async fn init(&self, _ctx: &crate::context::GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

static CONSUMER_BOTH: ConsumerRegistration = ConsumerRegistration {
    owner_gear: "consumer",
    dep_gear: "parcel",
    wire: wire_both,
};

/// The in-process start-up of a `parcel` provider with `provides` as its
/// `clients.provides.parcel_api` entry and a consumer of it that picks gRPC.
#[expect(
    clippy::needless_pass_by_value,
    reason = "callers build the entry inline"
)]
fn provider_and_consumer(
    provides: serde_json::Value,
) -> (Arc<ClientHub>, CancellationToken, HostRuntime) {
    let mut builder = RegistryBuilder::default();
    builder.register_core_with_meta("parcel", &[], Arc::new(ParcelProvider));
    builder.register_core_with_meta("consumer", &[], Arc::new(Consumer));
    builder.register_consumes(CONSUMER_BOTH.owner_gear, CONSUMER_BOTH.dep_gear);
    let hub = Arc::new(ClientHub::new());
    let cancel = CancellationToken::new();
    let runtime = HostRuntime::new(
        builder.build_topo_sorted().unwrap(),
        config(serde_json::json!({
            "parcel": { "clients": { "provides": { "parcel_api": provides } } },
            "consumer": { "clients": { "consumes": { "parcel": { "transport": "grpc" } } } },
        })),
        DbOptions::None,
        Arc::clone(&hub),
        cancel.clone(),
        Uuid::new_v4(),
        None,
    )
    .with_shutdown_deadline(Duration::from_secs(2))
    .with_consumer_registrations(vec![&CONSUMER_BOTH]);
    (hub, cancel, runtime)
}

/// The provider sets `clients.provides.parcel_api.transport`: the consumer in
/// the same process gets that one client, builds none, and the dependency is
/// resolved without a probe.
#[tokio::test]
async fn a_consumer_in_the_process_gets_the_client_of_a_provides_entry() {
    let (hub, cancel, runtime) = provider_and_consumer(serde_json::json!({
        "transport": "rest",
        "endpoint": "http://parcel.elsewhere:8080"
    }));
    let checker = hub.get::<crate::runtime::DependencyChecker>().unwrap();
    let running = tokio::spawn(runtime.run_gear_phases());
    super::host_runtime_wiring_tests::until("the end of the preparation", || {
        !checker
            .unresolved_deps()
            .iter()
            .any(|dep| dep == PREPARATION_GATE)
    })
    .await;

    assert_eq!(checker.unresolved_deps(), Vec::<String>::new());
    let consumer = hub.for_gear("consumer");
    let client = consumer.get::<dyn Parcel>().unwrap();
    assert_eq!(
        client.client().endpoint.as_deref(),
        Some("http://parcel.elsewhere:8080")
    );
    assert!(Arc::ptr_eq(&client, &hub.get::<dyn Parcel>().unwrap()));
    assert!(!consumer.has_remote_proxy::<dyn Parcel>(), "built none");
    assert!(hub.try_get_local::<dyn Parcel>().is_none(), "not local");
    cancel.cancel();
    running.await.unwrap().unwrap();
}

/// A provided endpoint that is not an absolute URI fails start-up naming it.
#[tokio::test]
async fn an_invalid_provides_endpoint_fails_start_up() {
    let (_hub, _cancel, runtime) = provider_and_consumer(serde_json::json!({
        "transport": "grpc",
        "endpoint": "parcel:50051"
    }));
    let err = tokio::time::timeout(Duration::from_secs(10), runtime.run_gear_phases())
        .await
        .expect("start-up must fail, not hang")
        .expect_err("start-up must fail");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("gears.parcel.clients.provides.parcel_api.endpoint"),
        "{msg}"
    );
    assert!(msg.contains("is not an absolute URI"), "{msg}");
}
