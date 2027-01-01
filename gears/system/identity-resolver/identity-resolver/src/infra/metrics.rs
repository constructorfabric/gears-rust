//! `OpenTelemetry` adapter behind the [`ResolverMetrics`] port.
//!
//! The counter has no `_total` suffix: the Prometheus exporter appends it. Every
//! label value comes from a closed set.

use std::sync::Arc;
use std::time::Duration;

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Histogram, Meter};

use crate::domain::{Operation, Outcome, ResolverMetrics};

/// The upper ones tell a slow plugin from one that ends at its time limit. That limit is
/// 5 s by default and 25 s at most.
const DURATION_BUCKETS_MS: [f64; 17] = [
    0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0, 5000.0,
    10000.0, 30000.0,
];

/// Records the finished calls and their duration.
pub struct ResolverMeter {
    operation: Counter<u64>,
    duration_ms: Histogram<f64>,
}

impl ResolverMeter {
    /// The instruments of the resolver on `meter`.
    #[must_use]
    pub fn new(meter: &Meter) -> Self {
        Self {
            operation: meter
                .u64_counter("identity_resolver_operation")
                .with_description("Identity resolver calls finished (operation, outcome)")
                .build(),
            duration_ms: meter
                .f64_histogram("identity_resolver_duration_ms")
                .with_description(
                    "Time of an identity resolver call including the plugin, in milliseconds \
                     (operation)",
                )
                .with_unit("ms")
                .with_boundaries(DURATION_BUCKETS_MS.to_vec())
                .build(),
        }
    }
}

impl ResolverMetrics for ResolverMeter {
    fn record_call(&self, operation: Operation, outcome: Outcome, took: Duration) {
        let operation = KeyValue::new("operation", operation.as_label());
        self.duration_ms.record(
            took.as_secs_f64() * 1_000.0,
            std::slice::from_ref(&operation),
        );
        let outcome = KeyValue::new("outcome", outcome.as_label());
        self.operation.add(1, &[operation, outcome]);
    }
}

/// The adapter on the global meter provider of the process. With metrics switched
/// off that provider does nothing.
#[must_use]
pub fn build_default_adapter() -> Arc<ResolverMeter> {
    let scope = opentelemetry::InstrumentationScope::builder("identity-resolver").build();
    let meter = opentelemetry::global::meter_with_scope(scope);
    Arc::new(ResolverMeter::new(&meter))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "metrics_tests.rs"]
mod metrics_tests;
