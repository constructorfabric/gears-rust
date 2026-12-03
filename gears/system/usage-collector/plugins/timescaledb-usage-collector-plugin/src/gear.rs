use std::sync::Arc;

use async_trait::async_trait;
use toolkit::Gear;
use toolkit::context::GearCtx;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationInputs;
use toolkit::plugins::bind_plugin_instances;
use tracing::info;
use types_registry_sdk::GtsId;
use usage_collector_sdk::{UsageCollectorPluginSpecV1, UsageCollectorPluginV1};

use crate::config::TimescaleDbPluginConfig;
use crate::domain::adapter::StorageAdapter;
use crate::domain::ports::{CatalogStore, RecordStore};
use crate::infra::metrics::Metrics;
use crate::infra::storage::catalog_store::PgCatalogStore;
use crate::infra::storage::pool::{MIGRATOR, apply_post_migration_setup, build_pool, check_dsn};
use crate::infra::storage::record_store::PgRecordStore;

/// GTS instance segment of this plugin's registration.
pub const INSTANCE_SUFFIX: &str = "cf.core._.timescaledb_usage_collector.v1";

/// `TimescaleDB` Usage Collector storage backend plugin module.
///
/// Conforms to the storage Plugin SPI. The runtime publishes the plugin
/// instance built from the configuration (vendor + priority) before `init`;
/// `init` connects + migrates a `TimescaleDB` database, then binds the scoped
/// `StorageAdapter` client to the admitted instance so the plugin host
/// resolves it on first dispatch. Until then the host reports the plugin
/// unavailable. The gear never calls the registry itself, so the registry may
/// run in another process.
#[toolkit::gear(
    name = "timescaledb-usage-collector-plugin",
    gts_publication(entities = Self::plugin_instance),
)]
#[derive(Default)]
pub struct TimescaleDbUsageCollectorPlugin;

impl TimescaleDbUsageCollectorPlugin {
    /// The publication's config-only document: the plugin instance. An invalid
    /// configuration fails here, before anything reaches the registry.
    fn plugin_instance(
        inputs: &GtsPublicationInputs<'_>,
    ) -> anyhow::Result<Vec<(GtsId, serde_json::Value)>> {
        let cfg: TimescaleDbPluginConfig = inputs.config_expanded_or_default()?;
        cfg.validate()
            .map_err(|e| anyhow::anyhow!("invalid timescaledb plugin config: {e}"))?;
        // `build_pool` would reject a malformed DSN only after the instance
        // was admitted: reject it before publishing.
        check_dsn(&cfg)?;
        let (id, document) = PluginV1::<UsageCollectorPluginSpecV1>::build_registration(
            INSTANCE_SUFFIX,
            cfg.vendor,
            cfg.priority,
        )?;
        Ok(vec![(GtsId::try_new(id.as_ref())?, document)])
    }
}

#[async_trait]
impl Gear for TimescaleDbUsageCollectorPlugin {
    // @cpt-flow:cpt-cf-usage-collector-flow-foundation-plugin-host-binding:p1
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let cfg: TimescaleDbPluginConfig = ctx.config_expanded_or_default()?;
        cfg.validate()
            .map_err(|e| anyhow::anyhow!("invalid timescaledb plugin config: {e}"))?;
        // The runtime admitted this gear's instance before `init`: with none to
        // bind, fail before any startup I/O.
        let manifest = ctx.gts_publication_manifest()?;

        // Connect, migrate, and install the config-driven retention policy.
        // Race the startup-I/O sequence against the gear's cancellation token so
        // a shutdown mid-startup aborts promptly instead of blocking on each
        // call's own timeout. `Metrics::new` and the migration-failure counter
        // stay inside the raced block (the metric needs the pool; the counter
        // must still fire on a migration error), so the block yields the
        // `(pool, metrics)` it built. The `ready` gauge is deliberately left
        // unset (0) here: it is flipped to 1 only once the full init sequence
        // has succeeded (see below), so the gauge means "fully initialized",
        // not merely "migrated".
        let cancel = ctx.cancellation_token().clone();
        let (pool, metrics) = toolkit::tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(anyhow::anyhow!("init cancelled during shutdown"));
            }
            res = async {
                let pool = build_pool(&cfg).await?;
                let metrics = Arc::new(Metrics::new(pool.clone()));
                if let Err(e) = MIGRATOR.run(&pool).await {
                    metrics.inc_migration_failure();
                    return Err::<_, anyhow::Error>(e.into());
                }
                apply_post_migration_setup(&pool, cfg.retention_period_secs).await?;
                Ok((pool, metrics))
            } => res?,
        };

        // Wire the storage stack: record + catalog stores behind the adapter.
        // Both stores share the one metric inventory via `Arc<Metrics>`.
        let record: Arc<dyn RecordStore> = Arc::new(PgRecordStore::new(
            pool.clone(),
            metrics.clone(),
            ctx.cancellation_token().clone(),
        ));
        let catalog: Arc<dyn CatalogStore> = Arc::new(PgCatalogStore::new(
            pool,
            metrics.clone(),
            ctx.cancellation_token().clone(),
        ));
        let adapter = StorageAdapter::new(record, catalog);

        // Bind the scoped backend client in ClientHub under the admitted
        // instance so the plugin host resolves it on first dispatch.
        let adapter: Arc<dyn UsageCollectorPluginV1> = Arc::new(adapter);
        bind_plugin_instances::<UsageCollectorPluginSpecV1, _>(
            &ctx.client_hub(),
            manifest.documents(),
            &adapter,
        )?;

        // The full init sequence — pool, migration, retention and the client
        // binding — has now succeeded, so mark the plugin ready. The Gear
        // trait exposes no shutdown hook (only `init`), so the cancellation
        // token is the only shutdown signal: a detached watcher flips `ready`
        // back to 0 when the gear is cancelled, so the gauge tracks live
        // readiness rather than "ready at last init". The watcher is spawned
        // AFTER `set_ready(true)` so a cancellation that already fired (a
        // shutdown racing the startup above) is still observed —
        // `cancelled()` resolves immediately on an already-cancelled token — and
        // clears the gauge rather than leaving it stuck at 1. Best-effort: if
        // the meter provider is already gone the record is a harmless no-op.
        metrics.set_ready(true);
        toolkit::tokio::spawn(async move {
            cancel.cancelled().await;
            metrics.set_ready(false);
        });

        info!(
            vendor = %cfg.vendor,
            priority = cfg.priority,
            "TimescaleDB usage-collector plugin ready"
        );
        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "gear_tests.rs"]
mod gear_tests;
