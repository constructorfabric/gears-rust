//! `OpenTelemetry` adapter behind the [`QeMetrics`] port.
//!
//! Instruments are declared on a scoped `Meter` from `ToolKit`'s global
//! `SdkMeterProvider`. The gear runs no exporter and exposes no scrape
//! endpoint; `ToolKit` pushes OTLP when its `otel` feature is on. Names are the
//! PRD section 5.16 catalogue names, optionally under a configured prefix.
//! Label values are `&'static str` from closed enums only.
//!
//! The three label-free lifecycle gauges observe the sample the elected
//! replica's refresh published into a [`LifecycleGaugeCell`]; a callback never
//! computes anything and observes nothing while no sample is published. The
//! `lease_unreclaimed_expired` gauge reads the lease sweeper's
//! [`LeaseBacklogCell`] the same way, and the two held-allocation-charge
//! gauges the retention sweeper's [`ChargeBacklogCell`].
//!
//! The lease instruments carry a `metric` label whose values are
//! [`MetricLabel`]s: the metrics the catalogue admitted at bootstrap.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use opentelemetry::metrics::{Counter, Histogram, Meter, ObservableGauge};
use opentelemetry::{KeyValue, StringValue};

use crate::config::MetricsConfig;
use crate::domain::ports::lifecycle_gauges::LifecycleCounts;
use crate::domain::ports::metrics::{
    BackgroundTask, CatalogReadPhase, DenialReason, EngineLabel, METRIC_LABEL, MetricLabel,
    OperationKind, PolicyTransition, QeMetrics, REASON_LABEL, RetentionTable, SURFACE_LABEL,
    SinkLabel, TaskFailure, ValidationReason, ValidationSurface,
};
use crate::infra::charge_backlog::{
    ALLOCATION_CHARGE_MAX_AGE_SECONDS, ALLOCATION_CHARGES_PAST_REPLAY_WINDOW, ChargeBacklogCell,
};
use crate::infra::lease_backlog::{LEASE_UNRECLAIMED_EXPIRED, LeaseBacklogCell};
use crate::infra::lifecycle_gauges::{
    LifecycleGaugeCell, QUOTA_CAP_UNBOUNDED_TOTAL, QUOTA_CAP_ZERO_TOTAL,
    QUOTA_CONDITIONS_UNFIT_TOTAL, QUOTA_FOR_DIRECT_METRIC_TOTAL,
};

/// Catalogue name of the admission-denial counter.
pub const DENIAL_TOTAL: &str = "denial_total";

/// Catalogue name of the contract-validation failure counter.
pub const CONTRACT_VALIDATION_FAILURES_TOTAL: &str = "contract_validation_failures_total";

/// Catalogue name of the counter of subject types a metric does not admit.
pub const ADMITTED_METRIC_VIOLATIONS_TOTAL: &str = "admitted_metric_violations_total";

/// Catalogue name of the hot-path latency histogram.
pub const EVALUATION_SECONDS: &str = "evaluation_seconds";

/// Catalogue name of the replay counter.
pub const IDEMPOTENCY_REPLAYS_TOTAL: &str = "idempotency_replays_total";

/// Catalogue name of the reclamation counter.
pub const RETENTION_RECLAIMED_TOTAL: &str = "retention_reclaimed_total";

/// Catalogue name of the reclamation-failure counter.
pub const RETENTION_SWEEP_FAILURES_TOTAL: &str = "retention_sweep_failures_total";

/// Catalogue name of the lease acquisition latency histogram.
pub const LEASE_ACQUISITION_WAIT_SECONDS: &str = "lease_acquisition_wait_seconds";

/// Catalogue name of the lease contention-rejection counter.
pub const LEASE_CONTENTION_REJECTED_TOTAL: &str = "lease_contention_rejected_total";

/// Catalogue name of the per-operation contention-rejection counter.
pub const CONTENTION_REJECTED_TOTAL: &str = "contention_rejected_total";

