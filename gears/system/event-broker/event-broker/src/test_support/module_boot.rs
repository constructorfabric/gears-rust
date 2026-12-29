//! Booting the gear itself: a `GearCtx` the way the platform hands one to
//! `EventBrokerModule::init`, and `serve()` on a task of its own. For the
//! module tests in this crate and for the engine-matrix tests that boot a
//! cluster mode on a server gear database.

use std::sync::Arc;

use serde_json::json;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use toolkit::config::ConfigProvider;
use toolkit::{ClientHub, GearCtx};
use uuid::Uuid;

use super::GearDb;
use super::gear_db::MigratedGearDb;
use crate::EventBrokerModule;

/// The platform's configuration, fixed to one JSON document.
pub struct StaticConfigProvider {
    pub root: serde_json::Value,
}

impl ConfigProvider for StaticConfigProvider {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        self.root.get(gear)
    }
}

/// `gear_db` opened and migrated, as the platform hands it to `init()`. Keep
/// the returned value bound for as long as its pool (or a clone of it) is in
/// use: dropping it removes a `SQLite` file, best effort, as
/// [`GearDb::Sqlite`] says.
pub async fn migrated_gear_db(gear_db: &GearDb) -> MigratedGearDb {
    gear_db.migrated().await
}

/// A context for `mode`, with `db` attached and `extra` merged into the
/// `event-broker` config over a single memory backend routed for every topic.
///
/// Registers an empty `MockTypesRegistry` on `hub` as the
/// `PlatformTypesRegistryApi` the gear consumes (a test that seeds one
/// registers its own afterwards), and binds a `standalone` cache provider
/// under the `event-broker` cluster profile unless `hub` already resolves one.
pub async fn module_ctx(
    mode: &str,
    hub: Arc<ClientHub>,
    extra: &serde_json::Value,
    db: toolkit_db::legacy::DBProvider<toolkit_db::DbError>,
) -> GearCtx {
    hub.register::<dyn types_registry_sdk::PlatformTypesRegistryApi>(Arc::new(
        types_registry_sdk::testing_platform::MockTypesRegistry::new(),
    ));
    if hub.try_get::<dyn cluster_sdk::ClusterClient>().is_none() {
        // Bind the `event-broker` cluster profile through `cluster-sdk`'s stub
        // over a `standalone-cluster-plugin` cache, the way a consumer's tests
        // do - no cluster gear is linked. Tested on the client's presence, not
        // on `resolve()`: `resolve()` returns an unbound backend on an empty
        // hub rather than erring, so it would never take this branch.
        super::register_standalone_cluster_stub(&hub).await;
    }
    let mut cfg = json!({
        "event-broker": {
            "config": {
                "mode": mode,
                // `single_process` lets the cluster roles build memory: this
                // test process is the only one; harmless for `standalone`.
                "backends": { "main": {
                    "type": "gts.cf.core.events.backend.v1~cf.core.backend.memory.v1~",
                    "single_process": true,
                } },
                "backend_routing": { "gts.cf.core.events.topic.v1~": "main" },
                // Only load-bearing for cluster_ingest/cluster_delivery
                // (registration `init`-time validation); harmless for the other
                // two modes.
                "registration": { "advertise_addr": "127.0.0.1:8080" },
            }
        }
    });
    for (key, value) in extra.as_object().expect("extra config is an object") {
        cfg["event-broker"]["config"][key] = value.clone();
    }
    GearCtx::new(
        EventBrokerModule::MODULE_NAME,
        Uuid::new_v4(),
        Arc::new(StaticConfigProvider { root: cfg }),
        hub,
        CancellationToken::new(),
    )
    .with_db(db)
}

/// Runs `module`'s `serve()` on a task of its own until `cancel` fires.
pub fn spawn_serve(
    module: &Arc<EventBrokerModule>,
    cancel: &CancellationToken,
) -> JoinHandle<anyhow::Result<()>> {
    let module = Arc::clone(module);
    let cancel = cancel.clone();
    tokio::spawn(async move { module.serve(cancel).await })
}
