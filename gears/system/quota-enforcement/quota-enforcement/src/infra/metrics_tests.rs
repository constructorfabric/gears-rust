//! Rendered names and labels against an in-memory `OpenTelemetry` exporter.

#![allow(clippy::expect_used)]

use opentelemetry::metrics::MeterProvider;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};

use std::sync::Arc;

use super::{
    ADMITTED_METRIC_VIOLATIONS_TOTAL, BACKGROUND_TASK_FAILURES_TOTAL,
    CONTRACT_VALIDATION_FAILURES_TOTAL, DENIAL_TOTAL, QeMetricsMeter, TASK_LABEL,
    build_default_adapter,
};
use crate::config::MetricsConfig;
use crate::domain::ports::coordination::SingletonScope;
use crate::domain::ports::lifecycle_gauges::{LifecycleCounts, LifecycleGaugeSink};
use crate::domain::ports::metrics::{
    BackgroundTask, DenialReason, OperationKind, QeMetrics, REASON_LABEL, RetentionTable,
    SURFACE_LABEL, TaskFailure, ValidationReason, ValidationSurface,
};
use crate::infra::lifecycle_gauges::{
    LifecycleGaugeCell, QUOTA_CAP_UNBOUNDED_TOTAL, QUOTA_CAP_ZERO_TOTAL,
    QUOTA_FOR_DIRECT_METRIC_TOTAL,
};

fn cell() -> Arc<LifecycleGaugeCell> {
    Arc::new(LifecycleGaugeCell::default())
}

fn local_provider() -> (SdkMeterProvider, InMemoryMetricExporter) {
    let exporter = InMemoryMetricExporter::default();
    let provider = SdkMeterProvider::builder()
        .with_reader(PeriodicReader::builder(exporter.clone()).build())
        .build();
    (provider, exporter)
}

/// Sum of a `u64` counter over the data points whose `label` equals `value`.
/// `None` when no instrument of that name was exported.
fn counter_sum(
    exporter: &InMemoryMetricExporter,
    name: &str,
    label: Option<(&str, &str)>,
) -> Option<u64> {
    let metrics = exporter.get_finished_metrics().expect("finished metrics");
    for rm in &metrics {
        for sm in rm.scope_metrics() {
            for metric in sm.metrics() {
                if metric.name() != name {
                    continue;
                }
                let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
                    return None;
                };
                return Some(
                    sum.data_points()
                        .filter(|dp| {
                            label.is_none_or(|(k, v)| {
                                dp.attributes()
                                    .any(|kv| kv.key.as_str() == k && kv.value.as_str() == v)
                            })
                        })
                        .map(opentelemetry_sdk::metrics::data::SumDataPoint::value)
                        .sum(),
                );
            }
        }
    }
    None
}

#[test]
fn denial_total_is_rendered_under_the_catalogue_name_with_the_reason_label() {
    let (provider, exporter) = local_provider();
    let meter = QeMetricsMeter::new(
        &provider.meter("quota-enforcement"),
        &MetricsConfig::default(),
        cell(),
    );

    meter.record_denial(DenialReason::PermissionDenied);
    meter.record_denial(DenialReason::PermissionDenied);
    meter.record_denial(DenialReason::PdpUnavailable);
    provider.force_flush().expect("flush");

    assert_eq!(
        counter_sum(
            &exporter,
            DENIAL_TOTAL,
            Some((REASON_LABEL, "permission_denied"))
        ),
        Some(2)
    );
    assert_eq!(
        counter_sum(
            &exporter,
            DENIAL_TOTAL,
            Some((REASON_LABEL, "pdp_unavailable"))
        ),
        Some(1)
    );
    assert_eq!(
        counter_sum(&exporter, DENIAL_TOTAL, Some((REASON_LABEL, "not_ready"))),
        Some(0),
        "an unrecorded reason has no series"
    );
    assert_eq!(counter_sum(&exporter, DENIAL_TOTAL, None), Some(3));
}

