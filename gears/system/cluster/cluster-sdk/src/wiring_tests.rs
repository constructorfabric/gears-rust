//! Direct tests of the SDK's client choice and a `HostRuntime` test of real
//! inventory replay. The host fixture isolates addressing with a preinstalled
//! client whose descriptor is unavailable.
//!
//! Cases that set or clear `POD_NAMESPACE` use `temp_env` to isolate changes
//! to the process environment.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::ClientHub;
use toolkit::directory::test_support::ManagerDirectoryClient;
use toolkit::discovery::{
    DirectoryEndpointResolver, EndpointResolver, NullEndpointResolver, ResolveError,
    StaticEndpointResolver, WireInput, WireOutcome,
};
use toolkit::registry::RegistryBuilder;
use toolkit::runtime::{
    DbOptions, DependencyChecker, Endpoint, GearInstance, GearManager, HostRuntime,
};
use toolkit::{ConfigProvider, DirectoryClient, Gear, GearCtx};
use toolkit_contract::wiring::ClientTuning;

use super::{
    CLUSTER_GEAR, CLUSTER_GRPC_PORT, POD_NAMESPACE_ENV, PROFILE_SERVICE, STATIC_ENDPOINT_KEYS,
    derive_endpoint, register_remote_client, wire,
};
use crate::ClusterError;
use crate::client::ClusterClient;
use crate::profile::{ClusterProfile, registered_profiles};
use crate::test_support::StubClusterClient;

/// A namespace no real deployment would use, so a leaked variable is obvious.
const NS: &str = "platform-test";

fn input() -> WireInput {
    WireInput::new(Arc::new(NullEndpointResolver), ClientTuning::default())
}

/// Wires with an explicit resolver and tuning.
fn wire_via(
    hub: &ClientHub,
    resolver: Arc<dyn EndpointResolver>,
    tuning: ClientTuning,
) -> toolkit::Result<WireOutcome> {
    wire(hub, WireInput::new(resolver, tuning))
}

// derive_endpoint

#[test]
fn endpoint_is_the_kubernetes_service_name_and_the_convention_port() {
    temp_env::with_var(POD_NAMESPACE_ENV, Some(NS), || {
        let endpoint = derive_endpoint().expect("a valid namespace yields an endpoint");
        assert_eq!(
            endpoint,
            format!("http://{CLUSTER_GEAR}.{NS}.svc.cluster.local:{CLUSTER_GRPC_PORT}"),
            "the endpoint is built from convention alone - gear name, namespace, port"
        );
        // Spelled out once, so a change to any of the three constants is visible
        // here as a diff rather than as a formatted-string tautology.
        assert_eq!(
            endpoint, "http://cluster.platform-test.svc.cluster.local:50051",
            "the literal an operator's Service and NetworkPolicy must match"
        );
    });
}

#[test]
fn a_missing_namespace_is_a_named_error_not_a_default() {
    temp_env::with_var_unset(POD_NAMESPACE_ENV, || {
        let Err(ClusterError::InvalidConfig { reason }) = derive_endpoint() else {
            panic!("an unset namespace must be InvalidConfig, not a guess at `default`");
        };
        assert!(
            reason.contains(POD_NAMESPACE_ENV),
            "the error must name the variable an operator has to set, got: {reason}"
        );
    });
}

#[test]
fn an_empty_or_blank_namespace_reads_as_unset() {
    for value in ["", "   "] {
        temp_env::with_var(POD_NAMESPACE_ENV, Some(value), || {
            assert!(
                matches!(derive_endpoint(), Err(ClusterError::InvalidConfig { .. })),
                "a blank namespace (`{value}`) must not build an endpoint with an empty label"
            );
        });
    }
}

/// A namespace that is not a DNS label would silently change the *host* the
/// channel connects to, which is the one failure mode a `format!` cannot survive.
#[test]
fn a_namespace_that_is_not_a_dns_label_is_rejected() {
    for value in [
        "ns/evil",      // a path separator: changes the authority
        "ns.other.svc", // extra labels: a different service entirely
        "ns:9999",      // an embedded port
        "under_score",  // legal in a cluster name, illegal in a DNS label
        "has space",
    ] {
        temp_env::with_var(POD_NAMESPACE_ENV, Some(value), || {
            let result = derive_endpoint();
            assert!(
                matches!(result, Err(ClusterError::InvalidConfig { .. })),
                "`{value}` must be rejected as a namespace, got {result:?}"
            );
        });
    }
}

