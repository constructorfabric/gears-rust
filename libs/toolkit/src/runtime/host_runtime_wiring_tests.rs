//! Per-gear consumer wiring (contract-binding ADR-0004, amendment of
//! 2026-12-13): a gear's registrations are wired right before its `init`, an
//! SDK-level registration right after its provider's `init` or, with the
//! provider absent, once a directory client is guaranteed. Readiness stays
//! process-wide, the union of every batch's targets.
//!
//! The gears and the wire fn write to one [`Journal`], so the order of wiring
//! and `init` is observable.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use cf_system_sdks::directory::{RegisterInstanceInfo, ServiceEndpoint, ServiceInstanceInfo};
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
    /// Client options the wire fn received.
    options: Mutex<Vec<Option<serde_json::Value>>>,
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
    journal.options.lock().push(input.options);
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
    directory: bool,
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
        if self.directory {
            hub.register::<dyn crate::DirectoryClient>(Arc::new(FakeDirectory::resolving()));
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

/// A directory that counts REST lookups and either finds every gear or never
/// answers.
pub(super) struct FakeDirectory {
    lookups: AtomicUsize,
    hang: bool,
}

impl FakeDirectory {
    pub(super) fn resolving() -> Self {
        Self {
            lookups: AtomicUsize::new(0),
            hang: false,
        }
    }

    fn hanging() -> Self {
        Self {
            lookups: AtomicUsize::new(0),
            hang: true,
        }
    }
}

#[async_trait]
impl crate::DirectoryClient for FakeDirectory {
    async fn resolve_grpc_service(&self, service: &str) -> anyhow::Result<ServiceEndpoint> {
        Ok(ServiceEndpoint::new(format!("http://{service}")))
    }
    async fn resolve_rest_service(&self, gear: &str) -> anyhow::Result<ServiceEndpoint> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        if self.hang {
            std::future::pending::<()>().await;
        }
        Ok(ServiceEndpoint::new(format!("http://{gear}:8080")))
    }
    async fn list_instances(&self, _gear: &str) -> anyhow::Result<Vec<ServiceInstanceInfo>> {
        Ok(vec![])
    }
    async fn list_all_instances(&self) -> anyhow::Result<Vec<ServiceInstanceInfo>> {
        Ok(vec![])
    }
    async fn register_instance(&self, _info: RegisterInstanceInfo) -> anyhow::Result<()> {
        Ok(())
    }
    async fn deregister_instance(&self, _gear: &str, _instance: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_heartbeat(&self, _gear: &str, _instance: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

/// A gear of the test process: `system`, providing and/or consuming
/// [`Widget`].
#[derive(Clone, Copy)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent traits of a test gear"
)]
pub(super) struct Spec {
    pub(super) name: &'static str,
    pub(super) system: bool,
    pub(super) provides: bool,
    pub(super) consumes: bool,
    /// Registers a [`FakeDirectory`] in `init`, as service-discovery does.
    pub(super) directory: bool,
}

impl Spec {
    pub(super) const fn app(name: &'static str) -> Self {
        Self {
            name,
            system: false,
            provides: false,
            consumes: false,
            directory: false,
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

    pub(super) const fn directory(self) -> Self {
        Self {
            directory: true,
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
            directory: spec.directory,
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
    start_until(gears, regs, cfg, |_| true).await
}

/// [`start`], also waiting until `settled` holds before shutting down.
async fn start_until(
    gears: &[Spec],
    regs: Vec<&'static ConsumerRegistration>,
    cfg: Arc<dyn ConfigProvider>,
    settled: impl Fn(&DependencyChecker) -> bool,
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
            && settled(&checker)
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

/// The entry's `options` reach the wire fn unparsed, for a local binding as
/// for a remote one; an entry without them passes none (#6106).
#[tokio::test]
async fn the_wire_fn_gets_the_entrys_options_for_either_binding() {
    let options = serde_json::json!({ "cache": { "max_entries": 8 } });
    let cfg = || {
        config(serde_json::json!({
            "consumer": { "clients": { "consumes": {
                "provider": { "options": options },
                "remote": { "timeout": "1s" },
            } } }
        }))
    };

    let gears = [
        Spec::app("consumer").consumer(),
        Spec::app("provider").provider(),
    ];
    let (journal, _) = start(&gears, vec![&CONSUMER_OF_PROVIDER], cfg()).await;
    assert!(
        journal.has("wire:consumer:local"),
        "{:?}",
        journal.entries()
    );
    assert_eq!(*journal.options.lock(), [Some(options.clone())]);

    let (journal, _) = start(
        &[Spec::app("consumer").consumer()],
        vec![&CONSUMER_OF_REMOTE],
        cfg(),
    )
    .await;
    assert!(
        journal.has("wire:consumer:remote"),
        "{:?}",
        journal.entries()
    );
    assert_eq!(*journal.options.lock(), [None], "the entry sets no options");
}

/// [`wire_widget`] for a client that has options: it reads the block.
#[allow(
    clippy::unnecessary_wraps,
    reason = "must match the WireFn signature the consumes macro emits"
)]
fn wire_widget_reading_options(hub: &ClientHub, input: WireInput) -> anyhow::Result<WireOutcome> {
    if input.options.is_some() {
        input
            .options_read
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
    wire_widget(hub, input)
}

/// Collects formatted log lines.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A non-empty `options` block no client read is reported at boot by its
/// path: one for a dependency the gear does not consume, one for a client
/// without options. A read block and an empty one are not (#6106).
#[tokio::test]
async fn an_options_block_no_client_reads_is_warned_about() {
    static READS_OPTIONS: ConsumerRegistration = ConsumerRegistration {
        owner_gear: "consumer",
        dep_gear: "provider",
        wire: wire_widget_reading_options,
    };
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .finish();
    crate::test_tracing::keep_interest_shared();
    let _guard = tracing::subscriber::set_default(subscriber);

    let gears = [
        Spec::app("consumer").consumer(),
        Spec::app("provider").provider(),
    ];
    let cfg = config(serde_json::json!({
        "consumer": { "clients": { "consumes": {
            "provider": { "options": { "read": 1 } },
            "remote": { "options": { "unread": 1 } },
            "ghost": { "options": { "unread": 1 } },
            "quiet": { "options": { "cache": {} } },
        } } }
    }));
    start(&gears, vec![&READS_OPTIONS, &CONSUMER_OF_REMOTE], cfg).await;

    let logs = String::from_utf8(captured.0.lock().clone()).unwrap();
    let unread = |dep: &str| {
        logs.contains(&format!(
            "gears.consumer.clients.consumes.{dep}.options is not read by any client"
        ))
    };
    assert!(unread("remote"), "{logs}");
    assert!(unread("ghost"), "{logs}");
    assert!(!unread("provider"), "{logs}");
    assert!(!unread("quiet"), "{logs}");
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

/// In process the directory client comes from service-discovery's `init`, and
/// service-discovery starts first in the system group. A consumer of an
/// absent provider that starts after it, system or application gear, is wired
/// with the directory resolver, not the null one: its dependency is probed
/// and resolves once the directory finds the provider.
#[tokio::test]
async fn a_consumer_after_service_discovery_gets_the_directory_resolver() {
    static SYSTEM_CONSUMER: ConsumerRegistration = ConsumerRegistration {
        owner_gear: "a-sys",
        dep_gear: "remote",
        wire: wire_widget,
    };
    static APP_CONSUMER: ConsumerRegistration = ConsumerRegistration {
        owner_gear: "app",
        dep_gear: "other-remote",
        wire: wire_widget,
    };
    let discovery = crate::registry::SERVICE_DISCOVERY_GEAR;
    // `a-sys` sorts before service-discovery: only the implicit edge starts
    // service-discovery first.
    let gears = [
        Spec::system("a-sys").consumer(),
        Spec::system(discovery).directory(),
        Spec::app("app").consumer(),
    ];

    let (journal, checker) = start_until(
        &gears,
        vec![&SYSTEM_CONSUMER, &APP_CONSUMER],
        no_config(),
        DependencyChecker::all_resolved,
    )
    .await;

    journal.assert_before(&format!("init:{discovery}"), "wire:a-sys:remote");
    journal.assert_before("wire:a-sys:remote", "init:a-sys");
    journal.assert_before("wire:app:remote", "init:app");
    assert_eq!(unresolved(&checker), Vec::<String>::new());
}

/// Two gears consuming one remote dependency through discovery are wired in
/// two batches; the second adds no new directory target, so it starts no
/// second probe: the directory sees one lookup in flight.
#[tokio::test]
async fn a_target_already_probed_starts_no_second_probe() {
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
    let journal = Arc::new(Journal::default());
    let hub = hub_with(&journal);
    let directory = Arc::new(FakeDirectory::hanging());
    hub.register::<dyn crate::DirectoryClient>(directory.clone());
    let gears = [Spec::app("a").consumer(), Spec::app("b").consumer()];
    let runtime = HostRuntime::new(
        registry(&gears, &[&A, &B], &journal),
        no_config(),
        DbOptions::None,
        Arc::clone(&hub),
        CancellationToken::new(),
        Uuid::new_v4(),
        None,
    );

    runtime.wire_consumer_registrations(&[&A]).unwrap();
    runtime.wire_consumer_registrations(&[&B]).unwrap();
    until("the first lookup", || {
        directory.lookups.load(Ordering::SeqCst) > 0
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert_eq!(directory.lookups.load(Ordering::SeqCst), 1);
    assert_eq!(
        unresolved(&runtime.dep_checker),
        [PREPARATION_GATE, "remote"]
    );
    runtime.cancel.cancel();
}

/// A target recorded by a batch without a directory has no probe; a later
/// batch with a directory that needs the same target probes it.
#[tokio::test]
async fn a_target_recorded_without_a_directory_is_probed_by_a_later_batch() {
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
    let journal = Arc::new(Journal::default());
    let hub = hub_with(&journal);
    let gears = [Spec::app("a").consumer(), Spec::app("b").consumer()];
    let runtime = HostRuntime::new(
        registry(&gears, &[&A, &B], &journal),
        no_config(),
        DbOptions::None,
        Arc::clone(&hub),
        CancellationToken::new(),
        Uuid::new_v4(),
        None,
    );

    runtime.wire_consumer_registrations(&[&A]).unwrap();
    assert_eq!(
        unresolved(&runtime.dep_checker),
        [PREPARATION_GATE, "remote"]
    );
    hub.register::<dyn crate::DirectoryClient>(Arc::new(FakeDirectory::resolving()));
    runtime.wire_consumer_registrations(&[&B]).unwrap();

    until("the dependency resolves", || {
        unresolved(&runtime.dep_checker) == [PREPARATION_GATE]
    })
    .await;
    runtime.cancel.cancel();
}