#[test]
fn background_task_failures_render_with_their_closed_labels() {
    let (provider, exporter) = local_provider();
    let meter = QeMetricsMeter::new(
        &provider.meter("quota-enforcement"),
        &MetricsConfig::default(),
        cell(),
    );
    for scope in SingletonScope::ALL {
        meter.record_background_task_failure(BackgroundTask::Leader(scope), TaskFailure::Panicked);
    }
    meter.record_background_task_failure(BackgroundTask::CatalogRead, TaskFailure::Returned);
    meter.record_background_task_failure(BackgroundTask::CatalogRead, TaskFailure::ElectionFailed);
    provider.force_flush().expect("flush");

    let count = |label, value| {
        counter_sum(
            &exporter,
            BACKGROUND_TASK_FAILURES_TOTAL,
            Some((label, value)),
        )
    };
    for (task, expected) in [
        ("lease_sweeper", 1),
        ("retention_sweeper", 1),
        ("lifecycle_gauges", 1),
        ("catalog_read", 2),
    ] {
        assert_eq!(count(TASK_LABEL, task), Some(expected), "{task}");
    }
    for (reason, expected) in [("panicked", 3), ("returned", 1), ("election_failed", 1)] {
        assert_eq!(count(REASON_LABEL, reason), Some(expected), "{reason}");
    }
}

#[test]
fn a_configured_prefix_namespaces_the_instrument() {
    let (provider, exporter) = local_provider();
    let config = MetricsConfig {
        prefix: "qe".to_owned(),
    };
    let meter = QeMetricsMeter::new(&provider.meter("quota-enforcement"), &config, cell());
    meter.record_denial(DenialReason::InvalidArgument);
    provider.force_flush().expect("flush");
    assert_eq!(counter_sum(&exporter, "qe_denial_total", None), Some(1));
    assert_eq!(
        counter_sum(&exporter, DENIAL_TOTAL, None),
        None,
        "no unprefixed series"
    );
}

#[test]
fn contract_validation_counters_render_with_their_closed_labels() {
    let (provider, exporter) = local_provider();
    let meter = QeMetricsMeter::new(
        &provider.meter("quota-enforcement"),
        &MetricsConfig::default(),
        cell(),
    );

    meter.record_contract_validation_failure(
        ValidationSurface::RequestSubject,
        ValidationReason::SchemaViolation,
    );
    meter.record_contract_validation_failure(
        ValidationSurface::RequestSubject,
        ValidationReason::SchemaViolation,
    );
    meter.record_contract_validation_failure(
        ValidationSurface::Bootstrap,
        ValidationReason::TraitInvalid,
    );
    meter.record_admitted_metric_violation(ValidationSurface::Bootstrap);
    provider.force_flush().expect("flush");

    assert_eq!(
        counter_sum(
            &exporter,
            CONTRACT_VALIDATION_FAILURES_TOTAL,
            Some((SURFACE_LABEL, "request_subject"))
        ),
        Some(2)
    );
    assert_eq!(
        counter_sum(
            &exporter,
            CONTRACT_VALIDATION_FAILURES_TOTAL,
            Some((REASON_LABEL, "trait_invalid"))
        ),
        Some(1)
    );
    assert_eq!(
        counter_sum(&exporter, CONTRACT_VALIDATION_FAILURES_TOTAL, None),
        Some(3)
    );
    assert_eq!(
        counter_sum(
            &exporter,
            ADMITTED_METRIC_VIOLATIONS_TOTAL,
            Some((SURFACE_LABEL, "bootstrap"))
        ),
        Some(1)
    );
}

fn assert_distinct_snake_case(labels: &[&str]) {
    let mut dedup = labels.to_vec();
    dedup.sort_unstable();
    dedup.dedup();
    assert_eq!(dedup.len(), labels.len(), "duplicate labels: {labels:?}");
    for label in labels {
        assert!(
            label.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
            "label {label:?} must be snake_case"
        );
    }
}