/// Catalogue name of the lease cap-rejection counter.
pub const LEASE_INFLIGHT_LIMIT_EXCEEDED_TOTAL: &str = "lease_inflight_limit_exceeded_total";

/// Catalogue name of the per-sink dispatch failure counter.
pub const NOTIFICATION_DISPATCH_FAILURES_TOTAL: &str = "notification_dispatch_failures_total";

/// Catalogue name of the handler rejection counter.
pub const OUTBOX_REJECTIONS_TOTAL: &str = "outbox_rejections_total";

/// Catalogue name of the counter of Policies that cannot evaluate a request.
pub const POLICY_EVALUATION_FAILURES_TOTAL: &str = "policy_evaluation_failures_total";

/// Catalogue name of the counter of failed registry reads.
pub const CATALOG_READ_FAILURES_TOTAL: &str = "catalog_read_failures_total";

/// Catalogue name of the time of the last scheduled catalogue read that
/// succeeded.
pub const CATALOG_LAST_SCHEDULED_READ_TIMESTAMP_SECONDS: &str =
    "catalog_last_scheduled_read_timestamp_seconds";

/// Catalogue name of the number of unavailable catalogue entries.
pub const CATALOG_UNAVAILABLE_METRICS: &str = "catalog_unavailable_metrics";

/// Catalogue name of the counter of background tasks that ended early.
pub const BACKGROUND_TASK_FAILURES_TOTAL: &str = "background_task_failures_total";

/// Label carrying a closed background task.
pub const TASK_LABEL: &str = "task";

/// Label carrying a closed catalogue read phase.
pub const PHASE_LABEL: &str = "phase";

/// Label carrying the id of a sink resolved at bootstrap.
pub const SINK_ID_LABEL: &str = "sink_id";

/// Label carrying a closed notification event kind.
pub const EVENT_KIND_LABEL: &str = "event_kind";

/// Label carrying an outbox queue.
pub const QUEUE_LABEL: &str = "queue";

/// The `queue` value of the notification counters: the storage plugin's
/// notification queue, the only queue this gear dispatches.
pub const NOTIFICATION_QUEUE: &str = "qe_notifications";

/// Bucket bounds of the acquisition histogram, in seconds: dense around the
/// 100 ms p95 target, sparse beyond a second.
const LEASE_WAIT_BOUNDARIES: [f64; 11] = [
    0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0,
];

/// Label carrying a closed operation kind.
pub const OPERATION_LABEL: &str = "operation";

/// Label carrying a closed retention table.
pub const TABLE_LABEL: &str = "table";

/// The gear's instruments.
// @cpt-dod:cpt-cf-quota-enforcement-dod-telemetry-conventions:p1
// @cpt-dod:cpt-cf-quota-enforcement-dod-contract-validation-telemetry:p1
pub struct QeMetricsMeter {
    engine_bootstrap_failures: Counter<u64>,
    engine_evaluation: Histogram<f64>,
    plan_violations: Counter<u64>,
    policy_transitions: Counter<u64>,
    policy_conflicts: Counter<u64>,
    denials: Counter<u64>,
    contract_validation_failures: Counter<u64>,
    admitted_metric_violations: Counter<u64>,
    evaluation_seconds: Histogram<f64>,
    idempotency_replays: Counter<u64>,
    retention_reclaimed: Counter<u64>,
    retention_failures: Counter<u64>,
    lease_acquisition_wait: Histogram<f64>,
    lease_contention_rejected: Counter<u64>,
    contention_rejected: Counter<u64>,
    lease_inflight_limit_exceeded: Counter<u64>,
    notification_dispatch_failures: Counter<u64>,
    outbox_rejections: Counter<u64>,
    policy_evaluation_failures: Counter<u64>,
    catalog_read_failures: Counter<u64>,
    background_task_failures: Counter<u64>,
    /// Unix seconds of the last scheduled read that succeeded; 0 before one.
    catalog_last_read: Arc<AtomicU64>,
    catalog_unavailable: Arc<AtomicU64>,
    /// Held so the catalogue gauges stay registered.
    _catalog_gauges: [ObservableGauge<u64>; 2],
    /// Held so the observable gauges stay registered for the meter's life.
    _lifecycle_gauges: [ObservableGauge<u64>; 4],
    /// Held for the same reason.
    _lease_backlog: ObservableGauge<u64>,
    /// Held for the same reason.
    _charge_backlog: [ObservableGauge<u64>; 2],
}

