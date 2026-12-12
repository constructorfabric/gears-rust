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

use crate::config::ClickHousePluginConfig;
use crate::domain::adapter::StorageAdapter;
use crate::domain::ports::{CatalogStore, RecordStore};
use crate::infra::metrics::Metrics;
use crate::infra::storage::catalog_store::ChCatalogStore;
use crate::infra::storage::migrator::{MigrationOptions, migration_client, run_migrations};
use crate::infra::storage::pool::{build_client, ensure_retention_ttl, validate_cluster_schema};
use crate::infra::storage::record_store::ChRecordStore;
use crate::infra::storage::topology::Topology;

/// GTS instance segment of this plugin's registration.
pub const INSTANCE_SUFFIX: &str = "cf.core._.clickhouse_usage_collector.v1";

/// `ClickHouse` Usage Collector storage backend plugin module.
///
/// Conforms to the storage Plugin SPI. The runtime publishes the plugin
/// instance built from the configuration (vendor + priority) before `init`;
/// `init` connects and migrates a `ClickHouse` database, then binds the
/// scoped `StorageAdapter` client to the admitted instance so the plugin host
/// resolves it on first dispatch. Until then the host reports the plugin
/// unavailable.
///
/// It has no gear dependency: the gear never calls the registry itself, so
/// the registry may run in another process, and no cluster or coordination
/// backend is required.
#[toolkit::gear(
    name = "clickhouse-usage-collector-plugin",
    gts_publication(entities = Self::plugin_instance),
)]
#[derive(Default)]
pub struct ClickHouseUsageCollectorPlugin;

impl ClickHouseUsageCollectorPlugin {
    /// The publication's config-only document: the plugin instance. An invalid
    /// configuration fails here, before anything reaches the registry.
    fn plugin_instance(
        inputs: &GtsPublicationInputs<'_>,
    ) -> anyhow::Result<Vec<(GtsId, serde_json::Value)>> {
        let cfg: ClickHousePluginConfig = inputs.config_expanded_or_default()?;
        cfg.validate().map_err(|e| {
            anyhow::anyhow!("invalid clickhouse-usage-collector-plugin config: {e}")
        })?;
        let (id, document) = PluginV1::<UsageCollectorPluginSpecV1>::build_registration(
            INSTANCE_SUFFIX,
            cfg.vendor,
            cfg.priority,
        )?;
        Ok(vec![(GtsId::try_new(id.as_ref())?, document)])
    }
}

#[async_trait]
impl Gear for ClickHouseUsageCollectorPlugin {
    // @cpt-flow:cpt-cf-usage-collector-flow-foundation-plugin-host-binding:p1
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let cfg: ClickHousePluginConfig = ctx.config_expanded_or_default()?;
        cfg.validate().map_err(|e| {
            anyhow::anyhow!("invalid clickhouse-usage-collector-plugin config: {e}")
        })?;
        // The runtime admitted this gear's instance before `init`: with none to
        // bind, fail before any startup I/O.
        let manifest = ctx.gts_publication_manifest()?;

        // Build the metric inventory once; shared via Arc across all stores.
        // The gear token is bound so the request path stops re-arming the
        // readiness gauge once shutdown begins (`Metrics::rearm_ready`).
        let cancel = ctx.cancellation_token().clone();
        let metrics = Arc::new(Metrics::new().with_shutdown(cancel.clone()));

        // Publish readiness as 0 before any startup I/O so an init that never
        // completes is distinguishable from a gear that never started at all
        // (no series). Flipped to 1 only after the full sequence below.
        metrics.set_ready(false);

        // --- Three-step init sequence ---

