#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! The registry seeds itself from the documents linked into its process. Those of a gear
//! disabled by `gears.<name>.enabled: false` are linked too, but the gear publishes nothing.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::GearCtx;
use toolkit::client_hub::ClientHub;
use toolkit::config::ConfigProvider;
use toolkit::contracts::{DatabaseCapability, Gear, RunnableCapability, SystemCapability};
use toolkit::gts_publication::GtsPublicationCapability;
use toolkit::registry::RegistryBuilder;
use toolkit::runtime::{DbOptions, DependencyChecker, HostRuntime};
use toolkit_gts::gts_id;
use toolkit_security::PlatformSecurityContext;
use types_registry::gear::TypesRegistryGear;
use types_registry_sdk::{
    BatchGetEntitiesRequest, EntityKey, EntityLookup, PlatformTypesRegistryApi, Projection,
};

#[path = "it/common/mod.rs"]
mod common;

toolkit_gts::declare_gts_inventory!();

const REGISTRY: &str = "types-registry";
const PUBLISHER: &str = "switched-publisher";

/// Declared by this crate, the crate of the publishing gear.
const OWN: &str = gts_id!("cf.toolkit.authz.permission.v1~cf.core.disabled_seed.read.v1");
/// Declared by a library, whatever the gear's switch says.
const SHARED: &str = gts_id!("cf.toolkit.authz.permission.v1~");

toolkit_gts::local::gts_instance_raw!({
    "id": gts_id!("cf.toolkit.authz.permission.v1~cf.core.disabled_seed.read.v1"),
    "resource_type": "gts.cf.core.disabled_seed.thing.v1~",
    "action": "read",
    "display_name": "Read things",
});

#[toolkit::gear(name = "switched-publisher", gts_publication(crates = [crate]))]
#[derive(Default)]
pub struct SwitchedPublisher;

#[async_trait]
impl Gear for SwitchedPublisher {
    async fn init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        Ok(())
    }
}

struct Config(HashMap<String, Value>);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear_name: &str) -> Option<&Value> {
        self.0.get(gear_name)
    }
}

/// Boot a host whose `switched-publisher` has the given switch; whether the database holds
/// each id once the host is ready.
async fn stored(enabled: bool, ids: [&str; 2]) -> [bool; 2] {
    let dir = common::TestDir::new("tr-disabled-seed");
    // The raw path: gear config takes no percent-escapes, unlike `sqlite_file_dsn`.
    let database_file = dir.path().join("registry.db");
    let sections = HashMap::from([
        (
            REGISTRY.to_owned(),
            json!({ "database": {
                "engine": "sqlite",
                "path": std::path::absolute(&database_file)
                    .expect("absolute SQLite test path")
                    .to_str()
                    .expect("SQLite test path is UTF-8")
                    .to_owned(),
                "pool": { "max_conns": 4 },
            } }),
        ),
        (PUBLISHER.to_owned(), json!({ "enabled": enabled })),
    ]);
    let figment = figment::Figment::new().merge(figment::providers::Serialized::defaults(
        json!({ "gears": sections }),
    ));
    let db_manager = toolkit_db::DbManager::from_figment(figment, dir.path().to_path_buf())
        .expect("database manager");
    // Without the registry's REST routes, which need a REST host.
    let mut builder = RegistryBuilder::default();
    let lifecycle = Arc::new(TypesRegistryGear::default().into_gear());
    let gear = lifecycle.inner_arc();
    builder.register_core_with_meta(REGISTRY, &[], gear.clone() as Arc<dyn Gear>);
    builder.register_db_with_meta(REGISTRY, gear.clone() as Arc<dyn DatabaseCapability>);
    builder.register_system_with_meta(REGISTRY, gear as Arc<dyn SystemCapability>);
    builder.register_stateful_with_meta(REGISTRY, lifecycle as Arc<dyn RunnableCapability>);
    let publisher = Arc::new(SwitchedPublisher);
    builder.register_core_with_meta(PUBLISHER, &[], publisher.clone() as Arc<dyn Gear>);
    builder.register_gts_publication_with_meta(
        PUBLISHER,
        publisher as Arc<dyn GtsPublicationCapability>,
    );

    let hub = Arc::new(ClientHub::default());
    let cancel = CancellationToken::new();
    let runtime = HostRuntime::new(
        builder.build_topo_sorted().expect("registry"),
        Arc::new(Config(sections)),
        DbOptions::Manager(Arc::new(db_manager)),
        Arc::clone(&hub),
        cancel.clone(),
        uuid::Uuid::new_v4(),
        None,
    );
    let checker = hub.get::<DependencyChecker>().expect("readiness");
    let host = tokio::spawn(runtime.run_gear_phases());
    // A bound for a hang only: a loaded machine boots slowly.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let unresolved = checker.unresolved_deps();
        if unresolved.is_empty() {
            break;
        }
        assert!(
            !host.is_finished(),
            "the host stopped before it was ready: {:?}",
            host.await
        );
        assert!(
            tokio::time::Instant::now() < deadline,
            "the host is not ready, waiting for {unresolved:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let platform = hub
        .get::<dyn PlatformTypesRegistryApi>()
        .expect("the platform API");
    let mut found = [false; 2];
    for (id, found) in ids.iter().zip(&mut found) {
        let answer = platform
            .batch_get_entities(
                &PlatformSecurityContext::outbound_marker(),
                BatchGetEntitiesRequest {
                    items: vec![EntityKey::GtsId(gts::GtsId::try_new(id).unwrap()).into()],
                    projection: Projection::Default,
                    fresh: true,
                },
            )
            .await
            .expect("read");
        *found = matches!(answer.0.values().next(), Some(EntityLookup::Found { .. }));
    }

    cancel.cancel();
    host.await.expect("host task").expect("a clean shutdown");
    found
}

#[tokio::test]
async fn a_disabled_gears_own_documents_are_not_seeded() {
    assert_eq!(stored(true, [OWN, SHARED]).await, [true, true]);
    assert_eq!(stored(false, [OWN, SHARED]).await, [false, true]);
}
