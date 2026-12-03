#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! The rate-provider family's GTS publication against the real registry.
//!
//! The runtime publishes each gear's manifest before any application `init`.
//! These tests build the manifests the runtime builds for `bss-rate-provider`,
//! its ECB / http-json source plugins and `bss-ledger` (the owner of the
//! composite-plugin spec the core gear's composite instance belongs to), and
//! admit them through the registry's local client over an isolated database —
//! seeded with the two platform base types only, never the process-wide
//! inventory, so a document admits only through its owner's publication.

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
use types_registry_sdk::item_failure::context::DEPENDENCY_ID;
use types_registry_sdk::{
    AdmissionFailure, GtsId, GtsInstanceId, GtsTypeId, LifecycleStatus, PlatformTypesRegistryApi,
    PlatformTypesRegistryApiExt, Publication, PublisherContext, ReadOptions, ReconcileOptions,
    ReconcileOutcome, ReconcilePendingCause, ReconcileReport, ReconcileStop,
};

use bss_ledger::module::BssLedgerGear;
use bss_rate_provider::module::BssRateProviderGear;
use bss_rate_provider_ecb_plugin::gear::EcbRateProviderPlugin;
use bss_rate_provider_http_json_plugin::gear::HttpJsonRateProviderPlugin;

const PERMISSION_BASE: &str = "gts.cf.toolkit.authz.permission.v1~";
const PLUGIN_BASE: &str = "gts.cf.toolkit.plugins.plugin.v1~";
const COMPOSITE_SPEC: &str = "gts.cf.toolkit.plugins.plugin.v1~cf.bss.rate_provider.plugin.v1~";
const SOURCE_SPEC: &str = "gts.cf.toolkit.plugins.plugin.v1~cf.bss.rate_provider_source.plugin.v1~";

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

/// Reconcile `desired` under `name`, stopping once a pass admits nothing and
/// only missing dependencies remain; the report of a call that did not
/// complete.
async fn admit_until_stalled(
    registry: &Registry,
    name: &str,
    desired: &[(GtsId, Value)],
) -> ReconcileReport {
    let api: &dyn PlatformTypesRegistryApi = &registry.client;
    let mut options = ReconcileOptions::default();
    options.stop_when_stalled = true;
    let error = api
        .reconcile_entities_and_await(
            &PlatformSecurityContext::outbound_marker(),
            &publisher(name),
            desired,
            &options,
            &CancellationToken::new(),
        )
        .await
        .expect_err("the reconciliation does not complete");
    ReconcileReport::from_canonical(&error)
        .unwrap_or_else(|| panic!("an incomplete reconciliation carries its report: {error:?}"))
}

/// A whole-process configuration: `gears.<name>.config`.
struct Config(Value);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        self.0.get(gear)
    }
}

/// Every rate-provider gear configured, as an FX deployment configures them.
fn fx_config() -> Config {
    Config(json!({
        "bss-ledger": { "config": {} },
        "bss-rate-provider": { "config": { "vendor": "cf.bss", "source_vendor": "cf.bss" } },
        "bss-rate-provider-ecb-plugin": { "config": { "vendor": "cf.bss", "priority": 100 } },
        "bss-rate-provider-http-json-plugin": { "config": {
            "id": "bank-x",
            "vendor": "cf.bss",
            "priority": 200,
            "base_url": "https://feed.example/rates",
            "mapping": { "base": "EUR", "rates": "rates", "rate": "value", "as_of": "date" }
        } },
    }))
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

/// The four publishers of an FX deployment publish concurrently, as the
/// runtime does: the composite instance waits for the ledger's spec and the
/// source instances for the core gear's, and every document is admitted.
#[tokio::test]
async fn the_fx_family_admits_under_concurrent_publication() {
    let registry = registry().await;
    let config = fx_config();
    let ledger = manifest(&BssLedgerGear::default(), &config);
    let core = manifest(&BssRateProviderGear, &config);
    let ecb = manifest(&EcbRateProviderPlugin, &config);
    let http_json = manifest(&HttpJsonRateProviderPlugin, &config);
    assert!(core.iter().any(|(id, _)| id.as_ref() == SOURCE_SPEC));
    assert!(
        core.iter()
            .any(|(id, _)| id.as_ref().starts_with(COMPOSITE_SPEC) && !id.is_type())
    );
    assert_eq!(ecb.len(), 1);
    assert_eq!(http_json.len(), 1);

    let (a, b, c, d) = tokio::join!(
        admit(&registry, "bss-ledger", &ledger),
        admit(&registry, "bss-rate-provider", &core),
        admit(&registry, "bss-rate-provider-ecb-plugin", &ecb),
        admit(&registry, "bss-rate-provider-http-json-plugin", &http_json),
    );
    a.expect("ledger");
    b.expect("core");
    c.expect("ecb");
    d.expect("http-json");
    for (id, _) in ledger.iter().chain(&core).chain(&ecb).chain(&http_json) {
        assert!(is_active(&registry, id).await, "{id:?} is active");
    }
}

/// The composite instance belongs to the ledger's spec: a configured core gear
/// without the ledger is not admitted until a ledger publication supplied it.
#[tokio::test]
async fn the_composite_needs_the_ledger_owned_spec() {
    let registry = registry().await;
    let config = fx_config();
    let core = manifest(&BssRateProviderGear, &config);

    let report = admit_until_stalled(&registry, "bss-rate-provider", &core).await;
    assert_eq!(report.stop, ReconcileStop::Stalled, "{report:?}");
    let source_spec = GtsId::try_new(SOURCE_SPEC).unwrap();
    assert!(
        matches!(
            report.outcomes.get(&source_spec),
            Some(ReconcileOutcome::Admitted)
        ),
        "the core gear's own spec admits: {report:?}"
    );
    let (composite, _) = core
        .iter()
        .find(|(id, _)| id.as_ref().starts_with(COMPOSITE_SPEC) && !id.is_type())
        .expect("the configured core gear publishes its composite");
    let Some(ReconcileOutcome::Pending(ReconcilePendingCause::Dependency(cause))) =
        report.outcomes.get(composite)
    else {
        panic!("the composite waits for a dependency: {report:?}");
    };
    let failure = AdmissionFailure::from_canonical(cause)
        .unwrap_or_else(|| panic!("the dependency cause is an admission failure: {cause:?}"));
    assert_eq!(
        failure.context(DEPENDENCY_ID),
        Some(COMPOSITE_SPEC),
        "the missing dependency is the ledger-owned spec: {failure:?}"
    );

    admit(
        &registry,
        "bss-ledger",
        &manifest(&BssLedgerGear::default(), &config),
    )
    .await
    .expect("the ledger manifest admits");
    admit(&registry, "bss-rate-provider", &core)
        .await
        .expect("the composite admits once its type is there");
}

/// Unconfigured rate-provider gears are inert: the core gear publishes only
/// the source spec it owns, the plugins nothing.
#[tokio::test]
async fn unconfigured_rate_provider_gears_publish_only_owned_types() {
    let empty = Config(json!({}));
    let core = manifest(&BssRateProviderGear, &empty);
    assert_eq!(
        core.iter().map(|(id, _)| id.as_ref()).collect::<Vec<_>>(),
        vec![SOURCE_SPEC]
    );
    assert!(manifest(&EcbRateProviderPlugin, &empty).is_empty());
    assert!(manifest(&HttpJsonRateProviderPlugin, &empty).is_empty());
}
