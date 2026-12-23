//! A lazy client of a provider that the directory finds late, in a real
//! `HostRuntime`: the generated resolving client over the real
//! `DirectoryEndpointResolver` and `GearManager`.
//!
//! `far-late` binds `PaymentApi` in `init` and configures a short client
//! `timeout`. Within `with_binding_deadline`:
//!
//! - the wait for the provider to register may outlast that `timeout`;
//! - the call that follows still gets only that `timeout`, and is sent once;
//! - shutdown ends the wait.
//!
//! A separate binary from the other lazy binding tests: `inventory` collects
//! every `#[toolkit::consumes]` linked into one.
//!
//! Run: `cargo test -p cf-api-contracts --test lazy_binding_discovery`

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail, ensure};
use api_contracts_sdk::contract::PaymentApi;
use api_contracts_sdk::models::{ChargeRequest, ChargeResponse, ListPaymentsFilter, PaymentStatus};
use async_trait::async_trait;
use axum::{Json, Router, routing::post};
use futures_util::StreamExt as _;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use toolkit::binding::with_binding_deadline;
use toolkit::directory::test_support::ManagerDirectoryClient;
use toolkit::registry::RegistryBuilder;
use toolkit::runtime::HostRuntime;
use toolkit::{
    ClientHub, ConfigProvider, DbOptions, DirectoryClient, Endpoint, Gear, GearCtx, GearInstance,
    GearManager,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;
use uuid::Uuid;

const PROVIDER: &str = "far-late-payments";
const CLIENT_TIMEOUT: Duration = Duration::from_millis(300);
const REGISTERED_AFTER: Duration = Duration::from_secs(1);
/// Far beyond the rest, so an answer that needs it is a failure.
const DEADLINE: Duration = Duration::from_secs(15);

type Payments = Arc<dyn PaymentApi>;

#[toolkit::consumes(contract = api_contracts_sdk::PaymentApi, from = "far-late-payments")]
struct FarLate {
    payments: OnceLock<Payments>,
    wired: AtomicBool,
}

#[async_trait]
impl Gear for FarLate {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let bound = ctx.client_hub().bind::<dyn PaymentApi>()?;
        self.payments.set(bound).map_err(|_| anyhow!("init twice"))
    }

    async fn post_init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        self.wired.store(true, Ordering::SeqCst);
        Ok(())
    }
}

struct Config(serde_json::Value);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        self.0.get(gear)
    }
}

/// A REST `PaymentApi` that never answers while `stalled`.
struct Provider {
    addr: SocketAddr,
    calls: Arc<AtomicUsize>,
    stalled: Arc<AtomicBool>,
    _task: AbortOnDropHandle<()>,
}

impl Provider {
    async fn start() -> anyhow::Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let calls = Arc::new(AtomicUsize::new(0));
        let stalled = Arc::new(AtomicBool::new(false));
        let (counter, stall) = (Arc::clone(&calls), Arc::clone(&stalled));
        let routes = Router::new().route(
            "/api-contracts/v1/payments/charge",
            post(move |Json(_): Json<ChargeRequest>| {
                counter.fetch_add(1, Ordering::SeqCst);
                let stall = stall.load(Ordering::SeqCst);
                async move {
                    if stall {
                        std::future::pending::<()>().await;
                    }
                    Json(ChargeResponse::new(Uuid::new_v4(), PaymentStatus::Pending))
                }
            }),
        );
        let task = tokio::spawn(async move {
            drop(axum::serve(listener, routes).await);
        });
        Ok(Self {
            addr,
            calls,
            stalled,
            _task: AbortOnDropHandle::new(task),
        })
    }

    fn register(&self, directory: &GearManager) -> anyhow::Result<()> {
        let id = Uuid::new_v4();
        let endpoint = Endpoint::http(&self.addr.ip().to_string(), self.addr.port());
        let instance = GearInstance::new(PROVIDER, id).with_rest_endpoint(endpoint);
        directory.register_instance(Arc::new(instance))?;
        ensure!(directory.heartbeat(PROVIDER, id, None), "not registered");
        Ok(())
    }
}

async fn charge(client: &Payments) -> Result<ChargeResponse, CanonicalError> {
    let request = ChargeRequest::new(100, "USD", "late");
    client.charge(SecurityContext::anonymous(), request).await
}

async fn charge_within_deadline(client: &Payments) -> Result<ChargeResponse, CanonicalError> {
    let deadline = Instant::now() + DEADLINE;
    with_binding_deadline(deadline, CancellationToken::new(), charge(client)).await
}

