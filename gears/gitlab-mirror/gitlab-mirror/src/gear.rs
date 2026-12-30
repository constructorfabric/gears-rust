use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::Router;
use tokio_util::sync::CancellationToken;
use toolkit::api::OpenApiRegistry;
use toolkit::{Gear, GearCtx, Healthcheck, HealthcheckResult, RestApiCapability};
use tracing::info;

use crate::api::rest::routes;
use crate::config::GitlabMirrorConfig;
use crate::domain::service::Service;

#[toolkit::gear(
    name = "gitlab-mirror",
    capabilities = [rest, stateful],
    lifecycle(entry = "serve", stop_timeout = "30s")
)]
#[derive(Default)]
pub struct GitlabMirrorGear {
    service: OnceLock<Arc<Service>>,
    rest_enabled: AtomicBool,
    running: Arc<AtomicBool>,
}

impl GitlabMirrorGear {
    async fn serve(self: Arc<Self>, cancel: CancellationToken) -> anyhow::Result<()> {
        self.running.store(true, Ordering::Release);
        info!(gear = Self::MODULE_NAME, "Gear started");
        cancel.cancelled().await;
        self.running.store(false, Ordering::Release);
        info!(gear = Self::MODULE_NAME, "Gear stopped");
        Ok(())
    }
}

#[async_trait]
impl Gear for GitlabMirrorGear {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let config: GitlabMirrorConfig = ctx.config_or_default()?;
        self.rest_enabled
            .store(config.rest.enabled, Ordering::Release);
        self.service
            .set(Arc::new(Service))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))
    }
}

impl RestApiCapability for GitlabMirrorGear {
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<Router> {
        let service = self
            .service
            .get()
            .ok_or_else(|| anyhow::anyhow!("{} service not initialized", Self::MODULE_NAME))?;

        if !self.rest_enabled.load(Ordering::Acquire) {
            info!(gear = Self::MODULE_NAME, "REST routes are turned off");
            return Ok(router);
        }
        Ok(routes::register_routes(
            router,
            openapi,
            Arc::clone(service),
        ))
    }

    fn healthcheck(&self, _ctx: &GearCtx) -> Option<Arc<dyn Healthcheck>> {
        Some(Arc::new(GitlabMirrorHealthcheck {
            running: Arc::clone(&self.running),
        }))
    }
}

struct GitlabMirrorHealthcheck {
    running: Arc<AtomicBool>,
}

#[async_trait]
impl Healthcheck for GitlabMirrorHealthcheck {
    fn name(&self) -> &'static str {
        GitlabMirrorGear::MODULE_NAME
    }

    async fn check(&self) -> HealthcheckResult {
        if self.running.load(Ordering::Acquire) {
            HealthcheckResult::healthy()
        } else {
            HealthcheckResult::unhealthy("gitlab-mirror is not running")
        }
    }
}
