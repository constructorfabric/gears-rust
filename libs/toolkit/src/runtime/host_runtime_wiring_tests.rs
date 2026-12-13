//! Per-gear consumer wiring (contract-binding ADR-0004, amendment of
//! 2026-12-13): a gear's registrations are wired right before its `init`, an
//! SDK-level registration right after its provider's `init` or, with the
//! provider absent, once a directory client is guaranteed. Readiness stays
//! process-wide, the union of every batch's targets.
//!
//! The gears and the wire fn write to one [`Journal`], so the order of wiring
//! and `init` is observable.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{DbOptions, HostRuntime};
use crate::client_hub::ClientHub;
use crate::config::ConfigProvider;
use crate::context::GearCtx;
use crate::contracts::{Gear, SystemCapability};
use crate::discovery::{ConsumerRegistration, WireInput, WireOutcome};
use crate::registry::{GearRegistry, RegistryBuilder};
use crate::runtime::{DependencyChecker, PREPARATION_GATE};

/// What happened, in order: `init:<gear>`, `post_init:<gear>`,
/// `saw:<gear>:<local|remote|none>` (the client a consumer found in `init`),
/// and `wire:<owner>:<local|remote>` (`sdk` for a process-wide wiring).
/// Registered in the process hub, where the wire fn finds it.
#[derive(Default)]
pub(super) struct Journal {
    entries: Mutex<Vec<String>>,
    /// Config paths the wire fn received.
    config_paths: Mutex<Vec<Option<String>>>,
}

impl Journal {
    fn push(&self, entry: impl Into<String>) {
        self.entries.lock().push(entry.into());
    }

    pub(super) fn entries(&self) -> Vec<String> {
        self.entries.lock().clone()
    }

    pub(super) fn has(&self, entry: &str) -> bool {
        self.entries.lock().iter().any(|e| e == entry)
    }

    /// Index of `entry`; panics with the journal when it is missing.
    pub(super) fn index(&self, entry: &str) -> usize {
        let entries = self.entries();
        entries
            .iter()
            .position(|e| e == entry)
            .unwrap_or_else(|| panic!("`{entry}` missing from {entries:?}"))
    }

    /// `first` happened before `second`.
    pub(super) fn assert_before(&self, first: &str, second: &str) {
        assert!(
            self.index(first) < self.index(second),
            "`{first}` must come before `{second}`: {:?}",
            self.entries()
        );
    }
}

/// The contract consumed in these tests.
pub(super) trait Widget: Send + Sync {
    fn kind(&self) -> &'static str;
}

struct LocalWidget;
impl Widget for LocalWidget {
    fn kind(&self) -> &'static str {
        "local"
    }
}

struct RemoteWidget;
impl Widget for RemoteWidget {
    fn kind(&self) -> &'static str {
        "remote"
    }
}

/// The wire fn `#[toolkit::consumes]` would emit for [`Widget`], recording
/// what it did.
#[allow(
    clippy::unnecessary_wraps,
    reason = "must match the WireFn signature the consumes macro emits"
)]
pub(super) fn wire_widget(hub: &ClientHub, input: WireInput) -> anyhow::Result<WireOutcome> {
    let journal = hub.get::<Journal>()?;
    journal.config_paths.lock().push(input.config_path);
    let owner = hub.owner().unwrap_or("sdk").to_owned();
    if hub.try_get_local::<dyn Widget>().is_some() {
        journal.push(format!("wire:{owner}:local"));
        return Ok(WireOutcome::Local);
    }
    if !hub.has_remote_proxy::<dyn Widget>() {
        hub.register_remote_proxy::<dyn Widget>(Arc::new(RemoteWidget));
    }
    journal.push(format!("wire:{owner}:remote"));
    Ok(WireOutcome::Remote)
}

/// A gear that journals its `init` and `post_init`; a provider registers the
/// local [`Widget`] in `init`, a consumer journals the one it finds there.
pub(super) struct Recorder {
    name: &'static str,
    provides: bool,
    consumes: bool,
    journal: Arc<Journal>,
}