// The wire closure

#[derive(Clone, Copy)]
struct OrdersProfile;
impl ClusterProfile for OrdersProfile {
    const NAME: &'static str = "orders";
}

/// Local lookup has priority over the proxy map. The test checks that wiring
/// returns `Local`, preserves the original local `Arc` and adds no proxy marker.
#[test]
fn a_local_client_wins_and_no_channel_is_built() {
    let hub = ClientHub::default();
    StubClusterClient::for_profile(OrdersProfile::NAME).register(&hub);
    // Captured before wiring, so the identity assertion below is against the exact
    // `Arc` that was there rather than against whatever is there afterwards.
    let local = hub
        .try_get_local::<dyn ClusterClient>()
        .expect("the stub registers under the trait");

    // Unset, so that a closure which ignored the local client would fail loudly
    // rather than silently building an endpoint.
    let outcome = temp_env::with_var_unset(POD_NAMESPACE_ENV, || {
        wire(&hub, input()).expect("wiring must not fail when a local client is present")
    });

    assert_eq!(outcome, WireOutcome::Local);
    assert!(
        !hub.has_remote_proxy::<dyn ClusterClient>(),
        "the local branch must register nothing - a proxy record here would make the \
         local client invisible to every later try_get_local"
    );
    let found = hub
        .try_get_local::<dyn ClusterClient>()
        .expect("the local client is still local");
    assert!(
        Arc::ptr_eq(&found, &local),
        "the very client that was there must still be the one in the hub"
    );
}

#[test]
fn a_preinstalled_cluster_proxy_is_reused_from_the_root_and_an_owner_view() {
    let root = ClientHub::new();
    let proxy: Arc<dyn ClusterClient> =
        Arc::new(StubClusterClient::for_profile(OrdersProfile::NAME));
    root.register_remote_proxy(Arc::clone(&proxy));
    let owner = root.for_gear("event-broker");

    // A synchronous caller has no Tokio runtime for descriptor prefetch.
    temp_env::with_var_unset(POD_NAMESPACE_ENV, || {
        for (hub, has_proxy) in [(&root, true), (owner.as_ref(), false)] {
            assert!(hub.try_get_local::<dyn ClusterClient>().is_none());
            assert_eq!(hub.has_remote_proxy::<dyn ClusterClient>(), has_proxy);
            let before = hub
                .try_get::<dyn ClusterClient>()
                .expect("injected cluster proxy");
            assert!(Arc::ptr_eq(&before, &proxy));

            assert_eq!(
                wire(hub, input()).expect("wiring reuses the proxy"),
                WireOutcome::RemoteGrpc {
                    service: "cluster.profile.v1.ClusterProfileApi",
                },
                "hub owner: {:?}",
                hub.owner(),
            );

            assert!(hub.try_get_local::<dyn ClusterClient>().is_none());
            assert_eq!(hub.has_remote_proxy::<dyn ClusterClient>(), has_proxy);
            let after = hub
                .try_get::<dyn ClusterClient>()
                .expect("retained cluster proxy");
            assert!(Arc::ptr_eq(&after, &proxy));
        }
    });
}

struct ConfigByGear(Value);

impl ConfigProvider for ConfigByGear {
    fn get_gear_config(&self, gear_name: &str) -> Option<&Value> {
        self.0.get(gear_name)
    }
}

struct CancelAfterWiring(CancellationToken);

#[async_trait::async_trait]
impl Gear for CancelAfterWiring {
    async fn init(&self, _ctx: &GearCtx) -> toolkit::Result<()> {
        Ok(())
    }

    async fn post_init(&self, _ctx: &GearCtx) -> toolkit::Result<()> {
        self.0.cancel();
        Ok(())
    }
}

