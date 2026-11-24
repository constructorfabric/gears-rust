//! The tenant pricing settings at startup.
//!
//! The gear's place in the start order, and the gear's manifest over the real types registry
//! and the real Settings Service: the registry admits every setting type, the Settings Service
//! declares each setting at its own `init` from the manifest of the gear linked into its
//! process, a tenant that stored nothing reads each declared default before pricing has
//! started, and the gear's settings source reads the declared defaults.
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use bss_pricing::domain::resolve::TenantDefaults;
use bss_pricing::domain::tenant_settings::{TenantSettings, TenantSettingsSource};
use bss_pricing::infra::reference_ticker::system_actor;
use bss_pricing::infra::tenant_settings::SettingsServiceSource;
use bss_pricing::module::BssPricingGear;
use serde_json::{Value, json};
use settings_service::SettingsService;
use settings_service_sdk::models::GetEffectiveRequest;
use settings_service_sdk::{EffectiveSource, SettingKey, SettingsReaderClient};
use tenant_resolver_sdk::{
    GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions, GetDescendantsResponse,
    GetTenantsOptions, IsAncestorOptions, TenantId, TenantInfo, TenantRef, TenantResolverClient,
    TenantResolverError, TenantStatus,
};
use tokio_util::sync::CancellationToken;
use toolkit::config::ConfigProvider;
use toolkit::contracts::DatabaseCapability;
use toolkit::gts_publication::{GtsPublicationCapability, PreparedGtsPublication};
use toolkit::registry::GearRegistry;
use toolkit::{ClientHub, Gear, GearCtx};
use toolkit_canonical_errors::CanonicalError;
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::{ConnectOpts, DBProvider, DbError, connect_db};
use toolkit_security::SecurityContext;
use types_registry::gear::TypesRegistryGear;
use types_registry_sdk::PlatformTypesRegistryApi;
use uuid::Uuid;

mod common;

const PRICING: &str = "bss-pricing";
const SETTINGS: &str = "settings-service";
const REGISTRY: &str = "types-registry";

/// The base every setting type derives from; a setting's key starts with it.
const SETTING_TYPE_BASE: &str = "gts.cf.core.settings.setting_type.v2~";

/// The full key of the setting named `name`.
fn key_of(name: &str) -> String {
    format!("{SETTING_TYPE_BASE}cf.bss.pricing.{name}.v1~")
}

/// The setting types among the documents of a prepared manifest, sorted. The manifest carries
/// the gear's permissions and authz labels beside them.
fn setting_types_of(prepared: &PreparedGtsPublication) -> Vec<String> {
    let mut published: Vec<String> = prepared
        .gts_manifest()
        .documents()
        .iter()
        .map(|(id, _)| id.to_string())
        .filter(|id| id.starts_with(SETTING_TYPE_BASE))
        .collect();
    published.sort();
    published
}

/// Each declared setting with the value a tenant that stored nothing reads.
fn defaults() -> Vec<(&'static str, Value)> {
    vec![
        ("default_timing", json!({ "timing": "advance" })),
        ("default_gl", json!({})),
        ("default_tax_category", json!({})),
        ("invoice_line_templates", json!({})),
        ("offered_currencies", json!({ "currencies": [] })),
    ]
}

/// A config provider answering every gear with an empty section.
struct EmptySections(Value);

impl ConfigProvider for EmptySections {
    fn get_gear_config(&self, _gear_name: &str) -> Option<&Value> {
        Some(&self.0)
    }
}

fn empty_sections() -> Arc<EmptySections> {
    Arc::new(EmptySections(json!({ "config": {} })))
}

/// A deployment that configures no gear.
struct NoSections;

impl ConfigProvider for NoSections {
    fn get_gear_config(&self, _gear_name: &str) -> Option<&Value> {
        None
    }
}

// ── The gear's place in the start order ─────────────────────────────────────

/// The gear as `#[toolkit::gear]` registers it, with the gears it names linked in.
#[test]
fn the_gear_starts_after_the_settings_service() {
    let registry = GearRegistry::discover_and_build().expect("the linked gears form a start order");
    let position = |name: &str| {
        registry
            .gears()
            .iter()
            .position(|gear| gear.name() == name)
            .unwrap_or_else(|| panic!("`{name}` is not registered"))
    };
    let pricing = &registry.gears()[position(PRICING)];
    assert!(
        pricing.deps().contains(&SETTINGS),
        "`{PRICING}` names {:?} and not `{SETTINGS}`: that gear publishes the base the setting \
         types derive from and declares the settings from them",
        pricing.deps()
    );
    assert!(position(SETTINGS) < position(PRICING));
}

// ── What the gear publishes ─────────────────────────────────────────────────

#[test]
fn the_manifest_carries_one_type_for_each_setting() {
    let hub = ClientHub::new();
    hub.register::<dyn PlatformTypesRegistryApi>(Arc::new(
        types_registry_sdk::testing_platform::MockTypesRegistry::new(),
    ));
    let prepared = PreparedGtsPublication::prepare(
        BssPricingGear::default().descriptor(),
        empty_sections().as_ref(),
        &hub,
    )
    .expect("the manifest is prepared");
    let published = setting_types_of(&prepared);
    let mut expected: Vec<String> = defaults().iter().map(|(name, _)| key_of(name)).collect();
    expected.sort();
    assert_eq!(published, expected);
}

