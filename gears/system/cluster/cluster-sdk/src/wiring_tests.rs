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
    StaticEndpointResolver, WireOutcome,
};
use toolkit::registry::RegistryBuilder;
use toolkit::runtime::{
    DbOptions, DependencyChecker, Endpoint, GearInstance, GearManager, HostRuntime,
};
use toolkit::{ConfigProvider, DirectoryClient, Gear, GearCtx};
use toolkit_contract::runtime::tls::{BetweenProcesses, ClientTlsContext, TlsRequirement};
use toolkit_contract::wiring::{ClientTlsSettings, ClientTuning};

use super::{
    CLUSTER_GEAR, CLUSTER_GRPC_PORT, POD_NAMESPACE_ENV, PROFILE_SERVICE, STATIC_ENDPOINT_KEYS,
    WiringTls, derive_endpoint, derive_endpoint_with_tls, register_remote_client, wire,
};
use crate::ClusterError;
use crate::client::ClusterClient;
use crate::profile::{ClusterProfile, registered_profiles};
use crate::test_support::StubClusterClient;
use crate::tls_fixture::TlsFixture;

/// A namespace no real deployment would use, so a leaked variable is obvious.
const NS: &str = "platform-test";

fn resolver() -> Arc<dyn EndpointResolver> {
    Arc::new(NullEndpointResolver)
}

// derive_endpoint