#[tokio::test]
async fn cluster_addressing_uses_the_sdk_owners_static_grpc_endpoint() {
    const HOST_LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(10);

    for (override_owner, expected_unresolved) in
        [("event-broker", &["cluster"][..]), ("cluster-sdk", &[])]
    {
        let root = Arc::new(ClientHub::new());
        let proxy: Arc<dyn ClusterClient> =
            Arc::new(StubClusterClient::for_profile(OrdersProfile::NAME).without_descriptor());
        root.register_remote_proxy(Arc::clone(&proxy));
        root.register::<dyn DirectoryClient>(Arc::new(ManagerDirectoryClient::new(Arc::new(
            GearManager::new(),
        ))));

        let cancel = CancellationToken::new();
        let mut registry = RegistryBuilder::default();
        registry.register_core_with_meta(
            "event-broker",
            &[],
            Arc::new(CancelAfterWiring(cancel.clone())),
        );
        let config = ConfigByGear(json!({
            (override_owner): {
                "clients": {
                    "consumes": {
                        "cluster": { "grpc_endpoint": "http://127.0.0.1:50051" }
                    }
                }
            }
        }));
        let host = HostRuntime::new(
            registry
                .build_topo_sorted()
                .expect("fixture registry builds"),
            Arc::new(config),
            DbOptions::None,
            Arc::clone(&root),
            cancel,
            "00000000-0000-0000-0000-000000000000"
                .parse()
                .expect("nil instance ID"),
            None,
        );
        let checker = root
            .get::<DependencyChecker>()
            .expect("host publishes a dependency checker");

        tokio::time::timeout(HOST_LIFECYCLE_TIMEOUT, Box::pin(host.run_gear_phases()))
            .await
            .expect("the host lifecycle completes within the timeout")
            .expect("the host lifecycle completes successfully");

        let found = root
            .get::<dyn ClusterClient>()
            .expect("injected cluster proxy");
        assert!(Arc::ptr_eq(&found, &proxy));
        assert_eq!(
            checker.unresolved_deps(),
            expected_unresolved,
            "configuration owner: {override_owner}",
        );
    }
}

/// Real inventory replay with only `grpc_endpoint` configured and no
/// `POD_NAMESPACE`, with and without a directory: the SDK builds a client for
/// that address, and the host marks cluster resolved.
#[tokio::test]
async fn host_wiring_builds_a_client_from_the_static_grpc_endpoint() {
    const HOST_LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(10);

    for with_directory in [true, false] {
        let (listener, uri) = listener().await;
        let root = Arc::new(ClientHub::new());
        if with_directory {
            root.register::<dyn DirectoryClient>(Arc::new(ManagerDirectoryClient::new(Arc::new(
                GearManager::new(),
            ))));
        }
        let cancel = CancellationToken::new();
        let mut registry = RegistryBuilder::default();
        registry.register_core_with_meta(
            "event-broker",
            &[],
            Arc::new(CancelAfterWiring(cancel.clone())),
        );
        let config = ConfigByGear(json!({
            "cluster-sdk": { "clients": { "consumes": { "cluster": {
                "grpc_endpoint": uri,
                "require_tls": false
            } } } }
        }));
        let host = HostRuntime::new(
            registry
                .build_topo_sorted()
                .expect("fixture registry builds"),
            Arc::new(config),
            DbOptions::None,
            Arc::clone(&root),
            cancel,
            "00000000-0000-0000-0000-000000000000"
                .parse()
                .expect("nil instance ID"),
            None,
        );
        let checker = root
            .get::<DependencyChecker>()
            .expect("host publishes a dependency checker");

        temp_env::async_with_vars([(POD_NAMESPACE_ENV, None::<&str>)], async {
            tokio::time::timeout(HOST_LIFECYCLE_TIMEOUT, Box::pin(host.run_gear_phases()))
                .await
                .expect("the host lifecycle completes within the timeout")
                .expect("the host lifecycle completes successfully");
        })
        .await;

        assert!(
            checker.unresolved_deps().is_empty(),
            "a static address resolves cluster (directory: {with_directory}): {:?}",
            checker.unresolved_deps()
        );
        assert_dials(&root, &listener).await;
    }
}

/// Signals when the host has finished consumer wiring.
struct SignalAfterWiring(Arc<tokio::sync::Notify>);

#[async_trait::async_trait]
impl Gear for SignalAfterWiring {
    async fn init(&self, _ctx: &GearCtx) -> toolkit::Result<()> {
        Ok(())
    }

    async fn post_init(&self, _ctx: &GearCtx) -> toolkit::Result<()> {
        self.0.notify_one();
        Ok(())
    }
}

