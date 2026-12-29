#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! The model-registry GTS publication against the real registry.
//!
//! The runtime publishes each gear's manifest before any application `init`.
//! This test builds the manifest the runtime builds for `model-registry` and
//! admits it through the registry's local client over an isolated database,
//! seeded with the platform permission base only, never the process-wide
//! inventory, so a document admits only through its owner's publication.

use model_registry::ModelRegistryGear;
use model_registry_sdk::{MODEL_RESOURCE_TYPE, PROVIDER_BASE_TYPE, PROVIDER_RESOURCE_TYPE};
use serde_json::{Value, json};
use toolkit::ConfigProvider;
use toolkit::gts_publication::{GtsManifest, GtsPublicationCapability};
use toolkit_security::PlatformSecurityContext;
use types_registry::testing::TestRegistry;
use types_registry_sdk::{
    EntityField, FieldSelection, GtsId, GtsTypeId, LifecycleStatus, PlatformTypesRegistryApiExt,
    PublisherContext, ReadOptions, Reconciliation,
};

const PERMISSION_BASE: &str = "gts.cf.toolkit.authz.permission.v1~";
const PERMISSION_PREFIX: &str = "gts.cf.toolkit.authz.permission.v1~cf.model_registry._.";

/// A whole-process configuration: `gears.<name>.config`.
struct Config(Value);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        self.0.get(gear)
    }
}

fn manifest(config: &Config) -> GtsManifest {
    ModelRegistryGear::default()
        .descriptor()
        .build_gts_manifest(config)
        .expect("the manifest builds")
}

/// The gear owns the provider base type, its two PDP resource types and its
/// permission catalogue, and they all admit on a registry that holds nothing
/// but the permission base.
#[tokio::test]
async fn the_model_registry_manifest_admits_on_an_isolated_registry() {
    let registry = TestRegistry::new(&[PERMISSION_BASE])
        .await
        .expect("registry with the permission base");
    let manifest = manifest(&Config(json!({ "model-registry": { "config": {} } })));
    assert_eq!(manifest.publisher_name(), "model-registry");
    assert_eq!(manifest.publisher_version(), env!("CARGO_PKG_VERSION"));

    let ids: Vec<&str> = manifest
        .documents()
        .iter()
        .map(|(id, _)| id.as_ref())
        .collect();
    let (permissions, types): (Vec<&str>, Vec<&str>) =
        ids.iter().partition(|id| id.starts_with(PERMISSION_PREFIX));
    assert_eq!(
        permissions.len(),
        11,
        "every permission is published: {ids:?}"
    );
    let mut expected = vec![
        PROVIDER_BASE_TYPE,
        PROVIDER_RESOURCE_TYPE,
        MODEL_RESOURCE_TYPE,
    ];
    expected.sort_unstable();
    assert_eq!(types, expected, "and these types, and nothing else");

    let cold = registry
        .publish_manifest(&manifest)
        .await
        .expect("model-registry admits");
    assert!(
        matches!(cold, Reconciliation::Reconciled(_)),
        "a cold registry admits the manifest: {cold:?}"
    );
    registry.verify_active(&manifest).await.unwrap();
    // Both collectors are published: the gear's own documents and the SDK's.
    for (krate, declarations) in [
        ("model-registry", model_registry::gts_declarations()),
        ("model-registry-sdk", model_registry_sdk::gts_declarations()),
    ] {
        assert!(!declarations.is_empty(), "{krate} declares GTS documents");
        for (id, _) in declarations {
            let status = registry
                .status(&GtsId::try_new(&id).unwrap())
                .await
                .unwrap_or_else(|error| panic!("{krate}: {id} is in the registry: {error}"));
            assert_eq!(status, LifecycleStatus::Active, "{krate}: {id}");
        }
    }

    // Publishing again submits nothing.
    let again = registry
        .publish_manifest(&manifest)
        .await
        .expect("model-registry admits");
    assert!(
        matches!(again, Reconciliation::UpToDate),
        "the same manifest is up to date: {again:?}"
    );
}

/// A provider plugin derives its type from the published base, and the
/// registry serves the envelope the gear validates provider settings against.
#[tokio::test]
async fn a_provider_type_derives_from_the_published_base() {
    let registry = TestRegistry::new(&[PERMISSION_BASE])
        .await
        .expect("registry with the permission base");
    registry
        .publish_manifest(&manifest(&Config(json!({}))))
        .await
        .expect("model-registry admits");

    let provider_type = format!("{PROVIDER_BASE_TYPE}cf.genai._.publication_test.v1~");
    let document = json!({
        "$id": format!("gts://{provider_type}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "type": "object",
        "allOf": [
            { "$ref": format!("gts://{PROVIDER_BASE_TYPE}") },
            {
                "type": "object",
                "properties": {
                    "provider_settings": {
                        "type": "object",
                        "properties": { "oagw_alias": { "type": "string" } },
                        "required": ["oagw_alias"]
                    }
                }
            }
        ]
    });
    registry
        .publish(
            PublisherContext {
                name: "a-provider-plugin".to_owned(),
                version: "1.0.0".parse().unwrap(),
            },
            &[(GtsId::try_new(&provider_type).unwrap(), document)],
        )
        .await
        .expect("a derived provider type admits");

    let schema = registry
        .platform()
        .get_type_schema(
            &PlatformSecurityContext::outbound_marker(),
            &GtsTypeId::try_new(&provider_type).unwrap(),
            ReadOptions::new().with_projection(FieldSelection::with(&[
                EntityField::Content,
                EntityField::ResolvedSchema,
            ])),
        )
        .await
        .expect("the derived type reads back");
    let validator = schema
        .compile_payload_validator()
        .expect("the resolved schema compiles");
    let envelope =
        |settings: Value| json!({ "gts_type": provider_type, "provider_settings": settings });
    validator
        .validate(&envelope(json!({ "oagw_alias": "openai" })))
        .expect("settings of the type pass");
    assert!(
        validator.validate(&envelope(json!({}))).is_err(),
        "settings missing the derived type's field are refused"
    );
}

/// The manifest is built from the crate collectors only: another
/// configuration publishes the same documents.
#[test]
fn the_manifest_does_not_depend_on_the_configuration() {
    let empty = manifest(&Config(json!({})));
    let configured = manifest(&Config(json!({
        "model-registry": { "config": { "chain_cache_ttl_seconds": 30 } }
    })));

    assert_eq!(empty.documents(), configured.documents());
}
