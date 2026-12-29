#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! The crate's GTS declarations against the real registry.
//!
//! No gear publishes this crate yet: the LLM Gateway gear will list it in its
//! `gts_publication`. Until then this test stands in for that publication. It
//! admits the crate collector on an isolated registry that holds the plugin
//! base only, never the process-wide inventory.

use gts::{GtsSchema, GtsTypeId};
use llm_gateway_sdk::LlmGatewayProviderPluginSpecV1;
use serde_json::Value;
use toolkit::gts::PluginV1;
use types_registry::testing::TestRegistry;
use types_registry_sdk::{GtsId, LifecycleStatus, PublisherContext, Reconciliation};

const PLUGIN_BASE: &str = "gts.cf.toolkit.plugins.plugin.v1~";
const SPEC: &str = "gts.cf.toolkit.plugins.plugin.v1~cf.llmgw.provider.plugin.v1~";

fn publisher() -> PublisherContext {
    PublisherContext {
        name: "llm-gateway-sdk-tests".to_owned(),
        version: env!("CARGO_PKG_VERSION").parse().unwrap(),
    }
}

fn declarations() -> Vec<(GtsId, Value)> {
    llm_gateway_sdk::gts_declarations()
        .into_iter()
        .map(|(id, document)| {
            (
                GtsId::try_new(&id).unwrap(),
                serde_json::from_str(&document).unwrap(),
            )
        })
        .collect()
}

/// The collector holds the provider plugin spec and nothing else: a document a
/// linked crate declares, such as model-registry-sdk's provider base, is
/// published by its own gear.
#[test]
fn the_crate_declares_exactly_the_provider_plugin_spec() {
    let ids: Vec<String> = llm_gateway_sdk::gts_declarations()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(ids, [SPEC]);
    assert_eq!(LlmGatewayProviderPluginSpecV1::TYPE_ID, SPEC);
}

#[tokio::test]
async fn the_declarations_admit_and_a_provider_plugin_instance_follows() {
    let registry = TestRegistry::new(&[PLUGIN_BASE])
        .await
        .expect("a registry with the plugin base");
    let declarations = declarations();

    let cold = registry
        .publish(publisher(), &declarations)
        .await
        .expect("the declarations admit");
    assert!(matches!(cold, Reconciliation::Reconciled(_)), "{cold:?}");
    let spec = GtsId::try_new(SPEC).unwrap();
    assert_eq!(
        registry.status(&spec).await.expect("the spec is stored"),
        LifecycleStatus::Active
    );

    let again = registry
        .publish(publisher(), &declarations)
        .await
        .expect("the declarations admit again");
    assert!(matches!(again, Reconciliation::UpToDate), "{again:?}");

    // What a provider plugin publishes: an instance of the admitted spec.
    let id =
        LlmGatewayProviderPluginSpecV1::gts_make_instance_id("cf.builtin.openai_test.plugin.v1");
    let instance = PluginV1::<LlmGatewayProviderPluginSpecV1> {
        id: id.clone(),
        vendor: "constructorfabric".to_owned(),
        priority: 100,
        properties: LlmGatewayProviderPluginSpecV1 {
            provider_type: GtsTypeId::new("gts.cf.genai.model.provider.v1~cf.genai._.openai.v1~"),
            tool_namespace: "openai".to_owned(),
        },
    };
    let id = GtsId::try_new(id.as_ref()).unwrap();
    registry
        .publish(
            publisher(),
            &[(id.clone(), serde_json::to_value(&instance).unwrap())],
        )
        .await
        .expect("a provider plugin instance admits");
    assert_eq!(
        registry.status(&id).await.expect("the instance is stored"),
        LifecycleStatus::Active
    );
}
