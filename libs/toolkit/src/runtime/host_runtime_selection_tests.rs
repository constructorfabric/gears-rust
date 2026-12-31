//! `gears.<name>.enabled` over an explicit registry built without the configuration: a
//! disabled gear leaves no trace in any phase, and a selection that cannot run fails before
//! any gear is called.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{DbOptions, HostRuntime};
use crate::api::OpenApiRegistryImpl;
use crate::client_hub::ClientHub;
use crate::config::ConfigProvider;
use crate::context::GearCtx;
use crate::contracts::{
    ApiGatewayCapability, Gear, OpenApiRegistry, RestApiCapability, RunnableCapability,
};
use crate::discovery::{ConsumerRegistration, WireOutcome};
use crate::gts_publication::{
    DeclarationSource, GtsPublicationBackend, GtsPublicationCapability, GtsPublicationDescriptor,
};
use crate::healthcheck::RestHealthcheckRegistry;
use crate::registry::{GearRegistry, RegistryBuilder, RegistryError};
use crate::runtime::{DependencyChecker, OopGearSpawnConfig, OopSpawnOptions};

struct Gears(Value);

impl ConfigProvider for Gears {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        self.0.get(gear)
    }
}

type Events = Arc<Mutex<Vec<String>>>;

/// Records every call; publishes [`PUBLICATION`], serves REST and has a database.
struct Recorder {
    name: &'static str,
    events: Events,
}

impl Recorder {
    fn log(&self, event: &str) {
        self.events.lock().push(format!("{event}:{}", self.name));
    }
}

#[async_trait]
impl Gear for Recorder {
    async fn pre_init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        self.log("pre_init");
        Ok(())
    }
    async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        self.log("init");
        Ok(())
    }
}

#[async_trait]
impl RunnableCapability for Recorder {
    async fn start(&self, _cancel: CancellationToken) -> anyhow::Result<()> {
        self.log("start");
        Ok(())
    }
    async fn stop(&self, _cancel: CancellationToken) -> anyhow::Result<()> {
        self.log("stop");
        Ok(())
    }
}

impl RestApiCapability for Recorder {
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: Router,
        _openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<Router> {
        self.log("rest");
        Ok(router)
    }
}

#[cfg(feature = "db")]
impl crate::contracts::DatabaseCapability for Recorder {
    fn migrations(&self) -> Vec<Box<dyn sea_orm_migration::MigrationTrait>> {
        self.log("migrations");
        Vec::new()
    }
}

impl GtsPublicationCapability for Recorder {
    fn descriptor(&self) -> &'static GtsPublicationDescriptor {
        &PUBLICATION
    }
}

fn no_backend(_hub: &ClientHub) -> anyhow::Result<GtsPublicationBackend> {
    anyhow::bail!("a disabled gear publishes nothing")
}

fn no_wire(
    _hub: &ClientHub,
    _resolver: Arc<dyn crate::discovery::EndpointResolver>,
    _tuning: toolkit_contract::wiring::ClientTuning,
) -> anyhow::Result<WireOutcome> {
    anyhow::bail!("a disabled gear needs no registry client")
}

static PUBLICATION: GtsPublicationDescriptor = GtsPublicationDescriptor {
    gear: "off",
    publisher_version: "1.0.0",
    declarations: || {
        vec![DeclarationSource::new(
            "test",
            vec![(
                "gts.cf.test.publication.base.v1~".to_owned(),
                "{}".to_owned(),
            )],
        )]
    },
    entities: None,
    backend: no_backend,
    provider: "fake-registry",
    wire: no_wire,
};

/// The host of the REST phase.
#[derive(Default)]
struct RestHost(OpenApiRegistryImpl);

