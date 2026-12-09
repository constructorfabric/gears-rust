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
//! `HostRuntime`. The hook gear registers in its `init()`, then AM's own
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
use toolkit::lifecycle::Status;
use toolkit::registry::RegistryBuilder;
use toolkit::runtime::{DbOptions, HostRuntime};
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use types_registry::gear::TypesRegistryGear;
use types_registry_sdk::{
    GtsId, PlatformTypesRegistryApi, PlatformTypesRegistryApiExt, PublisherContext,
    ReconcileOptions, TypesRegistryClient,
};
use uuid::Uuid;

const REGISTRY: &str = "types-registry";
const HOOK_GEAR: &str = "my-gear";
const SEGMENT: &str = "acme.core._.my_gear_cleanup.v1";
const HOST_TIMEOUT: Duration = Duration::from_secs(60);

/// How the hook gear publishes its instance.
#[derive(Clone, Copy)]
enum Registration {
    /// Verbatim the SDK doc example: `registry.register(vec![instance_json])`,
    /// the only `register(Vec<Value>)` in the SDK being the legacy client's.
    SdkDocExample,
    /// Through the platform API, as `gts_publication(entities = ...)` does.
    PlatformPublication,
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

struct HookGear {
    registration: Registration,
    calls: Arc<AtomicUsize>,
    done: mpsc::UnboundedSender<Result<(), String>>,
}

impl HookGear {
    async fn register(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let hook: Arc<dyn PrincipalLifecycleHookV1> =
            Arc::new(CountingHook(Arc::clone(&self.calls)));
        let (instance_id, instance_json) =
            PluginV1::<PrincipalLifecycleHookSpecV1>::build_registration(SEGMENT, "acme", 0)?;
        match self.registration {
            Registration::SdkDocExample => {
                let registry = ctx.client_hub().get::<dyn TypesRegistryClient>()?;
                let results = registry.register(vec![instance_json]).await?;
                types_registry_sdk::RegisterResult::ensure_all_ok(&results)?;
            }
            Registration::PlatformPublication => {
                let platform = ctx.client_hub().get::<dyn PlatformTypesRegistryApi>()?;
                let publisher = PublisherContext {
                    name: HOOK_GEAR.to_owned(),
                    version: "1.0.0".parse().expect("publisher version"),
                };
                let id = GtsId::try_new(instance_id.as_ref())?;
                platform
                    .reconcile_entities_and_await(
                        &PlatformSecurityContext::outbound_marker(),
                        &publisher,
                        &[(id, instance_json)],
                        &ReconcileOptions::default(),
                        ctx.cancellation_token(),
                    )
                    .await
                    .map_err(|e| {
                        let detail = types_registry_sdk::ReconcileReport::from_canonical(&e)
                            .map(|r| format!("{:?} {:?}", r.stop, r.outcomes))
                            .unwrap_or_default();
                        anyhow::anyhow!("reconcile: {e} {detail}")
                    })?;
            }
        }
        ctx.client_hub()
            .register_scoped::<dyn PrincipalLifecycleHookV1>(
                ClientScope::gts_id(&instance_id),
                hook,
            );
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
    builder.register_core_with_meta(
        HOOK_GEAR,
        &[REGISTRY],
        Arc::new(HookGear {
            registration,
            calls: Arc::clone(&calls),
            done,
        }) as Arc<dyn Gear>,
    );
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

/// A hook registered as the SDK documents receives the deletion. Were it not
/// discovered, AM's dispatcher would list no hook, report the deletion's
/// cleanup as delivered (`Ok`), and the deletion would complete without it.
#[tokio::test]
async fn a_hook_registered_as_the_sdk_documents_receives_the_deletion() {
    let delivery = deliver_after_boot(Registration::SdkDocExample).await;
    assert!(
        delivery.notify.is_ok(),
        "notify failed: {:?}",
        delivery.notify
    );
    assert_eq!(
        delivery.hook_calls, 1,
        "a hook registered verbatim per account_management_sdk::principal_lifecycle docs \
         was not delivered the UserDeprovisioned event, yet AM's dispatcher returned Ok: \
         the user deletion completes without the hook's cleanup"
    );
}

/// Control: the same hook published through the platform API is delivered to.
#[tokio::test]
async fn a_hook_published_through_the_platform_api_receives_the_deletion() {
    let delivery = deliver_after_boot(Registration::PlatformPublication).await;
    assert!(
        delivery.notify.is_ok(),
        "notify failed: {:?}",
        delivery.notify
    );
    assert_eq!(
        delivery.hook_calls, 1,
        "the published hook received the event"
    );
}
