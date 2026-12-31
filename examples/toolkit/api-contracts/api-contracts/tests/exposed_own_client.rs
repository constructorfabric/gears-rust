//! A gear that exposes contracts over REST and also calls them, while its
//! `clients.provides` config sends the other gears to a remote endpoint. In a
//! real `HostRuntime`, for each transport and in both hosts.
//!
//! `payments` provides both payment contracts with `expose = [rest]` and
//! consumes them itself; `peer` consumes them from `payments`. The routes of
//! `PaymentApi` come from the gear's own registrar, those of `PaymentApiV2` from
//! the generated one. Every call of a local factory creates a new payment store,
//! so two instances could not see each other's payments.
//!
//! - Each factory runs once, whatever transport is configured.
//! - The exposed routes and the gear's own clients use that one instance.
//! - The peer's clients use the configured endpoint.
//! - A failed factory fails startup: the routes have nothing else to serve.
//! - A later registration changes the clients, never the published routes.
//!
//! The out-of-process host needs the `oop_module` feature.
//!
//! Run: `cargo test -p cf-api-contracts --all-features --test exposed_own_client`

#![cfg(feature = "grpc-client")]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail, ensure};
use api_contracts_sdk::models::{ChargeRequest, ChargeV2Request, Invoice};
use api_contracts_sdk::rest_v2::register_payment_api_v2_rest_routes;
use api_contracts_sdk::{PaymentApi, PaymentApiRestClient, PaymentApiV2, PaymentApiV2RestClient};
use async_trait::async_trait;
use axum::{Extension, Router};
use cf_api_contracts::api::grpc::PaymentApiGrpcService;
use cf_api_contracts::api::rest::routes::register_routes;
use cf_api_contracts::domain::local_client::{PaymentApiV2LocalClient, PaymentLocalClient};
use cf_api_contracts::domain::service::PaymentDomainService;
use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use toolkit::api::{OpenApiRegistry, OpenApiRegistryImpl};
use toolkit::contracts::ApiGatewayCapability;
use toolkit::registry::RegistryBuilder;
use toolkit::runtime::HostRuntime;
use toolkit::{ClientHub, ConfigProvider, DbOptions, Gear, GearCtx, RestHealthcheckRegistry};
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::policy::PolicyStack;
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_security::SecurityContext;
use toolkit_security::constants::{DEFAULT_SUBJECT_ID, DEFAULT_TENANT_ID};
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(15);

/// The caller an out-of-process host without `AuthN` assumes. The other servers
/// here assume it too, so every call sees the same tenant.
#[allow(clippy::expect_used, reason = "constant input")]
fn sec() -> SecurityContext {
    SecurityContext::builder()
        .subject_id(DEFAULT_SUBJECT_ID)
        .subject_tenant_id(DEFAULT_TENANT_ID)
        .build()
        .expect("a valid context")
}

/// What the checks need of either contract version.
#[async_trait]
trait Version: Send + Sync {
    async fn pay(&self) -> Result<Uuid, CanonicalError>;
    async fn invoice(&self, payment: Uuid) -> Result<Invoice, CanonicalError>;
}

#[async_trait]
impl Version for dyn PaymentApi {
    async fn pay(&self) -> Result<Uuid, CanonicalError> {
        let request = ChargeRequest::new(100, "USD", "exposed");
        Ok(self.charge(sec(), request).await?.payment_id)
    }

    async fn invoice(&self, payment: Uuid) -> Result<Invoice, CanonicalError> {
        self.get_invoice(sec(), payment.to_string()).await
    }
}

#[async_trait]
impl Version for dyn PaymentApiV2 {
    async fn pay(&self) -> Result<Uuid, CanonicalError> {
        let request = ChargeV2Request::new(100, "USD", Uuid::new_v4().to_string());
        Ok(self.charge(sec(), request).await?.payment_id)
    }

    async fn invoice(&self, payment: Uuid) -> Result<Invoice, CanonicalError> {
        self.get_invoice(sec(), payment.to_string()).await
    }
}

async fn pay<C: ?Sized + Version>(client: &Arc<C>) -> anyhow::Result<Uuid> {
    client.pay().await.map_err(|err| anyhow!("{err:?}"))
}

