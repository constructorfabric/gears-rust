#![allow(clippy::expect_used, clippy::unwrap_used)]

//! What the gear publishes to types-registry, admitted by the real registry.
//!
//! The runtime publishes the gear's manifest before any application `init`:
//! the base ontology and the authorization resource schemas the SDK declares
//! (`graph_storage_sdk::gts`) and the gear's permissions (`src/gts.rs`). One
//! document the registry refuses stops the gear's startup, so they are proved
//! here against the registry itself rather than against what its rules are
//! believed to be: every one is admitted on a registry that holds nothing but
//! the permission base, every published schema is stored exactly as the gear
//! validates against it, and every permission names a resource type the
//! registry knows -- the policy-engine refuses a policy naming one it does not.

use graph_storage::GraphStorage;
use graph_storage_sdk::gts::published_schemas;
use gts::{GtsInstanceId, GtsTypeId};
use toolkit::ConfigProvider;
use toolkit::gts_publication::{GtsManifest, GtsPublicationCapability};
use toolkit_security::PlatformSecurityContext;
use types_registry::testing::TestRegistry;
use types_registry_sdk::{
    EntityField, FieldSelection, LifecycleStatus, PlatformTypesRegistryApiExt, ReadOptions,
    Reconciliation,
};

const PERMISSION_BASE: &str = "gts.cf.toolkit.authz.permission.v1~";

/// The permissions `src/gts.rs` declares, one per resource and action the PEP
/// checks.
const PERMISSIONS: [(&str, &str, &str); 7] = [
    ("node_read", graph_storage_sdk::gts::NODE_RESOURCE, "read"),
    ("node_write", graph_storage_sdk::gts::NODE_RESOURCE, "write"),
    (
        "node_delete",
        graph_storage_sdk::gts::NODE_RESOURCE,
        "delete",
    ),
    ("node_purge", graph_storage_sdk::gts::NODE_RESOURCE, "purge"),
    ("type_read", graph_storage_sdk::gts::TYPE_RESOURCE, "read"),
    ("type_admin", graph_storage_sdk::gts::TYPE_RESOURCE, "admin"),
    (
        "tenant_offboard",
        graph_storage_sdk::gts::TENANT_RESOURCE,
        "offboard",
    ),
];

struct NoConfig;

impl ConfigProvider for NoConfig {
    fn get_gear_config(&self, _gear_name: &str) -> Option<&serde_json::Value> {
        None
    }
}

/// The manifest the runtime publishes for the gear. It reads no configuration.
fn manifest() -> GtsManifest {
    GraphStorage::default()
        .descriptor()
        .build_gts_manifest(&NoConfig)
        .expect("the manifest builds")
}

fn permission_id(name: &str) -> String {
    format!("{PERMISSION_BASE}cf.core.graph.{name}.v1")
}

/// Both crate collectors reach the manifest, and nothing else does.
#[test]
fn the_manifest_holds_the_sdk_schemas_and_the_gear_permissions() {
    let manifest = manifest();
    assert_eq!(manifest.publisher_name(), "graph-storage");
    assert_eq!(manifest.publisher_version(), env!("CARGO_PKG_VERSION"));

    let mut published: Vec<String> = manifest
        .documents()
        .iter()
        .map(|(id, _)| id.as_ref().to_owned())
        .collect();
    published.sort();
    let mut expected: Vec<String> = published_schemas()
        .map(|(id, _)| id.to_owned())
        .chain(PERMISSIONS.map(|(name, ..)| permission_id(name)))
        .collect();
    expected.sort();
    assert_eq!(published, expected);
}

#[tokio::test]
async fn the_registry_admits_the_base_ontology_and_the_permissions_as_published() {
    let registry = TestRegistry::new(&[PERMISSION_BASE])
        .await
        .expect("a registry with the permission base");
    let manifest = manifest();

    let cold = registry
        .publish_manifest(&manifest)
        .await
        .expect("the registry admits the publication");
    assert!(
        matches!(cold, Reconciliation::Reconciled(_)),
        "a cold registry admits the manifest: {cold:?}"
    );
    registry.verify_active(&manifest).await.unwrap();

    let platform = registry.platform();
    let ctx = PlatformSecurityContext::outbound_marker();
    let content =
        || ReadOptions::new().with_projection(FieldSelection::with(&[EntityField::Content]));

    for (type_id, raw) in published_schemas() {
        let stored = platform
            .get_type_schema(&ctx, &GtsTypeId::try_new(type_id).unwrap(), content())
            .await
            .unwrap_or_else(|error| panic!("{type_id} is in the registry: {error}"));
        assert_eq!(
            stored.lifecycle_status,
            LifecycleStatus::Active,
            "{type_id}"
        );
        let published: serde_json::Value =
            serde_json::from_str(raw).expect("the embedded schema is JSON");
        assert_eq!(
            stored.content,
            Some(published),
            "{type_id}: the registry holds the schema the gear validates against"
        );
    }

    for (name, resource, action) in PERMISSIONS {
        let id = permission_id(name);
        let instance = platform
            .get_instance(&ctx, &GtsInstanceId::try_new(&id).unwrap(), content())
            .await
            .unwrap_or_else(|error| panic!("{id} is in the registry: {error}"));
        let object = instance.content.expect("the content was selected");
        assert_eq!(object["resource_type"], resource, "{id}");
        assert_eq!(object["action"], action, "{id}");
        platform
            .get_type_schema(&ctx, &GtsTypeId::try_new(resource).unwrap(), content())
            .await
            .unwrap_or_else(|error| {
                panic!("{id}: its resource type {resource} is in the registry: {error}")
            });
    }

    let again = registry
        .publish_manifest(&manifest)
        .await
        .expect("the registry admits the publication again");
    assert!(
        matches!(again, Reconciliation::UpToDate),
        "the same manifest is up to date: {again:?}"
    );
}