// @cpt-algo:cpt-cf-quota-enforcement-algo-telemetry-emission:p1
impl QeMetricsMeter {
    /// Declare the instruments on `meter`. The lifecycle gauges observe the
    /// sample in `gauges`, the cell the elected replica's refresh publishes to;
    /// the lease backlog gauge observes a cell of its own that nothing feeds.
    #[must_use]
    pub fn new(meter: &Meter, config: &MetricsConfig, gauges: Arc<LifecycleGaugeCell>) -> Self {
        Self::with_backlogs(meter, config, gauges, Arc::default(), Arc::default())
    }

    /// [`Self::new`], with the lease backlog gauge observing `backlog`, the
    /// cell the elected lease sweeper publishes to, and the held-charge
    /// gauges observing `charges`, the retention sweeper's.
    #[must_use]
    pub fn with_backlogs(
        meter: &Meter,
        config: &MetricsConfig,
        gauges: Arc<LifecycleGaugeCell>,
        backlog: Arc<LeaseBacklogCell>,
        charges: Arc<ChargeBacklogCell>,
    ) -> Self {
        // @cpt-begin:cpt-cf-quota-enforcement-algo-telemetry-emission:p1:inst-tel-closed
        // Only PRD 5.16 catalogue instruments are declared here.
        let denials = meter
            .u64_counter(config.instrument_name(DENIAL_TOTAL))
            .with_description("Admission denials by closed reason kind")
            .build();
        let contract_validation_failures = meter
            .u64_counter(config.instrument_name(CONTRACT_VALIDATION_FAILURES_TOTAL))
            .with_description("Rejected contract instances by closed validation surface and reason")
            .build();
        let admitted_metric_violations = meter
            .u64_counter(config.instrument_name(ADMITTED_METRIC_VIOLATIONS_TOTAL))
            .with_description("Subject types a metric does not admit, by closed validation surface")
            .build();
        let evaluation_seconds = meter
            .f64_histogram(config.instrument_name(EVALUATION_SECONDS))
            .with_description("Hot-path evaluation latency by closed operation kind")
            .with_unit("s")
            .build();
        let idempotency_replays = meter
            .u64_counter(config.instrument_name(IDEMPOTENCY_REPLAYS_TOTAL))
            .with_description("Replays answered from a stored record, by operation kind")
            .build();
        let retention_reclaimed = meter
            .u64_counter(config.instrument_name(RETENTION_RECLAIMED_TOTAL))
            .with_description("Rows the retention sweeper deleted, by table")
            .build();
        let retention_failures = meter
            .u64_counter(config.instrument_name(RETENTION_SWEEP_FAILURES_TOTAL))
            .with_description("Retention sweeps that failed, by table")
            .build();
        let lifecycle_gauges = lifecycle_gauges(meter, config, gauges);
        let lease_acquisition_wait = meter
            .f64_histogram(config.instrument_name(LEASE_ACQUISITION_WAIT_SECONDS))
            .with_description("Lease acquisition latency, lock wait included, by metric")
            .with_unit("s")
            .with_boundaries(LEASE_WAIT_BOUNDARIES.to_vec())
            .build();
        let lease_contention_rejected = meter
            .u64_counter(config.instrument_name(LEASE_CONTENTION_REJECTED_TOTAL))
            .with_description(
                "Debits and lease acquisitions refused on the contention timeout, by metric",
            )
            .build();
        let lease_inflight_limit_exceeded = meter
            .u64_counter(config.instrument_name(LEASE_INFLIGHT_LIMIT_EXCEEDED_TOTAL))
            .with_description("Lease acquisitions refused on the active-lease cap, by metric")
            .build();
        let notification_dispatch_failures = meter
            .u64_counter(config.instrument_name(NOTIFICATION_DISPATCH_FAILURES_TOTAL))
            .with_description("Failed sink dispatches, by sink and event kind")
            .build();
        let outbox_rejections = meter
            .u64_counter(config.instrument_name(OUTBOX_REJECTIONS_TOTAL))
            .with_description("Events the notification handler dead-lettered, by queue")
            .build();
        let lease_backlog = meter
            .u64_observable_gauge(config.instrument_name(LEASE_UNRECLAIMED_EXPIRED))
            .with_description("Expired leases the sweeper has not reclaimed yet, by metric")
            .with_callback(move |observer| {
                if let Some(backlog) = backlog.load() {
                    for (metric, count) in backlog.iter() {
                        observer.observe(*count, &[metric_key(metric)]);
                    }
                }
            })
            .build();
        let held = Arc::clone(&charges);
        let charge_backlog = [
            meter
                .u64_observable_gauge(config.instrument_name(ALLOCATION_CHARGES_PAST_REPLAY_WINDOW))
                .with_description(
                    "Allocation charges that hold an amount on an active Quota and are older \
                     than the replay window, by metric",
                )
                .with_callback(move |observer| {
                    if let Some(backlog) = held.load() {
                        for (metric, charges) in backlog.iter() {
                            observer.observe(charges.count, &[metric_key(metric)]);
                        }
                    }
                })
                .build(),
            meter
                .u64_observable_gauge(config.instrument_name(ALLOCATION_CHARGE_MAX_AGE_SECONDS))
                .with_description("Age of the oldest such allocation charge, by metric")
                .with_unit("s")
                .with_callback(move |observer| {
                    if let Some(backlog) = charges.load() {
                        for (metric, charges) in backlog.iter() {
                            observer.observe(charges.oldest_age_secs, &[metric_key(metric)]);
                        }
                    }
                })
                .build(),
        ];
        let catalog_last_read = Arc::new(AtomicU64::new(0));
        let catalog_unavailable = Arc::new(AtomicU64::new(0));
        let last_read = Arc::clone(&catalog_last_read);
        let unavailable = Arc::clone(&catalog_unavailable);
        let catalog_gauges = [
            meter
                .u64_observable_gauge(
                    config.instrument_name(CATALOG_LAST_SCHEDULED_READ_TIMESTAMP_SECONDS),
                )
                .with_description("Time of the last scheduled catalogue read that succeeded")
                .with_unit("s")
                .with_callback(move |observer| {
                    let at = last_read.load(Ordering::Relaxed);
                    if at > 0 {
                        observer.observe(at, &[]);
                    }
                })
                .build(),
            meter
                .u64_observable_gauge(config.instrument_name(CATALOG_UNAVAILABLE_METRICS))
                .with_description("Unavailable metric catalogue entries this replica holds")
                .with_callback(move |observer| {
                    observer.observe(unavailable.load(Ordering::Relaxed), &[]);
                })
                .build(),
        ];
        // @cpt-end:cpt-cf-quota-enforcement-algo-telemetry-emission:p1:inst-tel-closed
        Self {
            engine_bootstrap_failures: meter
                .u64_counter(config.instrument_name("engine_bootstrap_failures_total"))
                .build(),
            engine_evaluation: meter
                .f64_histogram(config.instrument_name("engine_evaluation_seconds"))
                .with_unit("s")
                .build(),
            plan_violations: meter
                .u64_counter(config.instrument_name("debit_plan_invariant_violations_total"))
                .build(),
            policy_transitions: meter
                .u64_counter(config.instrument_name("policy_version_transitions_total"))
                .build(),
            policy_conflicts: meter
                .u64_counter(config.instrument_name("policy_version_conflict_rejections_total"))
                .build(),
            denials,
            contract_validation_failures,
            admitted_metric_violations,
            evaluation_seconds,
            idempotency_replays,
            retention_reclaimed,
            retention_failures,
            lease_acquisition_wait,
            lease_contention_rejected,
            contention_rejected: meter
                .u64_counter(config.instrument_name(CONTENTION_REJECTED_TOTAL))
                .with_description("Operations refused on the contention timeout, by operation kind")
                .build(),
            lease_inflight_limit_exceeded,
            notification_dispatch_failures,
            outbox_rejections,
            policy_evaluation_failures: meter
                .u64_counter(config.instrument_name(POLICY_EVALUATION_FAILURES_TOTAL))
                .with_description(
                    "Requests the active Policy could not evaluate, by engine and metric",
                )
                .build(),
            catalog_read_failures: meter
                .u64_counter(config.instrument_name(CATALOG_READ_FAILURES_TOTAL))
                .with_description(
                    "types-registry reads that failed or reached their time limit, by phase",
                )
                .build(),
            background_task_failures: meter
                .u64_counter(config.instrument_name(BACKGROUND_TASK_FAILURES_TOTAL))
                .with_description("Background tasks that ended before shutdown, by task and reason")
                .build(),
            catalog_last_read,
            catalog_unavailable,
            _catalog_gauges: catalog_gauges,
            _lifecycle_gauges: lifecycle_gauges,
            _lease_backlog: lease_backlog,
            _charge_backlog: charge_backlog,
        }
    }