#[test]
fn a_deployment_that_does_not_configure_the_gear_publishes_nothing() {
    // The gear starts nothing when it has no configuration; its settings would be settings
    // of a gear that is not there.
    let hub = ClientHub::new();
    hub.register::<dyn PlatformTypesRegistryApi>(Arc::new(
        types_registry_sdk::testing_platform::MockTypesRegistry::new(),
    ));
    let prepared =
        PreparedGtsPublication::prepare(BssPricingGear::default().descriptor(), &NoSections, &hub)
            .expect("the manifest is prepared");
    assert_eq!(setting_types_of(&prepared), Vec::<String>::new());
}

/// A policy decision point that is down: startup asks it nothing.
struct UnreachablePdp;

#[async_trait]
impl authz_resolver_sdk::AuthZResolverApi for UnreachablePdp {
    async fn evaluate(
        &self,
        _ctx: toolkit_security::PlatformSecurityContext,
        _request: authz_resolver_sdk::EvaluationRequest,
    ) -> Result<authz_resolver_sdk::EvaluationResponse, CanonicalError> {
        Err(CanonicalError::service_unavailable().create())
    }

    async fn evaluate_batch(
        &self,
        ctx: toolkit_security::PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

// ── The gear over the real registry and the real Settings Service ───────────

async fn in_memory(
    migrations: Vec<Box<dyn sea_orm_migration::MigrationTrait>>,
) -> DBProvider<DbError> {
    let db = connect_db(
        "sqlite::memory:",
        ConnectOpts {
            max_conns: Some(1),
            min_conns: Some(1),
            ..ConnectOpts::default()
        },
    )
    .await
    .expect("an in-memory database");
    run_migrations_for_testing(&db, migrations)
        .await
        .expect("the migrations apply");
    DBProvider::new(db)
}

fn context(gear: &'static str, hub: &Arc<ClientHub>, db: DBProvider<DbError>) -> GearCtx {
    GearCtx::new(
        gear,
        Uuid::new_v4(),
        empty_sections(),
        Arc::clone(hub),
        CancellationToken::new(),
    )
    .with_db(db)
}

/// A platform of two tenants: the root and one tenant directly under it.
struct TwoTenants {
    root: Uuid,
    tenant: Uuid,
}

impl TwoTenants {
    fn reference(&self, id: Uuid) -> Result<TenantRef, TenantResolverError> {
        let parent_id = if id == self.root {
            None
        } else if id == self.tenant {
            Some(TenantId(self.root))
        } else {
            return Err(TenantResolverError::TenantNotFound {
                tenant_id: TenantId(id),
            });
        };
        Ok(TenantRef {
            id: TenantId(id),
            status: TenantStatus::Active,
            tenant_type: None,
            parent_id,
            self_managed: false,
        })
    }

    fn info(&self, id: Uuid) -> Result<TenantInfo, TenantResolverError> {
        let reference = self.reference(id)?;
        Ok(TenantInfo {
            id: reference.id,
            name: id.to_string(),
            status: reference.status,
            tenant_type: None,
            parent_id: reference.parent_id,
            self_managed: false,
        })
    }
}

#[async_trait]
impl TenantResolverClient for TwoTenants {
    async fn get_tenant(
        &self,
        _ctx: &SecurityContext,
        id: TenantId,
    ) -> Result<TenantInfo, TenantResolverError> {
        self.info(id.0)
    }

    async fn get_root_tenant(
        &self,
        _ctx: &SecurityContext,
    ) -> Result<TenantInfo, TenantResolverError> {
        self.info(self.root)
    }

    async fn get_tenants(
        &self,
        _ctx: &SecurityContext,
        ids: &[TenantId],
        _options: &GetTenantsOptions,
    ) -> Result<Vec<TenantInfo>, TenantResolverError> {
        Ok(ids.iter().filter_map(|id| self.info(id.0).ok()).collect())
    }

    async fn get_ancestors(
        &self,
        _ctx: &SecurityContext,
        id: TenantId,
        _options: &GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, TenantResolverError> {
        let tenant = self.reference(id.0)?;
        let ancestors = match tenant.parent_id {
            Some(parent) => vec![self.reference(parent.0)?],
            None => Vec::new(),
        };
        Ok(GetAncestorsResponse { tenant, ancestors })
    }

    async fn get_descendants(
        &self,
        _ctx: &SecurityContext,
        id: TenantId,
        _options: &GetDescendantsOptions,
    ) -> Result<GetDescendantsResponse, TenantResolverError> {
        let tenant = self.reference(id.0)?;
        let descendants = if id.0 == self.root {
            vec![self.reference(self.tenant)?]
        } else {
            Vec::new()
        };
        Ok(GetDescendantsResponse {
            tenant,
            descendants,
        })
    }

    async fn is_ancestor(
        &self,
        _ctx: &SecurityContext,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        _options: &IsAncestorOptions,
    ) -> Result<bool, TenantResolverError> {
        Ok(ancestor_id.0 == self.root && descendant_id.0 == self.tenant)
    }
}

/// The types registry and the Settings Service as a host has them when pricing's `init` runs:
/// the registry initialized, every gear's manifest admitted, and the Settings Service started.
struct Platform {
    hub: Arc<ClientHub>,
    _registry: TypesRegistryGear,
    _settings: SettingsService,
}

/// Publish a gear's manifest as the runtime does before any application `init`.
async fn publish(gear: &dyn GtsPublicationCapability, name: &str, hub: &Arc<ClientHub>) {
    PreparedGtsPublication::prepare(gear.descriptor(), empty_sections().as_ref(), hub)
        .unwrap_or_else(|error| panic!("the manifest of `{name}` is prepared: {error:#}"))
        .publish(&CancellationToken::new(), Arc::new(|_: &str| {}))
        .await
        .unwrap_or_else(|error| panic!("the registry admits the manifest of `{name}`: {error:#}"));
}

impl Platform {
    /// A started platform in which `tenant` sits directly under the root tenant.
    async fn started_with(tenant: Uuid) -> Self {
        let hub = Arc::new(ClientHub::new());
        hub.register::<dyn TenantResolverClient>(Arc::new(TwoTenants {
            root: Uuid::new_v4(),
            tenant,
        }));

        let registry = TypesRegistryGear::default();
        let ctx = context(REGISTRY, &hub, in_memory(registry.migrations()).await);
        registry.init(&ctx).await.expect("types-registry init");

        // The runtime admits every gear's manifest before any application `init`: the
        // Settings Service's base first, which pricing's setting types derive from. The
        // Settings Service declares from the manifest pricing builds in this process, and
        // only compares the registry's copy with it.
        let settings = SettingsService::default();
        publish(&settings, SETTINGS, &hub).await;
        publish(&BssPricingGear::default(), PRICING, &hub).await;

        hub.register::<dyn credstore_sdk::CredStoreClientV1>(Arc::new(
            credstore_sdk::test_util::MockCredStoreClient::empty(),
        ));
        let ctx = context(SETTINGS, &hub, in_memory(settings.migrations()).await);
        settings.init(&ctx).await.expect("settings-service init");

        Self {
            hub,
            _registry: registry,
            _settings: settings,
        }
    }
}

fn effective(name: &str, tenant: Uuid) -> GetEffectiveRequest {
    GetEffectiveRequest {
        key: SettingKey::parse(&key_of(name)).expect("a setting key"),
        scope: format!("/tenants/{tenant}"),
    }
}

/// The settings are declared by the time pricing's own `init` runs: the manifest is admitted
/// before any `init`, and the Settings Service, which pricing names in its `deps`, declares
/// from it at its own.
#[tokio::test]
async fn the_settings_are_declared_before_the_gear_starts() {
    let tenant = Uuid::new_v4();
    let platform = Platform::started_with(tenant).await;
    let reader = platform
        .hub
        .get::<dyn SettingsReaderClient>()
        .expect("the reader is bound");
    let actor = system_actor(tenant).expect("the gear's own actor");

    // A tenant that stored nothing reads each declared default.
    for (name, default) in defaults() {
        let read = reader
            .get_effective(&actor, effective(name, tenant))
            .await
            .unwrap_or_else(|error| panic!("{name} is readable: {error}"));
        assert_eq!(read.source, EffectiveSource::SchemaDefault, "{name}");
        assert_eq!(read.value, default, "{name}");
    }

    // The gear starts over what is declared, and declares nothing itself.
    platform
        .hub
        .register::<dyn authz_resolver_sdk::AuthZResolverApi>(Arc::new(UnreachablePdp));
    let pricing = BssPricingGear::default();
    // The context the runtime hands the gear's `init` carries the manifest it admitted.
    let manifest = pricing
        .descriptor()
        .build_gts_manifest(empty_sections().as_ref())
        .expect("the gear's manifest builds");
    let ctx = context(
        PRICING,
        &platform.hub,
        common::migrated_db().await.expect("a migrated database"),
    )
    .with_gts_publication_manifest_for_test(Arc::new(manifest));
    pricing.init(&ctx).await.expect("pricing init");
}

/// The read every pricing decision makes, against the real Settings Service: its bulk read knows
/// every key the gear asks for and answers the declared defaults in the shape the gear reads.
#[tokio::test]
async fn the_settings_source_reads_the_declared_defaults_from_the_real_settings_service() {
    let tenant = Uuid::new_v4();
    let platform = Platform::started_with(tenant).await;
    let source = SettingsServiceSource::new(Arc::clone(&platform.hub));

    assert_eq!(
        source
            .effective(tenant)
            .await
            .expect("the declared defaults are read"),
        TenantSettings {
            defaults: TenantDefaults {
                default_timing: "advance".to_owned(),
                default_gl: None,
                default_tax_category: None,
                invoice_line_templates: BTreeMap::new(),
            },
            offered_currencies: Vec::new(),
        }
    );
}