#[test]
fn every_reason_label_is_a_distinct_snake_case_token() {
    let denial: Vec<&str> = DenialReason::ALL.iter().map(|r| r.as_label()).collect();
    assert_distinct_snake_case(&denial);
    assert!(
        denial.contains(&"internal"),
        "an unknown authorization outcome has its own bounded label: {denial:?}"
    );
    let surfaces: Vec<&str> = ValidationSurface::ALL
        .iter()
        .map(|s| s.as_label())
        .collect();
    assert_distinct_snake_case(&surfaces);
    assert_eq!(
        surfaces,
        [
            "request_subject",
            "request_metric",
            "caller_attribution",
            "quota_write",
            "policy",
            "bootstrap"
        ],
        "the DESIGN 4.1 surface set"
    );
    let reasons: Vec<&str> = ValidationReason::ALL.iter().map(|r| r.as_label()).collect();
    assert_distinct_snake_case(&reasons);
    assert_eq!(
        reasons,
        [
            "shape_invalid",
            "metadata_missing",
            "schema_violation",
            "schema_invalid",
            "unregistered",
            "abstract",
            "not_derived",
            "metric_unregistered",
            "major_version_zero",
            "trait_invalid",
            "projection_not_resolvable"
        ],
        "the DESIGN 4.1 reason set"
    );
    // The hot path's two label sets are closed for the same reason: a denial
    // reason authored in a CEL policy, or an operation kind, must never widen
    // the cardinality of an instrument.
    let operations: Vec<&str> = OperationKind::ALL.iter().map(|o| o.as_label()).collect();
    assert_distinct_snake_case(&operations);
    assert_eq!(
        operations,
        [
            "debit", "credit", "rollback", "return", "preview", "reserve", "commit", "release"
        ]
    );
    let tables: Vec<&str> = RetentionTable::ALL.iter().map(|t| t.as_str()).collect();
    assert_distinct_snake_case(&tables);
    assert_eq!(tables, ["idempotency", "operation_log", "charges"]);
    assert_eq!(
        DenialReason::from_decision_reason("SOMETHING_A_POLICY_AUTHORED").as_label(),
        "engine_denied",
        "an engine-authored reason collapses instead of opening the label set"
    );
}

#[test]
fn the_default_adapter_builds_on_the_global_provider_without_panicking() {
    let adapter = build_default_adapter(
        &MetricsConfig::default(),
        cell(),
        Arc::default(),
        Arc::default(),
    );
    adapter.record_denial(DenialReason::NotReady);
}

/// Last value of the `u64` gauge named `name` in the most recent export, if
/// it carries a data point.
fn gauge_last_u64(exporter: &InMemoryMetricExporter, name: &str) -> Option<u64> {
    let metrics = exporter.get_finished_metrics().expect("finished metrics");
    let mut last = None;
    for rm in &metrics {
        for sm in rm.scope_metrics() {
            for metric in sm.metrics() {
                if metric.name() == name
                    && let AggregatedMetrics::U64(MetricData::Gauge(gauge)) = metric.data()
                {
                    last = gauge
                        .data_points()
                        .next()
                        .map(opentelemetry_sdk::metrics::data::GaugeDataPoint::value);
                }
            }
        }
    }
    last
}

#[test]
fn lifecycle_gauges_observe_the_published_sample_and_nothing_when_withdrawn() {
    let (provider, exporter) = local_provider();
    let cell = cell();
    let _meter = QeMetricsMeter::new(
        &provider.meter("quota-enforcement"),
        &MetricsConfig::default(),
        cell.clone(),
    );

    provider.force_flush().expect("flush");
    assert_eq!(
        gauge_last_u64(&exporter, QUOTA_CAP_ZERO_TOTAL),
        None,
        "no sample, no data point"
    );

    cell.publish(Some(LifecycleCounts {
        cap_zero: 2,
        cap_unbounded: 5,
        for_direct_metric: 1,
        conditions_unfit: 0,
    }));
    provider.force_flush().expect("flush");
    assert_eq!(gauge_last_u64(&exporter, QUOTA_CAP_ZERO_TOTAL), Some(2));
    assert_eq!(
        gauge_last_u64(&exporter, QUOTA_CAP_UNBOUNDED_TOTAL),
        Some(5)
    );
    assert_eq!(
        gauge_last_u64(&exporter, QUOTA_FOR_DIRECT_METRIC_TOTAL),
        Some(1)
    );

    cell.publish(None);
    exporter.reset();
    provider.force_flush().expect("flush");
    assert_eq!(
        gauge_last_u64(&exporter, QUOTA_CAP_ZERO_TOTAL),
        None,
        "a withdrawn sample is absent, never zero"
    );
}

#[test]
fn lifecycle_gauges_honour_the_configured_prefix() {
    let (provider, exporter) = local_provider();
    let cell = cell();
    let config = MetricsConfig {
        prefix: "qe".to_owned(),
    };
    let _meter = QeMetricsMeter::new(&provider.meter("quota-enforcement"), &config, cell.clone());
    cell.publish(Some(LifecycleCounts {
        cap_zero: 1,
        cap_unbounded: 0,
        for_direct_metric: 0,
        conditions_unfit: 0,
    }));
    provider.force_flush().expect("flush");
    assert_eq!(
        gauge_last_u64(&exporter, "qe_quota_cap_zero_total"),
        Some(1)
    );
    assert_eq!(gauge_last_u64(&exporter, QUOTA_CAP_ZERO_TOTAL), None);
}

