#![allow(clippy::expect_used)]
//! The crate's GTS declarations against the real registry, on an isolated
//! database that holds the plugin base only, never the process-wide inventory.

use std::path::Path;

use quota_resolver_sdk::QuotaResolverPluginSpecV1;
use quota_resolver_sdk::gts::{
    QUOTA_METRIC_TYPE_ID, QUOTA_SUBJECT_TYPE_ID, QUOTA_TENANT_SUBJECT_TYPE_ID,
};
use serde_json::{Value, json};
use toolkit_gts::GtsSchema;
use types_registry::config::TypesRegistryConfig;
use types_registry::testing::TestRegistry;
use types_registry_sdk::{GtsId, LifecycleStatus, PublisherContext, Reconciliation};

const PLUGIN_BASE: &str = "gts.cf.toolkit.plugins.plugin.v1~";
const EXAMPLES: [&str; 3] = [
    "gts.cf.core.quota.subj.v1~acme.core.quota.user.v1~",
    "gts.cf.core.quota.metric.v1~cf.genai.llm_gateway.ai_requests.v1~",
    "gts.cf.core.quota.metric.v1~cf.genai.llm_gateway.ai_tokens_input.v1~",
];

fn gts_id(id: &str) -> GtsId {
    GtsId::try_new(id).expect("a GTS id")
}

fn publisher(name: &str) -> PublisherContext {
    PublisherContext {
        name: name.to_owned(),
        version: env!("CARGO_PKG_VERSION").parse().expect("a version"),
    }
}

/// The documented user subject type belongs to vendor `acme`, which a registry
/// admits only where its operator opened the namespace.
fn registry_config() -> TypesRegistryConfig {
    serde_json::from_value(json!({
        "registration_policy": {
            "gts.cf.core.quota.subj.v1~acme.*": { "allowed_vendors": ["acme"] }
        }
    }))
    .expect("a registry configuration")
}

/// What the quota-resolver gear publishes for this crate.
fn declarations() -> Vec<(GtsId, Value)> {
    quota_resolver_sdk::gts_declarations()
        .into_iter()
        .map(|(id, document)| {
            let document = serde_json::from_str(&document).expect("a declaration is JSON");
            (gts_id(&id), document)
        })
        .collect()
}

fn example(type_id: &str) -> (GtsId, Value) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../docs/schemas/examples")
        .join(format!("{type_id}.schema.json"));
    let text = std::fs::read_to_string(&path).expect("read example");
    let document = serde_json::from_str(&text).expect("example is JSON");
    (gts_id(type_id), document)
}

#[tokio::test]
async fn the_bases_and_the_documented_examples_are_admitted() {
    let registry = TestRegistry::with_config(&[PLUGIN_BASE], registry_config())
        .await
        .expect("a registry with the plugin base");

    // The examples derive from the bases, so their owners publish after the gear.
    let examples: Vec<(GtsId, Value)> = EXAMPLES.into_iter().map(example).collect();
    for (owner, documents) in [
        ("quota-resolver", declarations()),
        ("quota-type-owner", examples),
    ] {
        let cold = registry
            .publish(publisher(owner), &documents)
            .await
            .unwrap_or_else(|error| panic!("{owner} admits: {error:#}"));
        assert!(
            matches!(cold, Reconciliation::Reconciled(_)),
            "{owner}: {cold:?}"
        );
        let again = registry
            .publish(publisher(owner), &documents)
            .await
            .unwrap_or_else(|error| panic!("{owner} admits again: {error:#}"));
        assert!(
            matches!(again, Reconciliation::UpToDate),
            "{owner}: {again:?}"
        );
    }

    for type_id in [
        QuotaResolverPluginSpecV1::TYPE_ID,
        QUOTA_SUBJECT_TYPE_ID,
        QUOTA_TENANT_SUBJECT_TYPE_ID,
        QUOTA_METRIC_TYPE_ID,
    ]
    .into_iter()
    .chain(EXAMPLES)
    {
        let status = registry
            .status(&gts_id(type_id))
            .await
            .unwrap_or_else(|error| panic!("{type_id} is registered: {error}"));
        assert_eq!(status, LifecycleStatus::Active, "{type_id}");
    }
}