#[async_trait]
impl Gear for Recorder {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let hub = ctx.client_hub();
        if self.consumes {
            let seen = hub.try_get::<dyn Widget>().map_or("none", |w| w.kind());
            self.journal.push(format!("saw:{}:{seen}", self.name));
        }
        if self.provides {
            hub.register::<dyn Widget>(Arc::new(LocalWidget));
        }
        self.journal.push(format!("init:{}", self.name));
        Ok(())
    }

    async fn post_init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        self.journal.push(format!("post_init:{}", self.name));
        Ok(())
    }
}

impl SystemCapability for Recorder {}

/// A gear of the test process: `system`, providing and/or consuming
/// [`Widget`].
#[derive(Clone, Copy)]
pub(super) struct Spec {
    pub(super) name: &'static str,
    pub(super) system: bool,
    pub(super) provides: bool,
    pub(super) consumes: bool,
}

impl Spec {
    pub(super) const fn app(name: &'static str) -> Self {
        Self {
            name,
            system: false,
            provides: false,
            consumes: false,
        }
    }

    pub(super) const fn system(name: &'static str) -> Self {
        Self {
            system: true,
            ..Self::app(name)
        }
    }

    pub(super) const fn provider(self) -> Self {
        Self {
            provides: true,
            ..self
        }
    }

    pub(super) const fn consumer(self) -> Self {
        Self {
            consumes: true,
            ..self
        }
    }
}

/// A registry of `gears` with the ordering edge of every registration whose
/// owner and provider are both among them, as `discover_and_build` adds.
pub(super) fn registry(
    gears: &[Spec],
    regs: &[&'static ConsumerRegistration],
    journal: &Arc<Journal>,
) -> GearRegistry {
    let mut builder = RegistryBuilder::default();
    for spec in gears {
        let gear = Arc::new(Recorder {
            name: spec.name,
            provides: spec.provides,
            consumes: spec.consumes,
            journal: Arc::clone(journal),
        });
        builder.register_core_with_meta(spec.name, &[], gear.clone() as Arc<dyn Gear>);
        if spec.system {
            builder.register_system_with_meta(spec.name, gear as Arc<dyn SystemCapability>);
        }
    }
    for reg in regs {
        builder.register_consumes(reg.owner_gear, reg.dep_gear);
    }
    builder.build_topo_sorted().unwrap()
}

/// A hub holding `journal`.
pub(super) fn hub_with(journal: &Arc<Journal>) -> Arc<ClientHub> {
    let hub = Arc::new(ClientHub::new());
    hub.register::<Journal>(Arc::clone(journal));
    hub
}

struct MapCfg(serde_json::Map<String, serde_json::Value>);
impl ConfigProvider for MapCfg {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        self.0.get(gear)
    }
}

pub(super) fn config(value: serde_json::Value) -> Arc<dyn ConfigProvider> {
    let serde_json::Value::Object(map) = value else {
        panic!("config must be an object");
    };
    Arc::new(MapCfg(map))
}

/// Wait until `condition` holds, for at most five seconds.
pub(super) async fn until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Run the in-process start-up of `gears` with `regs` to the end of the
/// preparation, then shut down. Returns the journal and the process's
/// readiness checker.
async fn start(
    gears: &[Spec],
    regs: Vec<&'static ConsumerRegistration>,
    cfg: Arc<dyn ConfigProvider>,
) -> (Arc<Journal>, Arc<DependencyChecker>) {
    let journal = Arc::new(Journal::default());
    let hub = hub_with(&journal);
    let cancel = CancellationToken::new();
    let runtime = HostRuntime::new(
        registry(gears, &regs, &journal),
        cfg,
        DbOptions::None,
        Arc::clone(&hub),
        cancel.clone(),
        Uuid::new_v4(),
        None,
    )
    .with_shutdown_deadline(Duration::from_secs(2))
    .with_consumer_registrations(regs);
    let checker = hub.get::<DependencyChecker>().unwrap();
    let running = tokio::spawn(runtime.run_gear_phases());
    until("the end of the preparation", || {
        !checker
            .unresolved_deps()
            .iter()
            .any(|dep| dep == PREPARATION_GATE)
    })
    .await;
    cancel.cancel();
    running.await.unwrap().unwrap();
    (journal, checker)
}

