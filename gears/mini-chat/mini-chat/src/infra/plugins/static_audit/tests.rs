//! Publication and binding: the runtime publishes the configured instance
//! before `init`, and `init` binds the plugin to it without a registry client.

use std::sync::Arc;

use serde_json::json;
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::ClientScope;
use toolkit::config::ConfigProvider;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationCapability as _;
use toolkit::{ClientHub, Gear, GearCtx};
use uuid::Uuid;

use mini_chat_sdk::{MiniChatAuditPluginClientV1, MiniChatAuditPluginSpecV1};

use super::gear::{INSTANCE_SUFFIX, StaticMiniChatAuditPlugin};

struct Config(serde_json::Value);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        self.0.get(gear)
    }
}

fn acme() -> Config {
    Config(json!({
        "static-mini-chat-audit-plugin": { "config": { "vendor": "acme", "priority": 7 } }
    }))
}

fn instance() -> (String, serde_json::Value) {
    let (id, document) =
        PluginV1::<MiniChatAuditPluginSpecV1>::build_registration(INSTANCE_SUFFIX, "acme", 7)
            .expect("instance");
    (id.to_string(), document)
}

fn ctx(hub: &Arc<ClientHub>) -> GearCtx {
    GearCtx::new(
        StaticMiniChatAuditPlugin::MODULE_NAME,
        Uuid::from_u128(1),
        Arc::new(acme()),
        Arc::clone(hub),
        CancellationToken::new(),
    )
}

#[test]
fn the_manifest_is_the_configured_instance() {
    let manifest = StaticMiniChatAuditPlugin::default()
        .descriptor()
        .build_gts_manifest(&acme())
        .expect("manifest");

    let (id, document) = instance();
    assert_eq!(
        manifest.documents(),
        [(
            types_registry_sdk::GtsId::try_new(&id).expect("id"),
            document
        )]
    );
}

#[tokio::test]
async fn init_without_an_admitted_manifest_fails_and_leaves_the_gear_uninitialized() {
    let hub = Arc::new(ClientHub::new());
    let plugin = StaticMiniChatAuditPlugin::default();

    assert!(plugin.init(&ctx(&hub)).await.is_err());
    assert!(
        hub.try_get_scoped::<dyn MiniChatAuditPluginClientV1>(&ClientScope::gts_id(&instance().0))
            .is_none()
    );

    let manifest = plugin
        .descriptor()
        .build_gts_manifest(&acme())
        .expect("manifest");
    plugin
        .init(&ctx(&hub).with_gts_publication_manifest_for_test(Arc::new(manifest)))
        .await
        .expect("init after a failed one");
    assert!(
        hub.try_get_scoped::<dyn MiniChatAuditPluginClientV1>(&ClientScope::gts_id(&instance().0))
            .is_some(),
        "bound without a registry client"
    );
}

/// A second `init` is refused before it binds anything: the live client
/// stays installed.
#[tokio::test]
async fn a_second_init_is_refused_and_keeps_the_live_client() {
    let hub = Arc::new(ClientHub::new());
    let plugin = StaticMiniChatAuditPlugin::default();
    let manifest = Arc::new(
        plugin
            .descriptor()
            .build_gts_manifest(&acme())
            .expect("manifest"),
    );
    plugin
        .init(&ctx(&hub).with_gts_publication_manifest_for_test(Arc::clone(&manifest)))
        .await
        .expect("init");
    let scope = ClientScope::gts_id(&instance().0);
    let live = hub
        .try_get_scoped::<dyn MiniChatAuditPluginClientV1>(&scope)
        .expect("bound");

    assert!(
        plugin
            .init(&ctx(&hub).with_gts_publication_manifest_for_test(manifest))
            .await
            .is_err()
    );

    let after = hub
        .try_get_scoped::<dyn MiniChatAuditPluginClientV1>(&scope)
        .expect("still bound");
    assert!(
        Arc::ptr_eq(&live, &after),
        "the live client is not replaced"
    );
}
