//! Two BSS rate providers publish one contract and one gRPC service name, each
//! for its own GTS instance. The test runs the configured gear, talks to it
//! over authenticated gRPC, and covers a single directory and two replicas that
//! share storage.

use std::sync::Arc;
use std::time::Duration;

use cf_system_sdks::directory::{
    DirectoryAmbiguousTarget, DirectoryClient, DirectoryGrpcClient, DirectoryNotFound,
    DirectoryPermissionDenied, DirectoryScopeRequired, DirectoryUnsupported, RegisterInstanceInfo,
    RegistrationLease, ReportedState, ScopedContract, ScopedTarget, ScopedTransport,
    ServiceEndpoint,
};
use secrecy::SecretString;
use standalone_cluster_plugin::StandaloneClusterPlugin;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tonic::service::RoutesBuilder;
use tonic::transport::server::{Server, TcpIncoming};
use toolkit::client_hub::ClientHub;
use toolkit::config::ConfigProvider;
use toolkit::context::GearCtx;
use toolkit::contracts::{
    Gear, GrpcServiceCapability, RestApiCapability, RunnableCapability, SystemCapability,
};
use toolkit::runtime::{GearManager, GrpcInstallerStore, SystemContext};
use toolkit_security::{
    DynInternalAuthenticator, InternalAuthNError, InternalAuthenticator, PlatformIdentity,
};
use toolkit_transport_grpc::{InternalAuthGrpcLayer, InternalAuthInterceptor};
use uuid::Uuid;

use crate::ServiceDiscoveryGear;
use crate::cache_directory_backend::CacheDirectoryBackend;
use crate::config::ServiceDiscoveryConfig;
use crate::directory_backend::{DirectoryBackend, MemoryDirectoryBackend};

const CONTRACT: &str = "bss.ledger.RateProvider.v1";
const SERVICE: &str = "bss.ledger.v1.RateProvider";
const ECB: &str = "bss-rate-provider-ecb-plugin";
const BANK: &str = "bss-rate-provider-http-json-plugin";
const ECB_SCOPE: &str = "gts:gts.cf.toolkit.plugins.plugin.v1~cf.bss.rate_provider_source.plugin.v1~cf.bss.rate_provider_ecb.plugin.v1";
const BANK_SCOPE: &str = "gts:gts.cf.toolkit.plugins.plugin.v1~cf.bss.rate_provider_source.plugin.v1~cf.bss.rate_provider_http_json.plugin.v1";
const GRPC: ScopedTransport<'static> = ScopedTransport::Grpc {
    service_name: SERVICE,
};

fn config() -> serde_json::Value {
    serde_json::json!({
        "scoped_contracts": {
            CONTRACT: {
                "grpc_service": SERVICE,
                "publishers": { ECB: [ECB_SCOPE], BANK: [BANK_SCOPE] }
            }
        }
    })
}

/// The section a gear reads its configuration from.
struct GearSection(serde_json::Value);

impl ConfigProvider for GearSection {
    fn get_gear_config(&self, gear_name: &str) -> Option<&serde_json::Value> {
        (gear_name == "service-discovery").then_some(&self.0)
    }
}

/// Authenticates a token as the service account of the same name, so every
/// caller has its own verified identity.
struct TokenNamesPeer;

impl InternalAuthenticator for TokenNamesPeer {
    async fn authenticate(&self, token: &str) -> Result<PlatformIdentity, InternalAuthNError> {
        Ok(PlatformIdentity::KubernetesServiceAccount {
            namespace: "bss".to_owned(),
            service_account: token.to_owned(),
            pod: None,
        })
    }
}

/// A running service-discovery gear behind an authenticated gRPC listener.
struct Directory {
    uri: String,
    gear: ServiceDiscoveryGear,
    server: JoinHandle<()>,
}

