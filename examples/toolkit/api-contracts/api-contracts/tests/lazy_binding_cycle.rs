//! Two gears of one process that consume each other, bound in `init` with
//! `ClientHub::bind`, in a real `HostRuntime`.
//!
//! `pay-a` provides `PaymentApi` and consumes `PaymentApiV2` from `pay-b`;
//! `pay-b` does the reverse. `pay-a` also consumes its own contract, and
//! `pay-legacy` consumes it with `get()` as before.
//!
//! - Either gear may initialize first. Its call of the other one is
//!   `BINDING_PENDING` until then, or waits within `with_binding_deadline`.
//! - With REST configured for `pay-a`, the other gears call the endpoint and
//!   `pay-a` calls its own implementation.
//! - When `pay-a` does not register, or cannot build its own client, startup
//!   fails; nobody calls the endpoint instead.
//! - After shutdown the held clients are expired and hold no provider.
//!
//! Run: `cargo test -p cf-api-contracts --test lazy_binding_cycle`

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail, ensure};
use api_contracts_sdk::contract::PaymentApi;
use api_contracts_sdk::contract_v2::PaymentApiV2;
use api_contracts_sdk::models::{ChargeRequest, ChargeResponse, ChargeV2Request, PaymentStatus};
use async_trait::async_trait;
use axum::{Json, Router, routing::post};
use cf_api_contracts::domain::local_client::{PaymentApiV2LocalClient, PaymentLocalClient};
use cf_api_contracts::domain::service::PaymentDomainService;
use parking_lot::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use toolkit::binding::with_binding_deadline;
use toolkit::registry::{GearRegistry, RegistryBuilder};
use toolkit::runtime::HostRuntime;
use toolkit::{ClientHub, ConfigProvider, DbOptions, Gear, GearCtx};
use toolkit_canonical_errors::CanonicalError;
use toolkit_contract::policy::PolicyStack;
use toolkit_security::SecurityContext;
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(15);

/// How `pay-a` provides its contract.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Provide {
    Yes,
    /// `init` forgets to wire it.
    Not,
    /// The local factory fails. `pay-a` binds its own contract, or only
    /// declares that it consumes it.
    FailedLocal {
        own_bound: bool,
    },
}

/// A client kept from `init` on.
struct Kept<C: ?Sized>(OnceLock<Arc<C>>);

impl<C: ?Sized> Kept<C> {
    const fn new() -> Self {
        Self(OnceLock::new())
    }

    fn keep(&self, client: Arc<C>) -> anyhow::Result<()> {
        self.0.set(client).map_err(|_| anyhow!("kept twice"))
    }

    fn client(&self) -> anyhow::Result<&Arc<C>> {
        self.0.get().context("no client kept")
    }
}

type Call = JoinHandle<Result<ChargeResponse, CanonicalError>>;

#[toolkit::provides(
    contract = api_contracts_sdk::PaymentApi,
    local = self.build_local,
    transports = [local, rest],
)]
#[toolkit::consumes(contract = api_contracts_sdk::PaymentApiV2, from = "pay-b")]
#[toolkit::consumes(contract = api_contracts_sdk::PaymentApi, from = "pay-a")]
struct PayA {
    provide: Provide,
    payments: Arc<PaymentDomainService>,
    peer: Kept<dyn PaymentApiV2>,
    own: Kept<dyn PaymentApi>,
    ready: AtomicUsize,
}

impl PayA {
    fn build_local(
        &self,
        _ctx: &GearCtx,
        policies: Arc<PolicyStack>,
    ) -> anyhow::Result<Arc<dyn PaymentApi>> {
        let fails = matches!(self.provide, Provide::FailedLocal { .. });
        ensure!(!fails, "no payment service");
        let payments = Arc::clone(&self.payments);
        Ok(Arc::new(PaymentLocalClient::new(payments, policies)))
    }
}

#[async_trait]
impl Gear for PayA {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        self.peer.keep(ctx.client_hub().bind()?)?;
        if self.provide != (Provide::FailedLocal { own_bound: false }) {
            self.own.keep(ctx.client_hub().bind()?)?;
        }
        if self.provide != Provide::Not {
            self.wire_payment_api(ctx).await?;
        }
        Ok(())
    }

    async fn post_init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        self.ready.store(1, Ordering::SeqCst);
        Ok(())
    }
}

