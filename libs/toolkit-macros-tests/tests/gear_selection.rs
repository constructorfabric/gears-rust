//! `gears.<name>.enabled` through the production entry point (`toolkit::runtime::run`) over
//! gears linked by the real macros: `off` publishes, consumes a remote contract and is
//! needed by another gear; none of that happens when the configuration disables it.
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![allow(
    clippy::unnecessary_wraps,
    reason = "the publisher adapter's signature is fixed by `gts_publication(...)`"
)]

#[path = "common/fake_publisher.rs"]
mod fake_publisher;

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use fake_publisher::{Config, LocalRegistry, until};
use parking_lot::Mutex;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use toolkit::contract_support::runtime::tls::{BetweenProcesses, ClientTlsContext};
use toolkit::runtime::{ClientRegistration, RunOptions, ShutdownOptions, run};
use toolkit::{ClientHub, DbOptions, DependencyChecker, Gear, GearCtx, GearRegistry};

toolkit_gts::declare_gts_inventory!();

const OFF_DOCUMENT: &str = "gts.cf.test.publication.widget.v1~cf.test.publication.off.v1";

toolkit_gts::local::gts_instance_raw!({
    "id": "gts.cf.test.publication.widget.v1~cf.test.publication.off.v1",
    "vendor": "off",
});

/// What the gears of one host report: `run` owns the hub.
#[derive(Default)]
struct Observed {
    initialized: Mutex<Vec<String>>,
    hub: OnceLock<Arc<ClientHub>>,
}

impl Observed {
    fn initialized(&self) -> Vec<String> {
        self.initialized.lock().clone()
    }

    /// Nothing gates readiness any more: preparation is over and no dependency is awaited.
    fn ready(&self) -> bool {
        self.hub.get().is_some_and(|hub| {
            hub.get::<DependencyChecker>()
                .is_ok_and(|checker| checker.unresolved_deps().is_empty())
        })
    }
}

fn observe(ctx: &GearCtx) -> anyhow::Result<()> {
    let observed = ctx.client_hub().get::<Observed>()?;
    observed.initialized.lock().push(ctx.gear_name().to_owned());
    Ok(())
}

/// Provides the registry `off` publishes to.
#[toolkit::gear(name = "fake-registry", capabilities = [system])]
#[derive(Default)]
pub struct FakeRegistryGear;

impl toolkit::contracts::SystemCapability for FakeRegistryGear {}

#[async_trait::async_trait]
impl Gear for FakeRegistryGear {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let hub = ctx.client_hub();
        hub.register::<fake_publisher::Registry>(hub.get::<LocalRegistry>()?);
        drop(hub.get::<Observed>()?.hub.set(Arc::clone(&hub)));
        observe(ctx)
    }
}

/// A contract of a gear no process here provides.
pub trait Elsewhere: Send + Sync {}

pub struct ElsewhereRestResolvingClient;

impl ElsewhereRestResolvingClient {
    #[must_use]
    pub fn new(
        _resolver: Arc<dyn toolkit::discovery::EndpointResolver>,
        _provider: &'static str,
        _tuning: toolkit::contract_support::wiring::ClientTuning,
    ) -> Self {
        Self
    }
}

impl Elsewhere for ElsewhereRestResolvingClient {}

#[toolkit::consumes(contract = Elsewhere, from = "elsewhere")]
#[toolkit::gear(
    name = "off",
    deps = [fake_registry],
    gts_publication(crates = [crate], publisher = fake_publisher),
)]
#[derive(Default)]
pub struct Off;

#[async_trait::async_trait]
impl Gear for Off {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        observe(ctx)
    }
}

#[toolkit::gear(name = "needs-off", deps = [off])]
#[derive(Default)]
pub struct NeedsOff;

#[async_trait::async_trait]
impl Gear for NeedsOff {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        observe(ctx)
    }
}

struct Host {
    observed: Arc<Observed>,
    registry: Arc<LocalRegistry>,
    cancel: CancellationToken,
    options: RunOptions,
}