impl Directory {
    async fn start(backend: Option<Arc<dyn DirectoryBackend>>) -> Self {
        let ctx = GearCtx::new(
            "service-discovery",
            Uuid::new_v4(),
            Arc::new(GearSection(serde_json::json!({ "config": config() }))),
            Arc::new(ClientHub::default()),
            CancellationToken::new(),
        );
        let gear = ServiceDiscoveryGear::default();
        gear.wire_runtime(&SystemContext::new(
            Uuid::new_v4(),
            Arc::new(GearManager::new()),
            Arc::new(GrpcInstallerStore::new()),
        ))
        .unwrap();
        if let Some(backend) = backend {
            gear.install_directory_backend(backend).unwrap();
        }
        gear.init(&ctx).await.unwrap();
        gear.start(CancellationToken::new()).await.unwrap();
        if let Some(readiness) = RestApiCapability::healthcheck(&gear, &ctx) {
            eventually("the snapshot must load", async || {
                (readiness.check().await.status == toolkit::HealthcheckStatus::Healthy)
                    .then_some(())
            })
            .await;
        }

        let mut routes = RoutesBuilder::default();
        for service in gear.get_grpc_services(&ctx).await.unwrap() {
            (service.register)(&mut routes);
        }
        let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let uri = format!("http://{}", incoming.local_addr().unwrap());
        let auth = InternalAuthGrpcLayer::new(DynInternalAuthenticator::new(TokenNamesPeer));
        let server = tokio::spawn(async move {
            Server::builder()
                .layer(auth)
                .add_routes(routes.routes())
                .serve_with_incoming(incoming)
                .await
                .unwrap();
        });
        Self { uri, gear, server }
    }

    async fn client(&self, peer: &str) -> DirectoryGrpcClient {
        DirectoryGrpcClient::connect_with_interceptor(
            self.uri.clone(),
            InternalAuthInterceptor::from_token(SecretString::from(peer)),
        )
        .await
        .unwrap()
    }

    async fn stop(self) {
        self.server.abort();
        self.gear.stop(CancellationToken::new()).await.unwrap();
    }
}

