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

use crate::domain::metrics::{Element, GraphMetrics, Observation};

/// Meter / instrumentation scope name.
pub const METER_NAME: &str = "graph_storage";

pub const OPERATION_DURATION: &str = "graph_storage_operation_duration_seconds";
pub const OPERATION_ITEMS: &str = "graph_storage_operation_items";
pub const TRUNCATED: &str = "graph_storage_truncated_total";
pub const PAYLOAD_BYTES: &str = "graph_storage_write_payload_bytes";
pub const PAYLOAD_MAX_BYTES: &str = "graph_storage_payload_max_bytes";

/// Latency buckets, seconds: a point read is milliseconds, a walk or an
/// embedded ingest can approach the configured deadline (10 s by default,
/// up to an hour for writes), and the buckets have to place both.
const DURATION_BOUNDARIES: [f64; 17] = [
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
    300.0, 1_800.0,
];

/// Item-count buckets: a node read is one, a projection page up to a
/// thousand, a traversal or an ingest batch tens of thousands.
const ITEM_BOUNDARIES: [f64; 10] = [
    1.0, 10.0, 50.0, 100.0, 200.0, 500.0, 1_000.0, 5_000.0, 10_000.0, 50_000.0,
];

/// Payload-size buckets, bytes: powers of two around the default ceiling
/// (64 KiB) up to the most a deployment may configure (1 MiB), so a type
/// creeping toward the ceiling moves between buckets before it is refused.
const PAYLOAD_BOUNDARIES: [f64; 10] = [
    256.0,
    1_024.0,
    4_096.0,
    16_384.0,
    32_768.0,
    65_536.0,
    131_072.0,
    262_144.0,
    524_288.0,
    1_048_576.0,
];

/// The instruments the service records into.
pub struct GraphStorageMeter {
    duration: Histogram<f64>,
    items: Histogram<u64>,
    truncated: Counter<u64>,
    payload: Histogram<u64>,
}

impl std::fmt::Debug for GraphStorageMeter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraphStorageMeter").finish_non_exhaustive()
    }
}

impl GraphStorageMeter {
    #[must_use]
    pub fn new(meter: &Meter, payload_max_bytes: u32) -> Self {
        // The provider owns the callback; there is no handle worth keeping.
        meter
            .u64_observable_gauge(PAYLOAD_MAX_BYTES)
            .with_description("The configured ceiling on one payload (payload_max_bytes)")
            .with_callback(move |observer| observer.observe(u64::from(payload_max_bytes), &[]))
            .build();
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
            payload: meter
                .u64_histogram(PAYLOAD_BYTES)
                .with_description(
                    "Serialized size of each payload an ingest carried, refused ones included, \
                     by element",
                )
                .with_boundaries(PAYLOAD_BOUNDARIES.to_vec())
                .build(),
        }
    }

    /// Bound to the process-global meter provider.
    #[must_use]
    pub fn from_global(payload_max_bytes: u32) -> Self {
        Self::new(&opentelemetry::global::meter(METER_NAME), payload_max_bytes)
    }
}

