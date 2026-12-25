//! OpenTelemetry adapter for [`GraphMetrics`].
//!
//! Instruments come from the process-global meter provider the host
//! installs, so they reach the backend the host's own metrics go to; until
//! the host wires an exporter they are no-ops. Names are literal Prometheus
//! names (counters end in `_total`, durations in `_seconds`, no
//! `.with_unit()`), the platform's `add_metric_suffixes: false` posture, as
//! in credstore and file-storage.

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Histogram, Meter};

use crate::domain::metrics::{GraphMetrics, Observation};

/// Meter / instrumentation scope name.
pub const METER_NAME: &str = "graph_storage";

pub const OPERATION_DURATION: &str = "graph_storage_operation_duration_seconds";
pub const OPERATION_ITEMS: &str = "graph_storage_operation_items";
pub const TRUNCATED: &str = "graph_storage_truncated_total";

/// Latency buckets, seconds: a point read is milliseconds, a walk or an
/// embedded ingest can approach the configured deadline (10 s by default,
/// up to an hour for writes), and the buckets have to place both.
const DURATION_BOUNDARIES: [f64; 14] = [
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
];

/// Item-count buckets: a node read is one, a projection page up to a
/// thousand, a traversal or an ingest batch tens of thousands.
const ITEM_BOUNDARIES: [f64; 10] = [
    1.0, 10.0, 50.0, 100.0, 200.0, 500.0, 1_000.0, 5_000.0, 10_000.0, 50_000.0,
];

/// The instruments the service records into.
pub struct GraphStorageMeter {
    duration: Histogram<f64>,
    items: Histogram<u64>,
    truncated: Counter<u64>,
}

impl std::fmt::Debug for GraphStorageMeter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraphStorageMeter").finish_non_exhaustive()
    }
}

impl GraphStorageMeter {
    #[must_use]
    pub fn new(meter: &Meter) -> Self {
        Self {
            duration: meter
                .f64_histogram(OPERATION_DURATION)
                .with_description("Graph Storage operation latency, by operation and outcome")
                .with_boundaries(DURATION_BOUNDARIES.to_vec())
                .build(),
            items: meter
                .u64_histogram(OPERATION_ITEMS)
                .with_description(
                    "Items an operation carried (ingest, registration) or returned (pages, \
                     walks, hits), by operation",
                )
                .with_boundaries(ITEM_BOUNDARIES.to_vec())
                .build(),
            truncated: meter
                .u64_counter(TRUNCATED)
                .with_description(
                    "Answers a bound cut short (traversal budgets, adjacency ceiling), by \
                     operation and reason",
                )
                .build(),
        }
    }

    /// Bound to the process-global meter provider.
    #[must_use]
    pub fn from_global() -> Self {
        Self::new(&opentelemetry::global::meter(METER_NAME))
    }
}

impl GraphMetrics for GraphStorageMeter {
    fn record(&self, observation: &Observation) {
        let operation = KeyValue::new("operation", observation.operation.as_str());
        self.duration.record(
            observation.elapsed.as_secs_f64(),
            &[
                operation.clone(),
                KeyValue::new("outcome", observation.outcome),
            ],
        );
        if let Some(items) = observation.items {
            self.items.record(items, std::slice::from_ref(&operation));
        }
        if let Some(cut) = observation.cut {
            self.truncated
                .add(1, &[operation, KeyValue::new("reason", cut.as_str())]);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use graph_storage_sdk::models::TruncationReason;
    use opentelemetry::metrics::MeterProvider as _;
    use opentelemetry_sdk::metrics::data::{
        AggregatedMetrics, HistogramDataPoint, MetricData, SumDataPoint,
    };
    use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};

    use super::*;
    use crate::domain::metrics::{Cut, Operation};

    fn names_of(exporter: &InMemoryMetricExporter) -> Vec<(String, u64)> {
        let mut seen = Vec::new();
        for resource in exporter.get_finished_metrics().expect("readable") {
            for scope in resource.scope_metrics() {
                for metric in scope.metrics() {
                    let count = match metric.data() {
                        AggregatedMetrics::F64(MetricData::Histogram(h)) => {
                            h.data_points().map(HistogramDataPoint::count).sum()
                        }
                        AggregatedMetrics::U64(MetricData::Histogram(h)) => {
                            h.data_points().map(HistogramDataPoint::count).sum()
                        }
                        AggregatedMetrics::U64(MetricData::Sum(s)) => {
                            s.data_points().map(SumDataPoint::value).sum()
                        }
                        _ => 0,
                    };
                    seen.push((metric.name().to_owned(), count));
                }
            }
        }
        seen.sort();
        seen
    }

    #[test]
    fn an_observation_reaches_every_instrument_it_names() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let meter = GraphStorageMeter::new(&provider.meter(METER_NAME));

        meter.record(&Observation {
            operation: Operation::Traverse,
            outcome: "ok",
            elapsed: Duration::from_millis(42),
            items: Some(1_000),
            cut: Some(Cut::Traversal(TruncationReason::NodeBudget)),
        });
        meter.record(&Observation {
            operation: Operation::GetNode,
            outcome: "not_found",
            elapsed: Duration::from_millis(1),
            items: None,
            cut: None,
        });
        provider.force_flush().expect("flushes");

        assert_eq!(
            names_of(&exporter),
            vec![
                (OPERATION_DURATION.to_owned(), 2),
                (OPERATION_ITEMS.to_owned(), 1),
                (TRUNCATED.to_owned(), 1),
            ]
        );
    }
}
