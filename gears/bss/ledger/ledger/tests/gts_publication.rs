#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! The ledger's GTS publication against the real registry.
//!
//! The runtime publishes each gear's manifest before any application `init`.
//! This test builds the manifest the runtime builds for `bss-ledger` and admits
//! it through the registry's local client over an isolated database — seeded
//! with the two platform base types only, never the process-wide inventory, so
//! a document admits only through its owner's publication. The publications
//! that depend on the ledger's (the rate-provider family) are tested in
//! `bss-rate-provider`.

use std::sync::Arc;

use sea_orm_migration::MigratorTrait;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::ConfigProvider;
use toolkit::gts_publication::GtsPublicationCapability;
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::{ConnectOpts, DBProvider, DbError, connect_db};
use toolkit_security::PlatformSecurityContext;
use types_registry::config::TypesRegistryConfig;
use types_registry::domain::admission::OperationDispatch;
use types_registry::domain::local_client::LocalClient;
use types_registry::domain::policy::RegistrationPolicy;
use types_registry::domain::registry_service::RegistryService;
use types_registry::infra::outbox::OutboxDispatch;
use types_registry_sdk::{
    GtsId, GtsInstanceId, GtsTypeId, LifecycleStatus, PlatformTypesRegistryApi,
    PlatformTypesRegistryApiExt, Publication, PublisherContext, ReadOptions,
};

use bss_ledger::module::BssLedgerGear;

const PERMISSION_BASE: &str = "gts.cf.toolkit.authz.permission.v1~";
const PLUGIN_BASE: &str = "gts.cf.toolkit.plugins.plugin.v1~";
const COMPOSITE_SPEC: &str = "gts.cf.toolkit.plugins.plugin.v1~cf.bss.rate_provider.plugin.v1~";

struct Registry {
    client: LocalClient,
    _outbox: Box<dyn std::any::Any + Send>,
}

/// A real registry over a fresh in-memory database holding only the platform
/// base types (`PluginV1`, `AuthzPermissionV1`).
async fn registry() -> Registry {
    let dsn = format!(
        "sqlite:file:bss-ledger-gts-{}?mode=memory&cache=shared",
        uuid::Uuid::new_v4()
    );
    let db = connect_db(
        &dsn,
        ConnectOpts {
            max_conns: Some(4),
            min_conns: Some(1),
            ..Default::default()
        },
    )
    .await
    .expect("connect admission database");
    let mut migrations = types_registry::infra::storage::Migrator::migrations();
    migrations.extend(
        toolkit_db::outbox::outbox_migrations_with_prefix(
            types_registry::infra::outbox::TABLE_PREFIX,
        )
        .expect("registry outbox prefix"),
    );
    run_migrations_for_testing(&db, migrations)
        .await
        .expect("registry and outbox migrations");
    let db: Arc<DBProvider<DbError>> = Arc::new(DBProvider::new(db));
    let dispatch = Arc::new(OutboxDispatch::new());
    let service = Arc::new(RegistryService::new(
        db.db(),
        Arc::new(types_registry::infra::storage::Repos),
        RegistrationPolicy::default(),
        TypesRegistryConfig::default(),
        Arc::clone(&dispatch) as Arc<dyn OperationDispatch>,
        Arc::new(types_registry::domain::ports::metrics::NoopMetrics),
    ));
    let outbox = types_registry::infra::outbox::start(db.db(), &service, &dispatch)
        .await
        .expect("start the admission outbox");
    let registry = Registry {
        client: LocalClient::new(service),
        _outbox: Box::new(outbox),
    };
    let bases: Vec<(GtsId, Value)> = toolkit_gts::all_inventory_type_schemas()
        .unwrap()
        .into_iter()
        .filter_map(|schema| {
            let id = schema["$id"].as_str()?.strip_prefix("gts://")?.to_owned();
            [PERMISSION_BASE, PLUGIN_BASE]
                .contains(&id.as_str())
                .then(|| (GtsId::try_new(&id).unwrap(), schema))
        })
        .collect();
    assert_eq!(bases.len(), 2, "both platform base types are linked");
    admit(&registry, "platform-bases", &bases)
        .await
        .expect("the platform base types admit");
    registry
}

fn publisher(name: &str) -> PublisherContext {
    PublisherContext {
        name: name.to_owned(),
        version: "0.1.0".parse().expect("version"),
    }
}

/// Publish `desired` under `name` the way the runtime does
/// (`Publication::publish`, its startup budget included: an instance submitted
/// before another publisher's type is admitted can wait for the registry
/// outbox's redelivery, tens of seconds).
async fn admit(registry: &Registry, name: &str, desired: &[(GtsId, Value)]) -> anyhow::Result<()> {
    Publication::new(&registry.client, publisher(name), desired.to_vec())
        .publish(&CancellationToken::new())
        .await
        .map(|_| ())
        .map_err(anyhow::Error::new)
}

/// A whole-process configuration: `gears.<name>.config`.
struct Config(Value);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        self.0.get(gear)
    }
}

/// The ledger's own configuration: its manifest reads none of it.
fn ledger_config() -> Config {
    Config(json!({ "bss-ledger": { "config": {} } }))
}

fn manifest(gear: &dyn GtsPublicationCapability, config: &Config) -> Vec<(GtsId, Value)> {
    gear.descriptor()
        .build_gts_manifest(config)
        .expect("the manifest builds")
        .documents()
        .to_vec()
}

async fn is_active(registry: &Registry, id: &GtsId) -> bool {
    let api: &dyn PlatformTypesRegistryApi = &registry.client;
    let ctx = PlatformSecurityContext::outbound_marker();
    if id.is_type() {
        api.get_type_schema(
            &ctx,
            &GtsTypeId::try_new(id.as_ref()).unwrap(),
            ReadOptions::default(),
        )
        .await
        .is_ok_and(|t| t.lifecycle_status == LifecycleStatus::Active)
    } else {
        api.get_instance(
            &ctx,
            &GtsInstanceId::try_new(id.as_ref()).unwrap(),
            ReadOptions::default(),
        )
        .await
        .is_ok_and(|i| i.lifecycle_status == LifecycleStatus::Active)
    }
}

/// The ledger owns its permission catalog, the composite plugin spec and its
/// authz-label stub schemas, and they all admit on a registry that holds
/// nothing but the platform bases.
#[tokio::test]
async fn the_ledger_manifest_admits_on_an_isolated_registry() {
    let registry = registry().await;
    let ledger = manifest(&BssLedgerGear::default(), &ledger_config());
    let ids: Vec<&str> = ledger.iter().map(|(id, _)| id.as_ref()).collect();
    assert!(ids.contains(&COMPOSITE_SPEC), "{ids:?}");
    assert_eq!(
        ids.iter()
            .filter(|id| id.starts_with(PERMISSION_BASE))
            .count(),
        25,
        "every ledger permission is published"
    );
    for label in bss_ledger::authz::labels::ALL {
        assert!(ids.contains(label), "label {label} is published: {ids:?}");
    }

    admit(&registry, "bss-ledger", &ledger)
        .await
        .expect("the ledger manifest admits");
    for (id, _) in &ledger {
        assert!(is_active(&registry, id).await, "{id:?} is active");
    }
}
