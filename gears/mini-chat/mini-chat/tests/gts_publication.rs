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
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::gts_publication::{GtsManifest, GtsPublicationCapability};
use toolkit::plugins::choose_registered_plugin_instance;
use toolkit::{ClientHub, ConfigProvider, Gear, GearCtx};
use toolkit_security::PlatformSecurityContext;
use types_registry::testing::TestRegistry;
use types_registry_sdk::item_failure::context::DEPENDENCY_ID;
use types_registry_sdk::{
    AdmissionFailure, EntityField, FieldSelection, GtsIdPattern, GtsInstanceId,
    ListEntitiesRequest, PlatformTypesRegistryApiExt, ReadOptions, ReconcileOutcome,
    ReconcilePendingCause, Reconciliation,
};

use gts::GtsSchema as _;
use mini_chat::MiniChatGear;

const PERMISSION_BASE: &str = "gts.cf.toolkit.authz.permission.v1~";
const PLUGIN_BASE: &str = "gts.cf.toolkit.plugins.plugin.v1~";
const PERMISSION_PREFIX: &str = "gts.cf.toolkit.authz.permission.v1~cf.mini_chat._.";

const HOST: &str = "mini-chat";
const AUDIT: &str = "static-mini-chat-audit-plugin";
const POLICY: &str = "static-mini-chat-model-policy-plugin";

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

fn manifest(gear: &dyn GtsPublicationCapability, config: &Config) -> GtsManifest {
    gear.descriptor()
        .build_gts_manifest(config)
        .expect("the manifest builds")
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
async fn discovered<P, C>(registry: &TestRegistry, hub: &ClientHub) -> String
where
    P: for<'de> gts::GtsDeserialize<'de> + gts::GtsSchema,
    C: ?Sized + Send + Sync + 'static,
{
    let api = registry.platform();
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
    let ids: Vec<&str> = host.documents().iter().map(|(id, _)| id.as_ref()).collect();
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
    assert_eq!(
        host.documents().len(),
        21,
        "mini-chat publishes nothing else: {ids:?}"
    );

    let audit = manifest(&StaticMiniChatAuditPlugin::default(), &config);
    let policy = manifest(&StaticMiniChatModelPolicyPlugin::default(), &config);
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
    let host = manifest(&gear, &Config(json!({})));
    assert_eq!(host.publisher_name(), HOST);
    assert_eq!(host.publisher_version(), env!("CARGO_PKG_VERSION"));
    assert_eq!(host.documents(), manifest(&gear, &config(7)).documents());
}

/// The three publishers publish concurrently, as the runtime does: each
/// plugin instance waits for mini-chat's spec, every document is admitted,
/// a repeat is up to date, and discovery over the shared registry finds the
/// instance each plugin bound.
#[tokio::test]
async fn the_mini_chat_family_admits_under_concurrent_publication_and_is_discovered() {
    let registry = TestRegistry::new(&[PERMISSION_BASE, PLUGIN_BASE])
        .await
        .expect("registry with platform bases");
    let config = config(7);
    let host = Arc::new(manifest(&MiniChatGear::default(), &config));
    let audit = Arc::new(manifest(&StaticMiniChatAuditPlugin::default(), &config));
    let policy = Arc::new(manifest(
        &StaticMiniChatModelPolicyPlugin::default(),
        &config,
    ));
    for (name, manifest) in [(HOST, &host), (AUDIT, &audit), (POLICY, &policy)] {
        assert_eq!(manifest.publisher_name(), name);
        assert_eq!(manifest.publisher_version(), env!("CARGO_PKG_VERSION"));
    }

    let (a, b, c) = tokio::join!(
        registry.publish_manifest(&host),
        registry.publish_manifest(&audit),
        registry.publish_manifest(&policy),
    );
    for (name, result) in [(HOST, a), (AUDIT, b), (POLICY, c)] {
        let cold = result.unwrap_or_else(|e| panic!("{name} admission failed: {e}"));
        assert!(
            matches!(cold, Reconciliation::Reconciled(_)),
            "{name}: a cold registry admits the manifest: {cold:?}"
        );
    }
    for manifest in [&host, &audit, &policy] {
        registry.verify_active(manifest).await.unwrap();
        let again = registry
            .publish_manifest(manifest)
            .await
            .expect("repeat publication");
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
    let registry = TestRegistry::new(&[PERMISSION_BASE, PLUGIN_BASE])
        .await
        .expect("registry with platform bases");
    let config = config(7);
    let audit = manifest(&StaticMiniChatAuditPlugin::default(), &config);

    let report = registry.reconcile_until_stalled(&audit).await.unwrap();
    let Some(ReconcileOutcome::Pending(ReconcilePendingCause::Dependency(cause))) =
        report.outcomes.get(&audit.documents()[0].0)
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

    registry
        .publish_manifest(&manifest(&MiniChatGear::default(), &config))
        .await
        .expect("the mini-chat manifest admits");
    registry
        .publish_manifest(&audit)
        .await
        .expect("the instance admits once its spec is there");
}

/// The instance id is fixed: a changed priority republishes the same
/// instance with the new priority, and a repeat is up to date.
#[tokio::test]
async fn a_changed_priority_republishes_the_same_instance() {
    let registry = TestRegistry::new(&[PERMISSION_BASE, PLUGIN_BASE])
        .await
        .expect("registry with platform bases");
    registry
        .publish_manifest(&manifest(&MiniChatGear::default(), &config(7)))
        .await
        .expect("mini-chat");
    let before = manifest(&StaticMiniChatModelPolicyPlugin::default(), &config(7));
    registry
        .publish_manifest(&before)
        .await
        .expect("priority 7");

    let after = manifest(&StaticMiniChatModelPolicyPlugin::default(), &config(9));
    assert_eq!(
        after.documents()[0].0,
        before.documents()[0].0,
        "the same instance id"
    );
    let changed = registry.publish_manifest(&after).await.expect("priority 9");
    assert!(
        matches!(changed, Reconciliation::Reconciled(_)),
        "the changed instance is submitted: {changed:?}"
    );

    let api = registry.platform();
    let instance = api
        .get_instance(
            &PlatformSecurityContext::outbound_marker(),
            &GtsInstanceId::try_new(after.documents()[0].0.as_ref()).unwrap(),
            ReadOptions::new().with_projection(FieldSelection::with(&[EntityField::Content])),
        )
        .await
        .expect("the instance reads back");
    assert_eq!(instance.content.as_ref().unwrap()["priority"], 9);

    let again = registry.publish_manifest(&after).await.expect("repeat");
    assert!(matches!(again, Reconciliation::UpToDate), "{again:?}");
}