mod pay_b {
    use super::*;

    #[toolkit::provides(
        contract = api_contracts_sdk::PaymentApiV2,
        local = Self::build_local,
    )]
    #[toolkit::consumes(contract = api_contracts_sdk::PaymentApi, from = "pay-a")]
    pub struct PayB {
        pub peer: Kept<dyn PaymentApi>,
        /// The answer of a call made in `init` without a deadline.
        pub early: OnceLock<Result<ChargeResponse, CanonicalError>>,
        /// A call started in `init` with one.
        pub waiting: Mutex<Option<Call>>,
    }

    impl PayB {
        #[expect(
            clippy::unnecessary_wraps,
            reason = "`#[toolkit::provides]` applies `?` to the local factory"
        )]
        fn build_local(
            _ctx: &GearCtx,
            policies: Arc<PolicyStack>,
        ) -> anyhow::Result<Arc<dyn PaymentApiV2>> {
            let payments = Arc::new(PaymentDomainService::new());
            Ok(Arc::new(PaymentApiV2LocalClient::new(payments, policies)))
        }
    }

    #[async_trait]
    impl Gear for PayB {
        async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
            let peer = ctx.client_hub().bind::<dyn PaymentApi>()?;
            self.early
                .set(charge(&peer).await)
                .map_err(|_| anyhow!("init ran twice"))?;
            let client = Arc::clone(&peer);
            *self.waiting.lock() = Some(tokio::spawn(async move {
                let deadline = tokio::time::Instant::now() + WAIT;
                with_binding_deadline(deadline, CancellationToken::new(), charge(&client)).await
            }));
            self.peer.keep(peer)?;
            self.wire_payment_api_v2(ctx).await
        }
    }
}
use pay_b::PayB;

mod pay_legacy {
    use super::*;

    /// Unchanged consumer code: ordered after `pay-a` and eager.
    #[toolkit::consumes(contract = api_contracts_sdk::PaymentApi, from = "pay-a")]
    pub struct PayLegacy {
        pub payments: Kept<dyn PaymentApi>,
    }

    #[async_trait]
    impl Gear for PayLegacy {
        async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
            let hub = ctx.client_hub();
            let client = hub.get::<dyn PaymentApi>()?;
            let local = hub
                .try_get_local::<dyn PaymentApi>()
                .context("no in-process client")?;
            ensure!(Arc::ptr_eq(&client, &local), "get() is not eager");
            self.payments.keep(client)
        }
    }
}
use pay_legacy::PayLegacy;

fn sec() -> SecurityContext {
    SecurityContext::anonymous()
}

async fn charge(client: &Arc<dyn PaymentApi>) -> Result<ChargeResponse, CanonicalError> {
    client
        .charge(sec(), ChargeRequest::new(100, "USD", "cycle"))
        .await
}

async fn charge_v2(client: &Arc<dyn PaymentApiV2>) -> Result<(), CanonicalError> {
    client
        .charge(sec(), ChargeV2Request::new(100, "EUR", "cycle"))
        .await
        .map(drop)
}

fn ok<T>(result: Result<T, CanonicalError>) -> anyhow::Result<T> {
    result.map_err(|err| anyhow!("{err:?}"))
}

fn is_unavailable<T>(result: &Result<T, CanonicalError>, reason: &str) -> bool {
    matches!(
        result,
        Err(CanonicalError::ServiceUnavailable { ctx, .. })
            if ctx.reason.as_deref() == Some(reason)
    )
}

struct Gears {
    a: Arc<PayA>,
    b: Arc<PayB>,
    legacy: Arc<PayLegacy>,
}

impl Gears {
    fn new(provide: Provide) -> Self {
        Self {
            a: Arc::new(PayA {
                provide,
                payments: Arc::new(PaymentDomainService::new()),
                peer: Kept::new(),
                own: Kept::new(),
                ready: AtomicUsize::new(0),
            }),
            b: Arc::new(PayB {
                peer: Kept::new(),
                early: OnceLock::new(),
                waiting: Mutex::new(None),
            }),
            legacy: Arc::new(PayLegacy {
                payments: Kept::new(),
            }),
        }
    }