#[test]
fn policy_engine_instruments_use_only_documented_labels() {
    use crate::domain::ports::metrics::{EngineLabel, PolicyTransition};
    use quota_enforcement_sdk::engine::DebitPlanInvariant;
    let (provider, exporter) = local_provider();
    let adapter = QeMetricsMeter::new(
        &provider.meter("qe-policy-test"),
        &MetricsConfig::default(),
        cell(),
    );
    adapter.record_engine_bootstrap_failure(EngineLabel::from_linked_id("cel"));
    adapter.record_engine_evaluation(
        EngineLabel::from_linked_id("cel"),
        std::time::Duration::from_millis(1),
    );
    adapter.record_plan_violation(
        EngineLabel::from_linked_id("cel"),
        DebitPlanInvariant::ChainSumMismatch,
    );
    adapter.record_policy_transition(PolicyTransition::Rollback);
    adapter.record_policy_conflict();
    provider.force_flush().expect("flush");
    assert_eq!(
        counter_sum(
            &exporter,
            "engine_bootstrap_failures_total",
            Some(("engine_id", "cel"))
        ),
        Some(1)
    );
    assert_eq!(
        counter_sum(
            &exporter,
            "policy_version_transitions_total",
            Some(("transition_kind", "rollback"))
        ),
        Some(1)
    );
    assert_eq!(
        counter_sum(&exporter, "policy_version_conflict_rejections_total", None),
        Some(1)
    );
    for resource in exporter.get_finished_metrics().expect("metrics") {
        for scope in resource.scope_metrics() {
            for metric in scope.metrics() {
                let expected: &[&str] = match metric.name() {
                    "engine_bootstrap_failures_total" | "engine_evaluation_seconds" => {
                        &["engine_id"]
                    }
                    "debit_plan_invariant_violations_total" => &["engine_id", "invariant"],
                    "policy_version_transitions_total" => &["transition_kind"],
                    "policy_version_conflict_rejections_total" => &[],
                    _ => continue,
                };
                match metric.data() {
                    AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                        for point in sum.data_points() {
                            let mut keys: Vec<_> = point
                                .attributes()
                                .map(|attribute| attribute.key.as_str())
                                .collect();
                            keys.sort_unstable();
                            assert_eq!(keys, expected);
                        }
                    }
                    AggregatedMetrics::F64(MetricData::Histogram(histogram)) => {
                        for point in histogram.data_points() {
                            assert_eq!(
                                point
                                    .attributes()
                                    .map(|attribute| attribute.key.as_str())
                                    .collect::<Vec<_>>(),
                                expected
                            );
                        }
                    }
                    _ => panic!("unexpected policy instrument type"),
                }
            }
        }
    }
}

#[test]
fn lease_instruments_carry_only_the_admitted_metric_label() {
    use crate::domain::ports::metrics::{LeaseBacklogSink, METRIC_LABEL, MetricLabel};
    use crate::infra::lease_backlog::{LEASE_UNRECLAIMED_EXPIRED, LeaseBacklogCell};
    let (provider, exporter) = local_provider();
    let backlog = Arc::new(LeaseBacklogCell::default());
    let adapter = QeMetricsMeter::with_backlogs(
        &provider.meter("quota-enforcement"),
        &MetricsConfig::default(),
        cell(),
        backlog.clone(),
        Arc::default(),
    );
    let tokens = MetricLabel::admitted(
        &quota_enforcement_sdk::MetricId::parse(crate::test_support::METRIC_TOKENS)
            .expect("metric"),
    );

    adapter.record_lease_contention_rejected(&tokens);
    adapter.record_lease_inflight_limit_exceeded(&tokens);
    adapter.record_lease_inflight_limit_exceeded(&tokens);
    adapter.record_lease_acquisition_wait(&tokens, std::time::Duration::from_millis(3));
    backlog.publish(Some(vec![(tokens.clone(), 4)]));
    provider.force_flush().expect("flush");

    let label = Some((METRIC_LABEL, tokens.as_str()));
    assert_eq!(
        counter_sum(&exporter, super::LEASE_CONTENTION_REJECTED_TOTAL, label),
        Some(1)
    );
    assert_eq!(
        counter_sum(&exporter, super::LEASE_INFLIGHT_LIMIT_EXCEEDED_TOTAL, label),
        Some(2)
    );
    assert_eq!(
        gauge_last_u64(&exporter, LEASE_UNRECLAIMED_EXPIRED),
        Some(4)
    );

    backlog.publish(None);
    exporter.reset();
    provider.force_flush().expect("flush");
    assert_eq!(
        gauge_last_u64(&exporter, LEASE_UNRECLAIMED_EXPIRED),
        None,
        "a withdrawn backlog is absent, never zero"
    );
}