/// Whether the client's provider has the payment.
async fn finds<C: ?Sized + Version>(client: &Arc<C>, payment: Uuid) -> anyhow::Result<bool> {
    match client.invoice(payment).await {
        Ok(_) => Ok(true),
        Err(CanonicalError::NotFound { .. }) => Ok(false),
        Err(err) => bail!("{err:?}"),
    }
}

/// The two clients a gear can hold: from `bind()` in `init` and from `get()`
/// in `post_init`.
struct Clients<C: ?Sized> {
    bound: OnceLock<Arc<C>>,
    eager: OnceLock<Arc<C>>,
}

impl<C: ?Sized> Default for Clients<C> {
    fn default() -> Self {
        Self {
            bound: OnceLock::new(),
            eager: OnceLock::new(),
        }
    }
}

impl<C: ?Sized + Send + Sync + 'static> Clients<C> {
    fn bind(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let client = ctx.client_hub().bind::<C>()?;
        self.bound.set(client).map_err(|_| anyhow!("bound twice"))
    }

    fn get(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let client = ctx.client_hub().get::<C>()?;
        self.eager.set(client).map_err(|_| anyhow!("fetched twice"))
    }

    fn both(&self) -> anyhow::Result<[&Arc<C>; 2]> {
        Ok([
            self.bound.get().context("not bound")?,
            self.eager.get().context("not fetched")?,
        ])
    }
}

#[toolkit::provides(
    contract = [
        api_contracts_sdk::PaymentApi(
            local = self.build_v1,
            transports = [local, rest, grpc],
            rest_registrar = register_v1,
        ),
        api_contracts_sdk::PaymentApiV2(local = self.build_v2, transports = [local, rest]),
    ],
    expose = [rest],
)]
#[toolkit::consumes(
    contract = [api_contracts_sdk::PaymentApi, api_contracts_sdk::PaymentApiV2],
    from = "payments",
)]
#[derive(Default)]
struct Payments {
    /// Major version of the contract whose factory fails.
    fails: Option<usize>,
    built_v1: AtomicUsize,
    built_v2: AtomicUsize,
    v1: Clients<dyn PaymentApi>,
    v2: Clients<dyn PaymentApiV2>,
}

impl Payments {
    fn build_v1(
        &self,
        _ctx: &GearCtx,
        policies: Arc<PolicyStack>,
    ) -> anyhow::Result<Arc<dyn PaymentApi>> {
        self.built_v1.fetch_add(1, Ordering::SeqCst);
        ensure!(self.fails != Some(1), "no store for v1");
        let store = Arc::new(PaymentDomainService::new());
        Ok(Arc::new(PaymentLocalClient::new(store, policies)))
    }

    fn build_v2(
        &self,
        _ctx: &GearCtx,
        policies: Arc<PolicyStack>,
    ) -> anyhow::Result<Arc<dyn PaymentApiV2>> {
        self.built_v2.fetch_add(1, Ordering::SeqCst);
        ensure!(self.fails != Some(2), "no store for v2");
        let store = Arc::new(PaymentDomainService::new());
        Ok(Arc::new(PaymentApiV2LocalClient::new(store, policies)))
    }

    /// How often each factory ran.
    fn built(&self) -> [usize; 2] {
        [&self.built_v1, &self.built_v2].map(|built| built.load(Ordering::SeqCst))
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "the signature of a `rest_registrar`"
)]
fn register_v1(
    _ctx: &GearCtx,
    router: Router,
    openapi: &dyn OpenApiRegistry,
    service: Arc<dyn PaymentApi>,
) -> anyhow::Result<Router> {
    Ok(register_routes(router, openapi, service))
}

#[async_trait]
impl Gear for Payments {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        self.v1.bind(ctx)?;
        self.v2.bind(ctx)?;
        self.wire_payment_api(ctx).await?;
        self.wire_payment_api_v2(ctx).await
    }

    async fn post_init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        self.v1.get(ctx)?;
        self.v2.get(ctx)
    }
}

mod peer {
    use super::*;