impl GraphMetrics for GraphStorageMeter {
    fn record(&self, observation: &Observation) {
        let operation = KeyValue::new("operation", observation.operation.as_str());
        self.duration.record(
            observation.elapsed.as_secs_f64(),
            &[
                operation.clone(),
                KeyValue::new("outcome", observation.outcome.as_str()),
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

    fn payload(&self, element: Element, bytes: u64) {
        self.payload
            .record(bytes, &[KeyValue::new("element", element.as_str())]);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use graph_storage_sdk::models::TruncationReason;
    use opentelemetry::metrics::MeterProvider as _;
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ScopeMetrics};
    use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};

    use super::*;
    use crate::domain::metrics::{Cut, Operation, Outcome};

    /// One exported point: its count, its sum (or value) and its buckets.
    #[derive(Debug, PartialEq)]
    struct Point {
        count: u64,
        sum: f64,
        bounds: Vec<f64>,
    }

    fn labels<'a>(attributes: impl Iterator<Item = &'a KeyValue>) -> String {
        let mut pairs: Vec<String> = attributes
            .map(|kv| format!("{}={}", kv.key, kv.value))
            .collect();
        pairs.sort();
        pairs.join(",")
    }

    fn whole(value: u64) -> f64 {
        f64::from(u32::try_from(value).expect("a small number"))
    }

    /// Every exported point, by `metric{labels}`.
    fn points(exporter: &InMemoryMetricExporter) -> BTreeMap<String, Point> {
        let mut seen = BTreeMap::new();
        for resource in exporter.get_finished_metrics().expect("readable") {
            for metric in resource.scope_metrics().flat_map(ScopeMetrics::metrics) {
                let mut add = |labels: String, point: Point| {
                    seen.insert(format!("{}{{{labels}}}", metric.name()), point);
                };
                match metric.data() {
                    AggregatedMetrics::F64(MetricData::Histogram(h)) => {
                        for p in h.data_points() {
                            add(
                                labels(p.attributes()),
                                Point {
                                    count: p.count(),
                                    sum: p.sum(),
                                    bounds: p.bounds().collect(),
                                },
                            );
                        }
                    }
                    AggregatedMetrics::U64(MetricData::Histogram(h)) => {
                        for p in h.data_points() {
                            add(
                                labels(p.attributes()),
                                Point {
                                    count: p.count(),
                                    sum: whole(p.sum()),
                                    bounds: p.bounds().collect(),
                                },
                            );
                        }
                    }
                    AggregatedMetrics::U64(MetricData::Sum(s)) => {
                        for p in s.data_points() {
                            add(
                                labels(p.attributes()),
                                Point {
                                    count: 1,
                                    sum: whole(p.value()),
                                    bounds: Vec::new(),
                                },
                            );
                        }
                    }
                    AggregatedMetrics::U64(MetricData::Gauge(g)) => {
                        for p in g.data_points() {
                            add(
                                labels(p.attributes()),
                                Point {
                                    count: 1,
                                    sum: whole(p.value()),
                                    bounds: Vec::new(),
                                },
                            );
                        }
                    }
                    other => panic!("an unexpected kind of metric: {other:?}"),
                }
            }
        }
        seen
    }

    /// The documented contract (README § Metrics): names, labels, units and
    /// buckets. Durations are powers of two so the sums compare exactly.
    #[test]
    fn an_observation_reaches_every_instrument_it_names() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let meter = GraphStorageMeter::new(&provider.meter(METER_NAME), 65_536);

        meter.record(&Observation {
            operation: Operation::Traverse,
            outcome: Outcome::Ok,
            elapsed: Duration::from_millis(500),
            items: Some(1_000),
            cut: Some(Cut::Traversal(TruncationReason::NodeBudget)),
        });
        meter.record(&Observation {
            operation: Operation::GetNode,
            outcome: Outcome::NotFound,
            elapsed: Duration::from_millis(250),
            items: None,
            cut: None,
        });
        meter.payload(Element::Node, 147_000);
        meter.payload(Element::Edge, 12);
        provider.force_flush().expect("flushes");

        let point = |sum: f64, bounds: &[f64]| Point {
            count: 1,
            sum,
            bounds: bounds.to_vec(),
        };
        let expected: BTreeMap<String, Point> = [
            (
                "graph_storage_operation_duration_seconds{operation=traverse,outcome=ok}",
                point(0.5, &DURATION_BOUNDARIES),
            ),
            (
                "graph_storage_operation_duration_seconds{operation=get_node,outcome=not_found}",
                point(0.25, &DURATION_BOUNDARIES),
            ),
            (
                "graph_storage_operation_items{operation=traverse}",
                point(1_000.0, &ITEM_BOUNDARIES),
            ),
            (
                "graph_storage_truncated_total{operation=traverse,reason=node_budget}",
                point(1.0, &[]),
            ),
            (
                "graph_storage_write_payload_bytes{element=node}",
                point(147_000.0, &PAYLOAD_BOUNDARIES),
            ),
            (
                "graph_storage_write_payload_bytes{element=edge}",
                point(12.0, &PAYLOAD_BOUNDARIES),
            ),
            ("graph_storage_payload_max_bytes{}", point(65_536.0, &[])),
        ]
        .into_iter()
        .map(|(name, point)| (name.to_owned(), point))
        .collect();
        assert_eq!(points(&exporter), expected);
    }
}
