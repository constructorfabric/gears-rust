//! The GTS documents of the resolver and of the static plugin against the real types
//! registry.
//!
//! The runtime publishes the manifest of each gear before any `init`. The mock of the
//! registry stores every document without a check. Here the registry itself admits them,
//! with an isolated database that has only the base type of all plugins.
#![allow(clippy::expect_used)]

use identity_resolver::gear::IdentityResolver;
use serde_json::{Value, json};
use static_identity_plugin::gear::StaticIdentityPlugin;
use toolkit::ConfigProvider;
use toolkit::gts_publication::{GtsManifest, GtsPublicationCapability};
use types_registry::testing::TestRegistry;

const PLUGIN_BASE: &str = "gts.cf.toolkit.plugins.plugin.v1~";
const PLUGIN_TYPE: &str = "gts.cf.toolkit.plugins.plugin.v1~cf.core.identity_resolver.plugin.v1~";

struct Config(Value);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        self.0.get(gear)
    }
}

fn manifest(gear: &dyn GtsPublicationCapability) -> GtsManifest {
    let config = Config(json!({ "static-identity-plugin": { "config": { "users": [] } } }));
    gear.descriptor()
        .build_gts_manifest(&config)
        .expect("the manifest builds")
}

/// Both publish at the same time, as in a process. The instance of the plugin waits for
/// the type, which the resolver owns.
#[tokio::test]
async fn the_registry_admits_the_type_of_the_resolver_and_the_instance_of_the_plugin() {
    let registry = TestRegistry::new(&[PLUGIN_BASE])
        .await
        .expect("a registry with the base type");
    let resolver = manifest(&IdentityResolver::default());
    let plugin = manifest(&StaticIdentityPlugin);
    let ids = |manifest: &GtsManifest| -> Vec<String> {
        let ids = manifest.documents().iter();
        ids.map(|(id, _)| id.as_ref().to_owned()).collect()
    };
    assert_eq!(ids(&resolver), [PLUGIN_TYPE]);
    let instance = format!("{PLUGIN_TYPE}cf.builtin.static_identity_resolver.plugin.v1");
    assert_eq!(ids(&plugin), [instance]);

    let (of_the_resolver, of_the_plugin) = tokio::join!(
        registry.publish_manifest(&resolver),
        registry.publish_manifest(&plugin)
    );

    of_the_resolver.expect("the type is admitted");
    of_the_plugin.expect("the instance is admitted");
    for manifest in [&resolver, &plugin] {
        let active = registry.verify_active(manifest).await;
        active.expect("every document is active");
    }
}
