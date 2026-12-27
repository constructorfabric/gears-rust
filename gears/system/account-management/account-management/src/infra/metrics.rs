//! OpenTelemetry-backed adapter for the AM metric ports.
//!
//! [`AmMetricsMeter`] owns all OpenTelemetry instruments declared by
//! the AM metric catalog (see [`crate::domain::metrics`]) and
//! implements every port trait from
//! [`crate::domain::ports::metrics`]. A single
//! `Arc<AmMetricsMeter>` is constructed at gear init and coerced
//! into per-trait `Arc<dyn ...>` views by DI.
//!
//! The adapter also implements
//! [`crate::domain::metrics::MetricsFacadeBridge`], which lets the
//! existing stringly-typed `emit_metric` / `emit_gauge_value` /
//! `emit_histogram_value` call sites continue to work during the
//! per-family migration. The bridge is removed in the same cleanup
//! PR that retires the last legacy call site.
//!
//! ## Instrument naming
//!
//! Instruments use the **full, literal Prometheus names** from
//! [`crate::domain::metrics`] (e.g. `am_dependency_health_total`), with
//! `prefix` substituted for the leading `am` segment. The suffix that
//! the OTel→Prometheus translation would otherwise add is baked into
//! the instrument name: counters carry `_total`, and gauges /
//! histograms that measure a quantity carry the unit word
//! (`_seconds`, `_milliseconds`); count-only gauges carry no suffix.
//! No `.with_unit()` hint is set. Because the name is already literal
//! and unit-free at the instrument level, the rendered Prometheus name
//! is identical whether the downstream collector has
//! `add_metric_suffixes` on or off (the exporter dedups an existing
//! `_total` and adds no unit suffix when none is configured).

use std::sync::Arc;
use std::time::Duration;

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Gauge, Histogram, Meter};

use crate::domain::metrics::{
    AM_BOOTSTRAP_LIFECYCLE, AM_CONVERSION_LIFECYCLE, AM_CROSS_TENANT_DENIAL, AM_DEPENDENCY_HEALTH,
    AM_HIERARCHY_DEPTH_EXCEEDANCE, AM_HIERARCHY_INTEGRITY_DURATION,
    AM_HIERARCHY_INTEGRITY_LAST_FAILURE, AM_HIERARCHY_INTEGRITY_LAST_SUCCESS,
    AM_HIERARCHY_INTEGRITY_REPAIR_RUNS, AM_HIERARCHY_INTEGRITY_REPAIRED,
    AM_HIERARCHY_INTEGRITY_RUNS, AM_HIERARCHY_INTEGRITY_VIOLATIONS, AM_INTEGRITY_LOCK_EVENTS,
    AM_METADATA_RESOLUTION, AM_RETENTION_INVALID_WINDOW, AM_SERIALIZABLE_RETRY,
    AM_TENANT_CLOSURE_ROWS, AM_TENANT_RETENTION, AM_TENANT_WRITE_WAIT, AM_TENANTS, MetricKind,
    MetricsFacadeBridge,
};
use crate::domain::ports::metrics::{
    BootstrapClassification, BootstrapMetricsPort, BootstrapOutcome, BootstrapPhase,
    ConversionMetricsPort, ConversionOp, ConversionOutcome, DependencyMetricsPort, DependencyOp,
    DependencyOutcome, DependencyTarget, HierarchyDepthMode, HierarchyDepthOutcome,
    IntegrityBucket, IntegrityLockEvent, IntegrityMetricsPort, IntegrityPhase, IntegrityRunOutcome,
    MetadataMetricsPort, OrphanCheckOutcome, OrphanMetricsPort, RetirementMetricsPort,
    RetirementPassOutcome, SerializableRetryOutcome, StorageMetricsPort, TenantMetricsPort,
    TenantRetentionJob, TenantRetentionOutcome, UserDeletionMetricsPort, UserDeletionSweepOutcome,
    UserGroupDeletionMetricsPort, UserGroupDeletionSweepOutcome,
};
use crate::domain::tenant::integrity::IntegrityCategory;
use crate::domain::user::pending_deprovision::DeletionPhase;

