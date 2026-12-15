//! The publication boundary: the runtime publishes the configured instance only for a policy
//! that compiles; `init` binds the scoped client to the admitted manifest.

use std::sync::Arc;

use authz_resolver_sdk::{AuthZResolverPluginClient, AuthZResolverPluginSpecV1};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::Gear;
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit::config::ConfigProvider;
use toolkit::context::GearCtx;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationCapability;
use types_registry_sdk::GtsId;
use uuid::Uuid;

use super::{INSTANCE_SEGMENT, OrdersTestAuthZPlugin};

struct Config(Value);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        self.0.get(gear)
    }
}

fn block(config: &Value) -> Config {
    Config(json!({ OrdersTestAuthZPlugin::MODULE_NAME: { "config": config } }))
}

/// A one-grant policy under `acme`, priority 7.
fn policy() -> Config {
    block(&json!({
        "vendor": "acme",
        "priority": 7,
        "unconditional_grants": [{
            "id": "grant",
            "subject": { "id": "0e0e0000-0000-4000-8000-000000000005" },
            "resource_type": "gts.cf.core.events.event_type.v1~",
            "action": "produce",
        }],
    }))
}

fn ctx(hub: &Arc<ClientHub>, config: Config) -> GearCtx {
    GearCtx::new(
        OrdersTestAuthZPlugin::MODULE_NAME,
        Uuid::new_v4(),
        Arc::new(config),
        Arc::clone(hub),
        CancellationToken::new(),
    )
}

fn instance() -> (GtsId, Value) {
    let (id, content) =
        PluginV1::<AuthZResolverPluginSpecV1>::build_registration(INSTANCE_SEGMENT, "acme", 7)
            .expect("plugin instance serializes");
    (GtsId::try_new(id.as_ref()).unwrap(), content)
}

fn bound(hub: &ClientHub) -> bool {
    hub.try_get_scoped::<dyn AuthZResolverPluginClient>(&ClientScope::gts_id(instance().0.as_ref()))
        .is_some()
}

fn manifest(config: &Config) -> anyhow::Result<toolkit::gts_publication::GtsManifest> {
    OrdersTestAuthZPlugin::default()
        .descriptor()
        .build_gts_manifest(config)
}

/// The manifest is the configured instance, built without `init` or a runtime.
#[test]
fn the_manifest_is_the_configured_instance() {
    let manifest = manifest(&policy()).unwrap();

    assert_eq!(manifest.documents(), [instance()]);
    assert_eq!(
        manifest.publisher_name(),
        OrdersTestAuthZPlugin::MODULE_NAME
    );
}

/// A block with no policy, an absent block and a policy that does not compile refuse the
/// publication, so the runtime publishes nothing and runs no `init`.
#[test]
fn a_missing_or_invalid_policy_refuses_the_publication() {
    let duplicate = json!({
        "id": "same",
        "subject": { "id": "0e0e0000-0000-4000-8000-000000000005" },
        "resource_type": "gts.cf.core.events.event_type.v1~",
        "action": "produce",
    });
    for (case, config, expected) in [
        ("empty block", block(&json!({})), "declares no `rules`"),
        ("absent block", Config(json!({})), "declares no `rules`"),
        (
            "duplicate id",
            block(&json!({ "unconditional_grants": [duplicate.clone(), duplicate] })),
            "same",
        ),
    ] {
        let err = manifest(&config).expect_err(case);
        assert!(format!("{err:#}").contains(expected), "{case}: {err:#}");
    }
}

/// Without an admitted manifest — outside the runtime — `init` fails and binds nothing, and
/// leaves the gear untouched: a retry of the same gear with its admitted manifest binds, and a
/// second successful `init` is refused.
#[tokio::test]
async fn init_without_an_admitted_manifest_binds_nothing_and_can_be_retried() {
    let hub = Arc::new(ClientHub::new());
    let gear = OrdersTestAuthZPlugin::default();

    let err = gear.init(&ctx(&hub, policy())).await.unwrap_err();

    assert!(
        format!("{err:#}").contains("admitted GTS manifest"),
        "{err:#}"
    );
    assert!(!bound(&hub));

    let admitted = ctx(&hub, policy())
        .with_gts_publication_manifest_for_test(Arc::new(manifest(&policy()).unwrap()));
    gear.init(&admitted)
        .await
        .expect("the retry with the admitted manifest binds");
    assert!(bound(&hub));

    let again = gear.init(&admitted).await.unwrap_err();
    assert!(
        format!("{again:#}").contains("already initialized"),
        "{again:#}"
    );
}

#[tokio::test]
async fn init_binds_the_admitted_instance() {
    let hub = Arc::new(ClientHub::new());
    let gear = OrdersTestAuthZPlugin::default();
    let manifest = Arc::new(manifest(&policy()).unwrap());

    gear.init(&ctx(&hub, policy()).with_gts_publication_manifest_for_test(manifest))
        .await
        .expect("init with an admitted manifest");

    assert!(bound(&hub));
}