    #[toolkit::consumes(
        contract = [api_contracts_sdk::PaymentApi, api_contracts_sdk::PaymentApiV2],
        from = "payments",
    )]
    #[derive(Default)]
    pub struct Peer {
        pub v1: Clients<dyn PaymentApi>,
        pub v2: Clients<dyn PaymentApiV2>,
    }

    #[async_trait]
    impl Gear for Peer {
        async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
            self.v1.bind(ctx)?;
            self.v2.bind(ctx)
        }

        async fn post_init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
            self.v1.get(ctx)?;
            self.v2.get(ctx)
        }
    }
}
use peer::Peer;

/// A gateway that keeps the finished router; the test serves it itself.
#[derive(Default)]
struct Gateway {
    openapi: OpenApiRegistryImpl,
    router: Mutex<Option<Router>>,
    done: Notify,
}

#[async_trait]
impl Gear for Gateway {
    async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

impl ApiGatewayCapability for Gateway {
    fn rest_prepare(
        &self,
        _ctx: &GearCtx,
        router: Router,
        _health: Arc<RestHealthcheckRegistry>,
    ) -> anyhow::Result<Router> {
        Ok(router)
    }

    fn rest_finalize(
        &self,
        _ctx: &GearCtx,
        router: Router,
        _health: Arc<RestHealthcheckRegistry>,
    ) -> anyhow::Result<Router> {
        *self.router.lock() = Some(router.clone());
        self.done.notify_one();
        Ok(router)
    }

    fn as_registry(&self) -> &dyn OpenApiRegistry {
        &self.openapi
    }

    /// Never called. Without an endpoint the host waits 5 s for the bind.
    fn bound_endpoint(&self) -> Option<String> {
        Some("http://127.0.0.1:0".to_owned())
    }
}

/// Serve `router` as a gateway would after `AuthN`.
async fn serve(router: Router) -> anyhow::Result<(String, AbortOnDropHandle<()>)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let app = router.layer(Extension(sec()));
    let task = tokio::spawn(async move {
        drop(axum::serve(listener, app).await);
    });
    Ok((endpoint, AbortOnDropHandle::new(task)))
}

#[derive(Clone, Copy, Debug)]
enum Transport {
    Rest,
    Grpc,
}

/// A configured endpoint with its own store. It serves both contracts over
/// REST, or `PaymentApi` over gRPC.
struct Remote {
    store: Arc<PaymentDomainService>,
    /// Its entry in `clients.provides`.
    entry: serde_json::Value,
    _task: AbortOnDropHandle<()>,
}

impl Remote {
    async fn start(transport: Transport) -> anyhow::Result<Self> {
        let store = Arc::new(PaymentDomainService::new());
        let (name, endpoint, task) = match transport {
            Transport::Rest => {
                let policies = Arc::new(PolicyStack::new());
                let v1 = PaymentLocalClient::new(Arc::clone(&store), Arc::clone(&policies));
                let v2 = PaymentApiV2LocalClient::new(Arc::clone(&store), policies);
                let openapi = OpenApiRegistryImpl::new();
                let router = register_routes(Router::new(), &openapi, Arc::new(v1));
                let router = register_payment_api_v2_rest_routes(router, &openapi, Arc::new(v2));
                let (endpoint, task) = serve(router).await?;
                ("rest", endpoint, task)
            }
            Transport::Grpc => {
                let service = PaymentApiGrpcService::new(Arc::clone(&store)).into_server();
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
                let endpoint = format!("http://{}", listener.local_addr()?);
                let task = tokio::spawn(async move {
                    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
                    let server = tonic::transport::Server::builder().add_service(service);
                    drop(server.serve_with_incoming(incoming).await);
                });
                ("grpc", endpoint, AbortOnDropHandle::new(task))
            }
        };
        Ok(Self {
            store,
            entry: serde_json::json!({
                "transport": name, "endpoint": endpoint, "require_tls": false
            }),
            _task: task,
        })
    }

    /// Whether a call reached this endpoint. Its gRPC service sees a caller
    /// without a token as anonymous.
    fn has(&self, payment: Uuid) -> bool {
        let id = payment.to_string();
        [sec(), SecurityContext::anonymous()]
            .iter()
            .any(|caller| self.store.get_invoice(caller, &id).is_ok())
    }
}

