#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! The mini-chat family's GTS publication against the real registry.
//!
//! The runtime publishes each gear's manifest before any application `init`.
//! These tests build the manifests the runtime builds for `mini-chat` (the
//! owner of both plugin specs and of the permission catalogue) and its static
//! audit and model-policy plugins, and admit them through the registry's
//! local client over an isolated database, seeded with the two platform base
//! types only, never the process-wide inventory, so a document admits only
//! through its owner's publication.

use std::sync::Arc;

use mini_chat::{StaticMiniChatAuditPlugin, StaticMiniChatModelPolicyPlugin};
use mini_chat_sdk::{
    MiniChatAuditPluginClientV1, MiniChatAuditPluginSpecV1, MiniChatModelPolicyPluginClientV1,
    MiniChatModelPolicyPluginSpecV1,
};
use sea_orm_migration::MigratorTrait;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::gts_publication::{GtsManifest, GtsPublicationCapability};
use toolkit::plugins::choose_registered_plugin_instance;
use toolkit::{ClientHub, ConfigProvider, Gear, GearCtx};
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
    AdmissionFailure, EntityField, FieldSelection, GtsId, GtsIdPattern, GtsInstanceId, GtsTypeId,
    LifecycleStatus, ListEntitiesRequest, PlatformTypesRegistryApi, PlatformTypesRegistryApiExt,
    Publication, PublisherContext, ReadOptions, ReconcileOptions, ReconcileOutcome,
    ReconcilePendingCause, ReconcileReport, ReconcileStop, Reconciliation,
};

use gts::GtsSchema as _;
use mini_chat::MiniChatGear;

const PERMISSION_BASE: &str = "gts.cf.toolkit.authz.permission.v1~";
const PLUGIN_BASE: &str = "gts.cf.toolkit.plugins.plugin.v1~";
const PERMISSION_PREFIX: &str = "gts.cf.toolkit.authz.permission.v1~cf.mini_chat._.";

const HOST: &str = "mini-chat";
const AUDIT: &str = "static-mini-chat-audit-plugin";
const POLICY: &str = "static-mini-chat-model-policy-plugin";

struct Registry {
    client: Arc<LocalClient>,
    _outbox: Box<dyn std::any::Any + Send>,
}