#[async_trait]
impl Gear for RestHost {
    async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

impl ApiGatewayCapability for RestHost {
    fn rest_prepare(
        &self,
        _ctx: &GearCtx,
        router: Router,
        _healthchecks: Arc<RestHealthcheckRegistry>,
    ) -> anyhow::Result<Router> {
        Ok(router)
    }
    fn rest_finalize(
        &self,
        _ctx: &GearCtx,
        router: Router,
        _healthchecks: Arc<RestHealthcheckRegistry>,
    ) -> anyhow::Result<Router> {
        Ok(router)
    }
    fn as_registry(&self) -> &dyn OpenApiRegistry {
        &self.0
    }
    // Startup waits for it.
    fn bound_endpoint(&self) -> Option<String> {
        Some("http://127.0.0.1:1".to_owned())
    }
}

/// `rest-host`, `on` and `off` (which depends on `on`), as linked: nothing filtered.
fn linked(events: &Events) -> GearRegistry {
    let mut builder = RegistryBuilder::default();
    let host = Arc::new(RestHost::default());
    builder.register_core_with_meta("rest-host", &[], host.clone());
    builder.register_rest_host_with_meta("rest-host", host);
    let gears: [(&'static str, &'static [&'static str]); 2] = [("on", &[]), ("off", &["on"])];
    for (name, deps) in gears {
        let gear = Arc::new(Recorder {
            name,
            events: Arc::clone(events),
        });
        builder.register_core_with_meta(name, deps, gear.clone());
        builder.register_stateful_with_meta(name, gear.clone());
        builder.register_rest_with_meta(name, gear.clone());
        #[cfg(feature = "db")]
        builder.register_db_with_meta(name, gear.clone());
        if name == "off" {
            builder.register_gts_publication_with_meta(name, gear);
        }
    }
    builder.build_topo_sorted().unwrap()
}

fn runtime(registry: GearRegistry, config: Value, hub: &Arc<ClientHub>) -> HostRuntime {
    HostRuntime::new(
        registry,
        Arc::new(Gears(config)),
        DbOptions::None,
        Arc::clone(hub),
        CancellationToken::new(),
        Uuid::new_v4(),
        None,
    )
    .with_shutdown_deadline(Duration::from_secs(2))
}

struct Client;

#[allow(
    clippy::unnecessary_wraps,
    clippy::needless_pass_by_value,
    reason = "must match the WireFn signature"
)]
fn wire(
    hub: &ClientHub,
    _resolver: Arc<dyn crate::discovery::EndpointResolver>,
    _tuning: toolkit_contract::wiring::ClientTuning,
) -> anyhow::Result<WireOutcome> {
    hub.register_remote_proxy::<Client>(Arc::new(Client));
    Ok(WireOutcome::Remote)
}

static CONSUMER: ConsumerRegistration = ConsumerRegistration {
    owner_gear: "off",
    dep_gear: "elsewhere",
    wire,
};

/// No hook, route, publication or client of the disabled gear, nothing gating readiness on
/// what it consumes; its invalid configuration is not read either.
#[tokio::test]
async fn a_disabled_gear_leaves_no_trace_in_an_explicit_registry() {
    let events = Events::default();
    let hub = Arc::new(ClientHub::new());
    let cancel = CancellationToken::new();
    let runtime = HostRuntime::new(
        linked(&events),
        Arc::new(Gears(json!({ "off": {
            "enabled": false,
            "config": { "gts_publication": { "timeout": "not a duration" } },
            "clients": "not a mapping",
        } }))),
        DbOptions::None,
        Arc::clone(&hub),
        cancel.clone(),
        Uuid::new_v4(),
        None,
    )
    .with_consumer_registrations(vec![&CONSUMER]);
    let checker = hub.get::<DependencyChecker>().unwrap();
    let running = tokio::spawn(runtime.run_gear_phases());
    for _ in 0..2000 {
        if checker.unresolved_deps().is_empty() || running.is_finished() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let unresolved = checker.unresolved_deps();
    cancel.cancel();
    running.await.unwrap().unwrap();

    assert!(unresolved.is_empty(), "{unresolved:?}");
    assert!(hub.for_gear("off").try_get::<Client>().is_none());
    assert_eq!(
        *events.lock(),
        ["pre_init:on", "init:on", "rest:on", "start:on", "stop:on"]
    );
}

/// The same consumer of an enabled owner is wired as before: a disabled provider is
/// resolved like one of another process, with no fallback of its own.
#[tokio::test]
async fn only_the_owner_of_a_consumed_client_decides_whether_it_is_wired() {
    static OF_ON: ConsumerRegistration = ConsumerRegistration {
        owner_gear: "on",
        dep_gear: "off",
        wire,
    };
    let hub = Arc::new(ClientHub::new());
    let runtime = runtime(
        linked(&Events::default()),
        json!({ "off": { "enabled": false } }),
        &hub,
    )
    .with_consumer_registrations(vec![&CONSUMER, &OF_ON]);

    let regs = runtime.consumer_registrations().unwrap();

    assert_eq!(regs.len(), 1);
    assert!(std::ptr::eq(regs[0], &raw const OF_ON));
    runtime.wire_consumer_registrations(&regs).unwrap();
    assert!(
        runtime
            .dep_checker
            .unresolved_deps()
            .contains(&"off".to_owned())
    );
}

/// Migration-only mode skips the disabled gear too, with its database.
#[cfg(feature = "db")]
#[tokio::test]
async fn a_disabled_gear_is_not_migrated() {
    let home = tempfile::tempdir().unwrap();
    let database = |gear: &str| {
        json!({
            "engine": "sqlite",
            "path": home.path().join(format!("{gear}.db")),
        })
    };
    let config = json!({
        "on": { "database": database("on") },
        "off": { "enabled": false, "database": database("off") },
    });
    let figment = figment::Figment::new().merge(figment::providers::Serialized::defaults(
        json!({ "gears": config }),
    ));
    let manager = toolkit_db::DbManager::from_figment(figment, home.path().to_owned()).unwrap();
    let events = Events::default();
    let runtime = HostRuntime::new(
        linked(&events),
        Arc::new(Gears(config)),
        DbOptions::Manager(Arc::new(manager)),
        Arc::new(ClientHub::new()),
        CancellationToken::new(),
        Uuid::new_v4(),
        None,
    );

    runtime.run_migration_phases().await.unwrap();

    assert_eq!(*events.lock(), ["pre_init:on", "migrations:on"]);
    assert!(home.path().join("on.db").exists());
    assert!(!home.path().join("off.db").exists());
}

/// Every entry point refuses the selection before a gear is called.
#[tokio::test]
async fn a_disabled_hard_dependency_fails_before_any_gear_runs() {
    let events = Events::default();
    let hub = Arc::new(ClientHub::new());
    let start = || runtime(linked(&events), json!({ "on": { "enabled": false } }), &hub);
    let named = |err: &RegistryError| {
        assert!(
            matches!(
                err,
                RegistryError::InvalidRegistryConfiguration { errors }
                    if errors[0].starts_with("gear 'off' requires gear 'on', which is disabled")
            ),
            "{err:?}"
        );
    };

    named(&start().run_pre_init_phase().await.unwrap_err());
    for err in [
        start().run_gear_phases().await.unwrap_err(),
        start().run_migration_phases().await.unwrap_err(),
    ] {
        named(err.downcast_ref().expect("a registry error"));
    }
    assert!(events.lock().is_empty(), "{:?}", events.lock());
}

#[tokio::test]
async fn an_invalid_switch_fails_startup_naming_the_gear() {
    let events = Events::default();
    let runtime = runtime(
        linked(&events),
        json!({ "off": { "enabled": "false" } }),
        &Arc::new(ClientHub::new()),
    );
    let err = runtime.run_gear_phases().await.unwrap_err();
    assert!(format!("{err:#}").contains("gears.off.enabled"), "{err:#}");
    assert!(events.lock().is_empty());
}

/// The runtime outlives a refused `run_pre_init_phase`; calling it again, or going on to the
/// other phases, must not run what was refused.
#[tokio::test]
async fn a_refused_selection_stays_refused_on_the_same_runtime() {
    for (config, reason) in [
        (json!({ "on": { "enabled": false } }), "requires gear 'on'"),
        (
            json!({ "off": { "enabled": "false" } }),
            "gears.off.enabled",
        ),
    ] {
        let events = Events::default();
        let runtime = runtime(linked(&events), config, &Arc::new(ClientHub::new()));

        let first = runtime.run_pre_init_phase().await.unwrap_err().to_string();
        let second = runtime.run_pre_init_phase().await.unwrap_err().to_string();
        let last = runtime.run_gear_phases().await.unwrap_err().to_string();

        assert!(first.contains(reason), "{first}");
        assert_eq!([&second, &last], [&first, &first]);
        assert!(events.lock().is_empty(), "{:?}", events.lock());
    }
}

/// A caller may pass children the configuration disables, as it may a registry.
#[test]
fn a_disabled_child_is_dropped_from_the_spawn_options() {
    struct NoBackend;
    #[async_trait]
    impl crate::backends::OopBackend for NoBackend {
        async fn spawn(&self, _config: crate::backends::OopSpawnConfig) -> anyhow::Result<()> {
            Ok(())
        }
        async fn shutdown_all(&self) {}
    }
    let child = |name: &str| OopGearSpawnConfig {
        gear_name: name.to_owned(),
        binary: "/bin/true".into(),
        args: Vec::new(),
        env: std::collections::HashMap::new(),
        working_directory: None,
        rendered_config_json: "{}".to_owned(),
        restart: crate::backends::RestartPolicy::default(),
    };
    let runtime = HostRuntime::new(
        RegistryBuilder::default().build_topo_sorted().unwrap(),
        Arc::new(Gears(json!({ "first": { "enabled": false } }))),
        DbOptions::None,
        Arc::new(ClientHub::new()),
        CancellationToken::new(),
        Uuid::new_v4(),
        Some(OopSpawnOptions {
            gears: vec![child("first"), child("second")],
            backend: Box::new(NoBackend),
        }),
    );

    let spawned: Vec<_> = runtime
        .oop_options
        .iter()
        .flat_map(|options| &options.gears)
        .map(|child| child.gear_name.as_str())
        .collect();
    assert_eq!(spawned, ["second"]);
}
