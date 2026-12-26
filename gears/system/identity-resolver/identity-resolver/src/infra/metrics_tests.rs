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
        Operation::GetDirectGroupIds,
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

    let operation = label("operation", "get_direct_group_ids");
    let outcome = label("outcome", "plugin_error");
    assert_eq!(calls, [(vec![operation.clone(), outcome], 1)]);
    assert_eq!(durations, [(vec![operation], 1, 4.0)]);
}