/// Real inventory replay on the directory path: `cluster` gates readiness
/// until the cluster profile service registers in the directory, then
/// resolves.
#[tokio::test]
async fn host_directory_path_gates_readiness_until_cluster_registers() {
    const DEADLINE: Duration = Duration::from_secs(10);

    let (listener, uri) = listener().await;
    let root = Arc::new(ClientHub::new());
    let manager = Arc::new(GearManager::new());
    root.register::<dyn DirectoryClient>(Arc::new(ManagerDirectoryClient::new(Arc::clone(
        &manager,
    ))));
    let cancel = CancellationToken::new();
    let wired = Arc::new(tokio::sync::Notify::new());
    let mut registry = RegistryBuilder::default();
    registry.register_core_with_meta(
        "event-broker",
        &[],
        Arc::new(SignalAfterWiring(Arc::clone(&wired))),
    );
    let config = ConfigByGear(json!({
        "cluster-sdk": { "clients": { "consumes": { "cluster": { "require_tls": false } } } }
    }));
    let host = HostRuntime::new(
        registry
            .build_topo_sorted()
            .expect("fixture registry builds"),
        Arc::new(config),
        DbOptions::None,
        Arc::clone(&root),
        cancel.clone(),
        "00000000-0000-0000-0000-000000000000"
            .parse()
            .expect("nil instance ID"),
        None,
    );
    let checker = root
        .get::<DependencyChecker>()
        .expect("host publishes a dependency checker");

    temp_env::async_with_vars([(POD_NAMESPACE_ENV, None::<&str>)], async {
        let lifecycle = tokio::spawn(Box::pin(host.run_gear_phases()));
        tokio::time::timeout(DEADLINE, wired.notified())
            .await
            .expect("the host wires consumers");
        assert_eq!(
            checker.unresolved_deps(),
            ["cluster"],
            "cluster gates readiness while the directory does not know it"
        );

        manager
            .register_instance(Arc::new(
                GearInstance::new(
                    CLUSTER_GEAR,
                    "00000000-0000-0000-0000-000000000002"
                        .parse()
                        .expect("a literal instance ID"),
                )
                .with_grpc_service(PROFILE_SERVICE, Endpoint::from_uri(uri)),
            ))
            .expect("the directory accepts the cluster instance");
        tokio::time::timeout(DEADLINE, async {
            while !checker.unresolved_deps().is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("cluster resolves once its profile service is in the directory");

        cancel.cancel();
        tokio::time::timeout(DEADLINE, lifecycle)
            .await
            .expect("the lifecycle returns after cancellation")
            .expect("the lifecycle task does not panic")
            .expect("the lifecycle completes");
    })
    .await;
    assert_dials(&root, &listener).await;
}

/// A gear that is not `cluster` and registers a local `ClusterClient` in its
/// own `init`, then ends the run after `post_init`.
struct LocalClusterInInit {
    client: Arc<dyn ClusterClient>,
    cancel: CancellationToken,
}

#[async_trait::async_trait]
impl Gear for LocalClusterInInit {
    async fn init(&self, ctx: &GearCtx) -> toolkit::Result<()> {
        ctx.client_hub()
            .register::<dyn ClusterClient>(Arc::clone(&self.client));
        Ok(())
    }

    async fn post_init(&self, _ctx: &GearCtx) -> toolkit::Result<()> {
        self.cancel.cancel();
        Ok(())
    }
}

/// Run the in-process start-up of one application gear, `event-broker`, that
/// registers `client` locally in its `init`, with cluster absent and, when
/// `with_directory`, a directory in the hub. Returns the hub, the readiness
/// checker and the lifecycle result.
fn run_with_local_client_in_init(
    client: &Arc<dyn ClusterClient>,
    with_directory: bool,
) -> (Arc<ClientHub>, Arc<DependencyChecker>, toolkit::Result<()>) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    runtime.block_on(async {
        let root = Arc::new(ClientHub::new());
        if with_directory {
            root.register::<dyn DirectoryClient>(Arc::new(ManagerDirectoryClient::new(Arc::new(
                GearManager::new(),
            ))));
        }
        let cancel = CancellationToken::new();
        let mut registry = RegistryBuilder::default();
        registry.register_core_with_meta(
            "event-broker",
            &[],
            Arc::new(LocalClusterInInit {
                client: Arc::clone(client),
                cancel: cancel.clone(),
            }),
        );
        let host = HostRuntime::new(
            registry
                .build_topo_sorted()
                .expect("fixture registry builds"),
            Arc::new(ConfigByGear(json!({
                "cluster-sdk": { "clients": { "consumes": { "cluster": { "require_tls": false } } } }
            }))),
            DbOptions::None,
            Arc::clone(&root),
            cancel,
            "00000000-0000-0000-0000-000000000000"
                .parse()
                .expect("nil instance ID"),
            None,
        );
        let checker = root
            .get::<DependencyChecker>()
            .expect("host publishes a dependency checker");
        let result = tokio::time::timeout(Duration::from_secs(10), host.run_gear_phases())
            .await
            .expect("the host lifecycle completes within the timeout");
        (root, checker, result)
    })
}

/// With cluster absent, the SDK registration is wired after the system group's
/// `init`, before any application `init`, and that decision is final. A local
/// client another gear registers in its `init` comes too late:
///
/// - With no address source (no static address, `POD_NAMESPACE` unset, no
///   directory) the wiring fails, so start-up stops before that gear's `init`
///   runs.
/// - With `POD_NAMESPACE` set or a directory in the hub the wiring registers a
///   remote proxy. The gear's local client then wins every lookup, but
///   `cluster` stays a readiness target.
#[test]
fn a_local_client_registered_in_another_gears_init_comes_too_late() {
    let client: Arc<dyn ClusterClient> =
        Arc::new(StubClusterClient::for_profile(OrdersProfile::NAME).without_descriptor());

    let (root, _, result) = temp_env::with_var_unset(POD_NAMESPACE_ENV, || {
        run_with_local_client_in_init(&client, false)
    });
    let error = format!("{:#}", result.expect_err("the wiring fails"));
    assert!(error.contains("cluster-sdk"), "{error}");
    assert!(error.contains(POD_NAMESPACE_ENV), "{error}");
    assert!(
        root.try_get::<dyn ClusterClient>().is_none(),
        "the gear's init never ran"
    );

    for namespace in [Some(NS), None] {
        let (root, checker, result) = temp_env::with_var(POD_NAMESPACE_ENV, namespace, || {
            run_with_local_client_in_init(&client, true)
        });
        result.expect("the host lifecycle completes");
        assert!(
            root.has_remote_proxy::<dyn ClusterClient>(),
            "the wiring registered a remote proxy first (namespace: {namespace:?})"
        );
        let found = root
            .get::<dyn ClusterClient>()
            .expect("a cluster client is visible");
        assert!(
            Arc::ptr_eq(&found, &client),
            "the local client wins lookups (namespace: {namespace:?})"
        );
        assert_eq!(
            checker.unresolved_deps(),
            [CLUSTER_GEAR],
            "cluster stays a readiness target (namespace: {namespace:?})"
        );
    }
}

/// The DNS fallback needs a Tokio reactor for lazy channel construction. It
/// schedules descriptor prefetch on the current-thread runtime. The test
/// checks the outcome and registration without yielding to the prefetch task.
#[tokio::test]
async fn an_empty_hub_gets_a_remote_proxy_and_reports_remote() {
    let hub = ClientHub::default();

    let outcome = temp_env::with_var(POD_NAMESPACE_ENV, Some(NS), || {
        wire(&hub, input()).expect("a derivable endpoint wires without error")
    });

    assert_eq!(outcome, WireOutcome::Remote);
    assert!(
        hub.has_remote_proxy::<dyn ClusterClient>(),
        "a registered remote proxy must remain distinguishable from a local implementation"
    );
    assert!(
        hub.try_get_local::<dyn ClusterClient>().is_none(),
        "try_get_local must not see a proxy"
    );
    assert!(
        hub.try_get::<dyn ClusterClient>().is_some(),
        "resolve() looks it up with try_get, which does see it"
    );
}

/// Wiring twice in one process — two consumer gears, or the wiring phase followed
/// by `resolve()`'s self-construction — must not build a second channel.
#[tokio::test]
async fn wiring_twice_reuses_the_first_client() {
    let hub = ClientHub::default();

    let (first, second) = temp_env::with_var(POD_NAMESPACE_ENV, Some(NS), || {
        let first = register_remote_client(&hub, None).expect("first registration");
        let second = register_remote_client(&hub, None).expect("second registration");
        (first, second)
    });

    assert!(
        Arc::ptr_eq(&first, &second),
        "the second call must hand back the first client, not a second channel"
    );
}

/// With no source at all, wiring fails startup. A missing deployment setting is
/// a permanent configuration error (§4.7), not something readiness should wait
/// out, and the error names every way to fix it.
#[test]
fn no_address_source_fails_the_wiring_and_names_the_keys() {
    let hub = ClientHub::default();
    temp_env::with_var_unset(POD_NAMESPACE_ENV, || {
        let err = wire(&hub, input())
            .expect_err("an empty hub with no address source must not report Local");
        let message = format!("{err:#}");
        for needle in STATIC_ENDPOINT_KEYS
            .iter()
            .copied()
            .chain([POD_NAMESPACE_ENV])
        {
            assert!(
                message.contains(needle),
                "the error must name `{needle}`, got: {message}"
            );
        }
        assert!(
            hub.try_get::<dyn ClusterClient>().is_none(),
            "a failed wiring must leave the hub untouched"
        );
    });
}

/// A namespace that is set but not a DNS label is still a wiring error.
#[test]
fn an_invalid_namespace_fails_the_wiring() {
    let hub = ClientHub::default();
    temp_env::with_var(POD_NAMESPACE_ENV, Some("ns/evil"), || {
        let err = wire(&hub, input()).expect_err("an invalid namespace must fail the wiring");
        assert!(format!("{err:#}").contains(POD_NAMESPACE_ENV), "{err:#}");
        assert!(hub.try_get::<dyn ClusterClient>().is_none());
    });
}

// Static and directory addressing

const RGRPC: WireOutcome = WireOutcome::RemoteGrpc {
    service: "cluster.profile.v1.ClusterProfileApi",
};

/// A listener on a free loopback port, and its address as a URI.
async fn listener() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port");
    let uri = format!(
        "http://{}",
        listener
            .local_addr()
            .expect("a bound listener has an address")
    );
    (listener, uri)
}

