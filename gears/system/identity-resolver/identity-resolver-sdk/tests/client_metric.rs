//! The metric of the HTTP client shows what the resolver answered, also when the answer is
//! refused.
//!
//! It is a test binary of its own, because the meter provider is one for the process.
#![cfg(all(feature = "rest-client", feature = "rest-server", feature = "otel"))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use common::{clients, ctx, direct, directories, in_tenant, peer, viewer};
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ScopeMetrics};
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};

#[tokio::test]
async fn a_success_that_is_no_answer_is_in_the_metric_with_its_status() {
    let exporter = InMemoryMetricExporter::default();
    let provider = SdkMeterProvider::builder()
        .with_reader(PeriodicReader::builder(exporter.clone()).build())
        .build();
    opentelemetry::global::set_meter_provider(provider.clone());

    let body = r#"{"group_ids":[],"in_tenant":false}"#;
    let (endpoint, _) = peer(206, &[("content-type", "application/json")], body).await;
    for (name, client) in clients(&endpoint) {
        let answer = client.get_direct_group_ids(ctx(), direct()).await;
        answer.expect_err(name);
    }
    for (name, client) in directories(&endpoint) {
        let answer = client.is_user_in_tenant(viewer(), in_tenant()).await;
        answer.expect_err(name);
    }
    provider.force_flush().unwrap();

    let mut calls = 0;
    for resource in exporter.get_finished_metrics().unwrap() {
        for metric in resource.scope_metrics().flat_map(ScopeMetrics::metrics) {
            assert_eq!(metric.name(), "http.client.request.duration");
            let AggregatedMetrics::F64(MetricData::Histogram(durations)) = metric.data() else {
                panic!("the duration is a histogram");
            };
            for point in durations.data_points() {
                let labels: Vec<_> = point.attributes().collect();
                let status = labels
                    .iter()
                    .find(|label| label.key.as_str() == "http.response.status_code");
                let status = status.map(|label| label.value.to_string());
                assert_eq!(status.as_deref(), Some("206"), "{labels:?}");
                calls += point.count();
            }
        }
    }
    assert_eq!(calls, 4);
}