#[test]
fn held_charge_gauges_carry_only_the_admitted_metric_label() {
    use crate::domain::ports::metrics::{ChargeBacklogSink, HeldCharges, MetricLabel};
    use crate::infra::charge_backlog::{
        ALLOCATION_CHARGE_MAX_AGE_SECONDS, ALLOCATION_CHARGES_PAST_REPLAY_WINDOW, ChargeBacklogCell,
    };
    let (provider, exporter) = local_provider();
    let charges = Arc::new(ChargeBacklogCell::default());
    let _adapter = QeMetricsMeter::with_backlogs(
        &provider.meter("quota-enforcement"),
        &MetricsConfig::default(),
        cell(),
        Arc::default(),
        charges.clone(),
    );
    let tokens = MetricLabel::admitted(
        &quota_enforcement_sdk::MetricId::parse(crate::test_support::METRIC_TOKENS)
            .expect("metric"),
    );

    charges.publish(Some(vec![(
        tokens,
        HeldCharges {
            count: 3,
            oldest_age_secs: 7_200,
        },
    )]));
    provider.force_flush().expect("flush");
    assert_eq!(
        gauge_last_u64(&exporter, ALLOCATION_CHARGES_PAST_REPLAY_WINDOW),
        Some(3)
    );
    assert_eq!(
        gauge_last_u64(&exporter, ALLOCATION_CHARGE_MAX_AGE_SECONDS),
        Some(7_200)
    );

    charges.publish(None);
    exporter.reset();
    provider.force_flush().expect("flush");
    assert_eq!(
        gauge_last_u64(&exporter, ALLOCATION_CHARGES_PAST_REPLAY_WINDOW),
        None,
        "a withdrawn sample is absent, never zero"
    );
}

#[test]
fn catalogue_instruments_carry_only_their_documented_labels() {
    use crate::domain::ports::metrics::{CatalogReadPhase, EngineLabel, METRIC_LABEL, MetricLabel};
    let (provider, exporter) = local_provider();
    let adapter = QeMetricsMeter::new(
        &provider.meter("quota-enforcement"),
        &MetricsConfig::default(),
        cell(),
    );
    let tokens = MetricLabel::admitted(
        &quota_enforcement_sdk::MetricId::parse(crate::test_support::METRIC_TOKENS)
            .expect("metric"),
    );
    provider.force_flush().expect("flush");
    assert_eq!(
        gauge_last_u64(
            &exporter,
            super::CATALOG_LAST_SCHEDULED_READ_TIMESTAMP_SECONDS
        ),
        None,
        "no scheduled read yet, no data point"
    );

    adapter.record_policy_evaluation_failure(EngineLabel::from_linked_id("cel"), &tokens);
    adapter.record_catalog_read_failure(CatalogReadPhase::Start);
    adapter.record_catalog_read_failure(CatalogReadPhase::Scheduled);
    adapter.record_catalog_read_failure(CatalogReadPhase::Scheduled);
    adapter.record_catalog_scheduled_read();
    adapter.set_catalog_unavailable_metrics(3);
    exporter.reset();
    provider.force_flush().expect("flush");

    assert_eq!(
        counter_sum(
            &exporter,
            super::POLICY_EVALUATION_FAILURES_TOTAL,
            Some((METRIC_LABEL, tokens.as_str()))
        ),
        Some(1)
    );
    assert_eq!(
        counter_sum(
            &exporter,
            super::CATALOG_READ_FAILURES_TOTAL,
            Some((super::PHASE_LABEL, "scheduled"))
        ),
        Some(2)
    );
    assert!(
        gauge_last_u64(
            &exporter,
            super::CATALOG_LAST_SCHEDULED_READ_TIMESTAMP_SECONDS
        )
        .is_some_and(|at| at > 0)
    );
    assert_eq!(
        gauge_last_u64(&exporter, super::CATALOG_UNAVAILABLE_METRICS),
        Some(3)
    );
    let phases: Vec<&str> = CatalogReadPhase::ALL.iter().map(|p| p.as_label()).collect();
    assert_eq!(phases, ["start", "first_use", "scheduled"]);
}