/// Asserts that the client wiring registered connects to `listener` when it is
/// used: a descriptor call (or the wiring's own prefetch) must open a connection.
async fn assert_dials(hub: &ClientHub, listener: &TcpListener) {
    let client = hub
        .try_get::<dyn ClusterClient>()
        .expect("wiring registered a cluster client");
    let call = tokio::spawn(async move { drop(client.descriptor("orders").await) });
    let accepted = tokio::time::timeout(Duration::from_secs(10), listener.accept()).await;
    call.abort();
    accepted
        .expect("the client must dial the configured address")
        .expect("accept succeeds");
}

/// A directory with no instance, as a resolver.
fn empty_directory(hub: &ClientHub) -> Arc<dyn EndpointResolver> {
    let directory: Arc<dyn DirectoryClient> =
        Arc::new(ManagerDirectoryClient::new(Arc::new(GearManager::new())));
    hub.register::<dyn DirectoryClient>(Arc::clone(&directory));
    Arc::new(DirectoryEndpointResolver::new(directory))
}

/// Plaintext explicitly allowed, so the tests hold under a FIPS build too.
fn plaintext() -> ClientTuning {
    ClientTuning {
        require_tls: Some(false),
        ..ClientTuning::default()
    }
}

/// The VM case: a static address and no `POD_NAMESPACE`. The client dials that
/// address, and the outcome lets the host settle addressing without a probe.
#[tokio::test]
async fn a_static_endpoint_without_a_namespace_dials_that_endpoint() {
    let (listener, uri) = listener().await;
    let hub = ClientHub::default();

    let outcome = temp_env::with_var_unset(POD_NAMESPACE_ENV, || {
        wire_via(
            &hub,
            Arc::new(StaticEndpointResolver::new(uri.clone())),
            plaintext(),
        )
        .expect("a static address wires without a namespace")
    });

    assert_eq!(outcome, RGRPC);
    assert!(hub.has_remote_proxy::<dyn ClusterClient>());
    assert!(hub.try_get_local::<dyn ClusterClient>().is_none());
    assert_dials(&hub, &listener).await;
}

