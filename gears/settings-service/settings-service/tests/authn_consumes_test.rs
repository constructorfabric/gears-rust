#![allow(
    clippy::expect_used,
    reason = "a failed expectation in the helpers is the test failing"
)]
//! The settings-service `#[toolkit::consumes]` declaration for the `AuthN`
//! resolver (SPEC §6.2, todo Task 3 step 8).
//!
//! The runtime replays each linked `ConsumerRegistration` after `init`: a
//! `Local` outcome is marked readiness-resolved, a `Remote` one gates
//! `/readyz` until the directory resolves an `authn-resolver` endpoint. The
//! first tests replay the gear's own registration against a hub with and
//! without a co-located resolver; the `the_host_*` tests run `HostRuntime`'s
//! phases and read its `DependencyChecker`.

use std::sync::Arc;

use authn_resolver_sdk::testing::MockAuthNResolver;
use authn_resolver_sdk::{AuthNResolverApi, AuthenticationRequest};
use toolkit::client_hub::ClientHub;
use toolkit::contract_support::wiring::ClientTuning;
use toolkit::discovery::{ConsumerRegistration, NullEndpointResolver, WireOutcome};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

// Link the gear so its registrations are in the inventory.
use cf_gears_settings_service as _;

/// The settings-service registration for `authn-resolver`.
fn registration() -> &'static ConsumerRegistration {
    let found: Vec<_> = toolkit::inventory::iter::<ConsumerRegistration>
        .into_iter()
        .filter(|reg| reg.owner_gear == "settings-service" && reg.dep_gear == "authn-resolver")
        .collect();
    assert_eq!(found.len(), 1, "exactly one AuthN consumes declaration");
    found[0]
}

fn wire(hub: &ClientHub) -> WireOutcome {
    (registration().wire)(hub, Arc::new(NullEndpointResolver), ClientTuning::default())
        .expect("wiring")
}

/// A co-located resolver satisfies the dependency locally, whatever its
/// `rest.enabled`: the in-process client is in the hub either way.
#[test]
fn a_local_resolver_satisfies_readiness() {
    let hub = ClientHub::default();
    let local: Arc<dyn AuthNResolverApi> = Arc::new(MockAuthNResolver::new());
    hub.register::<dyn AuthNResolverApi>(local);

    assert!(matches!(wire(&hub), WireOutcome::Local));
}

/// Without a co-located resolver the dependency is remote: it gates readiness
/// until the directory names an endpoint, and until then every call fails as
/// unavailable without reaching anything.
#[tokio::test]
async fn without_a_local_resolver_readiness_waits_for_the_directory() {
    let hub = ClientHub::default();

    assert!(matches!(wire(&hub), WireOutcome::Remote));
    let client = hub
        .get::<dyn AuthNResolverApi>()
        .expect("the resolving client is registered");
    let outcome = client
        .authenticate(
            PlatformSecurityContext::outbound_marker(),
            AuthenticationRequest::new("presented"),
        )
        .await;
    assert!(
        matches!(outcome, Err(CanonicalError::ServiceUnavailable { .. })),
        "an unresolved dependency is unavailable"
    );
}

/// The host's only gear. The settings-service registrations come from the
/// linked crate's inventory; `start` runs after the proxy-wiring phase, so it
/// signals that every linked registration has been wired.
struct Started(tokio::sync::watch::Sender<bool>);

#[async_trait::async_trait]
impl toolkit::contracts::Gear for Started {
    async fn init(&self, _ctx: &toolkit::GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

#[async_trait::async_trait]
impl toolkit::contracts::RunnableCapability for Started {
    async fn start(&self, _cancel: tokio_util::sync::CancellationToken) -> anyhow::Result<()> {
        self.0.send_replace(true);
        Ok(())
    }

    async fn stop(&self, _deadline: tokio_util::sync::CancellationToken) -> anyhow::Result<()> {
        Ok(())
    }
}

struct EmptyConfig;

impl toolkit::config::ConfigProvider for EmptyConfig {
    fn get_gear_config(&self, _gear_name: &str) -> Option<&serde_json::Value> {
        None
    }
}

/// Runs the host's gear phases over `hub` and `directory`, returning its readiness checker
/// once the linked registrations are wired.
async fn host(
    hub: &Arc<ClientHub>,
    directory: &Arc<toolkit::GearManager>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Arc<toolkit::DependencyChecker> {
    hub.register::<dyn toolkit::DirectoryClient>(Arc::new(
        toolkit::directory::test_support::ManagerDirectoryClient::new(Arc::clone(directory)),
    ));
    let (started, mut wired) = tokio::sync::watch::channel(false);
    let gear = Arc::new(Started(started));
    let mut builder = toolkit::registry::RegistryBuilder::default();
    builder.register_core_with_meta(
        "started",
        &[],
        Arc::clone(&gear) as Arc<dyn toolkit::contracts::Gear>,
    );
    builder.register_stateful_with_meta(
        "started",
        gear as Arc<dyn toolkit::contracts::RunnableCapability>,
    );
    let runtime = toolkit::runtime::HostRuntime::new(
        builder.build_topo_sorted().expect("registry"),
        Arc::new(EmptyConfig),
        toolkit::DbOptions::None,
        Arc::clone(hub),
        cancel.clone(),
        uuid::Uuid::new_v4(),
        None,
    );
    tokio::spawn(async move { runtime.run_gear_phases().await });
    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        wired.wait_for(|done| *done),
    )
    .await
    .expect("the host starts")
    .expect("the gear signals");
    hub.get::<toolkit::DependencyChecker>()
        .expect("the host publishes its readiness checker")
}

fn waits_for_authn(checker: &toolkit::DependencyChecker) -> bool {
    checker
        .unresolved_deps()
        .iter()
        .any(|dep| dep == "authn-resolver")
}

/// Through the host: without a co-located resolver, readiness waits on
/// `authn-resolver` until the directory lists one, then clears it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_host_gates_readiness_on_a_remote_resolver() {
    let (hub, directory) = (
        Arc::new(ClientHub::new()),
        Arc::new(toolkit::GearManager::new()),
    );
    let cancel = tokio_util::sync::CancellationToken::new();
    let checker = host(&hub, &directory, &cancel).await;

    assert!(waits_for_authn(&checker), "unresolved without a resolver");

    directory
        .register_instance(Arc::new(
            toolkit::runtime::GearInstance::new("authn-resolver", uuid::Uuid::new_v4())
                .with_rest_endpoint(toolkit::runtime::Endpoint::from_uri("http://127.0.0.1:9")),
        ))
        .expect("register");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while waits_for_authn(&checker) {
        assert!(
            std::time::Instant::now() < deadline,
            "a listed resolver resolves the dependency"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    cancel.cancel();
}

/// Through the host: a co-located resolver satisfies the dependency at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_host_does_not_wait_on_a_local_resolver() {
    let hub = Arc::new(ClientHub::new());
    let local: Arc<dyn AuthNResolverApi> = Arc::new(MockAuthNResolver::new());
    hub.register::<dyn AuthNResolverApi>(local);
    let cancel = tokio_util::sync::CancellationToken::new();
    let checker = host(&hub, &Arc::new(toolkit::GearManager::new()), &cancel).await;

    assert!(!waits_for_authn(&checker), "resolved by the local provider");
    cancel.cancel();
}
