#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! Construct's GTS publication against the real registry.
//!
//! The runtime publishes each gear's manifest before any application `init`.
//! This test builds the manifest the runtime builds for `construct` and admits
//! it through the registry's local client over an isolated database, seeded
//! with the platform permission base only, never the process-wide inventory,
//! so a document admits only through its owner's publication.
//!
//! The manifest reads no configuration: it is the two crate collectors
//! (`construct` and `construct-sdk`), so it is the same under every
//! configuration.

use std::sync::Arc;

use sea_orm_migration::MigratorTrait;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::ConfigProvider;
use toolkit::gts_publication::{GtsManifest, GtsPublicationCapability};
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
    PlatformTypesRegistryApiExt, Publication, PublisherContext, ReadOptions, Reconciliation,
};

use construct::ConstructGear;

const PERMISSION_BASE: &str = "gts.cf.toolkit.authz.permission.v1~";

struct Registry {
    client: LocalClient,
    _outbox: Box<dyn std::any::Any + Send>,
}

/// A real registry over a fresh in-memory database holding only the platform
/// permission base type (`AuthzPermissionV1`).
async fn registry() -> Registry {
    let dsn = format!(
        "sqlite:file:construct-gts-{}?mode=memory&cache=shared",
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
            (id == PERMISSION_BASE).then(|| (GtsId::try_new(&id).unwrap(), schema))
        })
        .collect();
    assert_eq!(bases.len(), 1, "the permission base type is linked");
    admit(&registry, "platform-bases", &bases)
        .await
        .expect("the permission base type admits");
    registry
}

fn publisher(name: &str) -> PublisherContext {
    PublisherContext {
        name: name.to_owned(),
        version: "0.1.0".parse().expect("version"),
    }
}

/// Publish `desired` under `name` the way the runtime does.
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

fn manifest(config: &Config) -> GtsManifest {
    ConstructGear::default()
        .descriptor()
        .build_gts_manifest(config)
        .expect("the manifest builds")
}

/// Publish the gear's manifest under its own publisher, as the runtime does.
async fn publish(registry: &Registry, manifest: &GtsManifest) -> Reconciliation {
    Publication::from_manifest(
        &registry.client,
        manifest.publisher_name(),
        manifest.publisher_version(),
        manifest.documents(),
    )
    .expect("the publisher version parses")
    .publish(&CancellationToken::new())
    .await
    .expect("the construct manifest admits")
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

/// Construct owns the connector record types and its permission catalogue,
/// and they all admit on a registry that holds nothing but the permission
/// base.
#[tokio::test]
async fn the_construct_manifest_admits_on_an_isolated_registry() {
    let registry = registry().await;
    let manifest = manifest(&Config(json!({ "construct": { "config": {} } })));
    assert_eq!(manifest.publisher_name(), "construct");
    assert_eq!(manifest.publisher_version(), env!("CARGO_PKG_VERSION"));
    let documents = manifest.documents();
    let ids: Vec<&str> = documents.iter().map(|(id, _)| id.as_ref()).collect();
    for record_type in construct_sdk::gts::RECORD_TYPES {
        assert!(
            ids.contains(&record_type),
            "{record_type} is published: {ids:?}"
        );
    }
    assert_eq!(
        ids.iter()
            .filter(|id| id.starts_with(PERMISSION_BASE))
            .count(),
        14,
        "every construct permission is published: {ids:?}"
    );
    assert_eq!(
        documents.len(),
        construct_sdk::gts::RECORD_TYPES.len() + 14,
        "construct publishes nothing else: {ids:?}"
    );

    let cold = publish(&registry, &manifest).await;
    assert!(
        matches!(cold, Reconciliation::Reconciled(_)),
        "a cold registry admits the manifest: {cold:?}"
    );
    for (id, _) in documents {
        assert!(is_active(&registry, id).await, "{id:?} is active");
    }

    // Publishing again submits nothing.
    let again = publish(&registry, &manifest).await;
    assert!(
        matches!(again, Reconciliation::UpToDate),
        "the same manifest is up to date: {again:?}"
    );
}

/// The manifest is built from the crate collectors only: another
/// configuration publishes the same documents.
#[test]
fn the_manifest_does_not_depend_on_the_configuration() {
    let empty = manifest(&Config(json!({})));
    let configured = manifest(&Config(json!({
        "construct": { "config": { "personalization_default": false } }
    })));

    assert_eq!(empty.documents(), configured.documents());
}
