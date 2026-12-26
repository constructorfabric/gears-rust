#![allow(clippy::expect_used)]

use std::sync::Arc;

use quota_enforcement_sdk::BootstrapBundle;
use sea_orm_migration::MigratorTrait;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use toolkit::config::ConfigProvider;
use toolkit::{ClientHub, Gear, GearCtx};
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::{ConnectOpts, connect_db, legacy::DBProvider};
use uuid::Uuid;

use quota_enforcement_sdk::{QuotaEnforcementStoragePluginSpecV1, QuotaEnforcementStoragePluginV1};
use toolkit::client_hub::ClientScope;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationCapability;

use super::{INSTANCE_SEGMENT, StoragePluginGear};
use crate::infra::storage::Migrator;
use crate::test_support::{actor, draft, tenant};

/// A hub with no registry client: the plugin publishes through the runtime's
/// GTS publication and binds in `init`, so it never calls a registry itself.
fn hub() -> Arc<ClientHub> {
    Arc::new(ClientHub::new())
}

fn config(vendor: &str) -> StaticConfigProvider {
    StaticConfigProvider {
        root: json!({ "quota-enforcement-storage-plugin": { "config": { "vendor": vendor } } }),
    }
}

/// The instance the runtime publishes for `vendor` at the default priority.
fn instance(vendor: &str) -> (String, serde_json::Value) {
    let (id, document) = PluginV1::<QuotaEnforcementStoragePluginSpecV1>::build_registration(
        INSTANCE_SEGMENT,
        vendor,
        crate::config::StoragePluginConfig::default().priority,
    )
    .expect("plugin instance serializes");
    (id.as_ref().to_owned(), document)
}

struct StaticConfigProvider {
    root: serde_json::Value,
}

impl ConfigProvider for StaticConfigProvider {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        self.root.get(gear)
    }
}

async fn make_ctx(vendor: &str, with_db: bool) -> GearCtx {
    make_ctx_over(vendor, with_db, hub()).await
}

/// A context as the runtime hands it to `init`: the admitted manifest of the
/// configured instance attached. The runtime refuses a blank vendor before
/// publication, so such a context carries no manifest.
async fn make_ctx_over(vendor: &str, with_db: bool, hub: Arc<ClientHub>) -> GearCtx {
    let mut ctx = GearCtx::new(
        StoragePluginGear::MODULE_NAME,
        Uuid::from_u128(1),
        Arc::new(config(vendor)),
        hub,
        CancellationToken::new(),
    );
    if !vendor.trim().is_empty() {
        let manifest = StoragePluginGear::default()
            .descriptor()
            .build_gts_manifest(&config(vendor))
            .expect("a valid vendor has a manifest");
        ctx = ctx.with_gts_publication_manifest_for_test(Arc::new(manifest));
    }
    if !with_db {
        return ctx;
    }
    let opts = ConnectOpts {
        max_conns: Some(1),
        min_conns: Some(1),
        ..ConnectOpts::default()
    };
    let db = connect_db("sqlite::memory:", opts)
        .await
        .expect("in-memory sqlite");
    run_migrations_for_testing(&db, Migrator::migrations())
        .await
        .expect("migrations");
    ctx.with_db(DBProvider::new(db))
}

#[tokio::test]
async fn init_binds_the_plugin_to_the_database_and_bootstrap_works_through_it() {
    let gear = StoragePluginGear::default();
    assert!(gear.plugin().is_none());
    gear.init(&make_ctx("acme", true).await)
        .await
        .expect("init succeeds");
    let plugin = gear.plugin().expect("plugin bound");
    let report = plugin
        .bootstrap(&BootstrapBundle::foundation())
        .await
        .expect("bootstrap through the bound plugin");
    assert_eq!(report.inserted, 3);

    // The Quota store is wired over the gear's late-bound outbox: until
    // delivery starts and binds it, a mutation that enqueues an event rolls
    // back as unavailable and nothing is written, while reads answer.
    assert!(!gear.notification_outbox().is_bound());
    let err = plugin
        .create_quota(
            &actor(),
            &toolkit_security::AccessScope::for_tenant(tenant().as_uuid()),
            draft(tenant(), "u1", Some(1)),
            &[crate::test_support::quota_changed(tenant())],
        )
        .await
        .expect_err("outbox unbound");
    assert!(
        matches!(err, quota_enforcement_sdk::StorageError::Unavailable(_)),
        "{err:?}"
    );
    let page = plugin
        .read_quotas(
            &toolkit_security::AccessScope::allow_all(),
            quota_enforcement_sdk::QuotaFilter::default(),
            quota_enforcement_sdk::PageRequest::default(),
        )
        .await
        .expect("reads need no outbox");
    assert!(page.items.is_empty());
}

#[tokio::test]
async fn init_fails_without_a_database_binding() {
    let gear = StoragePluginGear::default();
    let err = gear
        .init(&make_ctx("acme", false).await)
        .await
        .expect_err("db capability requires a binding");
    assert!(err.to_string().contains("Database"), "{err}");
    assert!(gear.plugin().is_none());
}

#[tokio::test]
async fn init_fails_on_a_blank_vendor_and_on_a_second_call() {
    let gear = StoragePluginGear::default();
    let err = gear
        .init(&make_ctx("  ", true).await)
        .await
        .expect_err("blank vendor rejected");
    assert!(err.to_string().contains("vendor"), "{err}");

    let ctx = make_ctx("acme", true).await;
    gear.init(&ctx).await.expect("first init");
    let err = gear.init(&ctx).await.expect_err("second init");
    assert!(err.to_string().contains("already initialized"), "{err}");
}

/// The runtime publishes exactly the configured instance, before `init`.
#[test]
fn the_manifest_is_the_configured_instance() {
    let manifest = StoragePluginGear::default()
        .descriptor()
        .build_gts_manifest(&config("acme"))
        .expect("manifest");
    let (id, document) = instance("acme");
    assert_eq!(
        manifest.documents(),
        [(
            types_registry_sdk::GtsId::try_new(&id).expect("id"),
            document
        )]
    );
    assert_eq!(manifest.publisher_name(), StoragePluginGear::MODULE_NAME);
}

#[tokio::test]
async fn init_binds_the_admitted_instance_whose_scoped_client_answers_the_contract() {
    let hub = hub();
    let gear = StoragePluginGear::default();
    gear.init(&make_ctx_over("acme", true, Arc::clone(&hub)).await)
        .await
        .expect("init with no registry client in the hub");

    let (id, _) = instance("acme");
    assert!(id.ends_with(INSTANCE_SEGMENT), "{id}");
    let client = hub
        .try_get_scoped::<dyn QuotaEnforcementStoragePluginV1>(&ClientScope::gts_id(&id))
        .expect("the scoped client is registered under the instance");
    client
        .bootstrap(&BootstrapBundle::foundation())
        .await
        .expect("the published client answers the contract");
}