#[test]
fn endpoint_is_the_kubernetes_service_name_and_the_convention_port() {
    temp_env::with_var(POD_NAMESPACE_ENV, Some(NS), || {
        let endpoint =
            derive_endpoint_with_tls(false).expect("a valid namespace yields an endpoint");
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

/// With TLS the scheme changes and nothing else: the host is the Service name
/// the server certificate must cover, and the port stays the convention port.
#[test]
fn a_tls_endpoint_differs_only_in_the_scheme() {
    temp_env::with_var(POD_NAMESPACE_ENV, Some(NS), || {
        assert_eq!(
            derive_endpoint_with_tls(true).expect("a valid namespace yields an endpoint"),
            "https://cluster.platform-test.svc.cluster.local:50051",
        );
    });
}

/// The public, argument-free `derive_endpoint` keeps its signature and takes
/// the scheme from a default `ClientTuning`: `https` on a FIPS build, whose
/// default `require_tls` is `true`, else `http`.
#[test]
fn the_public_derive_endpoint_follows_the_default_client_tuning() {
    let https = ClientTuning::default().effective_require_tls();
    let scheme = if https { "https" } else { "http" };
    temp_env::with_var(POD_NAMESPACE_ENV, Some(NS), || {
        let endpoint = derive_endpoint().expect("a valid namespace yields an endpoint");
        assert_eq!(
            endpoint,
            format!("{scheme}://cluster.platform-test.svc.cluster.local:50051"),
        );
        assert_eq!(
            endpoint,
            derive_endpoint_with_tls(https).expect("a valid namespace yields an endpoint"),
            "the public form is the wiring's helper under the default policy"
        );
    });
}

#[test]
fn a_missing_namespace_is_a_named_error_not_a_default() {
    temp_env::with_var_unset(POD_NAMESPACE_ENV, || {
        let results = [
            derive_endpoint(),
            derive_endpoint_with_tls(false),
            derive_endpoint_with_tls(true),
        ];
        for result in results {
            let Err(ClusterError::InvalidConfig { reason }) = result else {
                panic!("an unset namespace must be InvalidConfig, not a guess at `default`");
            };
            assert!(
                reason.contains(POD_NAMESPACE_ENV),
                "the error must name the variable an operator has to set, got: {reason}"
            );
        }
    });
}

#[test]
fn an_empty_or_blank_namespace_reads_as_unset() {
    for value in ["", "   "] {
        temp_env::with_var(POD_NAMESPACE_ENV, Some(value), || {
            for result in [derive_endpoint(), derive_endpoint_with_tls(true)] {
                assert!(
                    matches!(result, Err(ClusterError::InvalidConfig { .. })),
                    "a blank namespace (`{value}`) must not build an endpoint with an empty label"
                );
            }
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
            for result in [derive_endpoint(), derive_endpoint_with_tls(true)] {
                assert!(
                    matches!(result, Err(ClusterError::InvalidConfig { .. })),
                    "`{value}` must be rejected as a namespace, got {result:?}"
                );
            }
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
        wire(&hub, resolver(), ClientTuning::default())
            .expect("wiring must not fail when a local client is present")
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
                wire(hub, resolver(), ClientTuning::default()).expect("wiring reuses the proxy"),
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

/// What a gear saw of the cluster client before and after wiring.
#[derive(Default)]
struct Seen {
    /// A client was available in `init`.
    client_in_init: bool,
    /// The first call of the facade resolved in `init` reported
    /// `ProfileNotBound`.
    facade_unbound: bool,
    /// The client the gear's hub view holds after wiring.
    client_after_wiring: Option<Arc<dyn ClusterClient>>,
}

/// Resolves a cluster facade in `init`, before the wiring phase, which the
/// design forbids.
struct ResolvesInInit {
    seen: Arc<std::sync::Mutex<Seen>>,
    cancel: CancellationToken,
}

#[async_trait::async_trait]
impl Gear for ResolvesInInit {
    async fn init(&self, ctx: &GearCtx) -> toolkit::Result<()> {
        let hub = ctx.client_hub();
        let client_in_init = crate::binding::process_client(&hub).is_some();
        let cache = crate::ClusterCacheV1::resolver(&hub)
            .profile(OrdersProfile)
            .resolve()
            .await?;
        let facade_unbound = matches!(
            cache.get("k").await,
            Err(ClusterError::ProfileNotBound { .. })
        );
        let mut seen = self.seen.lock().expect("not poisoned");
        seen.client_in_init = client_in_init;
        seen.facade_unbound = facade_unbound;
        Ok(())
    }

    async fn post_init(&self, ctx: &GearCtx) -> toolkit::Result<()> {
        self.seen.lock().expect("not poisoned").client_after_wiring =
            ctx.client_hub().try_get::<dyn ClusterClient>();
        self.cancel.cancel();
        Ok(())
    }
}

/// A facade resolved before the host runtime wired cluster must not build a
/// client of its own: it would know neither the process TLS settings nor the
/// platform credential, and as the gear's own proxy it would hide the wired
/// client. The facade is unbound instead, and after wiring the gear sees the
/// process's client, built under `native`.
#[tokio::test]
async fn a_facade_resolved_before_wiring_builds_no_client_of_its_own() {
    const HOST_LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(10);

    let fixture = TlsFixture::new();
    let root = Arc::new(ClientHub::new());
    let cancel = CancellationToken::new();
    let seen = Arc::new(std::sync::Mutex::new(Seen::default()));
    let mut registry = RegistryBuilder::default();
    registry.register_core_with_meta(
        "event-broker",
        &[],
        Arc::new(ResolvesInInit {
            seen: Arc::clone(&seen),
            cancel: cancel.clone(),
        }),
    );
    let host = HostRuntime::new(
        registry
            .build_topo_sorted()
            .expect("fixture registry builds"),
        Arc::new(ConfigByGear(json!({}))),
        DbOptions::None,
        Arc::clone(&root),
        cancel,
        "00000000-0000-0000-0000-000000000000"
            .parse()
            .expect("nil instance ID"),
        None,
    )
    .with_client_tls(Some(
        fixture
            .context(BetweenProcesses::Native)
            .with_secure_profile(true),
    ));

    temp_env::async_with_vars([(POD_NAMESPACE_ENV, Some(NS))], async {
        tokio::time::timeout(HOST_LIFECYCLE_TIMEOUT, Box::pin(host.run_gear_phases()))
            .await
            .expect("the host lifecycle completes within the timeout")
            .expect("the host lifecycle completes successfully");
    })
    .await;

    let seen = seen.lock().expect("not poisoned");
    assert!(!seen.client_in_init, "a client was built before wiring");
    assert!(seen.facade_unbound, "the early facade must be unbound");
    let wired = root
        .get::<dyn ClusterClient>()
        .expect("wiring registered the process's client");
    assert!(
        seen.client_after_wiring
            .as_ref()
            .is_some_and(|client| Arc::ptr_eq(client, &wired)),
        "the gear must see the wired client, not one of its own"
    );
}

/// The DNS fallback needs a Tokio reactor for lazy channel construction. It
/// schedules descriptor prefetch on the current-thread runtime. The test
/// checks the outcome and registration without yielding to the prefetch task.
#[tokio::test]
async fn an_empty_hub_gets_a_remote_proxy_and_reports_remote() {
    let hub = ClientHub::default();

    let outcome = temp_env::with_var(POD_NAMESPACE_ENV, Some(NS), || {
        wire(&hub, resolver(), ClientTuning::default())
            .expect("a derivable endpoint wires without error")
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
        let first = register_remote_client(&hub, None, None).expect("first registration");
        let second = register_remote_client(&hub, None, None).expect("second registration");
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
        let err = wire(&hub, resolver(), ClientTuning::default())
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
        let err = wire(&hub, resolver(), ClientTuning::default())
            .expect_err("an invalid namespace must fail the wiring");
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

/// A directory that knows one cluster instance at `uri`, as a resolver.
fn directory_with(hub: &ClientHub, uri: String) -> Arc<dyn EndpointResolver> {
    let manager = Arc::new(GearManager::new());
    manager
        .register_instance(Arc::new(
            GearInstance::new(
                CLUSTER_GEAR,
                "00000000-0000-0000-0000-000000000003"
                    .parse()
                    .expect("a literal instance ID"),
            )
            .with_grpc_service(PROFILE_SERVICE, Endpoint::from_uri(uri)),
        ))
        .expect("the directory accepts the cluster instance");
    let directory: Arc<dyn DirectoryClient> = Arc::new(ManagerDirectoryClient::new(manager));
    hub.register::<dyn DirectoryClient>(Arc::clone(&directory));
    Arc::new(DirectoryEndpointResolver::new(directory))
}

/// Asserts that a call of the registered client fails with `reason` and that
/// nothing dialed `listener`.
async fn assert_call_refused(hub: &ClientHub, listener: &TcpListener, reason: &str) {
    let client = hub
        .try_get::<dyn ClusterClient>()
        .expect("wiring registered a cluster client");
    let err = client
        .descriptor("orders")
        .await
        .expect_err("a refused address fails the call");
    assert!(err.to_string().contains(reason), "{err}");
    let dialed = tokio::time::timeout(Duration::from_millis(200), listener.accept()).await;
    assert!(dialed.is_err(), "the refused address was dialed");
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
        wire(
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
        wire(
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
        wire(&hub, Arc::clone(&resolver), plaintext())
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
        wire(&hub, resolver, plaintext()).expect("a directory wires")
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

/// `require_tls` refuses a plaintext static address at wiring, a loopback one
/// included, so start-up fails instead of every RPC.
#[test]
fn require_tls_refuses_a_plaintext_static_address() {
    let hub = ClientHub::default();
    temp_env::with_var_unset(POD_NAMESPACE_ENV, || {
        let err = wire(
            &hub,
            Arc::new(StaticEndpointResolver::new("http://127.0.0.1:50051")),
            tls_required(),
        )
        .expect_err("a plaintext address must not satisfy require_tls");
        assert!(format!("{err:#}").contains("require_tls"), "{err:#}");
        assert!(hub.try_get::<dyn ClusterClient>().is_none());
    });
}

/// `require_tls` on the directory path is checked for each address the
/// directory returns: the plaintext one is refused without being dialed.
#[tokio::test]
async fn require_tls_refuses_a_plaintext_address_of_the_directory() {
    let (listener, uri) = listener().await;
    let hub = ClientHub::default();
    let resolver = directory_with(&hub, uri);

    let outcome = temp_env::with_var_unset(POD_NAMESPACE_ENV, || {
        wire(&hub, resolver, tls_required()).expect("the directory may return https addresses")
    });
    assert_eq!(outcome, RGRPC);
    assert_call_refused(&hub, &listener, "require_tls").await;
}

/// An `https://` static address wires and connects over TLS, in every mode and
/// with `require_tls`: the peer completes an mTLS handshake with the bundle.
#[tokio::test]
async fn an_https_static_endpoint_connects_over_tls() {
    let fixture = TlsFixture::new();
    for (mode, require_tls) in [
        (BetweenProcesses::None, Some(false)),
        (BetweenProcesses::None, Some(true)),
        (BetweenProcesses::Native, None),
    ] {
        let mut listener = fixture.mtls_listener().await;
        let hub = ClientHub::default();
        let tuning = ClientTuning {
            require_tls,
            ..ClientTuning::default()
        }
        .with_client_tls(Some(fixture.context(mode)));
        let outcome = temp_env::with_var_unset(POD_NAMESPACE_ENV, || {
            wire(
                &hub,
                Arc::new(StaticEndpointResolver::new(listener.uri())),
                tuning,
            )
            .expect("an https address wires")
        });
        assert_eq!(outcome, RGRPC);
        // Wiring's own descriptor prefetch is the first call.
        listener.assert_mtls_connection().await;
    }
}

/// The scheme of the derived DNS address for each mode and `require_tls`
/// (ADR-0013 "Advertised scheme"): `https` under `native` or when `require_tls`
/// is in effect, `http` otherwise. An unset value follows the mode's default:
/// the FIPS default in `none`, plaintext under `mesh`.
#[test]
fn the_derived_scheme_follows_the_effective_tls_policy() {
    let fixture = TlsFixture::new();
    // The shared default of an unset `require_tls` in `none`: `true` only on a
    // FIPS build. Read from the toolkit, not restated here.
    let fips_default =
        fixture.context(BetweenProcesses::None).requirement(None) != TlsRequirement::Optional;
    let cases = [
        // No process TLS settings (outside a host runtime) is mode `none`.
        (None, None, fips_default),
        (None, Some(true), true),
        (None, Some(false), false),
        (Some(BetweenProcesses::None), None, fips_default),
        (Some(BetweenProcesses::None), Some(true), true),
        (Some(BetweenProcesses::None), Some(false), false),
        (Some(BetweenProcesses::Mesh), None, false),
        (Some(BetweenProcesses::Mesh), Some(true), true),
        (Some(BetweenProcesses::Mesh), Some(false), false),
        (Some(BetweenProcesses::Native), None, true),
        (Some(BetweenProcesses::Native), Some(true), true),
    ];
    for (mode, require_tls, https) in cases {
        let tuning = ClientTuning {
            require_tls,
            ..ClientTuning::default()
        }
        .with_client_tls(mode.map(|mode| fixture.context(mode)));
        let tls = WiringTls::new(&tuning).expect("consistent TLS settings");
        assert_eq!(
            tls.derive_https, https,
            "mode {mode:?}, require_tls {require_tls:?}"
        );
    }
}

/// Where the policy requires TLS, the DNS path wires with an `https` address
/// instead of being refused: an `http` one would fail `require_tls` here, so a
/// successful wiring shows the scheme the client was built with.
#[tokio::test]
async fn an_explicit_require_tls_gets_an_https_dns_client() {
    let fixture = TlsFixture::new();
    for tuning in [
        tls_required(),
        tls_required().with_client_tls(Some(fixture.context(BetweenProcesses::None))),
        tls_required().with_client_tls(Some(fixture.context(BetweenProcesses::Mesh))),
    ] {
        let hub = ClientHub::default();
        let outcome = temp_env::with_var(POD_NAMESPACE_ENV, Some(NS), || {
            wire(&hub, resolver(), tuning).expect("require_tls derives an https DNS address")
        });
        assert_eq!(outcome, WireOutcome::Remote, "DNS keeps its legacy outcome");
        assert!(hub.has_remote_proxy::<dyn ClusterClient>());
    }
}

/// Plaintext stays available where the policy allows it: `require_tls: false`
/// in `none`, and an unset value under a declared mesh, whose local proxy
/// encrypts the hop.
#[tokio::test]
async fn plaintext_dns_stays_where_the_policy_allows_it() {
    let fixture = TlsFixture::new();
    for tuning in [
        plaintext(),
        plaintext().with_client_tls(Some(fixture.context(BetweenProcesses::None))),
        ClientTuning::default().with_client_tls(Some(fixture.context(BetweenProcesses::Mesh))),
    ] {
        assert!(
            !WiringTls::new(&tuning)
                .expect("consistent TLS settings")
                .derive_https
        );
        let hub = ClientHub::default();
        let outcome = temp_env::with_var(POD_NAMESPACE_ENV, Some(NS), || {
            wire(&hub, resolver(), tuning).expect("the policy allows a plaintext DNS address")
        });
        assert_eq!(outcome, WireOutcome::Remote);
        assert!(hub.has_remote_proxy::<dyn ClusterClient>());
    }
}

/// A static address the policy refuses fails the wiring even where the DNS
/// source would derive an acceptable `https` address: the operator's explicit
/// choice is never replaced by a lower-precedence source.
#[test]
fn a_refused_static_address_does_not_fall_back_to_dns() {
    let hub = ClientHub::default();
    temp_env::with_var(POD_NAMESPACE_ENV, Some(NS), || {
        let err = wire(
            &hub,
            Arc::new(StaticEndpointResolver::new("http://127.0.0.1:50051")),
            tls_required(),
        )
        .expect_err("a plaintext static address must not satisfy require_tls");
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
        wire(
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
        wire(&hub, resolver, ClientTuning::default()).expect("a derivable endpoint wires")
    });

    assert_eq!(outcome, WireOutcome::Remote);
    assert!(hub.has_remote_proxy::<dyn ClusterClient>());
}

/// The registration's tuning under `tls.between_processes: native`.
fn native(fixture: &TlsFixture) -> ClientTuning {
    ClientTuning::default().with_client_tls(Some(fixture.context(BetweenProcesses::Native)))
}

/// Under `tls.between_processes: native` with `require_tls` unset, the DNS
/// path derives `https://cluster.<ns>.svc.cluster.local` and wires. The mode
/// refuses a plaintext host name, so a successful wiring shows the scheme. The
/// client keeps the legacy `Remote` outcome.
#[tokio::test]
async fn native_derives_an_https_dns_client() {
    let fixture = TlsFixture::new();
    for tuning in [
        native(&fixture),
        ClientTuning {
            require_tls: Some(true),
            ..native(&fixture)
        },
    ] {
        assert!(
            WiringTls::new(&tuning)
                .expect("consistent TLS settings")
                .derive_https
        );
        let hub = ClientHub::default();
        let outcome = temp_env::with_var(POD_NAMESPACE_ENV, Some(NS), || {
            wire(&hub, resolver(), tuning).expect("native wires an https DNS address")
        });
        assert_eq!(outcome, WireOutcome::Remote);
        assert!(hub.has_remote_proxy::<dyn ClusterClient>());
    }
}

/// The registration's own TLS settings are checked before the DNS source is
/// tried: under `native`, `require_tls: false` fails the wiring and the hub
/// stays empty, whatever scheme DNS would have chosen.
#[test]
fn native_checks_the_registration_before_dns() {
    let fixture = TlsFixture::new();
    let hub = ClientHub::default();
    temp_env::with_var(POD_NAMESPACE_ENV, Some(NS), || {
        let err = wire(
            &hub,
            resolver(),
            ClientTuning {
                require_tls: Some(false),
                ..native(&fixture)
            },
        )
        .expect_err("require_tls: false contradicts native");
        assert!(format!("{err:#}").contains("require_tls: false"), "{err:#}");
        assert!(hub.try_get::<dyn ClusterClient>().is_none());
    });
}

/// The facade's DNS client follows the process mode: under `native` it is
/// built with an `https` address rather than refused.
#[tokio::test]
async fn the_facade_dns_client_derives_https_under_native() {
    let fixture = TlsFixture::new();
    let hub = ClientHub::default();
    let context = fixture.context(BetweenProcesses::Native);
    temp_env::with_var(POD_NAMESPACE_ENV, Some(NS), || {
        register_remote_client(&hub, None, Some(&context))
            .expect("native derives an https address for the facade too");
    });
    assert!(hub.has_remote_proxy::<dyn ClusterClient>());
}

/// Under `native` a plaintext static address named by host fails start-up
/// rather than falling through to DNS, and an `https://` one wins over the
/// derived address.
#[tokio::test]
async fn native_checks_the_static_address_before_dns() {
    let fixture = TlsFixture::new();
    let mut listener = fixture.mtls_listener().await;
    temp_env::with_var(POD_NAMESPACE_ENV, Some(NS), || {
        let hub = ClientHub::default();
        let err = wire(
            &hub,
            Arc::new(StaticEndpointResolver::new("http://cluster.example:50051")),
            native(&fixture),
        )
        .expect_err("native refuses a plaintext host name");
        assert!(
            format!("{err:#}").contains("between_processes is native"),
            "{err:#}"
        );
        assert!(hub.try_get::<dyn ClusterClient>().is_none());

        let outcome = wire(
            &hub,
            Arc::new(StaticEndpointResolver::new(listener.uri())),
            native(&fixture),
        )
        .expect("an https address wires under native");
        assert_eq!(outcome, RGRPC);
    });
    listener.assert_mtls_connection().await;
}

/// Under `native` the directory path wires, and the mode reaches the client: a
/// plaintext host name from the directory is refused without being dialed.
#[tokio::test]
async fn native_refuses_a_plaintext_host_name_of_the_directory() {
    let fixture = TlsFixture::new();
    let (listener, uri) = listener().await;
    let hub = ClientHub::default();
    let resolver = directory_with(&hub, uri.replace("127.0.0.1", "localhost"));

    let outcome = temp_env::with_var_unset(POD_NAMESPACE_ENV, || {
        wire(&hub, resolver, native(&fixture)).expect("the directory path wires under native")
    });
    assert_eq!(outcome, RGRPC);
    assert_call_refused(&hub, &listener, "between_processes is native").await;
}

/// The `native` tunings whose loopback exemption differs: `require_tls` unset
/// (exempt, except on a FIPS build) and an explicit `true` (never exempt).
fn native_tunings(fixture: &TlsFixture) -> [ClientTuning; 2] {
    [
        native(fixture),
        ClientTuning {
            require_tls: Some(true),
            ..native(fixture)
        },
    ]
}

/// Under `native` a plaintext loopback static address is exempt only while no
/// independent requirement applies (ADR-0013 "Exemptions"). With `require_tls`
/// unset outside FIPS it wires and dials. An explicit `true`, or the FIPS
/// default, refuses it at wiring and leaves the hub empty.
#[tokio::test]
async fn native_exempts_a_loopback_static_address_only_without_a_tls_requirement() {
    let fixture = TlsFixture::new();
    for tuning in native_tunings(&fixture) {
        let require_tls = tuning.require_tls;
        let exempt = tuning.allows_local_plaintext();
        assert!(
            !(exempt && require_tls == Some(true)),
            "an explicit require_tls: true never keeps the loopback exemption"
        );
        let (listener, uri) = listener().await;
        let hub = ClientHub::default();
        let result = temp_env::with_var_unset(POD_NAMESPACE_ENV, || {
            wire(&hub, Arc::new(StaticEndpointResolver::new(uri)), tuning)
        });
        if exempt {
            let outcome = result.expect("a loopback IP literal is exempt");
            assert_eq!(outcome, RGRPC, "require_tls {require_tls:?}");
            assert_dials(&hub, &listener).await;
        } else {
            let err = result.expect_err("TLS is required for loopback too");
            assert!(
                format!("{err:#}").contains("require_tls"),
                "require_tls {require_tls:?}: {err:#}"
            );
            assert!(hub.try_get::<dyn ClusterClient>().is_none());
        }
    }
}

/// The same rule for an address the directory returns: exempt only while no
/// independent requirement applies, otherwise refused for the RPC that
/// resolved it without being dialed.
#[tokio::test]
async fn native_exempts_a_loopback_directory_address_only_without_a_tls_requirement() {
    let fixture = TlsFixture::new();
    for tuning in native_tunings(&fixture) {
        let exempt = tuning.allows_local_plaintext();
        let (listener, uri) = listener().await;
        let hub = ClientHub::default();
        let resolver = directory_with(&hub, uri);
        let outcome = temp_env::with_var_unset(POD_NAMESPACE_ENV, || {
            wire(&hub, resolver, tuning).expect("the directory path wires under native")
        });
        assert_eq!(outcome, RGRPC);
        if exempt {
            assert_dials(&hub, &listener).await;
        } else {
            assert_call_refused(&hub, &listener, "require_tls").await;
        }
    }
}

/// `clients.consumes.cluster.tls.bundle` replaces the default bundle, and the
/// registration's TLS settings are checked at wiring.
#[tokio::test]
async fn the_registrations_own_tls_settings_are_applied_and_checked() {
    let fixture = TlsFixture::new();
    let with_bundle = |name: &str, context: ClientTlsContext| {
        ClientTuning {
            tls: Some(ClientTlsSettings {
                bundle: Some(name.to_owned()),
            }),
            ..ClientTuning::default()
        }
        .with_client_tls(Some(context))
    };
    let mut listener = fixture.mtls_listener().await;
    let hub = ClientHub::default();
    let wire_static = |tuning| {
        wire(
            &hub,
            Arc::new(StaticEndpointResolver::new(listener.uri())),
            tuning,
        )
    };

    let undefined = with_bundle("nope", fixture.context(BetweenProcesses::None));
    let err = wire_static(undefined).expect_err("an undefined bundle fails the wiring");
    assert!(format!("{err:#}").contains("`nope`"), "{err:#}");
    let contradiction = ClientTuning {
        require_tls: Some(false),
        ..native(&fixture)
    };
    let err = wire_static(contradiction).expect_err("require_tls: false contradicts native");
    assert!(format!("{err:#}").contains("require_tls: false"), "{err:#}");
    assert!(hub.try_get::<dyn ClusterClient>().is_none());

    // No default bundle: only the named one can complete the handshake.
    let context = ClientTlsContext::new(
        BetweenProcesses::Native,
        fixture.context(BetweenProcesses::Native).bundles().clone(),
        None,
    )
    .expect("no default bundle to resolve");
    wire_static(with_bundle(crate::tls_fixture::BUNDLE, context)).expect("the named bundle wires");
    listener.assert_mtls_connection().await;
}

/// `tls.secure_profile` with mode `none`: only a local address may be dialled,
/// whatever its scheme. A remote static address and the derived DNS address
/// fail the wiring; a loopback IP literal wires.
#[tokio::test]
async fn the_secure_profile_with_mode_none_refuses_remote_addresses_at_wiring() {
    let fixture = TlsFixture::new();
    let strict = || {
        plaintext().with_client_tls(Some(
            fixture
                .context(BetweenProcesses::None)
                .with_secure_profile(true),
        ))
    };
    let hub = ClientHub::default();
    let refused = |resolver: Arc<dyn EndpointResolver>| {
        let err = wire(&hub, resolver, strict()).expect_err("the profile refuses the address");
        assert!(format!("{err:#}").contains("secure profile"), "{err:#}");
        assert!(hub.try_get::<dyn ClusterClient>().is_none());
    };
    temp_env::with_var_unset(POD_NAMESPACE_ENV, || {
        for uri in [
            "http://cluster.example:50051",
            "https://cluster.example:50051",
        ] {
            refused(Arc::new(StaticEndpointResolver::new(uri)));
        }
    });
    temp_env::with_var(POD_NAMESPACE_ENV, Some(NS), || refused(resolver()));

    let (listener, uri) = listener().await;
    let outcome = temp_env::with_var_unset(POD_NAMESPACE_ENV, || {
        wire(&hub, Arc::new(StaticEndpointResolver::new(uri)), strict())
            .expect("a loopback IP literal is local")
    });
    assert_eq!(outcome, RGRPC);
    assert_dials(&hub, &listener).await;
}

/// The same rule for an address the directory returns: a host name fails the
/// RPC that resolved it, and nothing is dialed.
#[tokio::test]
async fn the_secure_profile_with_mode_none_refuses_a_remote_directory_address() {
    let fixture = TlsFixture::new();
    let (listener, uri) = listener().await;
    let hub = ClientHub::default();
    let resolver = directory_with(&hub, uri.replace("127.0.0.1", "localhost"));
    let tuning = plaintext().with_client_tls(Some(
        fixture
            .context(BetweenProcesses::None)
            .with_secure_profile(true),
    ));
    let outcome = temp_env::with_var_unset(POD_NAMESPACE_ENV, || {
        wire(&hub, resolver, tuning).expect("the directory path wires")
    });
    assert_eq!(outcome, RGRPC);
    assert_call_refused(&hub, &listener, "secure profile").await;
}

/// Under `native` the profile also needs the cluster client to present a
/// certificate: a bundle with only a `ca` fails the wiring, one with an
/// identity completes mTLS.
#[tokio::test]
async fn the_secure_profile_under_native_needs_a_client_certificate() {
    let fixture = TlsFixture::new();
    let mut listener = fixture.mtls_listener().await;
    let hub = ClientHub::default();
    let wire_with = |context: ClientTlsContext| {
        wire(
            &hub,
            Arc::new(StaticEndpointResolver::new(listener.uri())),
            ClientTuning::default().with_client_tls(Some(context.with_secure_profile(true))),
        )
    };

    let err = wire_with(fixture.context_without_identity(BetweenProcesses::Native))
        .expect_err("the profile needs a client certificate");
    assert!(format!("{err:#}").contains("secure profile"), "{err:#}");
    assert!(hub.try_get::<dyn ClusterClient>().is_none());

    wire_with(fixture.context(BetweenProcesses::Native)).expect("a bundle with an identity wires");
    listener.assert_mtls_connection().await;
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