    /// `a_first` only fixes the order: neither gear needs it.
    fn registry(&self, a_first: bool, legacy: bool) -> anyhow::Result<GearRegistry> {
        let (a_deps, b_deps): (&'static [&'static str], &'static [&'static str]) = if a_first {
            (&[], &["pay-a"])
        } else {
            (&["pay-b"], &[])
        };
        let mut builder = RegistryBuilder::default();
        builder.register_core_with_meta("pay-a", a_deps, Arc::clone(&self.a) as Arc<dyn Gear>);
        builder.register_core_with_meta("pay-b", b_deps, Arc::clone(&self.b) as Arc<dyn Gear>);
        if legacy {
            let gear = Arc::clone(&self.legacy) as Arc<dyn Gear>;
            builder.register_core_with_meta("pay-legacy", &["pay-a"], gear);
        }
        Ok(builder.build_topo_sorted()?)
    }
}

/// A REST `PaymentApi` that answers with its own id and counts the calls.
struct Stub {
    endpoint: String,
    id: Uuid,
    hits: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Stub {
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
            task,
        })
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Config that wires `pay-a`'s `PaymentApi` over REST, if a stub is given.
struct Config(serde_json::Value);

impl Config {
    fn new(rest: Option<&Stub>) -> Self {
        let provides = rest.map_or_else(
            || serde_json::json!({}),
            |stub| {
                serde_json::json!({ "payment_api": {
                    "transport": "rest", "endpoint": stub.endpoint, "require_tls": false
                } })
            },
        );
        Self(serde_json::json!({ "pay-a": { "clients": { "provides": provides } } }))
    }
}

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        self.0.get(gear)
    }
}

struct Running {
    cancel: CancellationToken,
    hub: Arc<ClientHub>,
    task: JoinHandle<anyhow::Result<()>>,
}

fn run(registry: GearRegistry, config: Config) -> Running {
    let cancel = CancellationToken::new();
    let hub = Arc::new(ClientHub::new());
    let runtime = HostRuntime::new(
        registry,
        Arc::new(config),
        DbOptions::None,
        Arc::clone(&hub),
        cancel.clone(),
        Uuid::new_v4(),
        None,
    );
    let task = tokio::spawn(runtime.run_gear_phases());
    Running { cancel, hub, task }
}

impl Running {
    /// Wait for `pay-a`'s `post_init`, or the startup error.
    async fn started(&mut self, a: &PayA) -> anyhow::Result<()> {
        let ready = async {
            while a.ready.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            ended = &mut self.task => { ended??; bail!("the runtime ended early") }
            result = tokio::time::timeout(WAIT, ready) => Ok(result?),
        }
    }

    async fn stop(self) -> anyhow::Result<()> {
        self.cancel.cancel();
        tokio::time::timeout(WAIT, self.task).await??
    }
}

/// The startup error, in full.
async fn startup_error(registry: GearRegistry, config: Config) -> anyhow::Result<String> {
    let running = run(registry, config);
    match tokio::time::timeout(WAIT, running.task).await?? {
        Ok(()) => bail!("startup succeeded"),
        Err(err) => Ok(format!("{err:#}")),
    }
}

#[tokio::test]
async fn gears_bind_each_other_in_either_init_order() -> anyhow::Result<()> {
    for a_first in [true, false] {
        let gears = Gears::new(Provide::Yes);
        let mut running = run(gears.registry(a_first, true)?, Config::new(None));
        running.started(&gears.a).await?;

        // `pay-b` called `pay-a` in its `init`.
        let early = gears.b.early.get().context("no early call")?;
        if a_first {
            ensure!(early.is_ok(), "{early:?}");
        } else {
            ensure!(is_unavailable(early, "BINDING_PENDING"), "{early:?}");
        }
        let waiting = gears.b.waiting.lock().take().context("no waiting call")?;
        ok(waiting.await?)?;

        // New and legacy clients side by side, in both directions.
        ok(charge(gears.b.peer.client()?).await)?;
        ok(charge_v2(gears.a.peer.client()?).await)?;
        ok(charge(gears.a.own.client()?).await)?;
        ok(charge(gears.legacy.payments.client()?).await)?;

        running.stop().await?;
        let after = charge(gears.b.peer.client()?).await;
        ensure!(is_unavailable(&after, "BINDING_EXPIRED"), "{after:?}");
        let after = charge_v2(gears.a.peer.client()?).await;
        ensure!(is_unavailable(&after, "BINDING_EXPIRED"), "{after:?}");
    }
    Ok(())
}