/// A configured address is the operator's explicit choice, so it wins over the
/// Kubernetes convention and over a directory in the hub.
#[tokio::test]
async fn a_static_endpoint_wins_over_the_namespace_and_the_directory() {
    let (listener, uri) = listener().await;
    let hub = ClientHub::default();
    drop(empty_directory(&hub));

    let outcome = temp_env::with_var(POD_NAMESPACE_ENV, Some(NS), || {
        wire_via(
            &hub,
            Arc::new(
                StaticEndpointResolver::new("http://192.0.2.1:9999")
                    .with_grpc_endpoint(uri.clone()),
            ),
            plaintext(),
        )
        .expect("a static address wires")
    });

    assert_eq!(outcome, RGRPC, "the gRPC address is used, not `endpoint`");
    assert_dials(&hub, &listener).await;
}

/// Without a static address or a namespace, a directory in the hub addresses
/// cluster: the client resolves the profile service through it on each call.
#[tokio::test]
async fn the_directory_addresses_cluster_without_a_namespace() {
    let (listener, uri) = listener().await;
    let hub = ClientHub::default();
    let manager = Arc::new(GearManager::new());
    let directory: Arc<dyn DirectoryClient> =
        Arc::new(ManagerDirectoryClient::new(Arc::clone(&manager)));
    hub.register::<dyn DirectoryClient>(Arc::clone(&directory));
    let resolver: Arc<dyn EndpointResolver> = Arc::new(DirectoryEndpointResolver::new(directory));

    let outcome = temp_env::with_var_unset(POD_NAMESPACE_ENV, || {
        wire_via(&hub, Arc::clone(&resolver), plaintext())
            .expect("a directory wires without a namespace")
    });
    assert_eq!(
        outcome, RGRPC,
        "the host probes the profile service in the directory for readiness"
    );

    // Registered after wiring: the client resolves per call, not at wiring time.
    manager
        .register_instance(Arc::new(
            GearInstance::new(
                CLUSTER_GEAR,
                "00000000-0000-0000-0000-000000000001"
                    .parse()
                    .expect("a literal instance ID"),
            )
            .with_grpc_service(PROFILE_SERVICE, Endpoint::from_uri(uri)),
        ))
        .expect("the directory accepts the cluster instance");
    assert_dials(&hub, &listener).await;
}