struct Config(serde_json::Value);

impl Config {
    /// `payments` without `clients.provides`.
    fn local() -> Self {
        Self(serde_json::json!({}))
    }

    fn remote(v1: &Remote, v2: &Remote) -> Self {
        Self(serde_json::json!({ "payments": { "clients": { "provides": {
            "payment_api": v1.entry, "payment_api_v2": v2.entry
        } } } }))
    }
}

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        self.0.get(gear)
    }
}

/// The published routes of both contracts, called over HTTP.
struct Routes {
    v1: Arc<dyn PaymentApi>,
    v2: Arc<dyn PaymentApiV2>,
}

impl Routes {
    fn at(endpoint: &str) -> anyhow::Result<Self> {
        Ok(Self {
            v1: Arc::new(PaymentApiRestClient::new(ClientConfig::new(endpoint))?),
            v2: Arc::new(PaymentApiV2RestClient::new(ClientConfig::new(endpoint))?),
        })
    }
}

/// The gears of one process and what they share.
struct Host {
    payments: Arc<Payments>,
    peer: Arc<Peer>,
    config: Arc<Config>,
    hub: Arc<ClientHub>,
    cancel: CancellationToken,
}

impl Host {
    fn new(payments: Payments, config: Config) -> Self {
        Self {
            payments: Arc::new(payments),
            peer: Arc::new(Peer::default()),
            config: Arc::new(config),
            hub: Arc::new(ClientHub::new()),
            cancel: CancellationToken::new(),
        }
    }

    fn runtime(&self, gateway: Option<&Arc<Gateway>>) -> anyhow::Result<HostRuntime> {
        let mut builder = RegistryBuilder::default();
        builder.register_core_with_meta("payments", &[], Arc::clone(&self.payments) as _);
        builder.register_core_with_meta("peer", &[], Arc::clone(&self.peer) as _);
        if let Some(gateway) = gateway {
            builder.register_core_with_meta("gateway", &[], Arc::clone(gateway) as _);
            builder.register_rest_host_with_meta("gateway", Arc::clone(gateway) as _);
        }
        Ok(HostRuntime::new(
            builder.build_topo_sorted()?,
            Arc::clone(&self.config) as _,
            DbOptions::None,
            Arc::clone(&self.hub),
            self.cancel.clone(),
            Uuid::new_v4(),
            None,
        ))
    }

    /// Each contract's routes and own clients are one instance, and its peer
    /// calls the endpoint in `remotes`.
    async fn check_split(&self, routes: &Routes, remotes: [&Remote; 2]) -> anyhow::Result<()> {
        let (own, peer) = (&self.payments, &self.peer);
        check_split(&routes.v1, &own.v1, &peer.v1, remotes[0])
            .await
            .context("v1")?;
        check_split(&routes.v2, &own.v2, &peer.v2, remotes[1])
            .await
            .context("v2")?;
        self.check_built([1, 1])
    }

    fn check_built(&self, expected: [usize; 2]) -> anyhow::Result<()> {
        let built = self.payments.built();
        ensure!(built == expected, "the factories ran {built:?} times");
        Ok(())
    }
}

/// The routes and each of the gear's own clients see each other's payments.
async fn check_one_instance<C>(routes: &Arc<C>, own: &Clients<C>) -> anyhow::Result<Vec<Uuid>>
where
    C: ?Sized + Version + 'static,
{
    let [bound, eager] = own.both()?;
    let clients = [routes, bound, eager];
    let mut payments = Vec::new();
    for client in clients {
        payments.push(pay(client).await?);
    }
    for &payment in &payments {
        for (client, name) in clients.into_iter().zip(["routes", "bound", "eager"]) {
            ensure!(finds(client, payment).await?, "not in `{name}`");
        }
    }
    Ok(payments)
}