/// The gears still hold their bound clients here, and each other's through
/// them. An eager client would keep the provider.
#[tokio::test]
async fn bound_clients_hold_no_provider_after_shutdown() -> anyhow::Result<()> {
    let gears = Gears::new(Provide::Yes);
    let mut running = run(gears.registry(true, false)?, Config::new(None));
    running.started(&gears.a).await?;
    ok(charge(gears.b.peer.client()?).await)?;
    ok(charge(gears.a.own.client()?).await)?;
    let waiting = gears.b.waiting.lock().take().context("no waiting call")?;
    ok(waiting.await?)?;
    ensure!(Arc::strong_count(&gears.a.payments) > 1, "not registered");

    let hub = Arc::downgrade(&running.hub);
    running.stop().await?;
    ensure!(hub.strong_count() == 0, "something holds the hub");
    ensure!(
        Arc::strong_count(&gears.a.payments) == 1,
        "a bound client holds the provider"
    );
    Ok(())
}

#[tokio::test]
async fn under_rest_the_provider_calls_itself_and_its_peers_the_endpoint() -> anyhow::Result<()> {
    for a_first in [true, false] {
        let stub = Stub::start().await?;
        let gears = Gears::new(Provide::Yes);
        let mut running = run(gears.registry(a_first, true)?, Config::new(Some(&stub)));
        running.started(&gears.a).await?;
        let waiting = gears.b.waiting.lock().take().context("no waiting call")?;
        ensure!(ok(waiting.await?)?.payment_id == stub.id);

        let before = stub.hits();
        let own = ok(charge(gears.a.own.client()?).await)?;
        ensure!(own.payment_id != stub.id, "pay-a called the endpoint");
        ensure!(stub.hits() == before, "pay-a called the endpoint");
        let peer = ok(charge(gears.b.peer.client()?).await)?;
        let legacy = ok(charge(gears.legacy.payments.client()?).await)?;
        ensure!([peer.payment_id, legacy.payment_id] == [stub.id; 2]);
        ensure!(stub.hits() == before + 2);
        running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_missing_or_failed_provider_fails_startup_without_a_remote_call() -> anyhow::Result<()> {
    let stub = Stub::start().await?;

    // `pay-a` registered nothing: the waiting call of `pay-b` ends with the
    // runtime instead of reaching the configured endpoint.
    let gears = Gears::new(Provide::Not);
    let registry = gears.registry(false, false)?;
    let err = startup_error(registry, Config::new(Some(&stub))).await?;
    ensure!(
        err.contains("in-process gear 'pay-a', which has not registered it"),
        "{err}"
    );
    let waiting = gears.b.waiting.lock().take().context("no waiting call")?;
    let waited = waiting.await?;
    ensure!(is_unavailable(&waited, "BINDING_EXPIRED"), "{waited:?}");
    ensure!(stub.hits() == 0, "the endpoint was called instead");

    // `pay-a` registered the REST client but has no client for itself. It must
    // not get a proxy to its own endpoint.
    for (own_bound, expected) in [
        (true, "gear 'pay-a' binds its own `PaymentApi`"),
        (false, "gear 'pay-a' consumes its own"),
    ] {
        let gears = Gears::new(Provide::FailedLocal { own_bound });
        let registry = gears.registry(false, false)?;
        let err = startup_error(registry, Config::new(Some(&stub))).await?;
        ensure!(err.contains(expected), "{err}");
    }
    Ok(())
}
