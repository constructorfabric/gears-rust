use opentelemetry::metrics::MeterProvider;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ScopeMetrics};
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};

use super::*;

fn labels<'a>(attributes: impl Iterator<Item = &'a KeyValue>) -> Vec<(String, String)> {
    let mut labels: Vec<_> = attributes
        .map(|kv| (kv.key.to_string(), kv.value.to_string()))
        .collect();
    labels.sort();
    labels
}

/// The calls in each bucket of the histogram after one call for each of `durations`, and
/// its bounds.
fn buckets(durations: &[Duration]) -> (Vec<u64>, Vec<f64>) {
    let exporter = InMemoryMetricExporter::default();
    let provider = SdkMeterProvider::builder()
        .with_reader(PeriodicReader::builder(exporter.clone()).build())
        .build();
    let meter = ResolverMeter::new(&provider.meter("identity-resolver"));
    for took in durations {
        meter.record_call(Operation::GetUsers, Outcome::Answered, *took);
    }
    provider.force_flush().unwrap();
    for resource in exporter.get_finished_metrics().unwrap() {
        for metric in resource.scope_metrics().flat_map(ScopeMetrics::metrics) {
            if let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = metric.data() {
                let point = histogram.data_points().next().expect("one operation");
                return (point.bucket_counts().collect(), point.bounds().collect());
            }
        }
    }
    panic!("no histogram")
}

/// A plugin that gets slower moves to another bucket at each of these steps. A call at the
/// default limit, and one at the highest limit, are still below the last bound.
#[test]
fn the_histogram_shows_a_slow_plugin() {
    let steps = [200, 400, 600, 2_000, 4_000, 5_010, 25_010];
    let (counts, bounds) = buckets(&steps.map(Duration::from_millis));

    assert!(bounds.is_sorted(), "{bounds:?}");
    assert_eq!(counts.iter().max(), Some(&1), "{counts:?} in {bounds:?}");
    assert_eq!(counts.last(), Some(&0), "above {bounds:?}");
}

fn label(key: &str, value: &str) -> (String, String) {
    (key.to_owned(), value.to_owned())
}

#[test]
fn a_call_is_counted_by_operation_and_outcome_and_timed_by_operation() {
    let exporter = InMemoryMetricExporter::default();
    let provider = SdkMeterProvider::builder()
        .with_reader(PeriodicReader::builder(exporter.clone()).build())
        .build();
    let meter = ResolverMeter::new(&provider.meter("identity-resolver"));

    meter.record_call(
        Operation::GetUsers,
        Outcome::PluginError,
        Duration::from_millis(4),
    );
    provider.force_flush().unwrap();

    let mut calls = Vec::new();
    let mut durations = Vec::new();
    for resource in exporter.get_finished_metrics().unwrap() {
        for metric in resource.scope_metrics().flat_map(ScopeMetrics::metrics) {
            match (metric.name(), metric.data()) {
                ("identity_resolver_operation", AggregatedMetrics::U64(MetricData::Sum(sum))) => {
                    calls.extend(
                        sum.data_points()
                            .map(|point| (labels(point.attributes()), point.value())),
                    );
                }
                (
                    "identity_resolver_duration_ms",
                    AggregatedMetrics::F64(MetricData::Histogram(histogram)),
                ) => durations.extend(
                    histogram
                        .data_points()
                        .map(|point| (labels(point.attributes()), point.count(), point.sum())),
                ),
                other => panic!("an instrument that nobody documented: {}", other.0),
            }
        }
    }

    let operation = label("operation", "get_users");
    let outcome = label("outcome", "plugin_error");
    assert_eq!(calls, [(vec![operation.clone(), outcome], 1)]);
    assert_eq!(durations, [(vec![operation], 1, 4.0)]);
}