/// OpenTelemetry adapter that owns one instrument per AM metric family
/// and implements every port trait.
///
/// Pre-allocates families that have no live call sites today so typed-port
/// methods can light up without an adapter change.
pub struct AmMetricsMeter {
    // Counters (16)
    bootstrap_lifecycle: Counter<u64>,
    conversion_lifecycle: Counter<u64>,
    cross_tenant_denial: Counter<u64>,
    dependency_health: Counter<u64>,
    hierarchy_depth_exceedance: Counter<u64>,
    hierarchy_integrity_repair_runs: Counter<u64>,
    hierarchy_integrity_runs: Counter<u64>,
    integrity_lock_events: Counter<u64>,
    metadata_resolution: Counter<u64>,
    retention_invalid_window: Counter<u64>,
    retirement_sweep_passes: Counter<u64>,
    serializable_retry: Counter<u64>,
    tenant_retention: Counter<u64>,
    user_deletion_sweep: Counter<u64>,
    user_group_deletion_sweep: Counter<u64>,
    user_group_orphan_checks: Counter<u64>,

    // Gauges (10)
    hierarchy_integrity_last_failure: Gauge<i64>,
    hierarchy_integrity_last_success: Gauge<i64>,
    hierarchy_integrity_repaired: Gauge<i64>,
    hierarchy_integrity_violations: Gauge<i64>,
    tenants: Gauge<i64>,
    tenant_closure_rows: Gauge<i64>,
    user_deletion_oldest_unfinished: Gauge<i64>,
    user_deletions: Gauge<i64>,
    user_group_deletion_oldest_unfinished: Gauge<i64>,
    user_group_deletions: Gauge<i64>,

    // Histograms (2)
    hierarchy_integrity_duration: Histogram<f64>,
    tenant_write_wait: Histogram<f64>,
}