fn host(gears: serde_json::Value) -> Host {
    let observed = Arc::new(Observed::default());
    let registry = Arc::new(LocalRegistry::default());
    let cancel = CancellationToken::new();
    let options = RunOptions::new(
        Arc::new(Config(gears)),
        DbOptions::None,
        ShutdownOptions::Token(cancel.clone()),
        uuid::Uuid::new_v4(),
    )
    .with_clients(vec![
        ClientRegistration::new(Arc::clone(&observed)),
        ClientRegistration::new(Arc::clone(&registry)),
    ]);
    Host {
        observed,
        registry,
        cancel,
        options,
    }
}

#[tokio::test]
async fn a_disabled_gear_is_neither_started_nor_published_nor_waited_for() {
    let host = host(json!({ "off": { "enabled": false }, "needs-off": { "enabled": false } }));
    let running = tokio::spawn(run(host.options));
    until("readiness", || host.observed.ready()).await;
    let hub = host.observed.hub.get().unwrap();
    assert!(hub.try_get::<dyn Elsewhere>().is_none());
    host.cancel.cancel();
    running.await.unwrap().unwrap();

    assert_eq!(host.observed.initialized(), ["fake-registry"]);
    assert!(host.registry.admitted.lock().is_empty());
}

/// The control: the same binary, enabled by default. The contract `off` consumes has no
/// provider, so its client gates readiness here.
#[tokio::test]
async fn without_configuration_every_linked_gear_runs() {
    let host = host(json!({}));
    let running = tokio::spawn(run(host.options));
    until("the last gear and the consumed contract", || {
        host.observed.initialized().len() == 3
            && host.observed.hub.get().is_some_and(|hub| {
                hub.get::<DependencyChecker>()
                    .is_ok_and(|checker| checker.unresolved_deps() == ["elsewhere"])
            })
    })
    .await;
    host.cancel.cancel();
    running.await.unwrap().unwrap();

    assert_eq!(
        host.observed.initialized(),
        ["fake-registry", "off", "needs-off"]
    );
    let published: Vec<_> = host
        .registry
        .admitted
        .lock()
        .iter()
        .flat_map(|(_, documents)| documents.iter().map(|(id, _)| id.id().to_owned()))
        .collect();
    assert_eq!(published, [OFF_DOCUMENT]);
}

#[tokio::test]
async fn an_enabled_gear_needing_the_disabled_one_fails_startup_naming_both() {
    let host = host(json!({ "off": { "enabled": false } }));

    let error = run(host.options).await.unwrap_err();

    let message = format!("{error:#}");
    assert!(
        message.contains("gear 'needs-off' requires gear 'off', which is disabled"),
        "{message}"
    );
    assert!(host.observed.initialized().is_empty());
    // Tools reading the whole composition are not affected by the configuration.
    assert_eq!(GearRegistry::discover_and_build().unwrap().gears().len(), 3);
}

/// The start-up TLS check of `gears.<gear>.clients` (ADR-0013) follows the selection: it
/// refuses a gear that would run, before any gear is called, and does not read the section
/// of a disabled one.
#[tokio::test]
async fn the_client_tls_check_covers_the_enabled_gears_only() {
    let native = || {
        let mode = BetweenProcesses::Native;
        ClientTlsContext::new(mode, BTreeMap::new(), None).unwrap()
    };
    for (client, reason) in [
        (json!({ "tls": { "bundle": "missing" } }), "`missing`"),
        (json!({ "require_tls": false }), "`require_tls: false`"),
    ] {
        let gears = |enabled: bool| {
            json!({
                "off": {
                    "enabled": enabled,
                    "clients": { "consumes": { "elsewhere": client.clone() } },
                },
                "needs-off": { "enabled": enabled },
            })
        };

        let refused = host(gears(true));
        // A host that is not refused runs until it is cancelled.
        let refusal = run(refused.options.with_client_tls(Some(native())));
        let error = tokio::time::timeout(Duration::from_secs(5), refusal)
            .await
            .expect("start-up refuses the client")
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("gears.off.clients.consumes.elsewhere") && message.contains(reason),
            "{message}"
        );
        assert!(refused.observed.initialized().is_empty());

        let host = host(gears(false));
        let running = tokio::spawn(run(host.options.with_client_tls(Some(native()))));
        until("readiness", || host.observed.ready()).await;
        host.cancel.cancel();
        running.await.unwrap().unwrap();
        assert_eq!(host.observed.initialized(), ["fake-registry"]);
    }
}
