//! The gear: it declares the task type and runs the worker.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use authn_resolver_sdk::{AuthNResolverApi, ServiceCredentials};
use task_engine_sdk::TaskEngineApi;
use task_engine_sdk::worker::{Worker, WorkerConfig, WorkerIdentity};
use tokio_util::sync::CancellationToken;
use toolkit::{Gear, GearCtx};
use toolkit_security::SecurityContext;

use crate::config::ExampleConfig;
use crate::gts::{EXPORT_REPORT, export_report_schema};
use crate::handler::ExportReport;

/// What the gear holds after `init`.
struct State {
    config: ExampleConfig,
    hub: Arc<toolkit::client_hub::ClientHub>,
}

impl State {
    /// The caller the worker acts as.
    ///
    /// With client credentials it is the service client of the gear, and
    /// its token is renewed for as long as the worker runs. Without them it
    /// is a fixed subject that has no token: enough beside the engine, and
    /// refused by an engine in another process.
    fn identity(&self) -> anyhow::Result<Arc<dyn WorkerIdentity>> {
        let config = &self.config;
        if let Some(credentials) = &config.client_credentials {
            let authn = self
                .hub
                .get::<dyn AuthNResolverApi>()
                .map_err(|e| anyhow::anyhow!("the example needs the AuthN resolver: {e}"))?;
            return Ok(Arc::new(ServiceCredentials::new(authn, credentials)?));
        }
        let ctx = SecurityContext::builder()
            .subject_id(config.subject_id)
            .subject_tenant_id(config.tenant_id)
            .build()
            .map_err(|e| anyhow::anyhow!("the worker has no valid identity: {e}"))?;
        Ok(Arc::new(ctx))
    }
}

/// The example gear.
///
/// `#[toolkit::consumes]` gives it the engine wherever the engine runs: the
/// local client when both gears are in one process, the REST client when
/// the engine is another process. The gear asks for the client in `serve`,
/// after every gear is initialized and the wiring is done, so it names no
/// gear in `deps` and starts without the engine linked in.
///
/// The `AuthN` resolver is consumed the same way: a worker in a process of
/// its own gets its token there.
#[toolkit::consumes(contract = authn_resolver_sdk::AuthNResolverApi, from = "authn-resolver")]
#[toolkit::consumes(contract = task_engine_sdk::TaskEngineApi, from = "task-engine")]
#[toolkit::gear(
    name = "task-engine-example",
    capabilities = [stateful],
    lifecycle(entry = "serve", stop_timeout = "40s"),
    gts_publication(entities = Self::gts_entities)
)]
#[derive(Default)]
pub struct TaskEngineExample {
    state: OnceLock<State>,
}

impl TaskEngineExample {
    /// The task type of the gear. The runtime publishes it to the Types
    /// Registry before any gear starts.
    fn gts_entities(
        inputs: &toolkit::gts_publication::GtsPublicationInputs<'_>,
    ) -> anyhow::Result<Vec<(types_registry_sdk::GtsId, serde_json::Value)>> {
        let config: ExampleConfig = inputs.config_or_default()?;
        if !config.declare_type {
            return Ok(Vec::new());
        }
        let id = types_registry_sdk::GtsId::try_new(EXPORT_REPORT)
            .map_err(|e| anyhow::anyhow!("the example task type has a bad identifier: {e}"))?;
        Ok(vec![(id, export_report_schema())])
    }

    /// Runs the worker until the gear is stopped.
    pub(crate) async fn serve(self: Arc<Self>, cancel: CancellationToken) -> anyhow::Result<()> {
        let state = self
            .state
            .get()
            .ok_or_else(|| anyhow::anyhow!("{}: serve invoked before init", Self::MODULE_NAME))?;
        let config = &state.config;
        if !config.worker_enabled {
            cancel.cancelled().await;
            return Ok(());
        }
        let engine = state
            .hub
            .get::<dyn TaskEngineApi>()
            .map_err(|e| anyhow::anyhow!("the example needs the task engine: {e}"))?;
        let worker = Worker::signed_in(
            engine,
            state.identity()?,
            WorkerConfig {
                concurrency: config.concurrency,
                heartbeat_interval: Duration::from_millis(config.heartbeat_interval_ms.max(100)),
                ..WorkerConfig::new(vec![config.queue.clone()], config.worker_id.clone())
            },
            Arc::new(ExportReport::new(Duration::from_millis(
                config.step_delay_ms,
            ))),
        );
        tracing::info!(queue = %config.queue, worker_id = %config.worker_id, "the example worker runs");
        worker.run(cancel).await.map_err(|error| {
            anyhow::anyhow!("the engine does not take the worker id of the example worker: {error}")
        })?;
        tracing::info!("the example worker stopped");
        Ok(())
    }
}

#[async_trait]
impl Gear for TaskEngineExample {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let config: ExampleConfig = ctx.config_expanded_or_default()?;
        self.state
            .set(State {
                config,
                hub: ctx.client_hub(),
            })
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
        Ok(())
    }
}