impl AmMetricsMeter {
    /// Build every instrument. `prefix` defaults to `"am"` and is the
    /// leading namespace segment of every metric name
    /// (`{prefix}_dependency_health_total`, etc.). Instrument names are
    /// the full, literal Prometheus names with the OTel→Prometheus
    /// suffix baked in (counters `_total`; quantity gauges / histograms
    /// carry the unit word `_seconds` / `_milliseconds`); no
    /// `.with_unit()` hint is set.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn new(meter: &Meter, prefix: &str) -> Self {
        Self {
            // ── Counters ────────────────────────────────────────────
            bootstrap_lifecycle: meter
                .u64_counter(format!("{prefix}_bootstrap_lifecycle_total"))
                .with_description(
                    "Root-tenant bootstrap saga telemetry by (phase, outcome, classification)",
                )
                .build(),
            conversion_lifecycle: meter
                .u64_counter(format!("{prefix}_conversion_lifecycle_total"))
                .with_description("Mode-conversion request transitions and outcomes")
                .build(),
            cross_tenant_denial: meter
                .u64_counter(format!("{prefix}_cross_tenant_denial_total"))
                .with_description("Cross-tenant denial counter (security-alert candidate)")
                .build(),
            dependency_health: meter
                .u64_counter(format!("{prefix}_dependency_health_total"))
                .with_description(
                    "Calls by (target, op, outcome). The targets are idp, resource_group, \
                     types_registry, metadata_upsert, tenant_lifecycle_hook, \
                     principal_lifecycle_hook, grant_guard, and user_group_reader for the answers \
                     of AM itself to authorization. A query must filter on target, because the \
                     outcomes differ",
                )
                .build(),
            hierarchy_depth_exceedance: meter
                .u64_counter(format!("{prefix}_hierarchy_depth_exceedance_total"))
                .with_description("Hierarchy-depth threshold exceedance (advisory + strict)")
                .build(),
            hierarchy_integrity_repair_runs: meter
                .u64_counter(format!("{prefix}_hierarchy_integrity_repair_runs_total"))
                .with_description("Periodic auto-repair tick outcomes")
                .build(),
            hierarchy_integrity_runs: meter
                .u64_counter(format!("{prefix}_hierarchy_integrity_runs_total"))
                .with_description("Periodic integrity-check job tick outcomes")
                .build(),
            integrity_lock_events: meter
                .u64_counter(format!("{prefix}_integrity_lock_events_total"))
                .with_description("Integrity-check lock-lifecycle events (stale-lock sweep)")
                .build(),
            metadata_resolution: meter
                .u64_counter(format!("{prefix}_metadata_resolution_total"))
                .with_description(
                    "Tenant-metadata resolution operations and inheritance policy outcomes",
                )
                .build(),
            retention_invalid_window: meter
                .u64_counter(format!("{prefix}_retention_invalid_window_total"))
                .with_description("Invalid retention-window configuration encountered")
                .build(),
            retirement_sweep_passes: meter
                .u64_counter(format!("{prefix}_retirement_sweep_passes_total"))
                .with_description(
                    "Passes of the sweep over unfinished user and user group deletions, by outcome",
                )
                .build(),
            serializable_retry: meter
                .u64_counter(format!("{prefix}_serializable_retry_total"))
                .with_description("SERIALIZABLE-isolation retry helper outcomes")
                .build(),
            tenant_retention: meter
                .u64_counter(format!("{prefix}_tenant_retention_total"))
                .with_description(
                    "Provisioning reaper / hard-delete / deprovision background-job telemetry",
                )
                .build(),
            user_deletion_sweep: meter
                .u64_counter(format!("{prefix}_user_deletion_sweep_total"))
                .with_description(
                    "What the sweep did with user deletions that nobody went on with, by outcome",
                )
                .build(),
            user_group_deletion_sweep: meter
                .u64_counter(format!("{prefix}_user_group_deletion_sweep_total"))
                .with_description(
                    "What the sweep did with user group deletions that no request went on with, \
                     by outcome",
                )
                .build(),
            user_group_orphan_checks: meter
                .u64_counter(format!("{prefix}_user_group_orphan_checks_total"))
                .with_description(
                    "Whether members of user groups still exist in the identity provider, by \
                     outcome",
                )
                .build(),

            // ── Gauges ─────────────────────────────────────────────
            hierarchy_integrity_last_failure: meter
                .i64_gauge(format!("{prefix}_hierarchy_integrity_last_failure_seconds"))
                .with_description("Unix-epoch seconds of last failed integrity-check tick")
                .build(),
            hierarchy_integrity_last_success: meter
                .i64_gauge(format!("{prefix}_hierarchy_integrity_last_success_seconds"))
                .with_description("Unix-epoch seconds of last successful integrity-check tick")
                .build(),
            hierarchy_integrity_repaired: meter
                .i64_gauge(format!("{prefix}_hierarchy_integrity_repaired"))
                .with_description(
                    "Per-run repair telemetry: one sample per (category, bucket) pair",
                )
                .build(),
            hierarchy_integrity_violations: meter
                .i64_gauge(format!("{prefix}_hierarchy_integrity_violations"))
                .with_description("Hierarchy-integrity violation count per category")
                .build(),
            tenants: meter
                .i64_gauge(format!("{prefix}_tenants"))
                .with_description("Live tenant inventory by status and self_managed")
                .build(),
            tenant_closure_rows: meter
                .i64_gauge(format!("{prefix}_tenant_closure_rows"))
                .with_description("Live tenant_closure table size (ancestor-descendant edges)")
                .build(),
            user_deletion_oldest_unfinished: meter
                .i64_gauge(format!("{prefix}_user_deletion_oldest_unfinished_seconds"))
                .with_description("Age of the oldest user deletion that is not completed")
                .build(),
            user_deletions: meter
                .i64_gauge(format!("{prefix}_user_deletions"))
                .with_description("Recorded user deletions by phase")
                .build(),
            user_group_deletion_oldest_unfinished: meter
                .i64_gauge(format!(
                    "{prefix}_user_group_deletion_oldest_unfinished_seconds"
                ))
                .with_description("Age of the oldest user group deletion that is not over")
                .build(),
            user_group_deletions: meter
                .i64_gauge(format!("{prefix}_user_group_deletions"))
                .with_description("User group deletions that are not over")
                .build(),

            // ── Histograms ─────────────────────────────────────────
            hierarchy_integrity_duration: meter
                .f64_histogram(format!(
                    "{prefix}_hierarchy_integrity_duration_milliseconds"
                ))
                .with_description("Periodic integrity-check tick wall-clock duration")
                .build(),
            tenant_write_wait: meter
                .f64_histogram(format!("{prefix}_tenant_write_wait_milliseconds"))
                .with_description(
                    "How long a write to the user groups or to a user deletion of a tenant, or \
                     the deletion of the tenant itself, waited before its transaction, by limit \
                     (tenant or pool) and outcome",
                )
                .build(),
        }
    }
}

