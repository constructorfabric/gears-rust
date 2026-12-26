#![allow(clippy::expect_used, clippy::unwrap_used)]

//! What the gear publishes to types-registry, seeded by the real registry.
//!
//! The SDK submits the base ontology and the type-catalogue resource schema
//! (`graph_storage_sdk::gts`), the gear its permissions (`src/gts.rs`), to the
//! `toolkit-gts` inventory, and types-registry admits the whole inventory at
//! its own startup. One entry it refuses stops that startup -- and the
//! platform with it -- so the entries are proved here against the registry
//! itself rather than against what its rules are believed to be: every one
//! is admitted, every published schema is stored exactly as the gear
//! validates against it, and every permission names a resource type the
//! registry knows -- the policy-engine refuses a policy naming one it does not.

use std::sync::Arc;

// The permissions are submitted by the gear crate and the schemas by its SDK.
// The inventory only holds what the binary links, and nothing below names an
// item of the gear crate, so it is linked explicitly: a test that linked the
// SDK alone would find the schemas and none of the permissions.
use graph_storage as _;
use graph_storage_sdk::gts::published_schemas;
use toolkit::config::ConfigProvider;
use toolkit::contracts::{DatabaseCapability, SystemCapability};
use toolkit::runtime::{GearManager, GrpcInstallerStore, SystemContext};
use toolkit::{ClientHub, Gear, GearCtx};
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::{ConnectOpts, connect_db, legacy::DBProvider};
use types_registry::gear::TypesRegistryGear;
use types_registry_sdk::TypesRegistryClient;
use uuid::Uuid;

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

fn system() -> SystemContext {
    SystemContext::new(
        Uuid::new_v4(),
        Arc::new(GearManager::new()),
        Arc::new(GrpcInstallerStore::new()),
    )
}

/// The registry, initialised and seeded: its `post_init` admits the inventory
/// and fails when any entry is refused.
async fn seeded_registry(hub: &Arc<ClientHub>) -> TypesRegistryGear {
    let gear = TypesRegistryGear::default();
    let db = connect_db(
        "sqlite::memory:",
        ConnectOpts {
            max_conns: Some(1),
            min_conns: Some(1),
            ..Default::default()
        },
    )
    .await
    .expect("an in-memory database");
    run_migrations_for_testing(&db, gear.migrations())
        .await
        .expect("the registry's migrations apply");
    let ctx = GearCtx::new(
        "types-registry",
        Uuid::new_v4(),
        Arc::new(NoConfig),
        Arc::clone(hub),
        tokio_util::sync::CancellationToken::new(),
    )
    .with_db(DBProvider::new(db));
    gear.init(&ctx).await.expect("types-registry init");
    gear.legacy_finalize_after_application_init(&system())
        .await
        .expect("the registry admits the whole inventory, this gear's entries included");
    gear
}

#[tokio::test]
async fn the_registry_admits_the_base_ontology_and_the_permissions_as_published() {
    let hub = Arc::new(ClientHub::new());
    let _registry = seeded_registry(&hub).await;
    let client = hub
        .get::<dyn TypesRegistryClient>()
        .expect("the registry client is wired");

    for (type_id, raw) in published_schemas() {
        let stored = client
            .get_type_schema(type_id)
            .await
            .unwrap_or_else(|error| panic!("{type_id} is in the registry: {error}"));
        let published: serde_json::Value =
            serde_json::from_str(raw).expect("the embedded schema is JSON");
        assert_eq!(
            stored.raw_schema, published,
            "{type_id}: the registry holds the schema the gear validates against"
        );
    }

    for (name, resource, action) in PERMISSIONS {
        let id = format!("gts.cf.toolkit.authz.permission.v1~cf.core.graph.{name}.v1");
        let instance = client
            .get_instance(&id)
            .await
            .unwrap_or_else(|error| panic!("{id} is in the registry: {error}"));
        assert_eq!(instance.object["resource_type"], resource, "{id}");
        assert_eq!(instance.object["action"], action, "{id}");
        client
            .get_type_schema(resource)
            .await
            .unwrap_or_else(|error| {
                panic!("{id}: its resource type {resource} is in the registry: {error}")
            });
    }
}