/// A real registry over a fresh in-memory database holding only the platform
/// permission and plugin base types.
async fn registry() -> Registry {
    let dsn = format!(
        "sqlite:file:mini-chat-gts-{}?mode=memory&cache=shared",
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
        client: Arc::new(LocalClient::new(service)),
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
/// outbox's redelivery).
async fn admit(registry: &Registry, name: &str, desired: &[(GtsId, Value)]) -> anyhow::Result<()> {
    publish(registry, name, desired).await.map(|_| ())
}

async fn publish(
    registry: &Registry,
    name: &str,
    desired: &[(GtsId, Value)],
) -> anyhow::Result<Reconciliation> {
    Publication::new(registry.client.as_ref(), publisher(name), desired.to_vec())
        .publish(&CancellationToken::new())
        .await
        .map_err(anyhow::Error::new)
}

/// Publish a gear's manifest under its own publisher name and version, as
/// the runtime does.
async fn publish_manifest(registry: &Registry, manifest: &GtsManifest) -> Reconciliation {
    Publication::from_manifest(
        registry.client.as_ref(),
        manifest.publisher_name(),
        manifest.publisher_version(),
        manifest.documents(),
    )
    .expect("the publisher version parses")
    .publish(&CancellationToken::new())
    .await
    .unwrap_or_else(|e| panic!("{} admits: {e}", manifest.publisher_name()))
}

/// Reconcile `desired` under `name`, stopping once a pass admits nothing and
/// only missing dependencies remain; the report of a call that did not
/// complete.
async fn admit_until_stalled(
    registry: &Registry,
    name: &str,
    desired: &[(GtsId, Value)],
) -> ReconcileReport {
    let api: &dyn PlatformTypesRegistryApi = registry.client.as_ref();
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

/// Both static plugins configured for vendor `acme`, the policy plugin at
/// `policy_priority`.
fn config(policy_priority: i16) -> Config {
    Config(json!({
        HOST: { "config": {} },
        AUDIT: { "config": { "vendor": "acme", "priority": 5 } },
        POLICY: { "config": { "vendor": "acme", "priority": policy_priority, "model_catalog": [] } },
    }))
}

fn gts_manifest(gear: &dyn GtsPublicationCapability, config: &Config) -> GtsManifest {
    gear.descriptor()
        .build_gts_manifest(config)
        .expect("the manifest builds")
}

fn manifest(gear: &dyn GtsPublicationCapability, config: &Config) -> Vec<(GtsId, Value)> {
    gts_manifest(gear, config).documents().to_vec()
}

async fn is_active(registry: &Registry, id: &GtsId) -> bool {
    let api: &dyn PlatformTypesRegistryApi = registry.client.as_ref();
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

/// Init `gear` against its admitted `manifest`, binding its client in `hub`.
async fn init_bound(
    gear: &dyn Gear,
    name: &str,
    hub: &Arc<ClientHub>,
    config: Config,
    manifest: Arc<GtsManifest>,
) {
    let ctx = GearCtx::new(
        name,
        uuid::Uuid::from_u128(1),
        Arc::new(config),
        Arc::clone(hub),
        CancellationToken::new(),
    )
    .with_gts_publication_manifest_for_test(manifest);
    gear.init(&ctx)
        .await
        .expect("the plugin binds its admitted instance");
}

/// The instance mini-chat would choose for `acme`, among the listed instances
/// of `P` whose client is bound in `hub`: the call its gateways make.
async fn discovered<P, C>(registry: &Registry, hub: &ClientHub) -> String
where
    P: for<'de> gts::GtsDeserialize<'de> + gts::GtsSchema,
    C: ?Sized + Send + Sync + 'static,
{
    let api: &dyn PlatformTypesRegistryApi = registry.client.as_ref();
    let instances = api
        .list_instances(
            &PlatformSecurityContext::outbound_marker(),
            ListEntitiesRequest::matching(GtsIdPattern::try_new(P::TYPE_ID).unwrap()),
        )
        .await
        .expect("the platform lists the spec's instances");
    choose_registered_plugin_instance::<P, C>(
        hub,
        "acme",
        instances
            .iter()
            .map(|instance| (instance.id.as_ref(), instance.content.as_ref())),
    )
    .expect("the bound instance is chosen")
}

/// mini-chat owns both plugin specs and its permission catalogue; each
/// static plugin owns its one configured instance, and nothing else.
#[test]
fn each_gear_publishes_only_what_it_owns() {
    let config = config(7);
    let host = manifest(&MiniChatGear::default(), &config);
    let ids: Vec<&str> = host.iter().map(|(id, _)| id.as_ref()).collect();
    assert_eq!(
        ids.iter()
            .filter(|id| id.starts_with(PERMISSION_PREFIX))
            .count(),
        19,
        "every mini-chat permission is published: {ids:?}"
    );
    for spec in [
        MiniChatAuditPluginSpecV1::TYPE_ID,
        MiniChatModelPolicyPluginSpecV1::TYPE_ID,
    ] {
        assert!(ids.contains(&spec), "{spec} is published: {ids:?}");
    }
    assert_eq!(host.len(), 21, "mini-chat publishes nothing else: {ids:?}");

    let audit = gts_manifest(&StaticMiniChatAuditPlugin::default(), &config);
    let policy = gts_manifest(&StaticMiniChatModelPolicyPlugin::default(), &config);
    assert_eq!(audit.publisher_name(), AUDIT);
    assert_eq!(policy.publisher_name(), POLICY);
    assert_eq!(audit.documents().len(), 1);
    assert_eq!(policy.documents().len(), 1);
    assert!(
        audit.documents()[0]
            .0
            .as_ref()
            .starts_with(MiniChatAuditPluginSpecV1::TYPE_ID)
    );
    assert!(
        policy.documents()[0]
            .0
            .as_ref()
            .starts_with(MiniChatModelPolicyPluginSpecV1::TYPE_ID)
    );
}

/// The host manifest reads no configuration: it is the two crate
/// collectors.
#[test]
fn the_host_manifest_does_not_depend_on_the_configuration() {
    let gear = MiniChatGear::default();
    let host = gts_manifest(&gear, &Config(json!({})));
    assert_eq!(host.publisher_name(), HOST);
    assert_eq!(host.publisher_version(), env!("CARGO_PKG_VERSION"));
    assert_eq!(
        host.documents(),
        gts_manifest(&gear, &config(7)).documents()
    );
}

/// The three publishers publish concurrently, as the runtime does: each
/// plugin instance waits for mini-chat's spec, every document is admitted,
/// a repeat is up to date, and discovery over the shared registry finds the
/// instance each plugin bound.
#[tokio::test]
async fn the_mini_chat_family_admits_under_concurrent_publication_and_is_discovered() {
    let registry = registry().await;
    let config = config(7);
    let host = Arc::new(gts_manifest(&MiniChatGear::default(), &config));
    let audit = Arc::new(gts_manifest(&StaticMiniChatAuditPlugin::default(), &config));
    let policy = Arc::new(gts_manifest(
        &StaticMiniChatModelPolicyPlugin::default(),
        &config,
    ));
    for (name, manifest) in [(HOST, &host), (AUDIT, &audit), (POLICY, &policy)] {
        assert_eq!(manifest.publisher_name(), name);
        assert_eq!(manifest.publisher_version(), env!("CARGO_PKG_VERSION"));
    }

    let (a, b, c) = tokio::join!(
        publish_manifest(&registry, &host),
        publish_manifest(&registry, &audit),
        publish_manifest(&registry, &policy),
    );
    for (name, cold) in [(HOST, a), (AUDIT, b), (POLICY, c)] {
        assert!(
            matches!(cold, Reconciliation::Reconciled(_)),
            "{name}: a cold registry admits the manifest: {cold:?}"
        );
    }
    for manifest in [&host, &audit, &policy] {
        for (id, _) in manifest.documents() {
            assert!(is_active(&registry, id).await, "{id:?} is active");
        }
        let again = publish_manifest(&registry, manifest).await;
        assert!(
            matches!(again, Reconciliation::UpToDate),
            "{}: the same manifest is up to date: {again:?}",
            manifest.publisher_name()
        );
    }

    // The plugins bind from the very manifests the registry admitted.
    let hub = Arc::new(ClientHub::new());
    init_bound(
        &StaticMiniChatAuditPlugin::default(),
        AUDIT,
        &hub,
        self::config(7),
        Arc::clone(&audit),
    )
    .await;
    init_bound(
        &StaticMiniChatModelPolicyPlugin::default(),
        POLICY,
        &hub,
        self::config(7),
        Arc::clone(&policy),
    )
    .await;

    assert_eq!(
        discovered::<MiniChatAuditPluginSpecV1, dyn MiniChatAuditPluginClientV1>(&registry, &hub)
            .await,
        audit.documents()[0].0.as_ref()
    );
    assert_eq!(
        discovered::<MiniChatModelPolicyPluginSpecV1, dyn MiniChatModelPolicyPluginClientV1>(
            &registry, &hub
        )
        .await,
        policy.documents()[0].0.as_ref()
    );
}

/// A plugin instance belongs to mini-chat's spec: published alone it is not
/// admitted until mini-chat's publication supplied the spec.
#[tokio::test]
async fn a_plugin_instance_needs_the_mini_chat_owned_spec() {
    let registry = registry().await;
    let config = config(7);
    let audit = manifest(&StaticMiniChatAuditPlugin::default(), &config);

    let report = admit_until_stalled(&registry, AUDIT, &audit).await;
    assert_eq!(report.stop, ReconcileStop::Stalled, "{report:?}");
    let Some(ReconcileOutcome::Pending(ReconcilePendingCause::Dependency(cause))) =
        report.outcomes.get(&audit[0].0)
    else {
        panic!("the instance waits for a dependency: {report:?}");
    };
    let failure = AdmissionFailure::from_canonical(cause)
        .unwrap_or_else(|| panic!("the dependency cause is an admission failure: {cause:?}"));
    assert_eq!(
        failure.context(DEPENDENCY_ID),
        Some(MiniChatAuditPluginSpecV1::TYPE_ID),
        "the missing dependency is the mini-chat-owned spec: {failure:?}"
    );

    admit(
        &registry,
        HOST,
        &manifest(&MiniChatGear::default(), &config),
    )
    .await
    .expect("the mini-chat manifest admits");
    admit(&registry, AUDIT, &audit)
        .await
        .expect("the instance admits once its spec is there");
}

/// The instance id is fixed: a changed priority republishes the same
/// instance with the new priority, and a repeat is up to date.
#[tokio::test]
async fn a_changed_priority_republishes_the_same_instance() {
    let registry = registry().await;
    admit(
        &registry,
        HOST,
        &manifest(&MiniChatGear::default(), &config(7)),
    )
    .await
    .expect("mini-chat");
    let before = manifest(&StaticMiniChatModelPolicyPlugin::default(), &config(7));
    admit(&registry, POLICY, &before).await.expect("priority 7");

    let after = manifest(&StaticMiniChatModelPolicyPlugin::default(), &config(9));
    assert_eq!(after[0].0, before[0].0, "the same instance id");
    let changed = publish(&registry, POLICY, &after)
        .await
        .expect("priority 9");
    assert!(
        matches!(changed, Reconciliation::Reconciled(_)),
        "the changed instance is submitted: {changed:?}"
    );

    let api: &dyn PlatformTypesRegistryApi = registry.client.as_ref();
    let instance = api
        .get_instance(
            &PlatformSecurityContext::outbound_marker(),
            &GtsInstanceId::try_new(after[0].0.as_ref()).unwrap(),
            ReadOptions::new().with_projection(FieldSelection::with(&[EntityField::Content])),
        )
        .await
        .expect("the instance reads back");
    assert_eq!(instance.content.as_ref().unwrap()["priority"], 9);

    let again = publish(&registry, POLICY, &after).await.expect("repeat");
    assert!(matches!(again, Reconciliation::UpToDate), "{again:?}");
}