    /// Build the adapter on the process-global meter provider.
    ///
    /// When metrics are disabled the global provider is a no-op, so the
    /// instruments cost nothing and are built unconditionally.
    #[must_use]
    pub fn on_global_meter(
        config: &MetricsConfig,
        gauges: Arc<LifecycleGaugeCell>,
        backlog: Arc<LeaseBacklogCell>,
        charges: Arc<ChargeBacklogCell>,
    ) -> Arc<Self> {
        // @cpt-begin:cpt-cf-quota-enforcement-algo-telemetry-emission:p1:inst-tel-export
        let scope = opentelemetry::InstrumentationScope::builder("quota-enforcement").build();
        let meter = opentelemetry::global::meter_with_scope(scope);
        // @cpt-end:cpt-cf-quota-enforcement-algo-telemetry-emission:p1:inst-tel-export
        Arc::new(Self::with_backlogs(
            &meter, config, gauges, backlog, charges,
        ))
    }

    /// Count one denial under its closed reason label.
    fn add_denial(&self, reason: DenialReason) {
        // @cpt-begin:cpt-cf-quota-enforcement-algo-telemetry-emission:p1:inst-tel-emit
        // @cpt-begin:cpt-cf-quota-enforcement-algo-telemetry-emission:p1:inst-tel-highcard
        // The only label is a closed-enum value. No identifier ever enters.
        self.denials
            .add(1, &[KeyValue::new(REASON_LABEL, reason.as_label())]);
        // @cpt-end:cpt-cf-quota-enforcement-algo-telemetry-emission:p1:inst-tel-highcard
        // @cpt-end:cpt-cf-quota-enforcement-algo-telemetry-emission:p1:inst-tel-emit
    }
}

