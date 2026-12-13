#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! The catalog family's GTS publication against the real registry (T38c).
//!
//! The runtime publishes each gear's manifest before any application `init`.
//! These tests build the manifests the runtime builds for `bss-pricing` and
//! `bss-products` (a Pricing host always carries Products) and admit them
//! through the registry's local client over an isolated database — seeded with
//! the platform permission base only, never the process-wide inventory, so a
//! document admits only through its owner's publication.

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

use bss_pricing::module::BssPricingGear;
use bss_products::gear::BssProductsGear;

const PERMISSION_BASE: &str = "gts.cf.toolkit.authz.permission.v1~";

struct Registry {
    client: LocalClient,
    _outbox: Box<dyn std::any::Any + Send>,
}

/// A real registry over a fresh in-memory database holding only the platform
/// permission base type (`AuthzPermissionV1`).
async fn registry() -> Registry {
    let dsn = format!(
        "sqlite:file:bss-pricing-gts-{}?mode=memory&cache=shared",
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

/// Publish `desired` under `name` the way the runtime does.
async fn admit(registry: &Registry, name: &str, desired: &[(GtsId, Value)]) -> anyhow::Result<()> {
    Publication::new(
        &registry.client,
        PublisherContext {
            name: name.to_owned(),
            version: "0.1.0".parse().expect("version"),
        },
        desired.to_vec(),
    )
    .publish(&CancellationToken::new())
    .await
    .map(|_| ())
    .map_err(anyhow::Error::new)
}

/// Neither gear needs configuration to publish.
struct NoConfig(Value);

impl ConfigProvider for NoConfig {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        self.0.get(gear)
    }
}

fn manifest(gear: &dyn GtsPublicationCapability) -> Vec<(GtsId, Value)> {
    gear.descriptor()
        .build_gts_manifest(&NoConfig(json!({})))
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

fn assert_owns(manifest: &[(GtsId, Value)], labels: &[&str], permissions: usize) {
    let ids: Vec<&str> = manifest.iter().map(|(id, _)| id.as_ref()).collect();
    for label in labels {
        assert!(ids.contains(label), "label {label} is published: {ids:?}");
    }
    assert_eq!(
        ids.iter()
            .filter(|id| id.starts_with(PERMISSION_BASE))
            .count(),
        permissions,
        "every permission is published: {ids:?}"
    );
    assert_eq!(
        manifest.len(),
        labels.len() + permissions,
        "the manifest holds the labels and permissions only: {ids:?}"
    );
}

/// Each gear owns its permission catalog and its authz-label stub schemas, and
/// both publications admit concurrently on a registry that holds nothing but
/// the permission base.
#[tokio::test]
async fn the_catalog_family_admits_under_concurrent_publication() {
    let registry = registry().await;
    let pricing = manifest(&BssPricingGear::default());
    let products = manifest(&BssProductsGear::default());
    assert_owns(
        &pricing,
        bss_pricing::authz::labels::ALL,
        bss_pricing::gts::permissions::all().len(),
    );
    assert_owns(&products, bss_products::authz::labels::ALL, 18);

    let (a, b) = tokio::join!(
        admit(&registry, "bss-pricing", &pricing),
        admit(&registry, "bss-products", &products),
    );
    a.expect("pricing");
    b.expect("products");
    for (id, _) in pricing.iter().chain(&products) {
        assert!(is_active(&registry, id).await, "{id:?} is active");
    }
}
