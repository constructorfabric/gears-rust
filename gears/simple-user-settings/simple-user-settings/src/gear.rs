use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::Router;
use toolkit::api::OpenApiRegistry;
use toolkit::{Gear, GearCtx};
use toolkit_db::DBProvider;
use toolkit_db::DbError;
use tracing::info;

use authz_resolver_sdk::{AuthZResolverApi, PolicyEnforcer};

use simple_user_settings_sdk::{NamedSettingsClientV1, SimpleUserSettingsClientV1};

use crate::api::rest::routes;
use crate::config::SettingsConfig;
use crate::domain::local_client::LocalClient;
use crate::domain::service::{Service, ServiceConfig};
use crate::infra::storage::sea_orm_repo::SeaOrmSettingsRepository;

/// Type alias for the concrete service type with ORM repository.
type ConcreteService = Service<SeaOrmSettingsRepository>;

#[toolkit::consumes(contract = authz_resolver_sdk::AuthZResolverApi, from = "authz-resolver")]
#[toolkit::gear(
    name = "simple-user-settings",
    capabilities = [rest, db]
)]
pub struct SettingsGear {
    service: OnceLock<Arc<ConcreteService>>,
}

impl Default for SettingsGear {
    fn default() -> Self {
        Self {
            service: OnceLock::new(),
        }
    }
}

impl toolkit::contracts::DatabaseCapability for SettingsGear {
    fn migrations(&self) -> Vec<Box<dyn sea_orm_migration::MigrationTrait>> {
        use sea_orm_migration::MigratorTrait;
        info!("Providing settings database migrations");
        crate::infra::storage::migrations::Migrator::migrations()
    }
}

#[async_trait]
impl Gear for SettingsGear {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let cfg: SettingsConfig = ctx.config_or_default()?;
        cfg.validate()?;

        let db: Arc<DBProvider<DbError>> = Arc::new(ctx.db_required()?);

        // Repository no longer stores connection - uses &impl DBRunner per-method
        let repo = Arc::new(SeaOrmSettingsRepository::new());

        // Fetch AuthZ resolver from ClientHub
        let authz = ctx
            .client_hub()
            .get::<dyn AuthZResolverApi>()
            .map_err(|e| anyhow::anyhow!("failed to get AuthZ resolver: {e}"))?;
        let policy_enforcer = PolicyEnforcer::new(authz);

        let service_config = ServiceConfig {
            max_field_length: cfg.max_field_length,
            named_settings_per_user: cfg.named_settings_per_user,
            named_value_max_bytes: cfg.named_value_max_bytes,
        };
        let service = Arc::new(Service::new(db, repo, policy_enforcer, service_config));
        self.service
            .set(service.clone())
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;

        let local_client = Arc::new(LocalClient::new(service));
        let settings_client: Arc<dyn SimpleUserSettingsClientV1> = local_client.clone();
        ctx.client_hub().register(settings_client);
        let named_client: Arc<dyn NamedSettingsClientV1> = local_client;
        ctx.client_hub().register(named_client);

        Ok(())
    }
}

#[async_trait]
impl toolkit::contracts::RestApiCapability for SettingsGear {
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<Router> {
        info!("Settings gear: register_rest called");
        let service = self
            .service
            .get()
            .ok_or_else(|| anyhow::anyhow!("Service not initialized"))?
            .clone();

        let router = routes::register_routes(router, openapi, service);
        info!("Settings gear: REST routes registered successfully");
        Ok(router)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_settings_gear_default() {
        let gear = SettingsGear::default();
        assert!(gear.service.get().is_none());
    }

    #[test]
    fn test_settings_gear_multiple_defaults_empty_service() {
        let gear = SettingsGear::default();
        let other = SettingsGear::default();
        assert!(other.service.get().is_none());
        assert!(gear.service.get().is_none());
    }
}
