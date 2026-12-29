// @cpt-dod:cpt-cf-settings-service-dod-value-writes-observability:p1
//! The write path's counters, and the Change Publisher binding of this
//! release.

use async_trait::async_trait;
use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Meter};
use tracing::info;
use uuid::Uuid;

use crate::domain::metric_labels::{ChangeType, Outcome, StepUpResult};
use crate::domain::ports::{ChangePublisher, StepUpOperation, ValueEvent, WriteMetrics};
use crate::log_text::LogSafe;

/// `settings_value_writes_total`, `settings_step_up_total` and
/// `settings_changes_total` on the process's meter. The failure ratio
/// is a dashboard derivation of the first; the third is its per-type breakdown.
pub struct OtelWriteMetrics {
    writes: Counter<u64>,
    step_ups: Counter<u64>,
    purge_releases: Counter<u64>,
    changes: Counter<u64>,
}

impl OtelWriteMetrics {
    /// On the gear's meter.
    #[must_use]
    pub fn new() -> Self {
        Self::on(&opentelemetry::global::meter("settings-service"))
    }

    /// On `meter`: the gear's in production, a test's own provider in tests.
    #[must_use]
    pub fn on(meter: &Meter) -> Self {
        Self {
            writes: meter
                .u64_counter("settings_value_writes_total")
                .with_description("Value writes by result")
                .build(),
            step_ups: meter
                .u64_counter("settings_step_up_total")
                .with_description("Step-up verifications by operation and result")
                .build(),
            purge_releases: meter
                .u64_counter("settings_declaration_purge_secret_releases_total")
                .with_description("Credential Store releases after a declaration purge, by result")
                .build(),
            changes: meter
                .u64_counter("settings_changes_total")
                .with_description("Value changes by change type and outcome")
                .build(),
        }
    }
}

impl Default for OtelWriteMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl WriteMetrics for OtelWriteMetrics {
    fn value_write(&self, outcome: Outcome) {
        self.writes
            .add(1, &[KeyValue::new("result", outcome.as_str())]);
    }

    fn step_up(&self, operation: StepUpOperation, result: StepUpResult) {
        self.step_ups.add(
            1,
            &[
                KeyValue::new("operation", operation.label()),
                KeyValue::new("result", result.as_str()),
            ],
        );
    }

    fn purge_released(&self) {
        self.purge_releases.add(1, &[KeyValue::new("result", "ok")]);
    }

    fn purge_release_failed(&self) {
        self.purge_releases
            .add(1, &[KeyValue::new("result", "failed")]);
    }

    fn change(&self, change_type: ChangeType, outcome: Outcome) {
        self.changes.add(
            1,
            &[
                KeyValue::new("change_type", change_type.as_str()),
                KeyValue::new("outcome", outcome.as_str()),
            ],
        );
    }
}

/// The Change Publisher that only logs: each event at `info`, so a failed
/// change is a visible notification even where no broker is bound. The broker
/// binding (`BrokerChangePublisher`) logs through [`LoggingPublisher::log`]
/// too, before it publishes.
pub struct LoggingPublisher;

#[async_trait]
impl ChangePublisher for LoggingPublisher {
    async fn publish(&self, event: ValueEvent) {
        Self::log(&event);
    }
}

impl LoggingPublisher {
    /// Log `event` at `info`, with its identifiers and never a value.
    pub fn log(event: &ValueEvent) {
        match event {
            ValueEvent::Changed {
                key,
                tenant_id,
                actor,
                actor_tenant,
                change_set_id,
            } => info!(
                event = "value_changed",
                %key,
                %tenant_id,
                %actor,
                %actor_tenant,
                %change_set_id,
                "setting value changed"
            ),
            ValueEvent::DeclarationRegistered { key, actor } => {
                Self::declaration(
                    "declaration_registered",
                    key,
                    actor,
                    "declaration registered",
                );
            }
            ValueEvent::DeclarationUpdated { key, actor } => Self::declaration(
                "declaration_updated",
                key,
                actor,
                "contributed declaration metadata rewritten by its owner",
            ),
            ValueEvent::DeclarationRetired { key, actor } => {
                Self::declaration("declaration_retired", key, actor, "declaration retired");
            }
            ValueEvent::DeclarationReactivated { key, actor } => {
                Self::declaration(
                    "declaration_reactivated",
                    key,
                    actor,
                    "declaration reactivated",
                );
            }
            ValueEvent::ChangeFailed {
                key,
                tenant_id,
                actor,
                reason,
                change_set_id,
                ..
            } => Self::change_failed(key, *tenant_id, actor, reason, *change_set_id),
            ValueEvent::SecretUsed {
                key,
                tenant_id,
                resolving_service,
                request_id,
            } => Self::secret_used(key, *tenant_id, resolving_service, request_id),
        }
    }

    /// One declaration event: the four share their fields.
    fn declaration(name: &'static str, key: &str, actor: &str, message: &str) {
        info!(event = name, %key, %actor, "{message}");
    }

    fn change_failed(key: &str, tenant_id: Uuid, actor: &str, reason: &str, change_set_id: Uuid) {
        info!(
            event = "value_change_failed",
            %key,
            %tenant_id,
            %actor,
            // The reason may quote a dependency's own text.
            reason = %LogSafe(reason),
            %change_set_id,
            "setting value change rejected"
        );
    }

    fn secret_used(key: &str, tenant_id: Uuid, resolving_service: &str, request_id: &str) {
        info!(
            event = "secret_used",
            %key,
            %tenant_id,
            %resolving_service,
            %request_id,
            "secret plaintext resolved for a service"
        );
    }
}

#[cfg(test)]
#[path = "write_metrics_tests.rs"]
mod write_metrics_tests;
