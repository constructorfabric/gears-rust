//! Retain the prepared router between stages; layer a clone for publication.

use std::sync::Arc;

use axum::Router;

use super::HostRuntime;
use crate::contracts::OpenApiRegistry;
use crate::exposed_rest::RouteLedger;
use crate::healthcheck::RestHealthcheckRegistry;
use crate::registry::{GearEntry, RegistryError, RestApiCap};

pub(super) struct RestComposition {
    router: Router,
    health: Arc<RestHealthcheckRegistry>,
    /// Shared by the system and application groups: they serve one listener.
    ledger: RouteLedger,
}

impl HostRuntime {
    pub(super) fn rest_health_registry(&self) -> Arc<RestHealthcheckRegistry> {
        let health = Arc::new(RestHealthcheckRegistry::with_cancellation(
            self.owned.clone(),
        ));
        health.register(
            "readiness",
            Arc::new(crate::runtime::ReadinessHealthcheck::new(Arc::clone(
                &self.dep_checker,
            ))),
        );
        health
    }

    pub(super) async fn bind_rest_bootstrap(
        &self,
    ) -> Result<Option<RestComposition>, RegistryError> {
        let Some((entry, host)) = self.rest_host() else {
            return Ok(None);
        };
        let prepare = |source| RegistryError::RestPrepare {
            gear: entry.name,
            source,
        };
        let ctx = self
            .ctx_builder
            .for_gear(entry.name)
            .await
            .map_err(prepare)?;
        let health = self.rest_health_registry();
        let router = host
            .rest_bootstrap(&ctx, Arc::clone(&health), self.owned.clone())
            .await
            .map_err(prepare)?;
        Ok(router.map(|router| RestComposition {
            router,
            health,
            ledger: RouteLedger::default(),
        }))
    }

    pub(super) async fn add_rest_routes(
        &self,
        mut router: Router,
        health: &Arc<RestHealthcheckRegistry>,
        entries: &[&GearEntry],
        registry: &dyn OpenApiRegistry,
        ledger: &mut RouteLedger,
    ) -> Result<Router, RegistryError> {
        for entry in entries {
            let Some(rest) = entry.caps.query::<RestApiCap>() else {
                continue;
            };
            let ctx = self
                .ctx_builder
                .for_gear(entry.name)
                .await
                .map_err(|source| RegistryError::RestRegister {
                    gear: entry.name,
                    source,
                })?;
            router = ledger
                .add_gear(entry, rest.as_ref(), &ctx, router, registry)
                .map_err(|source| RegistryError::RestRegister {
                    gear: entry.name,
                    source,
                })?;
            if let Some(check) = rest.healthcheck(&ctx) {
                health.register(entry.name, check);
            }
        }
        Ok(router)
    }

    pub(super) async fn publish_system_rest(
        &self,
        composition: &mut RestComposition,
        system: &[&GearEntry],
    ) -> Result<(), RegistryError> {
        let (entry, host) = self
            .rest_host()
            .ok_or(RegistryError::RestHostNotFoundAfterValidation)?;
        composition.router = self
            .add_rest_routes(
                composition.router.clone(),
                &composition.health,
                system,
                host.as_registry(),
                &mut composition.ledger,
            )
            .await?;
        let finalize = |source| RegistryError::RestFinalize {
            gear: entry.name,
            source,
        };
        let ctx = self
            .ctx_builder
            .for_gear(entry.name)
            .await
            .map_err(finalize)?;
        host.rest_finalize_bootstrap(
            &ctx,
            composition.router.clone(),
            Arc::clone(&composition.health),
        )
        .map_err(finalize)?;
        self.run_directory_register_phase(system).await
    }

    pub(super) async fn finish_rest_bootstrap(
        &self,
        mut composition: RestComposition,
        app: &[&GearEntry],
    ) -> Result<(), RegistryError> {
        let (entry, host) = self
            .rest_host()
            .ok_or(RegistryError::RestHostNotFoundAfterValidation)?;
        let router = self
            .add_rest_routes(
                composition.router,
                &composition.health,
                app,
                host.as_registry(),
                &mut composition.ledger,
            )
            .await?;
        let finalize = |source| RegistryError::RestFinalize {
            gear: entry.name,
            source,
        };
        let ctx = self
            .ctx_builder
            .for_gear(entry.name)
            .await
            .map_err(finalize)?;
        drop(
            host.rest_finalize(&ctx, router, composition.health)
                .map_err(finalize)?,
        );
        Ok(())
    }
}