impl QeMetrics for QeMetricsMeter {
    fn record_engine_bootstrap_failure(&self, engine: EngineLabel) {
        self.engine_bootstrap_failures
            .add(1, &[KeyValue::new("engine_id", engine.as_label())]);
    }
    fn record_engine_evaluation(&self, engine: EngineLabel, elapsed: std::time::Duration) {
        self.engine_evaluation.record(
            elapsed.as_secs_f64(),
            &[KeyValue::new("engine_id", engine.as_label())],
        );
    }
    fn record_plan_violation(
        &self,
        engine: EngineLabel,
        invariant: quota_enforcement_sdk::engine::DebitPlanInvariant,
    ) {
        self.plan_violations.add(
            1,
            &[
                KeyValue::new("engine_id", engine.as_label()),
                KeyValue::new("invariant", invariant.to_string()),
            ],
        );
    }
    fn record_policy_transition(&self, transition: PolicyTransition) {
        self.policy_transitions.add(
            1,
            &[KeyValue::new("transition_kind", transition.as_label())],
        );
    }
    fn record_policy_conflict(&self) {
        self.policy_conflicts.add(1, &[]);
    }

    fn record_denial(&self, reason: DenialReason) {
        self.add_denial(reason);
    }

    fn record_contract_validation_failure(
        &self,
        surface: ValidationSurface,
        reason: ValidationReason,
    ) {
        // Both labels are closed-enum values; metric names, subject types,
        // and caller attribution never enter (PRD section 5.16).
        self.contract_validation_failures.add(
            1,
            &[
                KeyValue::new(SURFACE_LABEL, surface.as_label()),
                KeyValue::new(REASON_LABEL, reason.as_label()),
            ],
        );
    }

