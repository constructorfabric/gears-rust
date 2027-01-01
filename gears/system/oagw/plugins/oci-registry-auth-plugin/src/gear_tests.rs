use serde_json::json;
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit::config::ConfigProvider;
use toolkit::gts_publication::GtsPublicationCapability;
use uuid::Uuid;

use super::*;

struct Config(serde_json::Value);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        self.0.get(gear)
    }
}

fn config(gear: &serde_json::Value) -> Config {
    Config(json!({ OciRegistryAuthPlugin::MODULE_NAME: { "config": gear } }))
}

/// Run `init` with `gear` as the configuration, under an admitted manifest.
async fn init(gear: serde_json::Value) -> anyhow::Result<Option<Arc<dyn AuthPlugin>>> {
    let hub = Arc::new(ClientHub::new());
    let manifest = OciRegistryAuthPlugin
        .descriptor()
        .build_gts_manifest(&config(&gear))?;
    let ctx = GearCtx::new(
        OciRegistryAuthPlugin::MODULE_NAME,
        Uuid::new_v4(),
        Arc::new(config(&gear)),
        Arc::clone(&hub),
        CancellationToken::new(),
    )
    .with_gts_publication_manifest_for_test(Arc::new(manifest));
    OciRegistryAuthPlugin.init(&ctx).await?;
    Ok(hub.try_get_scoped::<dyn AuthPlugin>(&ClientScope::gts_id(INSTANCE_ID)))
}

#[test]
fn the_manifest_is_the_plugin_instance() {
    let manifest = OciRegistryAuthPlugin
        .descriptor()
        .build_gts_manifest(&config(&json!({})))
        .unwrap();
    let ids: Vec<&str> = manifest
        .documents()
        .iter()
        .map(|(id, _)| id.as_ref())
        .collect();
    assert_eq!(ids, [INSTANCE_ID]);
    assert_eq!(manifest.documents()[0].1["id"], INSTANCE_ID);
}

#[tokio::test]
async fn init_binds_the_plugin_with_the_configured_hosts() {
    let plugin = init(json!({ "allowed_token_hosts": ["auth.example.com"] }))
        .await
        .unwrap()
        .expect("bound");
    let upstream = |endpoint: &str| {
        [
            ("token_endpoint", endpoint),
            ("username_ref", "cred://u"),
            ("password_ref", "cred://p"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .into()
    };
    plugin
        .validate_config(&upstream("https://auth.example.com/token"))
        .unwrap();
    assert!(
        plugin
            .validate_config(&upstream("https://evil.example.com/token"))
            .is_err()
    );
}

#[tokio::test]
async fn the_defaults_start_and_allow_no_host() {
    assert!(init(json!({})).await.unwrap().is_some());
}

#[tokio::test]
async fn an_unusable_configuration_stops_the_start() {
    let not_pem = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(not_pem.path(), "not pem").unwrap();
    for bad in [
        json!({ "allowed_token_hosts": ["https://auth.example.com"] }),
        json!({ "token_timeout_secs": 0 }),
        json!({ "cache_capacity": 0 }),
        json!({ "ca_file": "/nonexistent/ca.pem" }),
        json!({ "ca_file": not_pem.path() }),
        json!({ "allowed_hosts": [] }),
    ] {
        assert!(init(bad.clone()).await.is_err(), "{bad}");
    }
}