// ════════════════════════════════════════════════════════════════════
//  Port-trait implementations
// ════════════════════════════════════════════════════════════════════

impl BootstrapMetricsPort for AmMetricsMeter {
    fn bootstrap_lifecycle(
        &self,
        phase: BootstrapPhase,
        outcome: BootstrapOutcome,
        classification: Option<BootstrapClassification>,
    ) {
        let mut labels: Vec<KeyValue> = vec![
            KeyValue::new("phase", phase.as_str()),
            KeyValue::new("outcome", outcome.as_str()),
        ];
        if let Some(c) = classification {
            labels.push(KeyValue::new("classification", c.as_str()));
        }
        self.bootstrap_lifecycle.add(1, &labels);
    }
}

impl ConversionMetricsPort for AmMetricsMeter {
    fn conversion_lifecycle(&self, op: ConversionOp, outcome: ConversionOutcome) {
        self.conversion_lifecycle.add(
            1,
            &[
                KeyValue::new("op", op.as_str()),
                KeyValue::new("outcome", outcome.as_str()),
            ],
        );
    }
}

impl DependencyMetricsPort for AmMetricsMeter {
    fn dependency_health(
        &self,
        op: DependencyOp,
        target: DependencyTarget,
        outcome: Option<DependencyOutcome>,
    ) {
        let mut labels: Vec<KeyValue> = vec![
            KeyValue::new("op", op.as_str()),
            KeyValue::new("target", target.as_str()),
        ];
        if let Some(o) = outcome {
            labels.push(KeyValue::new("outcome", o.as_str()));
        }
        self.dependency_health.add(1, &labels);
    }
}

impl IntegrityMetricsPort for AmMetricsMeter {
    fn hierarchy_integrity_runs(&self, outcome: IntegrityRunOutcome) {
        self.hierarchy_integrity_runs
            .add(1, &[KeyValue::new("outcome", outcome.as_str())]);
    }

    fn hierarchy_integrity_repair_runs(&self, outcome: IntegrityRunOutcome) {
        self.hierarchy_integrity_repair_runs
            .add(1, &[KeyValue::new("outcome", outcome.as_str())]);
    }

    fn hierarchy_integrity_duration_ms(&self, phase: IntegrityPhase, millis: f64) {
        self.hierarchy_integrity_duration
            .record(millis, &[KeyValue::new("phase", phase.as_str())]);
    }

    fn hierarchy_integrity_last_success(&self, epoch_seconds: i64) {
        self.hierarchy_integrity_last_success
            .record(epoch_seconds, &[]);
    }

    fn hierarchy_integrity_last_failure(&self, outcome: IntegrityRunOutcome, epoch_seconds: i64) {
        self.hierarchy_integrity_last_failure
            .record(epoch_seconds, &[KeyValue::new("outcome", outcome.as_str())]);
    }

    fn hierarchy_integrity_violations(&self, category: IntegrityCategory, count: i64) {
        self.hierarchy_integrity_violations
            .record(count, &[KeyValue::new("category", category.as_str())]);
    }

    fn hierarchy_integrity_repaired(
        &self,
        category: IntegrityCategory,
        bucket: IntegrityBucket,
        count: i64,
    ) {
        self.hierarchy_integrity_repaired.record(
            count,
            &[
                KeyValue::new("category", category.as_str()),
                KeyValue::new("bucket", bucket.as_str()),
            ],
        );
    }

    fn integrity_lock_event(&self, event: IntegrityLockEvent) {
        self.integrity_lock_events
            .add(1, &[KeyValue::new("event", event.as_str())]);
    }
}

impl MetadataMetricsPort for AmMetricsMeter {}