    fn record_admitted_metric_violation(&self, surface: ValidationSurface) {
        self.admitted_metric_violations
            .add(1, &[KeyValue::new(SURFACE_LABEL, surface.as_label())]);
    }

    fn record_evaluation(&self, operation: OperationKind, elapsed: std::time::Duration) {
        self.evaluation_seconds.record(
            elapsed.as_secs_f64(),
            &[KeyValue::new(OPERATION_LABEL, operation.as_label())],
        );
    }

    fn record_idempotency_replay(&self, operation: OperationKind) {
        self.idempotency_replays
            .add(1, &[KeyValue::new(OPERATION_LABEL, operation.as_label())]);
    }

    fn record_contention_rejected(&self, operation: OperationKind) {
        self.contention_rejected
            .add(1, &[KeyValue::new(OPERATION_LABEL, operation.as_label())]);
    }

    fn record_retention_reclaimed(&self, table: RetentionTable, rows: u64) {
        self.retention_reclaimed
            .add(rows, &[KeyValue::new(TABLE_LABEL, table.as_str())]);
    }

    fn record_retention_failure(&self, table: RetentionTable) {
        self.retention_failures
            .add(1, &[KeyValue::new(TABLE_LABEL, table.as_str())]);
    }

    fn record_lease_acquisition_wait(&self, metric: &MetricLabel, elapsed: std::time::Duration) {
        self.lease_acquisition_wait
            .record(elapsed.as_secs_f64(), &[metric_key(metric)]);
    }

    fn record_lease_contention_rejected(&self, metric: &MetricLabel) {
        self.lease_contention_rejected.add(1, &[metric_key(metric)]);
    }

    fn record_lease_inflight_limit_exceeded(&self, metric: &MetricLabel) {
        self.lease_inflight_limit_exceeded
            .add(1, &[metric_key(metric)]);
    }

    fn record_notification_dispatch_failure(
        &self,
        sink: &SinkLabel,
        kind: quota_enforcement_sdk::NotificationEventKind,
    ) {
        // Both labels are bounded: the sink ids bootstrap resolved and the
        // closed event-kind set.
        self.notification_dispatch_failures.add(
            1,
            &[
                KeyValue::new(SINK_ID_LABEL, StringValue::from(sink.shared())),
                KeyValue::new(EVENT_KIND_LABEL, kind.as_str()),
            ],
        );
    }

    fn record_outbox_rejection(&self) {
        self.outbox_rejections
            .add(1, &[KeyValue::new(QUEUE_LABEL, NOTIFICATION_QUEUE)]);
    }