/// Poll `check` until it yields a value: replicas follow shared storage
/// through a change feed.
async fn eventually<T>(message: &str, mut check: impl AsyncFnMut() -> Option<T>) -> T {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(value) = check().await {
            return value;
        }
        assert!(tokio::time::Instant::now() < deadline, "{message}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn scope(scope: &str) -> ScopedContract {
    ScopedContract::new(CONTRACT, scope).unwrap()
}

fn rest_endpoint(host: &str) -> ServiceEndpoint {
    ServiceEndpoint::http(host, 8080)
}

fn grpc_endpoint(host: &str) -> ServiceEndpoint {
    ServiceEndpoint::http(host, 9000)
}

fn provider(gear: &str, host: &str, claim: &str) -> RegisterInstanceInfo {
    RegisterInstanceInfo::new(gear, Uuid::new_v4().to_string())
        .with_rest_endpoint(rest_endpoint(host))
        .with_grpc_services(vec![(SERVICE.to_owned(), grpc_endpoint(host))])
        .with_labels(scope(claim).labels())
        .with_reported_state(ReportedState::Serving)
}

/// Wait until `claim` resolves to `gear` at `host` over both transports.
async fn resolves_to(directory: &dyn DirectoryClient, claim: &str, gear: &str, host: &str) {
    for (transport, endpoint) in [
        (ScopedTransport::Rest, rest_endpoint(host)),
        (GRPC, grpc_endpoint(host)),
    ] {
        let target: ScopedTarget = eventually("the scope must resolve", async || {
            scope(claim)
                .resolve(directory, transport)
                .await
                .ok()
                .filter(|target| target.endpoint.uri == endpoint.uri)
        })
        .await;
        assert_eq!(target.gear, gear);
        assert!(
            target.endpoint.route_valid_until.is_some(),
            "the lease cutoff must reach the consumer"
        );
    }
}

/// Wait until `claim` has no serving target over either transport.
async fn has_no_target(directory: &dyn DirectoryClient, claim: &str) {
    for transport in [ScopedTransport::Rest, GRPC] {
        eventually("the scope must have no target", async || {
            let error = scope(claim).resolve(directory, transport).await.err()?;
            assert!(error.is::<DirectoryNotFound>(), "{error:#}");
            Some(())
        })
        .await;
    }
}

/// A provider process that has registered and can renew its lease.
struct Provider {
    client: DirectoryGrpcClient,
    gear: &'static str,
    id: String,
    lease: RegistrationLease,
}

impl Provider {
    async fn report(&self, state: ReportedState) {
        self.client
            .heartbeat(self.gear, &self.id, self.lease, Some(state))
            .await
            .unwrap();
    }
}

/// Publish a provider the way one process does: `grpc-hub` registers the gRPC
/// service first and the host adds the REST endpoint and the labels later.
async fn publish(
    directory: &Directory,
    gear: &'static str,
    host: &str,
    claim: &str,
    consumer: &dyn DirectoryClient,
) -> Provider {
    let client = directory.client(gear).await;
    let complete = provider(gear, host, claim);
    let id = complete.instance_id.clone();
    let grpc_half = RegisterInstanceInfo::new(gear, id.as_str())
        .with_grpc_services(complete.grpc_services.clone())
        .with_reported_state(ReportedState::Starting);
    let lease = client.register_with_lease(grpc_half).await.unwrap().lease;
    has_no_target(consumer, claim).await;
    let mut rest_half = complete.with_lease(lease);
    rest_half.grpc_services.clear();
    client.register_with_lease(rest_half).await.unwrap();
    Provider {
        client,
        gear,
        id,
        lease,
    }
}

/// The scenario. `first` and `second` may be the same directory.
async fn two_providers_share_one_contract(first: &Directory, second: &Directory) {
    let ledger = second.client("bss-ledger").await;
    has_no_target(&ledger, ECB_SCOPE).await;
    let ecb = publish(first, ECB, "ecb", ECB_SCOPE, &ledger).await;
    let bank = publish(second, BANK, "bank", BANK_SCOPE, &ledger).await;

    // Heartbeats renew the leases without dropping an endpoint.
    ecb.report(ReportedState::Serving).await;
    bank.report(ReportedState::Serving).await;
    keeps_scopes_apart(&ledger).await;
    keeps_scopes_apart(&first.client("bss-pricing").await).await;

    rejects_unauthorized_claims(first).await;
    keeps_scopes_apart(&ledger).await;
    removes_and_replaces_one_provider(&ecb, &ledger).await;
}

/// Each scope reaches its own provider, and no other lookup selects one.
async fn keeps_scopes_apart(consumer: &DirectoryGrpcClient) {
    resolves_to(consumer, ECB_SCOPE, ECB, "ecb").await;
    resolves_to(consumer, BANK_SCOPE, BANK, "bank").await;
    let unqualified = consumer.resolve_grpc_service(SERVICE).await.unwrap_err();
    assert!(
        unqualified.is::<DirectoryScopeRequired>(),
        "{unqualified:#}"
    );

    // The named lookup shows the service endpoint; the edge snapshot does not.
    let named = consumer.list_instances(ECB).await.unwrap();
    assert_eq!(named[0].grpc_services[0].0, SERVICE);
    for instance in consumer.list_all_instances().await.unwrap() {
        assert!(instance.grpc_services.is_empty() && instance.labels.is_empty());
        assert!(instance.rest_endpoint.is_some());
    }
}

async fn removes_and_replaces_one_provider(ecb: &Provider, ledger: &DirectoryGrpcClient) {
    ecb.report(ReportedState::Draining).await;
    has_no_target(ledger, ECB_SCOPE).await;
    let client = &ecb.client;
    client
        .deregister_instance(ECB, &ecb.id, ecb.lease)
        .await
        .unwrap();
    has_no_target(ledger, ECB_SCOPE).await;
    resolves_to(ledger, BANK_SCOPE, BANK, "bank").await;

    // A replacement takes over the scope. A second serving instance of the
    // same scope leaves no single target.
    client
        .register_instance(provider(ECB, "ecb-new", ECB_SCOPE))
        .await
        .unwrap();
    resolves_to(ledger, ECB_SCOPE, ECB, "ecb-new").await;
    client
        .register_instance(provider(ECB, "ecb-extra", ECB_SCOPE))
        .await
        .unwrap();
    let ambiguous = eventually("the duplicate must be reported", async || {
        scope(ECB_SCOPE).resolve(ledger, GRPC).await.err()
    })
    .await;
    let ambiguous = ambiguous
        .downcast_ref::<DirectoryAmbiguousTarget>()
        .unwrap();
    assert_eq!(ambiguous.targets.len(), 2);
    assert!(ambiguous.targets.iter().all(|target| target.gear == ECB));
    resolves_to(ledger, BANK_SCOPE, BANK, "bank").await;
}

async fn rejects_unauthorized_claims(directory: &Directory) {
    let mut unlabelled = provider("bss-other", "evil", ECB_SCOPE);
    unlabelled.labels.clear();
    let mut incomplete = provider(ECB, "evil", ECB_SCOPE);
    incomplete.labels.pop_last();
    for (peer, claim, denied) in [
        // A listed gear claims the scope of the other one.
        (ECB, provider(ECB, "evil", BANK_SCOPE), true),
        // The peer is authenticated, but as another gear.
        (ECB, provider(BANK, "evil", BANK_SCOPE), true),
        // An unlisted gear uses the labels, or only the service name.
        ("bss-other", provider("bss-other", "evil", ECB_SCOPE), true),
        ("bss-other", unlabelled, true),
        // Half a claim is malformed rather than ignored.
        (ECB, incomplete, false),
    ] {
        let error = directory
            .client(peer)
            .await
            .register_instance(claim)
            .await
            .unwrap_err();
        assert_eq!(
            error.is::<DirectoryPermissionDenied>(),
            denied,
            "{peer}: {error:#}"
        );
    }
    let anonymous = DirectoryGrpcClient::connect(directory.uri.clone())
        .await
        .unwrap();
    anonymous
        .register_instance(provider(ECB, "evil", ECB_SCOPE))
        .await
        .unwrap_err();
}

#[tokio::test]
async fn two_providers_share_one_contract_in_one_directory() {
    let directory = Directory::start(None).await;
    two_providers_share_one_contract(&directory, &directory).await;
    directory.stop().await;
}

#[tokio::test]
async fn two_providers_share_one_contract_across_replicas_of_shared_storage() {
    let plugin = StandaloneClusterPlugin::builder()
        .build_and_start()
        .unwrap();
    let config: ServiceDiscoveryConfig = serde_json::from_value(config()).unwrap();
    let policy = Arc::new(config.scoped_contract_policy().unwrap());
    let replica = || {
        let backend = CacheDirectoryBackend::new(plugin.cache(), Duration::from_secs(30))
            .unwrap()
            .with_scoped_contracts(Arc::clone(&policy));
        Directory::start(Some(Arc::new(backend)))
    };
    let (first, second) = (replica().await, replica().await);
    two_providers_share_one_contract(&first, &second).await;
    first.stop().await;
    second.stop().await;
    plugin.stop().await;
}

#[tokio::test]
async fn two_providers_share_one_contract_across_replicas_of_the_memory_backend() {
    let config: ServiceDiscoveryConfig = serde_json::from_value(config()).unwrap();
    let policy = Arc::new(config.scoped_contract_policy().unwrap());
    let backend = MemoryDirectoryBackend::default().with_scoped_contracts(policy);
    let first = Directory::start(Some(Arc::new(backend.clone()))).await;
    let second = Directory::start(Some(Arc::new(backend))).await;
    two_providers_share_one_contract(&first, &second).await;
    first.stop().await;
    second.stop().await;
}

/// A directory that predates cross-gear lookup ignores `all_gears` and answers
/// the empty gear name with `INVALID_ARGUMENT`.
#[tokio::test]
async fn a_new_client_fails_closed_against_an_older_directory() {
    let older = axum::Router::new().fallback(async || {
        tonic::Status::invalid_argument("gear_name must not be empty")
            .into_http::<axum::body::Body>()
    });
    let incoming = TcpIncoming::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let uri = format!("http://{}", incoming.local_addr().unwrap());
    let server = tokio::spawn(
        Server::builder()
            .add_routes(older.into())
            .serve_with_incoming(incoming),
    );
    let client = DirectoryGrpcClient::connect(uri).await.unwrap();
    let error = scope(ECB_SCOPE).resolve(&client, GRPC).await.unwrap_err();
    assert!(error.is::<DirectoryUnsupported>(), "{error:#}");
    server.abort();
}