impl TenantMetricsPort for AmMetricsMeter {
    fn tenant_retention(&self, job: TenantRetentionJob, outcome: TenantRetentionOutcome) {
        self.tenant_retention.add(
            1,
            &[
                KeyValue::new("retention_job", job.as_str()),
                KeyValue::new("outcome", outcome.as_str()),
            ],
        );
    }

    fn retention_invalid_window(&self) {
        self.retention_invalid_window.add(1, &[]);
    }

    fn hierarchy_depth_exceedance(
        &self,
        mode: HierarchyDepthMode,
        outcome: HierarchyDepthOutcome,
        threshold: u32,
    ) {
        self.hierarchy_depth_exceedance.add(
            1,
            &[
                KeyValue::new("mode", mode.as_str()),
                KeyValue::new("outcome", outcome.as_str()),
                KeyValue::new("threshold", threshold.to_string()),
            ],
        );
    }

    fn cross_tenant_denial(&self) {
        self.cross_tenant_denial.add(1, &[]);
    }
}

impl UserDeletionMetricsPort for AmMetricsMeter {
    fn user_deletions(&self, phase: DeletionPhase, count: u64) {
        self.user_deletions.record(
            i64::try_from(count).unwrap_or(i64::MAX),
            &[KeyValue::new("phase", phase.as_str())],
        );
    }

    fn user_deletion_oldest_unfinished(&self, age: Duration) {
        self.user_deletion_oldest_unfinished
            .record(i64::try_from(age.as_secs()).unwrap_or(i64::MAX), &[]);
    }

    fn user_deletion_sweep(&self, outcome: UserDeletionSweepOutcome, deletions: u64) {
        self.user_deletion_sweep
            .add(deletions, &[KeyValue::new("outcome", outcome.as_str())]);
    }
}

impl UserGroupDeletionMetricsPort for AmMetricsMeter {
    fn user_group_deletions(&self, unfinished: u64) {
        self.user_group_deletions
            .record(i64::try_from(unfinished).unwrap_or(i64::MAX), &[]);
    }

    fn user_group_deletion_oldest_unfinished(&self, age: Duration) {
        self.user_group_deletion_oldest_unfinished
            .record(i64::try_from(age.as_secs()).unwrap_or(i64::MAX), &[]);
    }

    fn user_group_deletion_sweep(&self, outcome: UserGroupDeletionSweepOutcome) {
        self.user_group_deletion_sweep
            .add(1, &[KeyValue::new("outcome", outcome.as_str())]);
    }
}

impl OrphanMetricsPort for AmMetricsMeter {
    fn user_group_orphan_check(&self, outcome: OrphanCheckOutcome, number: u64) {
        self.user_group_orphan_checks
            .add(number, &[KeyValue::new("outcome", outcome.as_str())]);
    }
}

impl RetirementMetricsPort for AmMetricsMeter {
    fn retirement_sweep_pass(&self, outcome: RetirementPassOutcome) {
        self.retirement_sweep_passes
            .add(1, &[KeyValue::new("outcome", outcome.as_str())]);
    }
}

impl StorageMetricsPort for AmMetricsMeter {
    fn serializable_retry(&self, outcome: SerializableRetryOutcome) {
        self.serializable_retry
            .add(1, &[KeyValue::new("outcome", outcome.as_str())]);
    }
}

// ════════════════════════════════════════════════════════════════════
//  Stringly-facade bridge (transitional)
// ════════════════════════════════════════════════════════════════════
//
// Transitional bridge: removed when the last legacy call site has moved
// to typed ports.