/// Before cluster registers, a call through the directory client fails fast with
/// a retryable error instead of hanging or dialing a guessed address.
#[tokio::test]
async fn an_unresolved_directory_call_fails_retryably() {
    let hub = ClientHub::default();
    let resolver = empty_directory(&hub);

    let outcome = temp_env::with_var_unset(POD_NAMESPACE_ENV, || {
        wire_via(&hub, resolver, plaintext()).expect("a directory wires")
    });
    assert_eq!(outcome, RGRPC);

    let client = hub
        .try_get::<dyn ClusterClient>()
        .expect("wiring registered a cluster client");
    let err = tokio::time::timeout(Duration::from_secs(5), client.descriptor("orders"))
        .await
        .expect("an unresolved call returns at once")
        .expect_err("no address means no descriptor");
    assert!(
        err.is_retryable(),
        "an unresolved address is transient: {err:?}"
    );
}

fn tls_required() -> ClientTuning {
    ClientTuning {
        require_tls: Some(true),
        ..ClientTuning::default()
    }
}

/// The cluster client dials plaintext only, so `require_tls` on a static or
/// directory address fails the wiring instead of being ignored.
#[test]
fn require_tls_refuses_the_static_and_directory_paths() {
    let static_hub = ClientHub::default();
    let directory_hub = ClientHub::default();
    let directory = empty_directory(&directory_hub);
    temp_env::with_var_unset(POD_NAMESPACE_ENV, || {
        for (hub, resolver) in [
            (
                &static_hub,
                Arc::new(StaticEndpointResolver::new("http://127.0.0.1:50051"))
                    as Arc<dyn EndpointResolver>,
            ),
            (&directory_hub, directory),
        ] {
            let err = wire_via(hub, resolver, tls_required())
                .expect_err("a plaintext-only client must not satisfy require_tls");
            assert!(format!("{err:#}").contains("require_tls"), "{err:#}");
            assert!(hub.try_get::<dyn ClusterClient>().is_none());
        }
    });
}

/// The channel has no TLS connector, so an `https://` static address is refused
/// at wiring rather than failing every RPC at connect.
#[test]
fn an_https_static_endpoint_is_refused_at_wiring() {
    let hub = ClientHub::default();
    temp_env::with_var_unset(POD_NAMESPACE_ENV, || {
        let err = wire_via(
            &hub,
            Arc::new(StaticEndpointResolver::new("https://cluster.example:50051")),
            plaintext(),
        )
        .expect_err("an https address cannot be dialed");
        assert!(format!("{err:#}").contains("https"), "{err:#}");
        assert!(hub.try_get::<dyn ClusterClient>().is_none());
    });
}

