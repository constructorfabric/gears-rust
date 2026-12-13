// Created: 2026-04-16 by Constructor Tech
// Updated: 2026-04-28 by Constructor Tech
// @cpt-dod:cpt-cf-resource-group-dod-e2e-test-suite:p1
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use authz_resolver_sdk::PolicyEnforcer;
use resource_group_sdk::{
    PlatformResourceGroupReadApi, ResourceGroupApi, ResourceGroupTenantCleanup,
    ResourceGroupTenantOwnership,
};
use sea_orm_migration::MigrationTrait;
use toolkit::api::OpenApiRegistry;
use toolkit::{DatabaseCapability, Gear, GearCtx, RestApiCapability};
use toolkit_contract::policy::PolicyStack;
use toolkit_db::DBProvider;
use toolkit_db::DbError;
use tracing::info;

use crate::api::rest::routes;
use crate::config::ResourceGroupConfig;
use crate::domain::group_service::{GroupService, QueryProfile, TenantTypes};
use crate::domain::membership_service::MembershipService;
use crate::domain::read_service::RgReadService;
use crate::domain::rg_service::RgService;
use crate::domain::tenant_cleanup_service::RgTenantCleanupService;
use crate::domain::tenant_ownership_service::RgTenantOwnershipService;
use crate::domain::type_catalog::{RgTypeCatalog, TenantDeletionTypes};
use crate::infra::storage::group_repo::GroupRepository;
use crate::infra::storage::membership_repo::MembershipRepository;
use crate::infra::types_registry::{PlatformTenantDeletionTypes, RegistryTypeCatalog};

pub type ConcreteGroupService = GroupService<GroupRepository>;
pub type ConcreteMembershipService = MembershipService<GroupRepository, MembershipRepository>;
pub type ConcreteRgService = RgService<GroupRepository, MembershipRepository>;

// @cpt-dod:cpt-cf-resource-group-dod-sdk-foundation-gear-scaffold:p1
// @cpt-dod:cpt-cf-resource-group-dod-type-mgmt-managed-publication:p1
/// Resource-group gear.
///
/// Publication (`gts_publication(...)`, run by the runtime before any application
/// `init`): the SDK's group and membership base schemas.
///
/// RG type definitions live only in the types registry: `init` takes its
/// tenant API (`TypesRegistryApi`, consumed and wired before the application
/// group, local or remote) and reads definitions under each caller's context.
/// The tenant-ownership read has no caller, so it reads group-type traits
/// through the platform API (`PlatformTypesRegistryApi`).
///
/// RG provides two contracts, each over `local` and `rest`: `ResourceGroupApi`
/// (tenant plane, the public REST routes) and `PlatformResourceGroupReadApi`
/// (platform plane, `/resource-group/v1/platform`). `init` wires both into the
/// `ClientHub` through the `provides`-generated `wire_*` methods; with no
/// wiring config they register the local services.
#[toolkit::consumes(contract = authz_resolver_sdk::AuthZResolverApi, from = "authz-resolver")]
#[toolkit::consumes(contract = types_registry_sdk::TypesRegistryApi, from = "types-registry")]
#[toolkit::consumes(contract = types_registry_sdk::PlatformTypesRegistryApi, from = "types-registry")]
#[toolkit::gear(
    name = "resource-group",
    capabilities = [db, rest],
    gts_publication(crates = [resource_group_sdk]),
)]
#[toolkit::provides(
    contract = resource_group_sdk::ResourceGroupApi,
    local = Self::build_api,
    transports = [local, rest],
)]
#[toolkit::provides(
    contract = resource_group_sdk::PlatformResourceGroupReadApi,
    local = Self::build_platform_reads,
    transports = [local, rest],
)]
#[allow(clippy::struct_field_names)]
pub struct ResourceGroup {
    group_service: OnceLock<Arc<ConcreteGroupService>>,
    membership_service: OnceLock<Arc<ConcreteMembershipService>>,
}

impl Default for ResourceGroup {
    fn default() -> Self {
        Self {
            group_service: OnceLock::new(),
            membership_service: OnceLock::new(),
        }
    }
}

#[async_trait]
impl Gear for ResourceGroup {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let cfg: ResourceGroupConfig = ctx.config_or_default()?;
        cfg.validate()?;
        info!(
            tenant_type_paths = ?cfg.tenant_type_paths,
            "Loaded resource-group configuration"
        );

        // Acquire DB capability (secure wrapper)
        let db: Arc<DBProvider<DbError>> = Arc::new(ctx.db_required()?);

        // The AuthZ resolver is consumed, wired after `init` (locally or
        // remotely); the enforcer fetches it from the hub per call.
        // RG owns the canonical membership and closure tables, but its group
        // resources are nested through `parent_id`/`resource_group_closure`,
        // not represented by membership rows. Their descriptors do not opt in
        // to native group predicates, and RG does not advertise the service-
        // level capabilities either; the PDP must expand group scopes to
        // explicit `in` predicates, or deny.
        let enforcer = PolicyEnforcer::from_hub(ctx.client_hub());

        // Create repo instances
        let group_repo = Arc::new(GroupRepository);
        let membership_repo = Arc::new(MembershipRepository);

        // RG type definitions: the types registry's tenant API, read under
        // each caller's `SecurityContext`. No local definition catalogue or cache (`gts_type` is only an identity dictionary).
        let registry: Arc<dyn types_registry_sdk::TypesRegistryApi> = ctx
            .client_hub()
            .get::<dyn types_registry_sdk::TypesRegistryApi>()
            .map_err(|e| anyhow::anyhow!("failed to get TypesRegistryApi: {e}"))?;
        let types: Arc<dyn RgTypeCatalog> = Arc::new(RegistryTypeCatalog::new(registry));
        // Group-type traits for the tenant-ownership read, platform-wide.
        // Resolved per read, like the AuthZ resolver: RG's own init does not
        // need the platform API, and the read fails closed without it.
        let deletion_types: Arc<dyn TenantDeletionTypes> =
            Arc::new(PlatformTenantDeletionTypes::from_hub(ctx.client_hub()));