fn no_config() -> Arc<dyn ConfigProvider> {
    config(serde_json::json!({}))
}

fn unresolved(checker: &DependencyChecker) -> Vec<String> {
    let mut deps = checker.unresolved_deps();
    deps.sort();
    deps
}

pub(super) static CONSUMER_OF_PROVIDER: ConsumerRegistration = ConsumerRegistration {
    owner_gear: "consumer",
    dep_gear: "provider",
    wire: wire_widget,
};

static CONSUMER_OF_REMOTE: ConsumerRegistration = ConsumerRegistration {
    owner_gear: "consumer",
    dep_gear: "remote",
    wire: wire_widget,
};

/// The SDK-level registration of a provider in the process.
static SDK_OF_PROVIDER: ConsumerRegistration = ConsumerRegistration {
    owner_gear: "widget-sdk",
    dep_gear: "provider",
    wire: wire_widget,
};

/// The SDK-level registration of a provider not in the process.
pub(super) static SDK_OF_REMOTE: ConsumerRegistration = ConsumerRegistration {
    owner_gear: "widget-sdk",
    dep_gear: "remote",
    wire: wire_widget,
};

/// A co-located provider is ordered first and has registered its local client
/// when its consumer is wired, right before the consumer's `init`: the
/// consumer finds the local client there, and the dependency is resolved.
#[tokio::test]
async fn a_co_located_provider_is_local_in_its_consumers_init() {
    // `consumer` sorts first: only the `#[toolkit::consumes]` edge starts
    // `provider` before it.
    let gears = [
        Spec::app("consumer").consumer(),
        Spec::app("provider").provider(),
    ];

    let (journal, checker) = start(&gears, vec![&CONSUMER_OF_PROVIDER], no_config()).await;

    journal.assert_before("init:provider", "wire:consumer:local");
    journal.assert_before("wire:consumer:local", "saw:consumer:local");
    journal.assert_before("saw:consumer:local", "init:consumer");
    assert_eq!(unresolved(&checker), Vec::<String>::new());
    assert_eq!(
        *journal.config_paths.lock(),
        [Some("gears.consumer.clients.consumes.provider".to_owned())],
        "the wire fn gets the entry's config path"
    );
}

/// The same in the system group.
#[tokio::test]
async fn a_co_located_system_provider_is_local_in_its_system_consumers_init() {
    static SYSTEM_CONSUMER: ConsumerRegistration = ConsumerRegistration {
        owner_gear: "a-sys",
        dep_gear: "b-sys",
        wire: wire_widget,
    };
    let gears = [
        Spec::system("a-sys").consumer(),
        Spec::system("b-sys").provider(),
    ];

    let (journal, _) = start(&gears, vec![&SYSTEM_CONSUMER], no_config()).await;

    journal.assert_before("init:b-sys", "wire:a-sys:local");
    journal.assert_before("wire:a-sys:local", "init:a-sys");
    assert!(journal.has("saw:a-sys:local"), "{:?}", journal.entries());
}

/// A consumer of a provider in no process here gets its proxy before its
/// `init`, and the dependency gates readiness.
#[tokio::test]
async fn a_consumer_of_a_remote_provider_gets_its_proxy_in_init() {
    let gears = [Spec::app("consumer").consumer()];

    let (journal, checker) = start(&gears, vec![&CONSUMER_OF_REMOTE], no_config()).await;

    journal.assert_before("wire:consumer:remote", "init:consumer");
    assert!(
        journal.has("saw:consumer:remote"),
        "{:?}",
        journal.entries()
    );
    assert_eq!(unresolved(&checker), ["remote"]);
}