/// A running host of the gear `far-late`.
struct Host {
    directory: Arc<GearManager>,
    hub: Arc<ClientHub>,
    /// What the gear bound in `init`.
    payments: Payments,
    cancel: CancellationToken,
    run: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Host {
    async fn start() -> anyhow::Result<Self> {
        let directory = Arc::new(GearManager::new());
        let hub = Arc::new(ClientHub::new());
        let client = ManagerDirectoryClient::new(Arc::clone(&directory));
        hub.register::<dyn DirectoryClient>(Arc::new(client));

        let gear = Arc::new(FarLate {
            payments: OnceLock::new(),
            wired: AtomicBool::new(false),
        });
        let mut builder = RegistryBuilder::default();
        builder.register_core_with_meta("far-late", &[], Arc::clone(&gear) as Arc<dyn Gear>);
        let timeout = format!("{}ms", CLIENT_TIMEOUT.as_millis());
        let config = serde_json::json!({ "far-late": { "clients": { "consumes": { PROVIDER: {
            "timeout": timeout, "require_tls": false
        } } } } });
        let cancel = CancellationToken::new();
        let runtime = HostRuntime::new(
            builder.build_topo_sorted()?,
            Arc::new(Config(config)),
            DbOptions::None,
            Arc::clone(&hub),
            cancel.clone(),
            Uuid::new_v4(),
            None,
        );
        let mut run = tokio::spawn(runtime.run_gear_phases());
        let wired = async {
            while !gear.wired.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            ended = &mut run => { ended??; bail!("the runtime ended early") }
            result = tokio::time::timeout(DEADLINE, wired) => result?,
        }
        let payments = Arc::clone(gear.payments.get().context("not bound")?);
        Ok(Self {
            directory,
            hub,
            payments,
            cancel,
            run,
        })
    }

    async fn stop(self) -> anyhow::Result<()> {
        self.cancel.cancel();
        tokio::time::timeout(DEADLINE, self.run).await??
    }
}

/// Shutdown ends the wait for a provider that never comes. Neither a client
/// from `get()` nor a stream with an immediate open starts one.
#[tokio::test]
async fn shutdown_ends_the_wait_and_only_an_async_bound_call_waits() -> anyhow::Result<()> {
    let host = Host::start().await?;
    let eager = host.hub.for_gear("far-late").get::<dyn PaymentApi>()?;
    let unavailable = |err: &CanonicalError| match err {
        CanonicalError::ServiceUnavailable { ctx, .. } => Ok(ctx.reason.clone()),
        _ => Err(anyhow!("{err:?}")),
    };

    let deadline = Instant::now() + DEADLINE;
    let started = Instant::now();
    let absent = charge_within_deadline(&eager).await;
    unavailable(&absent.err().context("no provider")?)?;
    for client in [&eager, &host.payments] {
        let first = with_binding_deadline(deadline, CancellationToken::new(), async {
            let filter = ListPaymentsFilter::new(None, None);
            let mut payments = client.list_payments(SecurityContext::anonymous(), filter);
            payments.next().await.transpose()
        });
        unavailable(&first.await.err().context("no provider")?)?;
    }
    ensure!(started.elapsed() < DEADLINE / 2, "{:?}", started.elapsed());

    let payments = Arc::clone(&host.payments);
    let waiting = tokio::spawn(async move { charge_within_deadline(&payments).await });
    tokio::time::sleep(CLIENT_TIMEOUT * 2).await;
    ensure!(!waiting.is_finished(), "does not wait");
    let started = Instant::now();
    host.stop().await?;
    let ended = waiting.await?.err().context("no provider")?;
    ensure!(started.elapsed() < DEADLINE / 2, "{:?}", started.elapsed());
    let reason = unavailable(&ended)?;
    ensure!(reason.as_deref() == Some("BINDING_EXPIRED"), "{ended:?}");
    Ok(())
}

#[tokio::test]
async fn a_late_provider_is_awaited_but_each_call_keeps_the_client_timeout() -> anyhow::Result<()> {
    let host = Host::start().await?;
    let payments = &host.payments;

    // Outside a deadline an absent provider is reported, not awaited.
    let absent = tokio::time::timeout(REGISTERED_AFTER, charge(payments)).await?;
    ensure!(
        matches!(absent, Err(CanonicalError::ServiceUnavailable { .. })),
        "{absent:?}"
    );

    // Registers after more than one client timeout.
    let provider = Provider::start().await?;
    let started = Instant::now();
    let (answer, registered) = tokio::join!(charge_within_deadline(payments), async {
        tokio::time::sleep(REGISTERED_AFTER).await;
        provider.register(&host.directory)
    });
    registered?;
    answer.map_err(|err| anyhow!("after {:?}: {err:?}", started.elapsed()))?;
    ensure!(started.elapsed() >= REGISTERED_AFTER);
    ensure!(provider.calls.load(Ordering::SeqCst) == 1);

    // The deadline does not extend the call itself, and nothing is repeated.
    provider.stalled.store(true, Ordering::SeqCst);
    let started = Instant::now();
    let stalled = charge_within_deadline(payments).await;
    let elapsed = started.elapsed();
    ensure!(
        matches!(stalled, Err(CanonicalError::DeadlineExceeded { .. })),
        "{stalled:?}"
    );
    ensure!(
        (CLIENT_TIMEOUT..DEADLINE / 2).contains(&elapsed),
        "{elapsed:?}"
    );
    ensure!(provider.calls.load(Ordering::SeqCst) == 2);

    host.stop().await
}
