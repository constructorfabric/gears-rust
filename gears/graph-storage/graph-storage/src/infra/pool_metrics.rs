//! Gauges over the database connection pool the built-in store draws from.
//!
//! Every store call holds one pooled connection for its statement or its
//! transaction, so a pool that is too small shows up as calls waiting on
//! `acquire_timeout` -- slow, then `unavailable` -- with nothing in the
//! database to explain it. These gauges make that visible: connections
//! checked out against the ceiling, read from the pool's own counters at
//! each collection, without taking a connection or running a query.

use std::sync::Arc;

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Meter, ObservableGauge};
use toolkit_db::{Db, PoolStats};

/// Connections open, by `state`: `in_use` or `idle`.
pub const POOL_CONNECTIONS: &str = "graph_storage_db_pool_connections";
/// The configured ceiling (`max_conns`).
pub const POOL_MAX: &str = "graph_storage_db_pool_max_connections";

/// The registered gauges; kept for as long as the gear runs.
pub struct PoolGauges {
    _connections: ObservableGauge<u64>,
    _max: ObservableGauge<u64>,
}

impl PoolGauges {
    /// Gauges over `db`'s pool, on `meter` -- the gear's own,
    /// `opentelemetry::global::meter("graph-storage")`. A handle with no
    /// pool behind it observes nothing.
    #[must_use]
    pub fn new(db: &Arc<Db>, meter: &Meter) -> Self {
        let connections = Arc::clone(db);
        let max = Arc::clone(db);
        Self {
            _connections: meter
                .u64_observable_gauge(POOL_CONNECTIONS)
                .with_description(
                    "Database connections the graph store's pool holds open, by state",
                )
                .with_callback(move |observer| {
                    for (value, state) in by_state(connections.pool_stats()) {
                        observer.observe(value, &[KeyValue::new("state", state)]);
                    }
                })
                .build(),
            _max: meter
                .u64_observable_gauge(POOL_MAX)
                .with_description("The ceiling on the graph store's database connections")
                .with_callback(move |observer| {
                    if let Some(stats) = max.pool_stats() {
                        observer.observe(u64::from(stats.max), &[]);
                    }
                })
                .build(),
        }
    }
}

/// The connection gauge's points for one snapshot.
fn by_state(stats: Option<PoolStats>) -> Vec<(u64, &'static str)> {
    stats.map_or_else(Vec::new, |stats| {
        vec![
            (u64::from(stats.in_use()), "in_use"),
            (u64::from(stats.idle), "idle"),
        ]
    })
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use opentelemetry::metrics::MeterProvider as _;
    use opentelemetry_sdk::metrics::data::{
        AggregatedMetrics, MetricData, ResourceMetrics, ScopeMetrics,
    };
    use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};

    #[test]
    fn a_snapshot_splits_into_in_use_and_idle() {
        let stats = PoolStats {
            size: 5,
            idle: 2,
            max: 8,
        };
        assert_eq!(by_state(Some(stats)), vec![(3, "in_use"), (2, "idle")]);
        assert!(by_state(None).is_empty(), "no pool, no points");
    }

    /// The gauges read a real pool: its ceiling, and its open connections.
    #[tokio::test]
    async fn the_gauges_report_the_pool_ceiling_and_its_connections() {
        let db = toolkit_db::connect_db(
            "sqlite::memory:",
            toolkit_db::ConnectOpts {
                max_conns: Some(4),
                ..toolkit_db::ConnectOpts::default()
            },
        )
        .await
        .expect("connects");
        let db = Arc::new(db);
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let _gauges = PoolGauges::new(&db, &provider.meter("graph-storage"));
        provider.force_flush().expect("flushes");

        let metrics = exporter.get_finished_metrics().expect("exported");
        let gauge = |name: &str| -> Vec<(u64, Vec<KeyValue>)> {
            metrics
                .iter()
                .flat_map(ResourceMetrics::scope_metrics)
                .flat_map(ScopeMetrics::metrics)
                .filter(|metric| metric.name() == name)
                .flat_map(|metric| match metric.data() {
                    AggregatedMetrics::U64(MetricData::Gauge(gauge)) => gauge
                        .data_points()
                        .map(|point| (point.value(), point.attributes().cloned().collect()))
                        .collect::<Vec<_>>(),
                    _ => Vec::new(),
                })
                .collect()
        };
        assert_eq!(gauge(POOL_MAX), vec![(4, Vec::new())]);
        let connections = gauge(POOL_CONNECTIONS);
        assert_eq!(connections.len(), 2, "one point per state: {connections:?}");
        let open: u64 = connections.iter().map(|(value, _)| value).sum();
        assert!(
            (1..=4).contains(&open),
            "connecting opened at least one: {open}"
        );
    }
}