        // Steps A and B are raced against the gear's cancellation token so a
        // shutdown mid-startup aborts promptly instead of blocking on each
        // call's own `client_deadline`. The migration-failure counter stays
        // inside the raced block so it still fires on a provisioning error; a
        // cancellation drops the future and is not counted as a failure. The
        // block yields the `client` it built.
        let client_deadline = cfg.client_deadline();
        let topology = Topology::from_config(&cfg);
        let client = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(anyhow::anyhow!("init cancelled during shutdown"));
            }
            res = async {
                // Step A: Build the ClickHouse HTTP client and configure
                // timeouts / pool. Fallible: the transport is built from the
                // process-wide rustls CryptoProvider, which
                // `toolkit::bootstrap::init_procedure` installs before any
                // `Gear::init` runs. Absent one, fail rather than fall back to
                // the `clickhouse` crate's hardcoded provider.
                let client = build_client(&cfg)?;

                // Step B: Provision the schema. Every step is bounded by a
                // client-side deadline — the request path's, or the cluster
                // migration budget for `ON CLUSTER` DDL: a hung init is worse than a failed one, since it
                // never surfaces.
                match (&topology, &cfg.cluster) {
                    // Single node: run the pending versioned migrations, then
                    // reconcile usage_records TTL with the configured
                    // retention window.
                    (Topology::SingleNode, _) => {
                        let opts = MigrationOptions {
                            retention_period_secs: cfg.retention_period_secs,
                        };
                        run_migrations(&client, &topology, opts, client_deadline)
                            .await
                            .inspect_err(|_| metrics.inc_migration_failure())?;
                        ensure_retention_ttl(
                            &client,
                            &topology,
                            cfg.retention_period_secs,
                            client_deadline,
                        )
                        .await
                        .inspect_err(|_| metrics.inc_migration_failure())?;
                    }
                    // Cluster, plugin-managed schema: the same, `ON CLUSTER`,
                    // under the longer migration budget; validation stays the
                    // final gate.
                    (Topology::Cluster { .. }, Some(cluster)) if cluster.manage_schema => {
                        let opts = MigrationOptions {
                            retention_period_secs: cfg.retention_period_secs,
                        };
                        let deadline = cluster.migration_deadline();
                        let migration_client =
                            migration_client(&client, cluster.migration_statement_timeout_secs);
                        run_migrations(&migration_client, &topology, opts, deadline)
                            .await
                            .inspect_err(|_| metrics.inc_migration_failure())?;
                        ensure_retention_ttl(
                            &migration_client,
                            &topology,
                            cfg.retention_period_secs,
                            deadline,
                        )
                            .await
                            .inspect_err(|_| metrics.inc_migration_failure())?;
                        validate_cluster_schema(
                            &client,
                            &topology,
                            cfg.retention_period_secs,
                            client_deadline,
                        )
                        .await
                        .inspect_err(|_| metrics.inc_migration_failure())?;
                    }
                    // Cluster, operator-provisioned schema: only check it.
                    (Topology::Cluster { .. }, _) => {
                        validate_cluster_schema(
                            &client,
                            &topology,
                            cfg.retention_period_secs,
                            client_deadline,
                        )
                        .await
                        .inspect_err(|_| metrics.inc_migration_failure())?;
                    }
                }
                Ok::<_, anyhow::Error>(client)
            } => res?,
        };

        // Step C: Build the domain stores and wire them into the StorageAdapter.
        //
        // Both stores share the same ClickHouse client (cheaply cloneable handle
        // to the shared HTTP pool). The cancel token is threaded in so the
        // catalog-size refresh worker aborts on shutdown.
        let record_store: Arc<dyn RecordStore> = Arc::new(
            ChRecordStore::new(
                client.clone(),
                Arc::clone(&metrics),
                client_deadline,
                cfg.async_insert,
            )
            .with_dedup_lookup(cfg.dedup_lookup),
        );

        let catalog_store: Arc<dyn CatalogStore> = Arc::new(ChCatalogStore::new(
            client,
            cancel.clone(),
            Arc::clone(&metrics),
            client_deadline,
            topology,
        ));

        // Construct the SPI adapter over the real stores.
        let service: Arc<dyn UsageCollectorPluginV1> =
            Arc::new(StorageAdapter::new(record_store, catalog_store));

        // Bind the scoped backend client in ClientHub under the admitted
        // instance so the plugin host resolves it on first dispatch.
        bind_plugin_instances::<UsageCollectorPluginSpecV1, _>(
            &ctx.client_hub(),
            manifest.documents(),
            &service,
        )?;

        // Signal plugin-local readiness after a successful init. From here on
        // the request path owns the gauge's live value: `tracked_ch_err`
        // clears it on a connectivity-class error and `with_deadline` re-arms
        // it on the next successful round-trip (`Metrics::clear_ready` /
        // `Metrics::rearm_ready`); the background catalog-size refresh worker
        // never touches it. The Gear trait exposes no shutdown hook, so the
        // cancellation token is the only shutdown signal: a detached watcher
        // clears the gauge instead of leaving it stuck at 1 for a drained
        // replica, and `rearm_ready` is a no-op once the token has fired.
        // Spawned after `set_ready(true)` so a cancellation that already fired
        // is still observed — `cancelled()` resolves immediately on a
        // cancelled token.
        //
        // The watcher deliberately does not `remove_scoped` the ClientHub
        // registration: the gear token is a child of the process root token
        // and only fires at process shutdown, ClientHub is process-local
        // memory that dies with it, and pulling the entry mid-drain would fail
        // in-flight requests the drain exists to finish. The reference plugin
        // behaves the same way.
        metrics.set_ready(true);
        let ready_metrics = Arc::clone(&metrics);
        tokio::spawn(async move {
            cancel.cancelled().await;
            ready_metrics.set_ready(false);
        });

        info!(
            vendor = %cfg.vendor,
            priority = cfg.priority,
            "ClickHouse usage-collector plugin ready"
        );
        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "gear_tests.rs"]
mod gear_tests;
