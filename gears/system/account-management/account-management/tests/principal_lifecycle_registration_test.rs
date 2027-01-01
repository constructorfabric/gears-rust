#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! A principal-lifecycle hook registered the way the SDK documents it
//! (`account_management_sdk::principal_lifecycle` module docs) must be the
//! hook AM delivers to.
//!
//! The production types-registry gear (`SQLite`) and a hook gear run under
//! `HostRuntime`. The hook gear publishes its instance through
//! `gts_publication` and binds it in `init()`, then AM's own
//! `HookDispatcher` delivers a `UserDeprovisioned` event through the hub the
//! host built. The hook must receive it.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use account_management::domain::principal_lifecycle::PrincipalLifecycleNotifier;
use account_management::infra::principal_lifecycle::HookDispatcher;
use account_management_sdk::{
    PrincipalLifecycleEvent, PrincipalLifecycleHookError, PrincipalLifecycleHookSpecV1,
    PrincipalLifecycleHookV1,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use toolkit::GearCtx;
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit::config::ConfigProvider;
use toolkit::contracts::{DatabaseCapability, Gear, RunnableCapability, SystemCapability};
use toolkit::gts::PluginV1;
use toolkit::gts_publication::{GtsPublicationCapability, GtsPublicationInputs};
use toolkit::lifecycle::Status;
use toolkit::plugins::bind_plugin_instances;
use toolkit::registry::RegistryBuilder;
use toolkit::runtime::{DbOptions, HostRuntime};
use toolkit_security::SecurityContext;
use types_registry::gear::TypesRegistryGear;
use types_registry_sdk::{GtsId, PlatformTypesRegistryApi, TypesRegistryClient};
use uuid::Uuid;

const REGISTRY: &str = "types-registry";
const HOOK_GEAR: &str = "my-gear";
const SEGMENT: &str = "acme.core._.my_gear_cleanup.v1";
const HOST_TIMEOUT: Duration = Duration::from_secs(60);

/// How the hook gear publishes its instance.
#[derive(Clone, Copy)]
enum Registration {
    /// A runtime write with the legacy `TypesRegistryClient`, which the SDK
    /// docs warn is never discovered.
    LegacyClient,
    /// The documented way: `gts_publication(entities = …)`, then
    /// `bind_plugin_instances` in `init`.
    GtsPublication,
}

struct CountingHook(Arc<AtomicUsize>);

#[async_trait]
impl PrincipalLifecycleHookV1 for CountingHook {
    async fn on_event(
        &self,
        _ctx: &SecurityContext,
        _event: &PrincipalLifecycleEvent,
    ) -> Result<(), PrincipalLifecycleHookError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[toolkit::gear(name = "my-gear", gts_publication(entities = HookGear::hook_instance))]
struct HookGear {
    registration: Registration,
    calls: Arc<AtomicUsize>,
    done: mpsc::UnboundedSender<Result<(), String>>,
}

/// Required by the gear macro's registrator; the test builds its own instance.
impl Default for HookGear {
    fn default() -> Self {
        Self {
            registration: Registration::GtsPublication,
            calls: Arc::default(),
            done: mpsc::unbounded_channel().0,
        }
    }
}

impl HookGear {
    fn hook_instance(_inputs: &GtsPublicationInputs<'_>) -> anyhow::Result<Vec<(GtsId, Value)>> {
        let (id, document) =
            PluginV1::<PrincipalLifecycleHookSpecV1>::build_registration(SEGMENT, "acme", 0)?;
        Ok(vec![(GtsId::try_new(id.as_ref())?, document)])
    }

    async fn register(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let hook: Arc<dyn PrincipalLifecycleHookV1> =
            Arc::new(CountingHook(Arc::clone(&self.calls)));
        match self.registration {
            Registration::LegacyClient => {
                let (instance_id, instance_json) =
                    PluginV1::<PrincipalLifecycleHookSpecV1>::build_registration(
                        SEGMENT, "acme", 0,
                    )?;
                let registry = ctx.client_hub().get::<dyn TypesRegistryClient>()?;
                let results = registry.register(vec![instance_json]).await?;
                types_registry_sdk::RegisterResult::ensure_all_ok(&results)?;
                ctx.client_hub()
                    .register_scoped::<dyn PrincipalLifecycleHookV1>(
                        ClientScope::gts_id(&instance_id),
                        hook,
                    );
            }
            Registration::GtsPublication => {
                bind_plugin_instances::<PrincipalLifecycleHookSpecV1, _>(
                    &ctx.client_hub(),
                    ctx.gts_publication_manifest()?.documents(),
                    &hook,
                )?;
            }
        }
        Ok(())
    }
}

#[async_trait]
impl Gear for HookGear {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let result = self.register(ctx).await;
        drop(
            self.done
                .send(result.as_ref().map(|&()| ()).map_err(ToString::to_string)),
        );
        result
    }
}

struct Config(HashMap<String, Value>);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear_name: &str) -> Option<&Value> {
        self.0.get(gear_name)
    }
}

/// What AM's dispatcher did with one `UserDeprovisioned` event.
struct Delivery {
    notify: Result<(), PrincipalLifecycleHookError>,
    hook_calls: usize,
}

