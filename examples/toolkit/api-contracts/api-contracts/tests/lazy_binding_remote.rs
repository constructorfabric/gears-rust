//! Lazy clients of providers in other processes, next to an eager one, in a
//! real `HostRuntime`.
//!
//! `far-rest`, `far-grpc` and `far-legacy` consume `PaymentApi` from three
//! providers that do not run here, each with an explicit endpoint in its own
//! `clients.consumes` entry. The first two bind in `init`, before consumer
//! wiring; the third calls `get()` in `post_init` as before. `far-rest` also
//! binds the contract in one scope, to a client for a fourth endpoint.
//!
//! - A bound client is `BINDING_PENDING` until wiring, then calls its own
//!   consumer's endpoint over its own transport.
//! - No consumer or scope ever reaches the endpoint of another one.
//!
//! A separate binary from `lazy_binding_cycle`: `inventory` collects every
//! `#[toolkit::consumes]` linked into one.
//!
//! Run: `cargo test -p cf-api-contracts --test lazy_binding_remote`

#![cfg(feature = "grpc-client")]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail, ensure};
use api_contracts_sdk::PaymentApiRestClient;
use api_contracts_sdk::contract::PaymentApi;
use api_contracts_sdk::models::{ChargeRequest, ChargeResponse, PaymentStatus};
use async_trait::async_trait;
use axum::{Json, Router, routing::post};
use cf_api_contracts::api::grpc::PaymentApiGrpcService;
use cf_api_contracts::domain::service::PaymentDomainService;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use toolkit::client_hub::ClientScope;
use toolkit::registry::RegistryBuilder;
use toolkit::runtime::HostRuntime;
use toolkit::{ClientHub, ConfigProvider, DbOptions, Gear, GearCtx};
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_security::SecurityContext;
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(15);

type Payments = Arc<dyn PaymentApi>;

#[toolkit::consumes(contract = api_contracts_sdk::PaymentApi, from = "far-rest-payments")]
struct FarRest {
    scoped_endpoint: String,
    bound: OnceLock<Payments>,
    scoped: OnceLock<Payments>,
}

#[toolkit::consumes(
    contract = api_contracts_sdk::PaymentApi,
    from = "far-grpc-payments",
    transport = grpc
)]
struct FarGrpc {
    bound: OnceLock<Payments>,
}

#[toolkit::consumes(contract = api_contracts_sdk::PaymentApi, from = "far-legacy-payments")]
struct FarLegacy {
    payments: OnceLock<Payments>,
}

fn keep(slot: &OnceLock<Payments>, client: Payments) -> anyhow::Result<()> {
    slot.set(client).map_err(|_| anyhow!("kept twice"))
}

async fn charge(client: &Payments) -> Result<ChargeResponse, CanonicalError> {
    client
        .charge(
            SecurityContext::anonymous(),
            ChargeRequest::new(100, "USD", "remote"),
        )
        .await
}

/// Bind before wiring: nothing to call yet, and `get()` finds nothing.
async fn bind_early(ctx: &GearCtx, slot: &OnceLock<Payments>) -> anyhow::Result<()> {
    let hub = ctx.client_hub();
    let bound = hub.bind::<dyn PaymentApi>()?;
    ensure!(
        hub.try_get::<dyn PaymentApi>().is_none(),
        "wired before init"
    );
    let early = charge(&bound).await;
    ensure!(
        matches!(
            &early,
            Err(CanonicalError::ServiceUnavailable { ctx, .. })
                if ctx.reason.as_deref() == Some("BINDING_PENDING")
        ),
        "{early:?}"
    );
    keep(slot, bound)
}

fn eu() -> ClientScope {
    ClientScope::new("eu")
}

#[async_trait]
impl Gear for FarRest {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let hub = ctx.client_hub();
        let client = PaymentApiRestClient::new(ClientConfig::new(self.scoped_endpoint.clone()))?;
        hub.register_scoped_remote_proxy::<dyn PaymentApi>(eu(), Arc::new(client))?;
        keep(&self.scoped, hub.bind_scoped::<dyn PaymentApi>(&eu())?)?;
        bind_early(ctx, &self.bound).await
    }

    async fn post_init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        // A later bind returns the same handle.
        let again = ctx.client_hub().bind::<dyn PaymentApi>()?;
        let bound = self.bound.get().context("not bound")?;
        ensure!(Arc::ptr_eq(&again, bound), "bind replaced the handle");
        Ok(())
    }
}

#[async_trait]
impl Gear for FarGrpc {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        bind_early(ctx, &self.bound).await
    }
}

#[async_trait]
impl Gear for FarLegacy {
    async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        Ok(())
    }

    async fn post_init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        keep(&self.payments, ctx.client_hub().get::<dyn PaymentApi>()?)
    }
}

