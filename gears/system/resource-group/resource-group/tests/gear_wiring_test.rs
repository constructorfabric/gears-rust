#![allow(clippy::expect_used)]
//! `init` wires both provided contracts through the `#[toolkit::provides]`
//! `wire_*` methods (contract IR validation, wiring config, local factory):
//! with no wiring configuration the `ClientHub` serves the local services
//! under `ResourceGroupApi` (and its alias `ResourceGroupClient`) and
//! `PlatformResourceGroupReadApi`.

use std::sync::Arc;

use resource_group::ResourceGroup;
use resource_group::infra::storage::migrations::Migrator;
use resource_group_sdk::{PlatformResourceGroupReadApi, ResourceGroupApi, ResourceGroupClient};
use sea_orm_migration::MigratorTrait;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::{ClientHub, ConfigProvider, Gear, GearCtx};
use toolkit_canonical_errors::CanonicalError;
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::{ConnectOpts, connect_db, legacy::DBProvider};
use toolkit_odata::ODataQuery;
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use types_registry_sdk::testing_platform::MockTypesRegistry;
use uuid::Uuid;

struct FixedConfig(Value);

impl ConfigProvider for FixedConfig {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        (gear == ResourceGroup::MODULE_NAME).then_some(&self.0)
    }
}

#[tokio::test]
async fn init_wires_both_contracts_locally() {
    let dsn = format!(
        "sqlite:file:resource_group_wiring_{}?mode=memory&cache=shared",
        Uuid::new_v4()
    );
    let db = connect_db(&dsn, ConnectOpts::default())
        .await
        .expect("connect sqlite");
    run_migrations_for_testing(&db, Migrator::migrations())
        .await
        .expect("run migrations");

    let hub = Arc::new(ClientHub::new());
    Arc::new(MockTypesRegistry::new()).install(&hub);
    let ctx = GearCtx::new(
        ResourceGroup::MODULE_NAME,
        Uuid::new_v4(),
        Arc::new(FixedConfig(json!({ "config": {} }))),
        Arc::clone(&hub),
        CancellationToken::default(),
    )
    .with_db(DBProvider::new(db));

    ResourceGroup::default().init(&ctx).await.expect("init");

    let api = hub
        .get::<dyn ResourceGroupApi>()
        .expect("ResourceGroupApi is wired");
    let alias = hub
        .get::<dyn ResourceGroupClient>()
        .expect("the alias resolves the same entry");
    assert!(Arc::ptr_eq(&api, &alias), "one registration, two names");

    // An unknown id answers before any PDP call, so no AuthZ is needed here.
    let caller = SecurityContext::builder()
        .subject_id(Uuid::now_v7())
        .subject_tenant_id(Uuid::now_v7())
        .build()
        .expect("a caller");
    let err = api
        .get_group(&caller, Uuid::now_v7())
        .await
        .expect_err("no such group");
    assert!(
        matches!(err, CanonicalError::NotFound { .. }),
        "the local service answered, got {err:?}"
    );

    let reads = hub
        .get::<dyn PlatformResourceGroupReadApi>()
        .expect("PlatformResourceGroupReadApi is wired");
    let page = reads
        .list_groups(
            &PlatformSecurityContext::outbound_marker(),
            &ODataQuery::default(),
        )
        .await
        .expect("an unscoped read of the empty store");
    assert!(page.items.is_empty());
}
