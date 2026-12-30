//! Gear-level tests for [`CredStoreGear`].
#![allow(clippy::expect_used)]

use std::sync::Arc;

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::gts_publication::GtsPublicationCapability;
use toolkit::{ClientHub, ConfigProvider, Gear, GearCtx};
use toolkit_db::{ConnectOpts, connect_db, legacy::DBProvider};
use types_registry_sdk::testing_platform::{Call, MockTypesRegistry};
use uuid::Uuid;

use super::CredStoreGear;

/// A config provider answering the gear from one `gears.credstore` section.
struct FixedConfig(Value);

impl ConfigProvider for FixedConfig {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        (gear == CredStoreGear::MODULE_NAME).then_some(&self.0)
    }
}

/// The enforcer looks up `AuthZ` on demand. The tenant resolver binding
/// accepts a provider that registers later in the startup sequence.
#[tokio::test]
async fn init_needs_neither_authz_nor_tenant_resolver_in_the_hub() {
    let dsn = format!(
        "sqlite:file:credstore_gear_{}?mode=memory&cache=shared",
        Uuid::new_v4()
    );
    let db = connect_db(&dsn, ConnectOpts::default())
        .await
        .expect("connect sqlite");

    let hub = Arc::new(ClientHub::new());
    let registry = Arc::new(MockTypesRegistry::new());
    registry.install(&hub);

    hub.for_gear(CredStoreGear::MODULE_NAME)
        .install_binding::<dyn tenant_resolver_sdk::PlatformTenantResolverApi>("tenant-resolver")
        .expect("tenant resolver binding");
    let ctx = GearCtx::new(
        CredStoreGear::MODULE_NAME,
        Uuid::new_v4(),
        Arc::new(FixedConfig(json!({ "config": {} }))),
        hub,
        CancellationToken::default(),
    )
    .with_db(DBProvider::new(db));

    CredStoreGear::default()
        .init(&ctx)
        .await
        .expect("init without AuthZ and tenant-resolver in the hub");
    // The declarations are published by the runtime before `init`: `init`
    // itself registers nothing in the registry.
    assert_eq!(registry.calls(Call::Register), 0);
}

/// `init` fails closed without the platform registry API: no secret type can
/// be resolved, so the gear does not come up.
#[tokio::test]
async fn init_fails_without_the_platform_registry_api() {
    let dsn = format!(
        "sqlite:file:credstore_gear_{}?mode=memory&cache=shared",
        Uuid::new_v4()
    );
    let db = connect_db(&dsn, ConnectOpts::default())
        .await
        .expect("connect sqlite");

    let hub = Arc::new(ClientHub::new());

    hub.for_gear(CredStoreGear::MODULE_NAME)
        .install_binding::<dyn tenant_resolver_sdk::PlatformTenantResolverApi>("tenant-resolver")
        .expect("tenant resolver binding");
    let ctx = GearCtx::new(
        CredStoreGear::MODULE_NAME,
        Uuid::new_v4(),
        Arc::new(FixedConfig(json!({ "config": {} }))),
        hub,
        CancellationToken::default(),
    )
    .with_db(DBProvider::new(db));

    let err = CredStoreGear::default()
        .init(&ctx)
        .await
        .expect_err("init without the registry API");
    assert!(
        format!("{err:#}").contains("PlatformTypesRegistryApi"),
        "{err:#}"
    );
}

/// The publication covers the SDK's credential types and plugin spec, the
/// permissions, and the audit topic and event type.
#[test]
fn the_manifest_declares_the_types_permissions_and_audit_entities() {
    let manifest = CredStoreGear::default()
        .descriptor()
        .build_gts_manifest(&FixedConfig(json!({ "config": {} })))
        .expect("manifest");
    let ids: Vec<&str> = manifest
        .documents()
        .iter()
        .map(|(id, _)| id.as_ref())
        .collect();

    for expected in [
        credstore_sdk::CREDENTIAL_RESOURCE_TYPE,
        <credstore_sdk::CredStorePluginSpecV2 as gts::GtsSchema>::TYPE_ID,
        crate::infra::audit::AUDIT_TOPIC_ID,
        crate::infra::audit::SECRET_AUDIT_EVENT_TYPE_ID,
        toolkit_gts::gts_id!("cf.toolkit.authz.permission.v1~cf.core.credstore.credential_read.v1"),
    ] {
        assert!(ids.contains(&expected), "missing {expected} in {ids:?}");
    }
}