/// Boot the registry and the hook gear, then deliver one event with AM's
/// production dispatcher over the host's own hub.
async fn deliver_after_boot(registration: Registration) -> Delivery {
    let dir = tempfile::tempdir().expect("temp dir");
    let dsn = format!("sqlite://{}?mode=rwc", dir.path().join("tr.db").display());
    // The deployment admits the hook's vendor (`acme`) for plugin instances, as
    // one hosting such a gear must; both variants boot the same registry.
    let registry_entry = json!({
        "config": {
            "registration_policy": {
                "gts.cf.toolkit.plugins.plugin.v1~*": { "allowed_vendors": ["acme"] },
            },
        },
        "database": { "dsn": dsn, "pool": { "max_conns": 4 } },
    });
    let figment = figment::Figment::new().merge(figment::providers::Serialized::defaults(
        json!({ "gears": { REGISTRY: registry_entry.clone() } }),
    ));
    let db_manager = Arc::new(
        toolkit_db::DbManager::from_figment(figment, dir.path().to_path_buf())
            .expect("database manager"),
    );

    let mut builder = RegistryBuilder::default();
    let lifecycle = Arc::new(TypesRegistryGear::default().into_gear());
    let gear = lifecycle.inner_arc();
    builder.register_core_with_meta(REGISTRY, &[], gear.clone() as Arc<dyn Gear>);
    builder.register_db_with_meta(REGISTRY, gear.clone() as Arc<dyn DatabaseCapability>);
    builder.register_system_with_meta(REGISTRY, gear as Arc<dyn SystemCapability>);
    builder.register_stateful_with_meta(
        REGISTRY,
        Arc::clone(&lifecycle) as Arc<dyn RunnableCapability>,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let (done, mut registered) = mpsc::unbounded_channel();
    let hook_gear = Arc::new(HookGear {
        registration,
        calls: Arc::clone(&calls),
        done,
    });
    builder.register_core_with_meta(HOOK_GEAR, &[REGISTRY], hook_gear.clone() as Arc<dyn Gear>);
    // The legacy variant declares no publication: it writes from `init`.
    if matches!(registration, Registration::GtsPublication) {
        builder.register_gts_publication_with_meta(
            HOOK_GEAR,
            hook_gear as Arc<dyn GtsPublicationCapability>,
        );
    }
    let registry = builder.build_topo_sorted().expect("registry");

    let hub = Arc::new(ClientHub::default());
    let cancel = CancellationToken::new();
    let config = Config(HashMap::from([
        (REGISTRY.to_owned(), registry_entry),
        (HOOK_GEAR.to_owned(), json!({ "config": {} })),
    ]));
    let runtime = HostRuntime::new(
        registry,
        Arc::new(config),
        DbOptions::Manager(db_manager),
        Arc::clone(&hub),
        cancel.clone(),
        Uuid::new_v4(),
        None,
    );
    let host = tokio::spawn(runtime.run_gear_phases());

    let delivery = tokio::time::timeout(HOST_TIMEOUT, async {
        registered
            .recv()
            .await
            .expect("the hook gear ran")
            .expect("the hook gear registered as documented");
        // Past every application init and the registry's legacy finalization.
        while lifecycle.status() != Status::Running {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let platform = hub
            .get::<dyn PlatformTypesRegistryApi>()
            .expect("the platform API is published");
        // Exactly what AM's gear wires in production (`gear.rs`).
        let dispatcher = HookDispatcher::new(Arc::clone(&hub), platform);
        let event = PrincipalLifecycleEvent::UserDeprovisioned {
            tenant_id: Uuid::now_v7(),
            user_id: Uuid::now_v7(),
        };
        let notify = dispatcher
            .notify(&SecurityContext::anonymous(), &event)
            .await;
        Delivery {
            notify,
            hook_calls: calls.load(Ordering::SeqCst),
        }
    })
    .await
    .expect("the host must boot within the timeout");

    cancel.cancel();
    host.await
        .expect("host task")
        .expect("a healthy host stops cleanly");
    delivery
}

/// The documented registration: the hook receives the deletion.
#[tokio::test]
async fn a_hook_registered_as_the_sdk_documents_receives_the_deletion() {
    let delivery = deliver_after_boot(Registration::GtsPublication).await;
    assert!(
        delivery.notify.is_ok(),
        "notify failed: {:?}",
        delivery.notify
    );
    assert_eq!(
        delivery.hook_calls, 1,
        "a hook published as account_management_sdk::principal_lifecycle documents \
         was not delivered the UserDeprovisioned event"
    );
}

/// What the SDK docs warn about: a legacy runtime write never reaches the
/// platform catalogue, so AM lists no hook and the hook is never called.
#[tokio::test]
async fn a_hook_written_with_the_legacy_client_is_not_discovered() {
    let delivery = deliver_after_boot(Registration::LegacyClient).await;
    assert!(
        delivery.notify.is_ok(),
        "notify failed: {:?}",
        delivery.notify
    );
    assert_eq!(
        delivery.hook_calls, 0,
        "a legacy write reached the platform catalogue: revisit the SDK docs' warning"
    );
}