/// An SDK-level registration has no `init` to precede: with its provider in
/// the process it is wired into the process-wide hub right after the
/// provider's `init`, before the next gear's.
#[tokio::test]
async fn an_sdk_registration_is_wired_right_after_its_providers_init() {
    let gears = [Spec::app("provider").provider(), Spec::app("z-app")];

    let (journal, checker) = start(&gears, vec![&SDK_OF_PROVIDER], no_config()).await;

    journal.assert_before("init:provider", "wire:sdk:local");
    journal.assert_before("wire:sdk:local", "init:z-app");
    assert_eq!(unresolved(&checker), Vec::<String>::new());
}

/// With its provider absent, an SDK-level registration is wired once a
/// directory client is guaranteed: after the system group's `init`, before
/// its `post_init` and before any application `init`.
#[tokio::test]
async fn an_sdk_registration_of_an_absent_provider_is_wired_after_the_system_init() {
    let gears = [
        Spec::system("sys-a"),
        Spec::system("sys-b"),
        Spec::app("app"),
    ];

    let (journal, checker) = start(&gears, vec![&SDK_OF_REMOTE], no_config()).await;

    journal.assert_before("init:sys-b", "wire:sdk:remote");
    journal.assert_before("wire:sdk:remote", "post_init:sys-a");
    journal.assert_before("wire:sdk:remote", "init:app");
    assert_eq!(unresolved(&checker), ["remote"]);
}

/// Two gears consume one remote dependency, one on a static endpoint and one
/// through discovery. Each is wired in its own batch, before its own `init`;
/// whichever comes first, the dependency still waits for the directory,
/// because the batches' targets merge.
#[tokio::test]
async fn readiness_targets_merge_across_per_gear_batches() {
    static A: ConsumerRegistration = ConsumerRegistration {
        owner_gear: "a",
        dep_gear: "remote",
        wire: wire_widget,
    };
    static B: ConsumerRegistration = ConsumerRegistration {
        owner_gear: "b",
        dep_gear: "remote",
        wire: wire_widget,
    };
    let gears = [Spec::app("a").consumer(), Spec::app("b").consumer()];
    let endpoint = serde_json::json!({ "clients": { "consumes": { "remote": {
        "endpoint": "http://remote:8080"
    } } } });

    for static_gear in ["a", "b"] {
        let cfg = config(serde_json::json!({ static_gear: endpoint.clone() }));

        let (journal, checker) = start(&gears, vec![&A, &B], cfg).await;

        journal.assert_before("wire:a:remote", "init:a");
        journal.assert_before("init:a", "wire:b:remote");
        journal.assert_before("wire:b:remote", "init:b");
        assert_eq!(
            unresolved(&checker),
            ["remote"],
            "static consumer {static_gear}"
        );
    }

    // Both on a static endpoint: nothing to discover.
    let cfg = config(serde_json::json!({ "a": endpoint.clone(), "b": endpoint }));
    let (_, checker) = start(&gears, vec![&A, &B], cfg).await;
    assert_eq!(unresolved(&checker), Vec::<String>::new());
}

/// A gear consuming its own contract has no earlier provider: its
/// registration is wired right after its own `init`, where its local client
/// exists, so it resolves locally instead of to a proxy of itself.
#[tokio::test]
async fn a_gear_consuming_its_own_contract_is_wired_after_its_init() {
    static SELF: ConsumerRegistration = ConsumerRegistration {
        owner_gear: "both",
        dep_gear: "both",
        wire: wire_widget,
    };
    let gears = [Spec::app("both").provider(), Spec::app("z-app")];

    let (journal, checker) = start(&gears, vec![&SELF], no_config()).await;

    journal.assert_before("init:both", "wire:both:local");
    journal.assert_before("wire:both:local", "init:z-app");
    assert_eq!(unresolved(&checker), Vec::<String>::new());
}