async fn check_split<C>(
    routes: &Arc<C>,
    own: &Clients<C>,
    peer: &Clients<C>,
    remote: &Remote,
) -> anyhow::Result<()>
where
    C: ?Sized + Version + 'static,
{
    for payment in check_one_instance(routes, own).await? {
        ensure!(!remote.has(payment), "a local call left the process");
        for client in peer.both()? {
            ensure!(!finds(client, payment).await?, "the peer is local");
        }
    }
    for client in peer.both()? {
        let payment = pay(client).await?;
        ensure!(remote.has(payment), "the peer stayed local");
        ensure!(!finds(routes, payment).await?, "the routes are remote");
    }
    Ok(())
}

/// A [`Host`] behind the in-process gateway.
struct Running {
    host: Host,
    gateway: Arc<Gateway>,
    task: JoinHandle<anyhow::Result<()>>,
}

impl Running {
    fn start(payments: Payments, config: Config) -> anyhow::Result<Self> {
        let host = Host::new(payments, config);
        let gateway = Arc::new(Gateway::default());
        let runtime = host.runtime(Some(&gateway))?;
        Ok(Self {
            host,
            gateway,
            task: tokio::spawn(runtime.run_gear_phases()),
        })
    }

    /// The published routes. Every client is wired by then.
    async fn routes(&mut self) -> anyhow::Result<(Routes, AbortOnDropHandle<()>)> {
        tokio::select! {
            ended = &mut self.task => { ended??; bail!("the runtime ended early") }
            done = tokio::time::timeout(WAIT, self.gateway.done.notified()) => done?,
        }
        let router = self.gateway.router.lock().take().context("no routes")?;
        let (endpoint, server) = serve(router).await?;
        Ok((Routes::at(&endpoint)?, server))
    }

    async fn stop(self) -> anyhow::Result<()> {
        self.host.cancel.cancel();
        tokio::time::timeout(WAIT, self.task).await??
    }
}