    fn record_policy_evaluation_failure(&self, engine: EngineLabel, metric: &MetricLabel) {
        self.policy_evaluation_failures.add(
            1,
            &[
                KeyValue::new("engine_id", engine.as_label()),
                metric_key(metric),
            ],
        );
    }

    fn record_catalog_read_failure(&self, phase: CatalogReadPhase) {
        self.catalog_read_failures
            .add(1, &[KeyValue::new(PHASE_LABEL, phase.as_label())]);
    }

    fn record_catalog_scheduled_read(&self) {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        self.catalog_last_read
            .store(u64::try_from(now).unwrap_or(0), Ordering::Relaxed);
    }

    fn set_catalog_unavailable_metrics(&self, count: u64) {
        self.catalog_unavailable.store(count, Ordering::Relaxed);
    }

    fn record_background_task_failure(&self, task: BackgroundTask, reason: TaskFailure) {
        self.background_task_failures.add(
            1,
            &[
                KeyValue::new(TASK_LABEL, task.as_label()),
                KeyValue::new(REASON_LABEL, reason.as_label()),
            ],
        );
    }
}

/// The `metric` attribute of a lease instrument: an admitted metric's id,
/// shared rather than copied.
fn metric_key(metric: &MetricLabel) -> KeyValue {
    KeyValue::new(METRIC_LABEL, StringValue::from(metric.shared()))
}

/// The label-free lifecycle gauges over the published sample.
fn lifecycle_gauges(
    meter: &Meter,
    config: &MetricsConfig,
    gauges: Arc<LifecycleGaugeCell>,
) -> [ObservableGauge<u64>; 4] {
    // Each callback reads the cell and observes only when a sample is
    // published: a withdrawn sample (stale, not leader) yields no data point
    // rather than zero.
    [
        lifecycle_gauge(
            meter,
            &config.instrument_name(QUOTA_CAP_ZERO_TOTAL),
            "Active cap = 0 Quotas",
            gauges.clone(),
            |c| c.cap_zero,
        ),
        lifecycle_gauge(
            meter,
            &config.instrument_name(QUOTA_CAP_UNBOUNDED_TOTAL),
            "Active unbounded-cap Quotas",
            gauges.clone(),
            |c| c.cap_unbounded,
        ),
        lifecycle_gauge(
            meter,
            &config.instrument_name(QUOTA_FOR_DIRECT_METRIC_TOTAL),
            "Active Quotas declared on metrics whose enforcement is direct",
            gauges.clone(),
            |c| c.for_direct_metric,
        ),
        lifecycle_gauge(
            meter,
            &config.instrument_name(QUOTA_CONDITIONS_UNFIT_TOTAL),
            "Active Quotas whose conditions do not fit their metric type",
            gauges,
            |c| c.conditions_unfit,
        ),
    ]
}

/// One label-free observable gauge over the published lifecycle sample.
fn lifecycle_gauge(
    meter: &Meter,
    name: &str,
    description: &'static str,
    cell: Arc<LifecycleGaugeCell>,
    pick: fn(&LifecycleCounts) -> u64,
) -> ObservableGauge<u64> {
    meter
        .u64_observable_gauge(name.to_owned())
        .with_description(description)
        .with_callback(move |observer| {
            if let Some(counts) = cell.load() {
                observer.observe(pick(&counts), &[]);
            }
        })
        .build()
}

/// Build the adapter on the process-global meter provider.
#[must_use]
pub fn build_default_adapter(
    config: &MetricsConfig,
    gauges: Arc<LifecycleGaugeCell>,
    backlog: Arc<LeaseBacklogCell>,
    charges: Arc<ChargeBacklogCell>,
) -> Arc<QeMetricsMeter> {
    QeMetricsMeter::on_global_meter(config, gauges, backlog, charges)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "metrics_tests.rs"]
mod metrics_tests;