/// An explicit `require_tls: true` refuses the plaintext DNS client too.
#[test]
fn an_explicit_require_tls_refuses_the_dns_path() {
    let hub = ClientHub::default();
    temp_env::with_var(POD_NAMESPACE_ENV, Some(NS), || {
        let err = wire_via(&hub, Arc::new(NullEndpointResolver), tls_required())
            .expect_err("an explicit require_tls must not get a plaintext DNS client");
        assert!(format!("{err:#}").contains("require_tls"), "{err:#}");
        assert!(hub.try_get::<dyn ClusterClient>().is_none());
    });
}

/// A directory whose lookups fail, counting them.
struct FailingDirectory(std::sync::atomic::AtomicUsize);

#[async_trait::async_trait]
impl EndpointResolver for FailingDirectory {
    async fn resolve_endpoint(&self, gear: &str) -> Result<Option<String>, ResolveError> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(ResolveError::new(gear, "directory down"))
    }

    async fn resolve_grpc_endpoint(&self, service: &str) -> Result<Option<String>, ResolveError> {
        self.resolve_endpoint(service).await
    }
}

/// Wiring reads no address from a directory: it neither looks one up nor reads
/// a failing directory as a static address. A failed lookup on a call is a
/// retryable error.
#[tokio::test]
async fn wiring_never_looks_the_directory_up_and_a_failed_lookup_is_retryable() {
    let hub = ClientHub::default();
    drop(empty_directory(&hub));
    let failing = Arc::new(FailingDirectory(std::sync::atomic::AtomicUsize::new(0)));

    let outcome = temp_env::with_var_unset(POD_NAMESPACE_ENV, || {
        wire_via(
            &hub,
            Arc::clone(&failing) as Arc<dyn EndpointResolver>,
            plaintext(),
        )
        .expect("a directory wires")
    });
    assert_eq!(outcome, RGRPC);
    assert_eq!(
        failing.0.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "wiring must not look the directory up"
    );

    let client = hub
        .try_get::<dyn ClusterClient>()
        .expect("wiring registered a cluster client");
    let err = tokio::time::timeout(Duration::from_secs(5), client.descriptor("orders"))
        .await
        .expect("a failed lookup returns at once")
        .expect_err("no address means no descriptor");
    assert!(
        err.is_retryable(),
        "a directory outage is transient: {err:?}"
    );
    assert!(failing.0.load(std::sync::atomic::Ordering::SeqCst) >= 1);
}

/// A Kubernetes deployment that sets no address keeps the DNS client and the
/// `Remote` outcome even though the directory is in the hub, as before.
#[tokio::test]
async fn a_namespace_keeps_dns_ahead_of_the_directory() {
    let hub = ClientHub::default();
    let resolver = empty_directory(&hub);

    let outcome = temp_env::with_var(POD_NAMESPACE_ENV, Some(NS), || {
        wire_via(&hub, resolver, ClientTuning::default()).expect("a derivable endpoint wires")
    });

    assert_eq!(outcome, WireOutcome::Remote);
    assert!(hub.has_remote_proxy::<dyn ClusterClient>());
}

// The profile-marker registry

#[derive(Clone, Copy)]
struct InventoriedProfile;
impl ClusterProfile for InventoriedProfile {
    const NAME: &'static str = "wiring-tests-inventoried";
}
crate::register_cluster_profile!(InventoriedProfile);

// Registered twice on purpose: a gear and its test fixture may both declare the
// same marker, and the enumeration must not report it as two profiles.
crate::register_cluster_profile!(InventoriedProfile);

#[test]
fn a_registered_marker_is_enumerable_and_deduplicated() {
    let profiles = registered_profiles();
    assert!(
        profiles.contains(&InventoriedProfile::NAME),
        "register_cluster_profile! must put the marker's NAME in the inventory, got {profiles:?}"
    );
    assert_eq!(
        profiles
            .iter()
            .filter(|name| **name == InventoriedProfile::NAME)
            .count(),
        1,
        "a marker registered twice must be enumerated once"
    );
    let mut sorted = profiles.clone();
    sorted.sort_unstable();
    assert_eq!(
        profiles, sorted,
        "the order must be stable across runs - inventory's own order is link order"
    );
}