#[tokio::test]
async fn under_a_transport_the_routes_and_own_calls_share_one_instance() -> anyhow::Result<()> {
    // `PaymentApiV2` has no gRPC projection.
    let v2 = Remote::start(Transport::Rest).await?;
    for transport in [Transport::Rest, Transport::Grpc] {
        let v1 = Remote::start(transport).await?;
        let mut running = Running::start(Payments::default(), Config::remote(&v1, &v2))?;
        let (routes, _server) = running.routes().await?;
        running
            .host
            .check_split(&routes, [&v1, &v2])
            .await
            .with_context(|| format!("{transport:?}"))?;
        running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn without_a_transport_everyone_shares_the_instance() -> anyhow::Result<()> {
    let mut running = Running::start(Payments::default(), Config::local())?;
    let (routes, _server) = running.routes().await?;
    let (own, peer) = (&running.host.payments, &running.host.peer);
    check_one_instance(&routes.v1, &own.v1).await?;
    check_one_instance(&routes.v2, &own.v2).await?;
    check_one_instance(&routes.v1, &peer.v1).await?;
    check_one_instance(&routes.v2, &peer.v2).await?;
    running.host.check_built([1, 1])?;
    running.stop().await
}

#[tokio::test]
async fn a_failed_factory_of_an_exposed_contract_fails_startup() -> anyhow::Result<()> {
    let remote = Remote::start(Transport::Rest).await?;
    for (version, built) in [(1, [1, 0]), (2, [1, 1])] {
        let payments = Payments {
            fails: Some(version),
            ..Payments::default()
        };
        let running = Running::start(payments, Config::remote(&remote, &remote))?;
        let Err(err) = tokio::time::timeout(WAIT, running.task).await?? else {
            bail!("startup succeeded without v{version}");
        };
        let expected = format!("no store for v{version}");
        ensure!(format!("{err:#}").contains(&expected), "{err:#}");
        running.host.check_built(built)?;
        ensure!(running.gateway.router.lock().is_none(), "published");
    }
    Ok(())
}

/// The replacement rules of the binding DESIGN, "Replace a registration".
#[tokio::test]
async fn a_later_registration_does_not_reach_the_published_routes() -> anyhow::Result<()> {
    let new_local = || -> Arc<dyn PaymentApiV2> {
        let store = Arc::new(PaymentDomainService::new());
        Arc::new(PaymentApiV2LocalClient::new(
            store,
            Arc::new(PolicyStack::new()),
        ))
    };
    let remote = Remote::start(Transport::Rest).await?;
    let mut running = Running::start(Payments::default(), Config::remote(&remote, &remote))?;
    let (routes, _server) = running.routes().await?;
    let host = &running.host;
    let [bound, held] = host.payments.v2.both()?;
    let [peer_bound, _] = host.peer.v2.both()?;
    let first = pay(&routes.v2).await?;

    // The owner replaces both clients of its registration.
    let (mine, theirs) = (new_local(), new_local());
    let own_view = host.hub.for_gear("payments");
    own_view.register_with_local(Arc::clone(&theirs), Ok(Arc::clone(&mine)));
    let replaced = pay(bound).await?;
    ensure!(finds(&mine, replaced).await?, "the handle did not follow");
    ensure!(finds(&own_view.get::<dyn PaymentApiV2>()?, replaced).await?);
    let peers = pay(peer_bound).await?;
    ensure!(finds(&theirs, peers).await?, "the peer did not follow");
    // The routes and a client from an earlier `get()` keep the first instance.
    for kept in [&routes.v2, held] {
        ensure!(finds(kept, first).await?);
        ensure!(!finds(kept, replaced).await?);
    }

    // Wiring again builds a second instance for the clients only.
    let ctx = GearCtx::new(
        "payments",
        Uuid::nil(),
        Arc::clone(&host.config) as _,
        Arc::clone(&host.hub),
        CancellationToken::new(),
    );
    host.payments.wire_payment_api_v2(&ctx).await?;
    host.check_built([1, 2])?;
    let rewired = pay(bound).await?;
    ensure!(!finds(&mine, rewired).await?, "still the replacement");
    ensure!(
        !finds(&routes.v2, rewired).await?,
        "the routes were swapped"
    );
    ensure!(finds(&routes.v2, first).await?);

    // Another gear takes the contract over: `get()` follows it, a handle bound
    // to `payments` has no target.
    let other_view = host.hub.for_gear("peer");
    other_view.register(Arc::clone(&theirs));
    ensure!(finds(&own_view.get::<dyn PaymentApiV2>()?, peers).await?);
    let orphaned = bound.pay().await;
    ensure!(
        matches!(
            &orphaned,
            Err(CanonicalError::ServiceUnavailable { ctx, .. })
                if ctx.reason.as_deref() == Some("BINDING_PENDING")
        ),
        "{orphaned:?}"
    );
    ensure!(finds(&routes.v2, first).await?);
    running.stop().await
}

#[cfg(feature = "oop_module")]
#[tokio::test]
async fn the_out_of_process_host_shares_the_instance_too() -> anyhow::Result<()> {
    use toolkit::GearManager;
    use toolkit::directory::test_support::ManagerDirectoryClient;
    use toolkit::runtime::OopServeOptions;

    let remote = Remote::start(Transport::Rest).await?;
    let host = Host::new(Payments::default(), Config::remote(&remote, &remote));
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let endpoint = format!("http://{addr}");
    let options = OopServeOptions::new(
        "payments".to_owned(),
        Uuid::new_v4().to_string(),
        endpoint.clone(),
        addr,
        Arc::new(ManagerDirectoryClient::new(Arc::new(GearManager::new()))),
    )
    .with_listener(listener)
    .with_auth_disabled(true);
    let mut task = tokio::spawn(host.runtime(None)?.run_oop_serving(options));

    // Tenant routes answer 503 until the gears are up. A new client per
    // attempt, so its circuit breaker does not count them.
    let published = async {
        loop {
            let routes = Routes::at(&endpoint)?;
            if let Ok(false) = finds(&routes.v2, Uuid::nil()).await {
                return anyhow::Ok(routes);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let routes = tokio::select! {
        ended = &mut task => { ended??; bail!("the runtime ended early") }
        routes = tokio::time::timeout(WAIT, published) => routes??,
    };
    host.check_split(&routes, [&remote, &remote]).await?;

    host.cancel.cancel();
    tokio::time::timeout(WAIT, task).await??
}