/// A REST `PaymentApi` that answers with its own id and counts the calls.
struct RestStub {
    endpoint: String,
    id: Uuid,
    hits: Arc<AtomicUsize>,
    _task: AbortOnDropHandle<()>,
}

impl RestStub {
    async fn start() -> anyhow::Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}", listener.local_addr()?);
        let (id, hits) = (Uuid::new_v4(), Arc::new(AtomicUsize::new(0)));
        let counter = Arc::clone(&hits);
        let routes = Router::new().route(
            "/api-contracts/v1/payments/charge",
            post(move |Json(_): Json<ChargeRequest>| {
                counter.fetch_add(1, Ordering::SeqCst);
                async move { Json(ChargeResponse::new(id, PaymentStatus::Pending)) }
            }),
        );
        let task = tokio::spawn(async move {
            drop(axum::serve(listener, routes).await);
        });
        Ok(Self {
            endpoint,
            id,
            hits,
            _task: AbortOnDropHandle::new(task),
        })
    }
}

/// A tonic `PaymentApi` server over its own store.
async fn grpc_server(
    payments: Arc<PaymentDomainService>,
) -> anyhow::Result<(String, AbortOnDropHandle<()>)> {
    let service = PaymentApiGrpcService::new(payments).into_server();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let task = tokio::spawn(async move {
        let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
        let server = tonic::transport::Server::builder().add_service(service);
        drop(server.serve_with_incoming(incoming).await);
    });
    Ok((endpoint, AbortOnDropHandle::new(task)))
}

struct Config(serde_json::Value);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        self.0.get(gear)
    }
}

fn endpoint(dep: &str, endpoint: &str) -> serde_json::Value {
    serde_json::json!({ "clients": { "consumes": { dep: {
        "endpoint": endpoint, "require_tls": false
    } } } })
}

#[tokio::test]
async fn each_consumer_and_scope_calls_its_own_endpoint() -> anyhow::Result<()> {
    let [rest, scoped, legacy] = [
        RestStub::start().await?,
        RestStub::start().await?,
        RestStub::start().await?,
    ];
    let store = Arc::new(PaymentDomainService::new());
    let (grpc_endpoint, _grpc) = grpc_server(Arc::clone(&store)).await?;

    let far_rest = Arc::new(FarRest {
        scoped_endpoint: scoped.endpoint.clone(),
        bound: OnceLock::new(),
        scoped: OnceLock::new(),
    });
    let far_grpc = Arc::new(FarGrpc {
        bound: OnceLock::new(),
    });
    let far_legacy = Arc::new(FarLegacy {
        payments: OnceLock::new(),
    });
    let mut builder = RegistryBuilder::default();
    let gears: [(&'static str, Arc<dyn Gear>); 3] = [
        ("far-rest", Arc::clone(&far_rest) as _),
        ("far-grpc", Arc::clone(&far_grpc) as _),
        ("far-legacy", Arc::clone(&far_legacy) as _),
    ];
    for (name, gear) in gears {
        builder.register_core_with_meta(name, &[], gear);
    }
    let cancel = CancellationToken::new();
    let runtime = HostRuntime::new(
        builder.build_topo_sorted()?,
        Arc::new(Config(serde_json::json!({
            "far-rest": endpoint("far-rest-payments", &rest.endpoint),
            "far-grpc": endpoint("far-grpc-payments", &grpc_endpoint),
            "far-legacy": endpoint("far-legacy-payments", &legacy.endpoint),
        }))),
        DbOptions::None,
        Arc::new(ClientHub::new()),
        cancel.clone(),
        Uuid::new_v4(),
        None,
    );
    let mut run = tokio::spawn(runtime.run_gear_phases());
    // Any `post_init` comes after the wiring of every consumer.
    let settled = async {
        while far_legacy.payments.get().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        ended = &mut run => { ended??; bail!("the runtime ended early") }
        result = tokio::time::timeout(WAIT, settled) => result?,
    }

    let call = async |slot: &OnceLock<Payments>| -> anyhow::Result<Uuid> {
        let answer = charge(slot.get().context("no client")?).await;
        Ok(answer.map_err(|err| anyhow!("{err:?}"))?.payment_id)
    };
    ensure!(call(&far_rest.bound).await? == rest.id);
    ensure!(call(&far_rest.scoped).await? == scoped.id);
    ensure!(call(&far_legacy.payments).await? == legacy.id);
    let over_grpc = call(&far_grpc.bound).await?;
    ensure!(![rest.id, scoped.id, legacy.id].contains(&over_grpc));
    for stub in [&rest, &scoped, &legacy] {
        ensure!(stub.hits.load(Ordering::SeqCst) == 1);
    }

    cancel.cancel();
    tokio::time::timeout(WAIT, run).await???;
    Ok(())
}