        // Create GroupService with default query profile and PolicyEnforcer
        let profile = QueryProfile::default();
        // The composition root is where the metrics recorder is chosen. The
        // service itself defaults to the no-op one, so nothing that builds a
        // `GroupService` outside this path -- tests, mostly -- records or
        // pays for anything.
        let group_service = Arc::new(
            GroupService::new(
                db.clone(),
                profile,
                enforcer.clone(),
                group_repo.clone(),
                types.clone(),
            )
            .with_metrics(Arc::new(
                crate::infra::metrics::RgMetricsMeter::from_global(),
            ))
            .with_tenant_types(TenantTypes::new(cfg.tenant_type_paths)),
        );

        self.group_service
            .set(group_service)
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;

        // Create MembershipService with PolicyEnforcer for AuthZ enforcement
        let membership_service = Arc::new(MembershipService::new(
            db,
            enforcer,
            group_repo,
            types,
            membership_repo,
        ));
        self.membership_service
            .set(membership_service.clone())
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;

        // Application init: register SDK clients before client wiring and route composition.
        let group_svc = self
            .group_service
            .get()
            .ok_or_else(|| anyhow::anyhow!("{} group_service not initialized", Self::MODULE_NAME))?
            .clone();

        // The local factories below find the services here; the key is crate-private.
        ctx.client_hub()
            .register::<LocalServices>(Arc::new(LocalServices {
                group_service: group_svc.clone(),
                membership_service,
            }));
        self.wire_resource_group_api(ctx).await?;
        self.wire_platform_resource_group_read_api(ctx).await?;

        // Un-gated, in-process tenant-lifecycle cleanup (hard-delete of a
        // soft-deleted tenant) -- see `ResourceGroupTenantCleanup`'s doc
        // comment for why it cannot go through the PEP. Never on the tenant plane.
        let cleanup_client: Arc<dyn ResourceGroupTenantCleanup> =
            Arc::new(RgTenantCleanupService::new(group_svc.clone()));
        ctx.client_hub()
            .register::<dyn ResourceGroupTenantCleanup>(cleanup_client);

        // Un-gated, in-process tenant-ownership read (the soft-delete
        // precondition) -- see `ResourceGroupTenantOwnership`'s doc comment for
        // why it cannot go through the PEP. Never on the tenant plane.
        let ownership_client: Arc<dyn ResourceGroupTenantOwnership> =
            Arc::new(RgTenantOwnershipService::new(group_svc, deletion_types));
        ctx.client_hub()
            .register::<dyn ResourceGroupTenantOwnership>(ownership_client);

        info!(
            "Resource Group gear initialized (ClientHub: ResourceGroupApi + PlatformResourceGroupReadApi + ResourceGroupTenantCleanup + ResourceGroupTenantOwnership)"
        );
        Ok(())
    }
}

impl ResourceGroup {
    /// Local factory of `ResourceGroupApi`, invoked by `#[toolkit::provides]`
    /// when the wiring resolves to `Local` (the default).
    fn build_api(
        ctx: &GearCtx,
        _policies: Arc<PolicyStack>,
    ) -> anyhow::Result<Arc<dyn ResourceGroupApi>> {
        let local = LocalServices::of(ctx)?;
        Ok(Arc::new(RgService::new(
            local.group_service.clone(),
            local.membership_service.clone(),
        )))
    }

    /// Local factory of `PlatformResourceGroupReadApi`.
    fn build_platform_reads(
        ctx: &GearCtx,
        _policies: Arc<PolicyStack>,
    ) -> anyhow::Result<Arc<dyn PlatformResourceGroupReadApi>> {
        let local = LocalServices::of(ctx)?;
        Ok(Arc::new(RgReadService::new(
            local.group_service.clone(),
            local.membership_service.clone(),
        )))
    }
}

/// The gear's services, published in the `ClientHub` under a type no other
/// crate can name, so the `provides` local factories (plain functions with no
/// `self`) can build the contract implementations from them.
pub(crate) struct LocalServices {
    group_service: Arc<ConcreteGroupService>,
    membership_service: Arc<ConcreteMembershipService>,
}

impl LocalServices {
    fn of(ctx: &GearCtx) -> anyhow::Result<Arc<Self>> {
        ctx.client_hub().get::<Self>().map_err(|e| {
            anyhow::anyhow!(
                "{}: the local services are registered before wiring: {e}",
                ResourceGroup::MODULE_NAME
            )
        })
    }
}

impl DatabaseCapability for ResourceGroup {
    fn migrations(&self) -> Vec<Box<dyn MigrationTrait>> {
        use sea_orm_migration::MigratorTrait;
        info!("Providing resource_group database migrations");
        crate::infra::storage::migrations::Migrator::migrations()
    }
}

impl RestApiCapability for ResourceGroup {
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: axum::Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<axum::Router> {
        info!("Registering resource_group REST routes");

        let group_service = self
            .group_service
            .get()
            .ok_or_else(|| anyhow::anyhow!("GroupService not initialized"))?
            .clone();

        let membership_service = self
            .membership_service
            .get()
            .ok_or_else(|| anyhow::anyhow!("MembershipService not initialized"))?
            .clone();

        let router = routes::register_routes(router, openapi, group_service, membership_service);

        info!("Resource Group REST routes registered successfully");
        Ok(router)
    }
}

#[cfg(test)]
#[path = "gear_tests.rs"]
mod gear_tests;