#[inline]
fn to_kvs(labels: &[(&'static str, &str)]) -> Vec<KeyValue> {
    labels
        .iter()
        .map(|(k, v)| KeyValue::new(*k, (*v).to_owned()))
        .collect()
}

impl MetricsFacadeBridge for AmMetricsMeter {
    fn emit(&self, family: &'static str, kind: MetricKind, labels: &[(&'static str, &str)]) {
        // Only counter-style emissions flow through here; the stringly
        // facade's gauge / histogram emissions go through the
        // dedicated helpers. A non-counter kind reaching this path is
        // a call-site bug — warn in debug, silently no-op in release
        // so a misconfigured caller does not crash the runtime.
        if !matches!(kind, MetricKind::Counter) {
            debug_assert!(
                false,
                "emit_metric called with non-counter kind {kind:?} for family {family}; \
                 use emit_gauge_value / emit_histogram_value instead",
            );
            return;
        }
        let kvs = to_kvs(labels);
        match family {
            AM_BOOTSTRAP_LIFECYCLE => self.bootstrap_lifecycle.add(1, &kvs),
            AM_CONVERSION_LIFECYCLE => self.conversion_lifecycle.add(1, &kvs),
            AM_CROSS_TENANT_DENIAL => self.cross_tenant_denial.add(1, &kvs),
            AM_DEPENDENCY_HEALTH => self.dependency_health.add(1, &kvs),
            AM_HIERARCHY_DEPTH_EXCEEDANCE => self.hierarchy_depth_exceedance.add(1, &kvs),
            AM_HIERARCHY_INTEGRITY_REPAIR_RUNS => self.hierarchy_integrity_repair_runs.add(1, &kvs),
            AM_HIERARCHY_INTEGRITY_RUNS => self.hierarchy_integrity_runs.add(1, &kvs),
            AM_INTEGRITY_LOCK_EVENTS => self.integrity_lock_events.add(1, &kvs),
            AM_METADATA_RESOLUTION => self.metadata_resolution.add(1, &kvs),
            AM_RETENTION_INVALID_WINDOW => self.retention_invalid_window.add(1, &kvs),
            AM_SERIALIZABLE_RETRY => self.serializable_retry.add(1, &kvs),
            AM_TENANT_RETENTION => self.tenant_retention.add(1, &kvs),
            _ => {
                debug_assert!(
                    false,
                    "emit_metric called with unknown counter family {family}"
                );
            }
        }
    }

    fn emit_gauge(&self, family: &'static str, value: i64, labels: &[(&'static str, &str)]) {
        let kvs = to_kvs(labels);
        match family {
            AM_HIERARCHY_INTEGRITY_LAST_FAILURE => {
                self.hierarchy_integrity_last_failure.record(value, &kvs);
            }
            AM_HIERARCHY_INTEGRITY_LAST_SUCCESS => {
                self.hierarchy_integrity_last_success.record(value, &kvs);
            }
            AM_HIERARCHY_INTEGRITY_REPAIRED => {
                self.hierarchy_integrity_repaired.record(value, &kvs);
            }
            AM_HIERARCHY_INTEGRITY_VIOLATIONS => {
                self.hierarchy_integrity_violations.record(value, &kvs);
            }
            AM_TENANTS => {
                self.tenants.record(value, &kvs);
            }
            AM_TENANT_CLOSURE_ROWS => {
                self.tenant_closure_rows.record(value, &kvs);
            }
            _ => {
                debug_assert!(
                    false,
                    "emit_gauge_value called with unknown gauge family {family}"
                );
            }
        }
    }

    fn emit_histogram(&self, family: &'static str, value: f64, labels: &[(&'static str, &str)]) {
        let kvs = to_kvs(labels);
        match family {
            AM_HIERARCHY_INTEGRITY_DURATION => {
                self.hierarchy_integrity_duration.record(value, &kvs);
            }
            AM_TENANT_WRITE_WAIT => {
                self.tenant_write_wait.record(value, &kvs);
            }
            _ => {
                debug_assert!(
                    false,
                    "emit_histogram_value called with unknown histogram family {family}",
                );
            }
        }
    }
}

/// Default instrument-name prefix. The leading namespace segment of
/// every `am_*` metric family.
pub const DEFAULT_PREFIX: &str = "am";

/// Convenience constructor used at gear init: builds an
/// `Arc<AmMetricsMeter>` against the process-global OpenTelemetry
/// meter provider, scoped to the AM instrumentation library.
#[must_use]
pub fn build_default_adapter() -> Arc<AmMetricsMeter> {
    let scope = opentelemetry::InstrumentationScope::builder("account-management").build();
    let meter = opentelemetry::global::meter_with_scope(scope);
    Arc::new(AmMetricsMeter::new(&meter, DEFAULT_PREFIX))
}

#[cfg(test)]
#[path = "metrics_tests.rs"]
mod tests;
