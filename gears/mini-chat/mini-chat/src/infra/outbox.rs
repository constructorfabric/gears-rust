use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use mini_chat_sdk::{
    MiniChatAuditPluginError, PublishError, TurnMutationAuditEventType, UsageEvent,
};
use toolkit_db::outbox::Outbox;
use tracing::{info, warn};

use crate::domain::model::audit_envelope::AuditEnvelope;
use crate::domain::ports::{MiniChatMetricsPort, metric_labels};
use crate::domain::repos::{
    AttachmentCleanupEvent, ChatCleanupEvent, OutboxEnqueuer, OutboxError, Wake,
};
use crate::infra::audit_gateway::AuditGateway;

const AUDIT_PLUGIN_TIMEOUT: Duration = Duration::from_secs(30);

/// Infrastructure implementation of [`OutboxEnqueuer`].
///
/// Serializes events to JSON and inserts into the outbox table
/// within the caller's transaction via `toolkit_db::outbox::Outbox::enqueue()`.
///
/// The `Outbox` handle is set lazily via [`set_outbox`] — this allows the
/// enqueuer to be constructed in `init()` (where services need it) while the
/// outbox pipeline starts later in `start()` (after OAGW registration).
/// Enqueue is never called before `start()` because HTTP traffic doesn't arrive
/// until after all gears have started.
pub struct InfraOutboxEnqueuer {
    outbox: std::sync::OnceLock<Arc<Outbox>>,
    usage_queue_name: String,
    cleanup_queue_name: String,
    chat_cleanup_queue_name: String,
    #[allow(dead_code)]
    thread_summary_queue_name: String,
    audit_queue_name: String,
    num_partitions: u32,
}

/// Build one outbox message for this gear.
///
/// Every queue here carries JSON, so the payload type is stated once rather
/// than at each of the six call sites, and a rejected request becomes a domain
/// error before any statement runs.
fn outbox_message(
    queue: &str,
    partition: u32,
    payload: Vec<u8>,
) -> Result<toolkit_db::outbox::Record<'_>, OutboxError> {
    toolkit_db::outbox::Record::to(queue, partition)
        .payload(payload, "application/json")
        .build()
        .map_err(|e| match e {
            // A caller-driven oversize payload is a bad request, not a server
            // fault: queue and payload type are gear constants here, so this is
            // the only build rejection a caller can actually provoke.
            toolkit_db::outbox::OutboxError::PayloadTooLarge { size, max } => {
                OutboxError::PayloadTooLarge { size, max }
            }
            other => OutboxError::enqueue(other.to_string()),
        })
}

impl InfraOutboxEnqueuer {
    pub(crate) fn new(
        usage_queue_name: String,
        cleanup_queue_name: String,
        chat_cleanup_queue_name: String,
        thread_summary_queue_name: String,
        audit_queue_name: String,
        num_partitions: u32,
    ) -> Self {
        Self {
            outbox: std::sync::OnceLock::new(),
            usage_queue_name,
            cleanup_queue_name,
            chat_cleanup_queue_name,
            thread_summary_queue_name,
            audit_queue_name,
            num_partitions,
        }
    }

    /// Set the outbox handle after the pipeline starts in `start()`.
    /// Panics if called more than once.
    pub(crate) fn set_outbox(&self, outbox: Arc<Outbox>) {
        assert!(
            self.outbox.set(outbox).is_ok(),
            "InfraOutboxEnqueuer::set_outbox called twice"
        );
    }

    fn outbox(&self) -> &Outbox {
        #[allow(clippy::expect_used)]
        self.outbox
            .get()
            .expect("outbox not set -- enqueue called before start()")
    }

    fn partition_for(&self, tenant_id: uuid::Uuid) -> u32 {
        Self::compute_partition(tenant_id, self.num_partitions)
    }

    fn compute_partition(tenant_id: uuid::Uuid, num_partitions: u32) -> u32 {
        let hash = tenant_id.as_u128();
        #[allow(clippy::cast_possible_truncation)]
        {
            (hash % u128::from(num_partitions)) as u32
        }
    }

    /// Enqueue a thread summary task event within the caller's transaction.
    ///
    /// Partitions by `chat_id` so all summary events for a given chat land in
    /// the same partition (processed in order by a single consumer).
    #[allow(dead_code)]
    pub async fn enqueue_thread_summary_task(
        &self,
        runner: &(dyn toolkit_db::secure::DBRunner + Sync),
        chat_id: uuid::Uuid,
        payload: Vec<u8>,
    ) -> Result<Wake, OutboxError> {
        let partition = Self::compute_partition(chat_id, self.num_partitions);

        let handle = self
            .outbox()
            .enqueue(
                runner,
                outbox_message(&self.thread_summary_queue_name, partition, payload)?,
            )
            .await
            .map_err(|e| OutboxError::enqueue(e.to_string()))?;

        info!(
            queue = %self.thread_summary_queue_name,
            partition,
            chat_id = %chat_id,
            "thread summary task enqueued"
        );

        Ok(Wake::from_wake(handle))
    }
}

#[async_trait]
impl OutboxEnqueuer for InfraOutboxEnqueuer {
    async fn enqueue_usage_event(
        &self,
        runner: &(dyn toolkit_db::secure::DBRunner + Sync),
        event: UsageEvent,
    ) -> Result<Wake, OutboxError> {
        let partition = self.partition_for(event.tenant_id);
        let payload = serde_json::to_vec(&event).map_err(|e| OutboxError::Serialize {
            event: "UsageEvent",
            source: e,
        })?;

        let handle = self
            .outbox()
            .enqueue(
                runner,
                outbox_message(&self.usage_queue_name, partition, payload)?,
            )
            .await
            .map_err(|e| OutboxError::enqueue(e.to_string()))?;

        info!(
            queue = %self.usage_queue_name,
            partition,
            tenant_id = %event.tenant_id,
            turn_id = ?event.turn_id,
            "usage event enqueued"
        );

        Ok(Wake::from_wake(handle))
    }

    async fn enqueue_attachment_cleanup(
        &self,
        runner: &(dyn toolkit_db::secure::DBRunner + Sync),
        event: AttachmentCleanupEvent,
    ) -> Result<Wake, OutboxError> {
        let partition = self.partition_for(event.tenant_id);
        let payload = serde_json::to_vec(&event).map_err(|e| OutboxError::Serialize {
            event: "AttachmentCleanupEvent",
            source: e,
        })?;

        let handle = self
            .outbox()
            .enqueue(
                runner,
                outbox_message(&self.cleanup_queue_name, partition, payload)?,
            )
            .await
            .map_err(|e| OutboxError::enqueue(e.to_string()))?;

        info!(
            queue = %self.cleanup_queue_name,
            partition,
            tenant_id = %event.tenant_id,
            attachment_id = %event.attachment_id,
            "attachment cleanup event enqueued"
        );

        Ok(Wake::from_wake(handle))
    }

    async fn enqueue_chat_cleanup(
        &self,
        runner: &(dyn toolkit_db::secure::DBRunner + Sync),
        event: ChatCleanupEvent,
    ) -> Result<Wake, OutboxError> {
        // Partition by chat_id so all cleanup messages for the same chat
        // are serialized within one partition.
        let partition = Self::compute_partition(event.chat_id, self.num_partitions);
        let payload = serde_json::to_vec(&event).map_err(|e| OutboxError::Serialize {
            event: "ChatCleanupEvent",
            source: e,
        })?;

        let handle = self
            .outbox()
            .enqueue(
                runner,
                outbox_message(&self.chat_cleanup_queue_name, partition, payload)?,
            )
            .await
            .map_err(|e| OutboxError::enqueue(e.to_string()))?;

        info!(
            queue = %self.chat_cleanup_queue_name,
            partition,
            chat_id = %event.chat_id,
            system_request_id = %event.system_request_id,
            "chat cleanup event enqueued"
        );

        Ok(Wake::from_wake(handle))
    }

    async fn enqueue_audit_event(
        &self,
        runner: &(dyn toolkit_db::secure::DBRunner + Sync),
        event: AuditEnvelope,
    ) -> Result<Wake, OutboxError> {
        let tenant_id = match &event {
            AuditEnvelope::Turn(e) => e.tenant_id,
            AuditEnvelope::Mutation(e) => e.tenant_id,
            AuditEnvelope::Delete(e) => e.tenant_id,
        };
        let partition = self.partition_for(tenant_id);
        let payload = serde_json::to_vec(&event).map_err(|e| OutboxError::Serialize {
            event: "AuditEnvelope",
            source: e,
        })?;

        let handle = self
            .outbox()
            .enqueue(
                runner,
                outbox_message(&self.audit_queue_name, partition, payload)?,
            )
            .await
            .map_err(|e| OutboxError::enqueue(e.to_string()))?;

        info!(
        queue = %self.audit_queue_name,
        partition,
        %tenant_id,
        "audit event enqueued"
        );

        Ok(Wake::from_wake(handle))
    }

    async fn enqueue_thread_summary(
        &self,
        runner: &(dyn toolkit_db::secure::DBRunner + Sync),
        payload: crate::domain::repos::ThreadSummaryTaskPayload,
    ) -> Result<Wake, OutboxError> {
        let partition = Self::compute_partition(payload.chat_id, self.num_partitions);
        let serialized = serde_json::to_vec(&payload).map_err(|e| OutboxError::Serialize {
            event: "ThreadSummaryTaskPayload",
            source: e,
        })?;

        let handle = self
            .outbox()
            .enqueue(
                runner,
                outbox_message(&self.thread_summary_queue_name, partition, serialized)?,
            )
            .await
            .map_err(|e| OutboxError::enqueue(e.to_string()))?;

        info!(
            queue = %self.thread_summary_queue_name,
            partition,
            chat_id = %payload.chat_id,
            system_request_id = %payload.system_request_id,
            "thread summary task enqueued"
        );

        Ok(Wake::from_wake(handle))
    }
}

/// Trait for lazily resolving the model-policy plugin.
///
/// Production code uses `ModelPolicyGateway` (lazy GTS resolution).
/// Tests provide a direct `Arc<dyn MiniChatModelPolicyPluginClientV1>`.
#[async_trait]
pub trait PolicyPluginProvider: Send + Sync {
    async fn get_plugin(
        &self,
    ) -> Result<
        Arc<dyn mini_chat_sdk::MiniChatModelPolicyPluginClientV1>,
        crate::domain::error::DomainError,
    >;
}

#[async_trait]
impl PolicyPluginProvider for crate::infra::model_policy::ModelPolicyGateway {
    async fn get_plugin(
        &self,
    ) -> Result<
        Arc<dyn mini_chat_sdk::MiniChatModelPolicyPluginClientV1>,
        crate::domain::error::DomainError,
    > {
        self.get_policy_plugin().await
    }
}

/// Delivers usage events to the model-policy plugin via `publish_usage()`.
///
/// Deserializes `OutboxMessage.payload` into `UsageEvent`, resolves the plugin
/// lazily via [`PolicyPluginProvider`], calls `publish_usage()`, and maps
/// `PublishError` variants to outbox `MessageResult`:
/// - `Ok(())` → `Ok` (ack + advance cursor)
/// - `PublishError::Transient` → `Retry` (exponential backoff, redelivery)
/// - `PublishError::Permanent` → `Reject` (dead-letter for manual inspection)
/// - Deserialization failure → `Reject` (corrupt payload, permanent)
/// - Plugin resolution failure → `Retry` (transient - plugin may not be ready yet)
/// - Resolution and publication together taking longer than
///   [`USAGE_PLUGIN_TIMEOUT`] → `Retry`
/// - A `Retry` on the last of `max_attempts` attempts → `Reject`
///   (dead-letter), so one event that keeps failing does not block the
///   usage events of every tenant in its partition
///
/// Every `Reject` is logged at `error` and counted in
/// `mini_chat_outbox_dead_total{queue="usage",reason}`.
pub struct UsageEventHandler {
    pub(crate) plugin_provider: Arc<dyn PolicyPluginProvider>,
    pub(crate) metrics: Arc<dyn MiniChatMetricsPort>,
    /// Delivery attempts per event before it is dead-lettered;
    /// [`USAGE_MAX_ATTEMPTS`] in production.
    pub(crate) max_attempts: u32,
}

/// Delivery attempts per usage event before it is dead-lettered. With the
/// default processor backoff (1 s doubling to 60 s) this is about two hours
/// of retries.
pub const USAGE_MAX_ATTEMPTS: u32 = 120;

/// Budget for resolving the plugin and publishing one usage event. It is
/// below the 28 s handler budget of the default 30 s lease, so a stalled
/// plugin ends in `retry_or_dead_letter` and counts toward
/// [`USAGE_MAX_ATTEMPTS`]; a handler dropped at the lease deadline never
/// gets to dead-letter the event.
const USAGE_PLUGIN_TIMEOUT: Duration = Duration::from_secs(20);

#[async_trait]
impl toolkit_db::outbox::LeasedMessageHandler for UsageEventHandler {
    #[tracing::instrument(name = "worker", skip_all, fields(worker = "usage_event"))]
    async fn handle(
        &self,
        msg: &toolkit_db::outbox::OutboxMessage,
    ) -> toolkit_db::outbox::MessageResult {
        let event = match serde_json::from_slice::<UsageEvent>(&msg.payload) {
            Ok(e) => e,
            Err(e) => {
                tracing::error!(
                    partition_id = msg.partition_id,
                    seq = msg.seq,
                    payload_len = msg.payload.len(),
                    "usage event deserialization failed: {e}"
                );
                self.metrics.record_outbox_dead(
                    metric_labels::outbox_queue::USAGE,
                    metric_labels::outbox_dead_reason::INVALID_PAYLOAD,
                );
                return toolkit_db::outbox::MessageResult::Reject(format!(
                    "deserialization failed: {e}"
                ));
            }
        };

        info!(
            tenant_id = %event.tenant_id,
            user_id = ?event.user_id,
            turn_id = ?event.turn_id,
            request_id = %event.request_id,
            effective_model = %event.effective_model,
            billing_outcome = ?event.billing_outcome,
            settlement_method = ?event.settlement_method,
            actual_credits_micro = event.actual_credits_micro,
            partition_id = msg.partition_id,
            seq = msg.seq,
            "publishing usage event to plugin"
        );

        let deadline = tokio::time::Instant::now() + USAGE_PLUGIN_TIMEOUT;
        let Ok(resolved) =
            tokio::time::timeout_at(deadline, self.plugin_provider.get_plugin()).await
        else {
            return self.timed_out(msg, "policy plugin resolution");
        };
        let plugin = match resolved {
            Ok(p) => p,
            Err(e) => {
                warn!(
                    partition_id = msg.partition_id,
                    seq = msg.seq,
                    attempts = msg.attempts,
                    error = %e,
                    "failed to resolve policy plugin - will retry"
                );
                return self.retry_or_dead_letter(msg, "policy plugin resolution failed");
            }
        };

        let Ok(published) = tokio::time::timeout_at(deadline, plugin.publish_usage(event)).await
        else {
            return self.timed_out(msg, "publish_usage");
        };
        match published {
            Ok(()) => toolkit_db::outbox::MessageResult::Ok,
            Err(PublishError::Transient(reason)) => {
                warn!(
                    partition_id = msg.partition_id,
                    seq = msg.seq,
                    attempts = msg.attempts,
                    %reason,
                    "publish_usage transient failure - will retry"
                );
                self.retry_or_dead_letter(msg, "publish_usage transient failure")
            }
            Err(PublishError::Permanent(reason)) => {
                tracing::error!(
                    partition_id = msg.partition_id,
                    seq = msg.seq,
                    %reason,
                    "publish_usage permanent failure - dead-lettering"
                );
                self.metrics.record_outbox_dead(
                    metric_labels::outbox_queue::USAGE,
                    metric_labels::outbox_dead_reason::PERMANENT,
                );
                toolkit_db::outbox::MessageResult::Reject(reason)
            }
        }
    }
}

impl UsageEventHandler {
    fn timed_out(
        &self,
        msg: &toolkit_db::outbox::OutboxMessage,
        what: &str,
    ) -> toolkit_db::outbox::MessageResult {
        warn!(
            partition_id = msg.partition_id,
            seq = msg.seq,
            attempts = msg.attempts,
            timeout = ?USAGE_PLUGIN_TIMEOUT,
            "{what} timed out - will retry"
        );
        self.retry_or_dead_letter(msg, &format!("{what} timed out"))
    }

    /// `Retry`, or `Reject` once this is the last of `max_attempts`.
    fn retry_or_dead_letter(
        &self,
        msg: &toolkit_db::outbox::OutboxMessage,
        what: &str,
    ) -> toolkit_db::outbox::MessageResult {
        let this_attempt = u32::try_from(msg.attempts).unwrap_or(0).saturating_add(1);
        if this_attempt < self.max_attempts {
            return toolkit_db::outbox::MessageResult::Retry;
        }
        tracing::error!(
            partition_id = msg.partition_id,
            seq = msg.seq,
            attempts = this_attempt,
            "{what}: max attempts reached - dead-lettering usage event"
        );
        self.metrics.record_outbox_dead(
            metric_labels::outbox_queue::USAGE,
            metric_labels::outbox_dead_reason::MAX_ATTEMPTS,
        );
        toolkit_db::outbox::MessageResult::Reject(format!(
            "{what}: max attempts ({}) reached",
            self.max_attempts
        ))
    }
}

/// Delivers audit events to the audit plugin via [`AuditGateway`].
///
/// Deserializes `OutboxMessage.payload` into [`AuditEnvelope`], resolves the
/// plugin via `AuditGateway`, dispatches to the correct `emit_*` method, and
/// maps [`MiniChatAuditPluginError`] to outbox `MessageResult`:
/// - `Ok(())` → `Ok`
/// - `Transient` → `Retry`
/// - `Permanent` → `Reject` (dead-letter)
/// - Deserialization failure → `Reject` (corrupt payload), checked before
///   the plugin is resolved, so it is dead-lettered with or without a plugin
/// - Plugin not configured → `Ok` (audit is optional; the gateway logs a
///   warning once and the event is dropped; the next delivery looks again)
/// - Plugin resolution error, or an instance listed in types-registry
///   whose client is not bound in this process → `Retry` (plugin may not be
///   ready yet)
/// - Resolution and emission share one [`AUDIT_PLUGIN_TIMEOUT`] deadline;
///   running out of it → `Retry`
/// - A `Retry` on the last of [`AUDIT_MAX_ATTEMPTS`] attempts → `Reject`
///   (dead-letter), so a misconfigured plugin does not block the partition
///
/// Every outcome is counted in `mini_chat_audit_emit_total{result}`; a
/// "plugin not configured" drop as `result = dropped`.
/// Delivery attempts per audit event before it is dead-lettered. With the
/// outbox backoff capped at 30 s this is about an hour of retries.
pub const AUDIT_MAX_ATTEMPTS: u32 = 120;

pub struct AuditEventHandler {
    pub(crate) audit_gateway: Arc<AuditGateway>,
    pub(crate) metrics: Arc<dyn MiniChatMetricsPort>,
}

#[async_trait]
impl toolkit_db::outbox::LeasedMessageHandler for AuditEventHandler {
    #[tracing::instrument(name = "worker", skip_all, fields(worker = "audit_event"))]
    async fn handle(
        &self,
        msg: &toolkit_db::outbox::OutboxMessage,
    ) -> toolkit_db::outbox::MessageResult {
        // Resolution and emission share one deadline: a slow cold discovery
        // leaves less time for the emit.
        self.handle_until(msg, tokio::time::Instant::now() + AUDIT_PLUGIN_TIMEOUT)
            .await
    }
}

impl AuditEventHandler {
    /// Handle `msg`, resolving the plugin and emitting by `deadline`.
    #[expect(
        clippy::cognitive_complexity,
        reason = "flat match on delivery outcomes; the tracing macros count toward the complexity"
    )]
    async fn handle_until(
        &self,
        msg: &toolkit_db::outbox::OutboxMessage,
        deadline: tokio::time::Instant,
    ) -> toolkit_db::outbox::MessageResult {
        let envelope = match serde_json::from_slice::<AuditEnvelope>(&msg.payload) {
            Ok(e) => e,
            Err(e) => {
                tracing::error!(
                    partition_id = msg.partition_id,
                    seq = msg.seq,
                    payload_len = msg.payload.len(),
                    "audit event deserialization failed: {e}"
                );
                self.metrics
                    .record_audit_emit(metric_labels::result::REJECT);
                return toolkit_db::outbox::MessageResult::Reject(format!(
                    "deserialization failed: {e}"
                ));
            }
        };

        let Ok(resolved) = tokio::time::timeout_at(deadline, self.audit_gateway.get_plugin()).await
        else {
            warn!(
                partition_id = msg.partition_id,
                seq = msg.seq,
                attempts = msg.attempts,
                timeout = ?AUDIT_PLUGIN_TIMEOUT,
                "audit plugin resolution timed out - will retry"
            );
            return self.retry_or_dead_letter(msg, "audit plugin resolution timed out");
        };
        let plugin = match resolved {
            Ok(Some(p)) => p,
            Ok(None) => {
                // No audit plugin registered - audit is optional; ack and
                // advance, counted so operators can alert on dropped events.
                self.metrics
                    .record_audit_emit(metric_labels::result::DROPPED);
                return toolkit_db::outbox::MessageResult::Ok;
            }
            Err(e) => {
                warn!(
                    partition_id = msg.partition_id,
                    seq = msg.seq,
                    attempts = msg.attempts,
                    error = %e,
                    "audit plugin resolution failed - will retry"
                );
                return self.retry_or_dead_letter(msg, "audit plugin resolution failed");
            }
        };

        let result: Result<(), MiniChatAuditPluginError> = match &envelope {
            AuditEnvelope::Turn(evt) => {
                tokio::time::timeout_at(deadline, plugin.emit_turn_audit(evt.clone()))
                    .await
                    .unwrap_or(Err(MiniChatAuditPluginError::PluginTimeout))
            }
            AuditEnvelope::Mutation(evt) => match evt.event_type {
                TurnMutationAuditEventType::TurnRetry => {
                    tokio::time::timeout_at(deadline, plugin.emit_turn_retry_audit(evt.clone()))
                        .await
                        .unwrap_or(Err(MiniChatAuditPluginError::PluginTimeout))
                }
                TurnMutationAuditEventType::TurnEdit => {
                    tokio::time::timeout_at(deadline, plugin.emit_turn_edit_audit(evt.clone()))
                        .await
                        .unwrap_or(Err(MiniChatAuditPluginError::PluginTimeout))
                }
            },
            AuditEnvelope::Delete(evt) => {
                tokio::time::timeout_at(deadline, plugin.emit_turn_delete_audit(evt.clone()))
                    .await
                    .unwrap_or(Err(MiniChatAuditPluginError::PluginTimeout))
            }
        };

        match result {
            Ok(()) => {
                self.metrics.record_audit_emit(metric_labels::result::OK);
                toolkit_db::outbox::MessageResult::Ok
            }
            Err(e) if e.is_transient() => {
                warn!(
                    partition_id = msg.partition_id,
                    seq = msg.seq,
                    attempts = msg.attempts,
                    error = %e,
                    "audit emit transient failure - will retry"
                );
                self.retry_or_dead_letter(msg, "audit emit transient failure")
            }
            Err(e) => {
                tracing::error!(
                    partition_id = msg.partition_id,
                    seq = msg.seq,
                    error = %e,
                    "audit emit permanent failure - dead-lettering"
                );
                self.metrics
                    .record_audit_emit(metric_labels::result::REJECT);
                toolkit_db::outbox::MessageResult::Reject(e.to_string())
            }
        }
    }
}

impl AuditEventHandler {
    /// `Retry`, or `Reject` once this is the last of [`AUDIT_MAX_ATTEMPTS`]:
    /// an audit event that keeps failing must not block its partition.
    fn retry_or_dead_letter(
        &self,
        msg: &toolkit_db::outbox::OutboxMessage,
        what: &str,
    ) -> toolkit_db::outbox::MessageResult {
        let this_attempt = u32::try_from(msg.attempts).unwrap_or(0).saturating_add(1);
        if this_attempt >= AUDIT_MAX_ATTEMPTS {
            tracing::error!(
                partition_id = msg.partition_id,
                seq = msg.seq,
                attempts = this_attempt,
                "{what}: max attempts reached - dead-lettering"
            );
            self.metrics
                .record_audit_emit(metric_labels::result::REJECT);
            return toolkit_db::outbox::MessageResult::Reject(format!(
                "{what}: max attempts ({AUDIT_MAX_ATTEMPTS}) reached"
            ));
        }
        self.metrics.record_audit_emit(metric_labels::result::RETRY);
        toolkit_db::outbox::MessageResult::Retry
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use mini_chat_sdk::{
        MiniChatAuditPluginClientV1, MiniChatAuditPluginError, MiniChatModelPolicyPluginClientV1,
        MiniChatModelPolicyPluginError, PolicySnapshot, PolicyVersionInfo, PublishError,
        TurnAuditEvent, TurnDeleteAuditEvent, TurnEditAuditEvent, TurnRetryAuditEvent, UserLimits,
    };
    use std::sync::atomic::{AtomicU32, Ordering};
    use time::OffsetDateTime;
    use toolkit_db::outbox::{LeasedMessageHandler, MessageResult, OutboxMessage};
    use uuid::Uuid;

    fn make_usage_event() -> UsageEvent {
        UsageEvent {
            tenant_id: Uuid::new_v4(),
            user_id: Some(Uuid::new_v4()),
            chat_id: Uuid::new_v4(),
            turn_id: Some(Uuid::new_v4()),
            request_id: Uuid::new_v4(),
            effective_model: "gpt-4o".to_owned(),
            selected_model: "gpt-4o".to_owned(),
            terminal_state: "completed".to_owned(),
            billing_outcome: "charged".to_owned(),
            usage: None,
            actual_credits_micro: 500,
            settlement_method: "quota".to_owned(),
            policy_version_applied: 1,
            web_search_calls: 0,
            code_interpreter_calls: 0,
            file_search_calls: 0,
            timestamp: OffsetDateTime::now_utc(),
            requester_type: "user".to_owned(),
            dedupe_key: None,
            system_task_type: None,
        }
    }

    #[test]
    fn oversize_payload_is_a_validation_error_not_internal() {
        // 64 KiB is the outbox cap; one byte over is caller-driven and must
        // surface as a 4xx, not a 500.
        let too_big = vec![0u8; 64 * 1024 + 1];
        let err = outbox_message("q", 0, too_big).unwrap_err();
        assert!(
            matches!(err, OutboxError::PayloadTooLarge { .. }),
            "expected a payload-too-large error, got {err:?}"
        );
        // Preserved as `Outbox(PayloadTooLarge)` so the source survives and the
        // REST layer can render it as a client (4xx) error rather than a 500.
        assert!(
            matches!(
                crate::domain::error::DomainError::from(err),
                crate::domain::error::DomainError::Outbox(OutboxError::PayloadTooLarge { .. })
            ),
            "oversize must be preserved as an Outbox error carrying its source",
        );
    }

    fn make_outbox_message(payload: Vec<u8>) -> OutboxMessage {
        OutboxMessage {
            partition_id: 1,
            seq: 42,
            payload,
            payload_type: "application/json".to_owned(),
            created_at: chrono::Utc::now(),
            attempts: 0,
        }
    }

    /// Mock plugin that records `publish_usage` calls and returns a configurable result.
    struct MockPlugin {
        result: std::sync::Mutex<Result<(), PublishError>>,
        /// `publish_usage` never completes.
        stall: bool,
        call_count: AtomicU32,
        notifier: tokio::sync::Notify,
    }

    impl MockPlugin {
        fn ok() -> Arc<Self> {
            Arc::new(Self {
                result: std::sync::Mutex::new(Ok(())),
                stall: false,
                call_count: AtomicU32::new(0),
                notifier: tokio::sync::Notify::new(),
            })
        }

        fn transient(reason: &str) -> Arc<Self> {
            Arc::new(Self {
                result: std::sync::Mutex::new(Err(PublishError::Transient(reason.to_owned()))),
                stall: false,
                call_count: AtomicU32::new(0),
                notifier: tokio::sync::Notify::new(),
            })
        }

        fn permanent(reason: &str) -> Arc<Self> {
            Arc::new(Self {
                result: std::sync::Mutex::new(Err(PublishError::Permanent(reason.to_owned()))),
                stall: false,
                call_count: AtomicU32::new(0),
                notifier: tokio::sync::Notify::new(),
            })
        }

        fn stalled() -> Arc<Self> {
            Arc::new(Self {
                result: std::sync::Mutex::new(Ok(())),
                stall: true,
                call_count: AtomicU32::new(0),
                notifier: tokio::sync::Notify::new(),
            })
        }

        fn calls(&self) -> u32 {
            self.call_count.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl MiniChatModelPolicyPluginClientV1 for MockPlugin {
        async fn get_current_policy_version(
            &self,
            _user_id: Uuid,
        ) -> Result<PolicyVersionInfo, MiniChatModelPolicyPluginError> {
            unimplemented!("not needed in outbox tests")
        }

        async fn get_policy_snapshot(
            &self,
            _user_id: Uuid,
            _policy_version: u64,
        ) -> Result<PolicySnapshot, MiniChatModelPolicyPluginError> {
            unimplemented!("not needed in outbox tests")
        }

        async fn get_user_limits(
            &self,
            _user_id: Uuid,
            _policy_version: u64,
        ) -> Result<UserLimits, MiniChatModelPolicyPluginError> {
            unimplemented!("not needed in outbox tests")
        }

        async fn check_user_license(
            &self,
            _user_id: Uuid,
        ) -> Result<mini_chat_sdk::UserLicenseStatus, MiniChatModelPolicyPluginError> {
            unimplemented!("not needed in outbox tests")
        }

        async fn publish_usage(&self, _payload: UsageEvent) -> Result<(), PublishError> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            if self.stall {
                std::future::pending::<()>().await;
            }
            let result = {
                let guard = self.result.lock().unwrap();
                match &*guard {
                    Ok(()) => Ok(()),
                    Err(PublishError::Transient(r)) => Err(PublishError::Transient(r.clone())),
                    Err(PublishError::Permanent(r)) => Err(PublishError::Permanent(r.clone())),
                }
            };
            self.notifier.notify_one();
            result
        }
    }

    /// Wraps a mock plugin as a [`PolicyPluginProvider`] for tests.
    struct MockProvider {
        plugin: Arc<dyn MiniChatModelPolicyPluginClientV1>,
    }

    #[async_trait]
    impl PolicyPluginProvider for MockProvider {
        async fn get_plugin(
            &self,
        ) -> Result<Arc<dyn MiniChatModelPolicyPluginClientV1>, crate::domain::error::DomainError>
        {
            Ok(self.plugin.clone())
        }
    }

    fn make_handler(plugin: &Arc<dyn MiniChatModelPolicyPluginClientV1>) -> UsageEventHandler {
        UsageEventHandler {
            plugin_provider: Arc::new(MockProvider {
                plugin: plugin.clone(),
            }),
            metrics: Arc::new(crate::domain::ports::metrics::NoopMetrics),
            max_attempts: USAGE_MAX_ATTEMPTS,
        }
    }

    // ── 7.1: partition_for returns values in [0, num_partitions) ──

    #[test]
    fn partition_for_returns_in_range() {
        for num_partitions in [1u32, 2, 4, 8, 16, 32, 64] {
            for _ in 0..100 {
                let tenant_id = Uuid::new_v4();
                let p = InfraOutboxEnqueuer::compute_partition(tenant_id, num_partitions);
                assert!(
                    p < num_partitions,
                    "partition {p} >= num_partitions {num_partitions} for tenant {tenant_id}"
                );
            }
        }
    }

    #[test]
    fn partition_for_deterministic() {
        let tenant_id = Uuid::new_v4();
        let a = InfraOutboxEnqueuer::compute_partition(tenant_id, 4);
        let b = InfraOutboxEnqueuer::compute_partition(tenant_id, 4);
        assert_eq!(a, b);
    }

    // ── 7.2 / 7.7: UsageEventHandler returns Ok when plugin returns Ok ──

    #[tokio::test]
    async fn handler_success_for_valid_event() {
        let plugin = MockPlugin::ok();
        let handler = make_handler(&(plugin.clone() as Arc<dyn MiniChatModelPolicyPluginClientV1>));
        let event = make_usage_event();
        let payload = serde_json::to_vec(&event).unwrap();
        let msg = make_outbox_message(payload);

        let result = LeasedMessageHandler::handle(&handler, &msg).await;
        assert!(matches!(result, MessageResult::Ok));
        assert_eq!(plugin.calls(), 1);
    }

    // ── 7.3: UsageEventHandler returns Reject for invalid payload ──

    #[tokio::test]
    async fn handler_reject_for_invalid_payload() {
        let plugin = MockPlugin::ok();
        let handler = make_handler(&(plugin.clone() as Arc<dyn MiniChatModelPolicyPluginClientV1>));
        let msg = make_outbox_message(b"not json".to_vec());

        let result = LeasedMessageHandler::handle(&handler, &msg).await;
        match result {
            MessageResult::Reject(reason) => {
                assert!(
                    reason.contains("deserialization failed"),
                    "unexpected reason: {reason}"
                );
            }
            MessageResult::Ok => panic!("expected Reject, got Ok"),
            MessageResult::Retry => panic!("expected Reject, got Retry"),
        }
        // Plugin should not be called for invalid payload.
        assert_eq!(plugin.calls(), 0);
    }

    // ── 7.8: UsageEventHandler returns Retry on PublishError::Transient ──

    #[tokio::test]
    async fn handler_retry_on_transient_error() {
        let plugin = MockPlugin::transient("network timeout");
        let handler = make_handler(&(plugin.clone() as Arc<dyn MiniChatModelPolicyPluginClientV1>));
        let event = make_usage_event();
        let payload = serde_json::to_vec(&event).unwrap();
        let msg = make_outbox_message(payload);

        let result = LeasedMessageHandler::handle(&handler, &msg).await;
        assert!(
            matches!(result, MessageResult::Retry),
            "expected Retry, got {result:?}"
        );
        assert_eq!(plugin.calls(), 1);
    }

    // ── 7.9: UsageEventHandler returns Reject on PublishError::Permanent ──

    #[tokio::test]
    async fn handler_reject_on_permanent_error() {
        let plugin = MockPlugin::permanent("schema mismatch");
        let handler = make_handler(&(plugin.clone() as Arc<dyn MiniChatModelPolicyPluginClientV1>));
        let event = make_usage_event();
        let payload = serde_json::to_vec(&event).unwrap();
        let msg = make_outbox_message(payload);

        let result = LeasedMessageHandler::handle(&handler, &msg).await;
        match result {
            MessageResult::Reject(reason) => {
                assert_eq!(reason, "schema mismatch");
            }
            MessageResult::Ok => panic!("expected Reject, got Ok"),
            MessageResult::Retry => panic!("expected Reject, got Retry"),
        }
        assert_eq!(plugin.calls(), 1);
    }

    // ── UsageEventHandler: retries are bounded ──

    /// A provider whose plugin never resolves.
    struct UnavailableProvider;

    #[async_trait]
    impl PolicyPluginProvider for UnavailableProvider {
        async fn get_plugin(
            &self,
        ) -> Result<Arc<dyn MiniChatModelPolicyPluginClientV1>, crate::domain::error::DomainError>
        {
            Err(crate::domain::error::DomainError::internal(
                "plugin not registered",
            ))
        }
    }

    #[tokio::test]
    async fn usage_handler_dead_letters_on_last_attempt() {
        let metrics = Arc::new(crate::domain::service::test_helpers::TestMetrics::new());
        let payload = serde_json::to_vec(&make_usage_event()).unwrap();
        let mut msg = make_outbox_message(payload);

        let transient = UsageEventHandler {
            plugin_provider: Arc::new(MockProvider {
                plugin: MockPlugin::transient("network blip"),
            }),
            metrics: Arc::clone(&metrics) as _,
            max_attempts: USAGE_MAX_ATTEMPTS,
        };
        let unresolved = UsageEventHandler {
            plugin_provider: Arc::new(UnavailableProvider),
            metrics: Arc::clone(&metrics) as _,
            max_attempts: USAGE_MAX_ATTEMPTS,
        };

        msg.attempts = i16::try_from(USAGE_MAX_ATTEMPTS - 2).unwrap();
        for handler in [&transient, &unresolved] {
            assert!(matches!(
                LeasedMessageHandler::handle(handler, &msg).await,
                MessageResult::Retry
            ));
        }
        assert!(metrics.outbox_dead.lock().unwrap().is_empty());

        msg.attempts += 1;
        for handler in [&transient, &unresolved] {
            match LeasedMessageHandler::handle(handler, &msg).await {
                MessageResult::Reject(reason) => {
                    assert!(reason.contains("max attempts"), "{reason}");
                }
                other => panic!("expected Reject, got {other:?}"),
            }
        }
        assert_eq!(
            *metrics.outbox_dead.lock().unwrap(),
            vec![("usage".to_owned(), "max_attempts".to_owned()); 2]
        );
    }

    /// A provider whose plugin resolution never completes.
    struct StalledProvider;

    #[async_trait]
    impl PolicyPluginProvider for StalledProvider {
        async fn get_plugin(
            &self,
        ) -> Result<Arc<dyn MiniChatModelPolicyPluginClientV1>, crate::domain::error::DomainError>
        {
            std::future::pending().await
        }
    }

    // A stalled plugin must time out inside the handler: if the lease
    // cancelled the handler instead, the event would never be dead-lettered.
    #[tokio::test(start_paused = true)]
    async fn usage_handler_times_out_a_stalled_plugin() {
        let metrics = Arc::new(crate::domain::service::test_helpers::TestMetrics::new());
        let payload = serde_json::to_vec(&make_usage_event()).unwrap();
        let mut msg = make_outbox_message(payload);

        let stalled_publish = UsageEventHandler {
            plugin_provider: Arc::new(MockProvider {
                plugin: MockPlugin::stalled(),
            }),
            metrics: Arc::clone(&metrics) as _,
            max_attempts: USAGE_MAX_ATTEMPTS,
        };
        let stalled_resolution = UsageEventHandler {
            plugin_provider: Arc::new(StalledProvider),
            metrics: Arc::clone(&metrics) as _,
            max_attempts: USAGE_MAX_ATTEMPTS,
        };

        msg.attempts = i16::try_from(USAGE_MAX_ATTEMPTS - 2).unwrap();
        for handler in [&stalled_publish, &stalled_resolution] {
            let started = tokio::time::Instant::now();
            assert!(matches!(
                LeasedMessageHandler::handle(handler, &msg).await,
                MessageResult::Retry
            ));
            assert_eq!(started.elapsed(), USAGE_PLUGIN_TIMEOUT);
        }
        assert!(metrics.outbox_dead.lock().unwrap().is_empty());

        msg.attempts += 1;
        for handler in [&stalled_publish, &stalled_resolution] {
            match LeasedMessageHandler::handle(handler, &msg).await {
                MessageResult::Reject(reason) => {
                    assert!(reason.contains("timed out"), "{reason}");
                    assert!(reason.contains("max attempts"), "{reason}");
                }
                other => panic!("expected Reject, got {other:?}"),
            }
        }
        assert_eq!(
            *metrics.outbox_dead.lock().unwrap(),
            vec![("usage".to_owned(), "max_attempts".to_owned()); 2]
        );
    }

    #[tokio::test]
    async fn usage_handler_counts_immediate_dead_letters() {
        let metrics = Arc::new(crate::domain::service::test_helpers::TestMetrics::new());
        let handler = UsageEventHandler {
            plugin_provider: Arc::new(MockProvider {
                plugin: MockPlugin::permanent("schema mismatch"),
            }),
            metrics: Arc::clone(&metrics) as _,
            max_attempts: USAGE_MAX_ATTEMPTS,
        };

        let invalid = make_outbox_message(b"not json".to_vec());
        let valid = make_outbox_message(serde_json::to_vec(&make_usage_event()).unwrap());
        for msg in [&invalid, &valid] {
            assert!(matches!(
                LeasedMessageHandler::handle(&handler, msg).await,
                MessageResult::Reject(_)
            ));
        }
        assert_eq!(
            *metrics.outbox_dead.lock().unwrap(),
            vec![
                ("usage".to_owned(), "invalid_payload".to_owned()),
                ("usage".to_owned(), "permanent".to_owned()),
            ]
        );
    }

    // ── AuditEventHandler unit tests ──

    /// Mock audit plugin that records `emit_*` calls and always returns `Ok(())`.
    enum AuditBehavior {
        Ok,
        Transient(String),
        Permanent(String),
        /// Never answers.
        Stalled,
    }

    struct MockAuditPlugin {
        call_count: AtomicU32,
        notifier: tokio::sync::Notify,
        behavior: AuditBehavior,
    }

    impl MockAuditPlugin {
        fn ok() -> Arc<Self> {
            Arc::new(Self {
                call_count: AtomicU32::new(0),
                notifier: tokio::sync::Notify::new(),
                behavior: AuditBehavior::Ok,
            })
        }

        fn transient(msg: &str) -> Arc<Self> {
            Arc::new(Self {
                call_count: AtomicU32::new(0),
                notifier: tokio::sync::Notify::new(),
                behavior: AuditBehavior::Transient(msg.to_owned()),
            })
        }

        fn permanent(msg: &str) -> Arc<Self> {
            Arc::new(Self {
                call_count: AtomicU32::new(0),
                notifier: tokio::sync::Notify::new(),
                behavior: AuditBehavior::Permanent(msg.to_owned()),
            })
        }

        fn stalled() -> Arc<Self> {
            Arc::new(Self {
                call_count: AtomicU32::new(0),
                notifier: tokio::sync::Notify::new(),
                behavior: AuditBehavior::Stalled,
            })
        }

        fn calls(&self) -> u32 {
            self.call_count.load(Ordering::SeqCst)
        }

        fn record(&self) {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            self.notifier.notify_one();
        }

        async fn emit_result(&self) -> Result<(), MiniChatAuditPluginError> {
            match &self.behavior {
                AuditBehavior::Stalled => std::future::pending().await,
                AuditBehavior::Ok => Ok(()),
                AuditBehavior::Transient(msg) => {
                    Err(MiniChatAuditPluginError::Transient(msg.clone()))
                }
                AuditBehavior::Permanent(msg) => {
                    Err(MiniChatAuditPluginError::Permanent(msg.clone()))
                }
            }
        }
    }

    #[async_trait]
    impl MiniChatAuditPluginClientV1 for MockAuditPlugin {
        async fn emit_turn_audit(&self, _: TurnAuditEvent) -> Result<(), MiniChatAuditPluginError> {
            self.record();
            self.emit_result().await
        }
        async fn emit_turn_retry_audit(
            &self,
            _: TurnRetryAuditEvent,
        ) -> Result<(), MiniChatAuditPluginError> {
            self.record();
            self.emit_result().await
        }
        async fn emit_turn_edit_audit(
            &self,
            _: TurnEditAuditEvent,
        ) -> Result<(), MiniChatAuditPluginError> {
            self.record();
            self.emit_result().await
        }
        async fn emit_turn_delete_audit(
            &self,
            _: TurnDeleteAuditEvent,
        ) -> Result<(), MiniChatAuditPluginError> {
            self.record();
            self.emit_result().await
        }
    }

    fn make_audit_envelope_payload() -> Vec<u8> {
        use mini_chat_sdk::{RequesterType, TurnAuditEventType};
        let event = AuditEnvelope::Turn(TurnAuditEvent {
            event_type: TurnAuditEventType::TurnCompleted,
            timestamp: OffsetDateTime::now_utc(),
            tenant_id: Uuid::new_v4(),
            requester_type: RequesterType::User,
            trace_id: None,
            user_id: Uuid::new_v4(),
            chat_id: Uuid::new_v4(),
            turn_id: Uuid::new_v4(),
            request_id: Uuid::new_v4(),
            selected_model: "gpt-4o".to_owned(),
            effective_model: "gpt-4o".to_owned(),
            policy_version_applied: None,
            usage: mini_chat_sdk::AuditUsageTokens {
                input_tokens: 10,
                output_tokens: 20,
                model: None,
                cache_read_input_tokens: None,
                cache_write_input_tokens: None,
                reasoning_tokens: None,
            },
            latency_ms: mini_chat_sdk::LatencyMs::default(),
            policy_decisions: mini_chat_sdk::PolicyDecisions {
                license: None,
                quota: mini_chat_sdk::QuotaDecision {
                    decision: "allowed".to_owned(),
                    quota_scope: None,
                    downgrade_from: None,
                    downgrade_reason: None,
                },
            },
            error_code: None,
            prompt: None,
            response: None,
            attachments: vec![],
            tool_calls: None,
        });
        serde_json::to_vec(&event).unwrap()
    }

    // ── AuditEventHandler: invalid payload → Reject ──

    #[tokio::test]
    async fn audit_handler_reject_for_invalid_payload() {
        let plugin = MockAuditPlugin::ok();
        let metrics = Arc::new(crate::domain::service::test_helpers::TestMetrics::new());
        let handler = AuditEventHandler {
            audit_gateway: AuditGateway::from_plugin(Arc::clone(&plugin) as _),
            metrics: Arc::clone(&metrics) as _,
        };
        let msg = make_outbox_message(b"not json".to_vec());
        let result = LeasedMessageHandler::handle(&handler, &msg).await;
        assert!(
            matches!(result, MessageResult::Reject(_)),
            "expected Reject for corrupt payload"
        );
        assert_eq!(plugin.calls(), 0);
        assert_eq!(
            *metrics.audit_emit_results.lock().unwrap(),
            [metric_labels::result::REJECT]
        );
    }

    // A corrupt payload is rejected before the plugin is resolved: a missing
    // client must not turn it into an endless retry.
    #[tokio::test]
    async fn audit_handler_rejects_invalid_payload_when_plugin_unresolvable() {
        let handler = AuditEventHandler {
            audit_gateway: AuditGateway::with_lookup(
                Arc::new(toolkit::client_hub::ClientHub::new()),
                || Some("test.audit.plugin.v1~test._.missing.v1".to_owned()),
            ),
            metrics: Arc::new(crate::domain::ports::metrics::NoopMetrics),
        };
        let msg = make_outbox_message(b"not json".to_vec());
        let result = LeasedMessageHandler::handle(&handler, &msg).await;
        assert!(
            matches!(result, MessageResult::Reject(_)),
            "expected Reject for corrupt payload, got {result:?}"
        );
    }

    // ── AuditEventHandler: no plugin configured → Ok ──

    #[tokio::test]
    async fn audit_handler_success_when_no_plugin_configured() {
        let metrics = Arc::new(crate::domain::service::test_helpers::TestMetrics::new());
        let handler = AuditEventHandler {
            audit_gateway: AuditGateway::noop(),
            metrics: Arc::clone(&metrics) as _,
        };
        let payload = make_audit_envelope_payload();
        let msg = make_outbox_message(payload);
        let result = LeasedMessageHandler::handle(&handler, &msg).await;
        assert!(
            matches!(result, MessageResult::Ok),
            "expected Ok when no plugin configured"
        );
        // The drop is counted (result = dropped), not silent.
        assert_eq!(
            *metrics.audit_emit_results.lock().unwrap(),
            [metric_labels::result::DROPPED]
        );
    }

    // ── AuditEventHandler: instance resolved, client missing → Retry ──

    #[tokio::test]
    async fn audit_handler_retry_when_plugin_client_missing() {
        let metrics = Arc::new(crate::domain::service::test_helpers::TestMetrics::new());
        let handler = AuditEventHandler {
            audit_gateway: AuditGateway::with_lookup(
                Arc::new(toolkit::client_hub::ClientHub::new()),
                || Some("test.audit.plugin.v1~test._.missing.v1".to_owned()),
            ),
            metrics: Arc::clone(&metrics) as _,
        };
        let msg = make_outbox_message(make_audit_envelope_payload());
        let result = LeasedMessageHandler::handle(&handler, &msg).await;
        assert!(
            matches!(result, MessageResult::Retry),
            "expected Retry when the plugin client is not in ClientHub"
        );
        assert_eq!(
            *metrics.audit_emit_results.lock().unwrap(),
            [metric_labels::result::RETRY]
        );
    }

    // ── AuditEventHandler: retries are bounded ──

    // A plugin that never becomes available must not block the partition:
    // the last attempt dead-letters instead of retrying.
    #[tokio::test]
    async fn audit_handler_dead_letters_on_last_attempt() {
        let metrics = Arc::new(crate::domain::service::test_helpers::TestMetrics::new());
        let handler = AuditEventHandler {
            audit_gateway: AuditGateway::with_lookup(
                Arc::new(toolkit::client_hub::ClientHub::new()),
                || Some("test.audit.plugin.v1~test._.missing.v1".to_owned()),
            ),
            metrics: Arc::clone(&metrics) as _,
        };
        let mut msg = make_outbox_message(make_audit_envelope_payload());
        msg.attempts = i16::try_from(AUDIT_MAX_ATTEMPTS - 2).unwrap();
        assert!(matches!(
            LeasedMessageHandler::handle(&handler, &msg).await,
            MessageResult::Retry
        ));
        msg.attempts += 1;
        assert!(matches!(
            LeasedMessageHandler::handle(&handler, &msg).await,
            MessageResult::Reject(_)
        ));

        let plugin = MockAuditPlugin::transient("network blip");
        let handler = AuditEventHandler {
            audit_gateway: AuditGateway::from_plugin(plugin.clone()),
            metrics: Arc::clone(&metrics) as _,
        };
        assert!(matches!(
            LeasedMessageHandler::handle(&handler, &msg).await,
            MessageResult::Reject(_)
        ));
        assert_eq!(
            *metrics.audit_emit_results.lock().unwrap(),
            [
                metric_labels::result::RETRY,
                metric_labels::result::REJECT,
                metric_labels::result::REJECT
            ]
        );
    }

    // Cold discovery that takes nearly its whole budget, then a plugin that
    // never answers: both share one handler budget, so the last attempt is
    // dead-lettered by the handler itself, before the lease would cancel it
    // and redeliver the event past its final attempt.
    #[tokio::test(start_paused = true)]
    async fn audit_handler_resolution_and_emit_share_one_budget() {
        use toolkit::client_hub::{ClientHub, ClientScope};
        use toolkit::gts::PluginV1;
        use types_registry_sdk::testing_platform::{Call, Fault, MockTypesRegistry};

        let hub = Arc::new(ClientHub::new());
        let registry = Arc::new(MockTypesRegistry::new());
        let (id, document) =
            PluginV1::<mini_chat_sdk::MiniChatAuditPluginSpecV1>::build_registration(
                "acme.test._.audit.v1",
                "acme",
                10,
            )
            .unwrap();
        registry.seed(id.as_ref(), document);
        registry.install(&hub);
        registry.inject(Fault::on(Call::List).delay(
            crate::infra::plugin_discovery::DISCOVERY_BUDGET.saturating_sub(Duration::from_secs(1)),
        ));
        let plugin = MockAuditPlugin::stalled();
        hub.register_scoped::<dyn MiniChatAuditPluginClientV1>(
            ClientScope::gts_id(id.as_ref()),
            Arc::clone(&plugin) as _,
        );
        let metrics = Arc::new(crate::domain::service::test_helpers::TestMetrics::new());
        let handler = AuditEventHandler {
            audit_gateway: Arc::new(AuditGateway::new(hub, "acme".to_owned())),
            metrics: Arc::clone(&metrics) as _,
        };
        let mut msg = make_outbox_message(make_audit_envelope_payload());
        msg.attempts = i16::try_from(AUDIT_MAX_ATTEMPTS - 1).unwrap();

        let started = tokio::time::Instant::now();
        let outcome = LeasedMessageHandler::handle(&handler, &msg).await;

        assert!(matches!(outcome, MessageResult::Reject(_)), "{outcome:?}");
        assert_eq!(plugin.calls(), 1, "the emit was reached");
        assert!(
            started.elapsed() <= AUDIT_PLUGIN_TIMEOUT,
            "{:?} spent of one {AUDIT_PLUGIN_TIMEOUT:?} budget",
            started.elapsed()
        );
        assert_eq!(
            *metrics.audit_emit_results.lock().unwrap(),
            [metric_labels::result::REJECT]
        );
    }

    // Discovery that outlasts the handler's deadline: the handler, not the
    // gateway's own discovery budget, gives up, retries and dead-letters on
    // the last attempt without reaching the emit.
    #[tokio::test(start_paused = true)]
    async fn audit_handler_resolution_past_its_deadline_retries() {
        use toolkit::client_hub::{ClientHub, ClientScope};
        use toolkit::gts::PluginV1;
        use types_registry_sdk::testing_platform::{Call, Fault, MockTypesRegistry};

        let hub = Arc::new(ClientHub::new());
        let registry = Arc::new(MockTypesRegistry::new());
        let (id, document) =
            PluginV1::<mini_chat_sdk::MiniChatAuditPluginSpecV1>::build_registration(
                "acme.test._.audit.v1",
                "acme",
                10,
            )
            .unwrap();
        registry.seed(id.as_ref(), document);
        registry.install(&hub);
        registry.inject(Fault::on(Call::List).delay(Duration::from_mins(1)));
        let plugin = MockAuditPlugin::stalled();
        hub.register_scoped::<dyn MiniChatAuditPluginClientV1>(
            ClientScope::gts_id(id.as_ref()),
            Arc::clone(&plugin) as _,
        );
        let metrics = Arc::new(crate::domain::service::test_helpers::TestMetrics::new());
        let handler = AuditEventHandler {
            audit_gateway: Arc::new(AuditGateway::new(hub, "acme".to_owned())),
            metrics: Arc::clone(&metrics) as _,
        };
        // Well inside the gateway's own discovery budget.
        let budget = Duration::from_secs(1);
        let mut msg = make_outbox_message(make_audit_envelope_payload());
        msg.attempts = i16::try_from(AUDIT_MAX_ATTEMPTS - 2).unwrap();

        let started = tokio::time::Instant::now();
        let first = handler.handle_until(&msg, started + budget).await;
        assert!(matches!(first, MessageResult::Retry), "{first:?}");
        assert_eq!(started.elapsed(), budget);

        msg.attempts += 1;
        let last = handler
            .handle_until(&msg, tokio::time::Instant::now() + budget)
            .await;
        let MessageResult::Reject(reason) = last else {
            panic!("expected a dead letter, got {last:?}");
        };
        assert!(reason.contains("resolution timed out"), "{reason}");
        assert_eq!(plugin.calls(), 0, "the emit was never reached");
    }

    // ── AuditEventHandler: plugin registered after a no-plugin delivery ──

    #[tokio::test]
    async fn audit_handler_uses_plugin_registered_later() {
        use std::sync::atomic::AtomicBool;

        const ID: &str = "test.audit.plugin.v1~test._.late.v1";
        let hub = Arc::new(toolkit::client_hub::ClientHub::new());
        let registered = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&registered);
        let handler = AuditEventHandler {
            audit_gateway: AuditGateway::with_lookup(Arc::clone(&hub), move || {
                flag.load(Ordering::SeqCst).then(|| ID.to_owned())
            }),
            metrics: Arc::new(crate::domain::ports::metrics::NoopMetrics),
        };

        let msg = make_outbox_message(make_audit_envelope_payload());
        assert!(matches!(
            LeasedMessageHandler::handle(&handler, &msg).await,
            MessageResult::Ok
        ));

        let plugin = MockAuditPlugin::ok();
        hub.register_scoped::<dyn MiniChatAuditPluginClientV1>(
            toolkit::client_hub::ClientScope::gts_id(ID),
            plugin.clone() as Arc<dyn MiniChatAuditPluginClientV1>,
        );
        registered.store(true, Ordering::SeqCst);

        assert!(matches!(
            LeasedMessageHandler::handle(&handler, &msg).await,
            MessageResult::Ok
        ));
        assert_eq!(plugin.calls(), 1, "the late plugin must receive the event");
    }

    // ── AuditEventHandler: transient plugin error → Retry ──

    #[tokio::test]
    async fn audit_handler_retry_on_transient_plugin_error() {
        let plugin = MockAuditPlugin::transient("network blip");
        let audit_gateway = AuditGateway::from_plugin(plugin.clone());
        let handler = AuditEventHandler {
            audit_gateway,
            metrics: Arc::new(crate::domain::ports::metrics::NoopMetrics),
        };
        let msg = make_outbox_message(make_audit_envelope_payload());
        let result = LeasedMessageHandler::handle(&handler, &msg).await;
        assert!(
            matches!(result, MessageResult::Retry),
            "expected Retry for transient plugin error"
        );
        assert_eq!(plugin.calls(), 1);
    }

    // ── AuditEventHandler: permanent plugin error → Reject ──

    #[tokio::test]
    async fn audit_handler_reject_on_permanent_plugin_error() {
        let plugin = MockAuditPlugin::permanent("schema mismatch");
        let audit_gateway = AuditGateway::from_plugin(plugin.clone());
        let handler = AuditEventHandler {
            audit_gateway,
            metrics: Arc::new(crate::domain::ports::metrics::NoopMetrics),
        };
        let msg = make_outbox_message(make_audit_envelope_payload());
        let result = LeasedMessageHandler::handle(&handler, &msg).await;
        assert!(
            matches!(result, MessageResult::Reject(_)),
            "expected Reject for permanent plugin error"
        );
        assert_eq!(plugin.calls(), 1);
    }

    // ── 7.11: Integration test - AuditEventHandler full pipeline ──

    #[tokio::test]
    async fn audit_pipeline_enqueue_and_deliver() {
        use std::time::Duration;
        use toolkit::client_hub::{ClientHub, ClientScope};
        use toolkit::plugins::GtsPluginSelector;
        use toolkit_db::outbox::{Outbox, Partitions};
        use toolkit_db::{ConnectOpts, connect_db, migration_runner::run_migrations_for_testing};

        let plugin = MockAuditPlugin::ok();

        let db = connect_db(
            "sqlite:file:audit_outbox_integration?mode=memory&cache=shared",
            ConnectOpts {
                max_conns: Some(1),
                ..Default::default()
            },
        )
        .await
        .expect("connect");

        run_migrations_for_testing(&db, toolkit_db::outbox::outbox_migrations())
            .await
            .expect("outbox migrations");

        // Build an AuditGateway backed by the mock plugin.
        // Pre-warm the selector with the instance ID and register the mock
        // directly in the ClientHub to bypass GTS types-registry resolution.
        let instance_id = "test.audit.plugin.v1~test._.recording.v1";
        let hub = Arc::new(ClientHub::new());
        hub.register_scoped::<dyn MiniChatAuditPluginClientV1>(
            ClientScope::gts_id(instance_id),
            plugin.clone() as Arc<dyn MiniChatAuditPluginClientV1>,
        );
        let selector = GtsPluginSelector::new();
        selector
            .get_or_init(|| async { Ok::<_, anyhow::Error>(instance_id.to_owned()) })
            .await
            .expect("pre-warm selector");
        let audit_gateway = crate::infra::audit_gateway::AuditGateway::new_preconfigured(
            hub,
            String::new(),
            selector,
        );

        let handle = Outbox::builder(db.clone())
            .queue("test.audit", Partitions::of(1))
            .leased(AuditEventHandler {
                audit_gateway: Arc::clone(&audit_gateway),
                metrics: Arc::new(crate::domain::ports::metrics::NoopMetrics),
            })
            .start()
            .await
            .expect("outbox start");

        let enqueuer = InfraOutboxEnqueuer::new(
            "test.usage".to_owned(),
            "test.cleanup".to_owned(),
            "test.chat_cleanup".to_owned(),
            "test.thread_summary".to_owned(),
            "test.audit".to_owned(),
            1u32,
        );
        enqueuer.set_outbox(Arc::clone(handle.outbox()));

        let payload = make_audit_envelope_payload();
        let envelope: AuditEnvelope = serde_json::from_slice(&payload).unwrap();
        let conn = db.conn().expect("conn");
        let wake = enqueuer
            .enqueue_audit_event(&conn, envelope)
            .await
            .expect("enqueue");
        wake.fire();

        tokio::time::timeout(Duration::from_secs(5), plugin.notifier.notified())
            .await
            .expect("audit plugin should have been called within 5s");

        assert_eq!(
            plugin.calls(),
            1,
            "emit_turn_audit should have been called once"
        );

        handle.stop().await;
    }

    // ── 7.5 / 7.10: Integration test - full pipeline with mock plugin ──

    #[tokio::test]
    async fn full_pipeline_enqueue_and_deliver() {
        use std::time::Duration;
        use toolkit_db::outbox::{Outbox, Partitions};
        use toolkit_db::{ConnectOpts, connect_db, migration_runner::run_migrations_for_testing};

        // Mock plugin that tracks calls.
        let plugin = MockPlugin::ok();

        // Set up in-memory DB with outbox migrations.
        let db = connect_db(
            "sqlite:file:outbox_integration?mode=memory&cache=shared",
            ConnectOpts {
                max_conns: Some(1),
                ..Default::default()
            },
        )
        .await
        .expect("connect");

        run_migrations_for_testing(&db, toolkit_db::outbox::outbox_migrations())
            .await
            .expect("outbox migrations");

        // Start outbox pipeline with the real UsageEventHandler + mock plugin.
        let handle = Outbox::builder(db.clone())
            .queue("test.usage", Partitions::of(1))
            .leased(UsageEventHandler {
                plugin_provider: Arc::new(MockProvider {
                    plugin: plugin.clone(),
                }),
                metrics: Arc::new(crate::domain::ports::metrics::NoopMetrics),
                max_attempts: USAGE_MAX_ATTEMPTS,
            })
            .start()
            .await
            .expect("outbox start");

        // Enqueue a usage event using InfraOutboxEnqueuer.
        let enqueuer = InfraOutboxEnqueuer::new(
            "test.usage".to_owned(),
            "test.cleanup".to_owned(),
            "test.chat_cleanup".to_owned(),
            "test.thread_summary".to_owned(),
            "test.audit".to_owned(),
            1u32,
        );
        enqueuer.set_outbox(Arc::clone(handle.outbox()));
        let event = make_usage_event();
        let conn = db.conn().expect("conn");
        let wake = enqueuer
            .enqueue_usage_event(&conn, event)
            .await
            .expect("enqueue");
        wake.fire();

        // Wait for the handler to process (notification-based, no fixed sleep).
        tokio::time::timeout(Duration::from_secs(5), plugin.notifier.notified())
            .await
            .expect("plugin should have been called within 5s");

        assert_eq!(
            plugin.calls(),
            1,
            "publish_usage should have been called once"
        );

        handle.stop().await;
    }

    /// Fails transiently for one request and accepts every other one.
    struct PoisonPlugin {
        poisoned: Uuid,
        delivered: std::sync::Mutex<Vec<Uuid>>,
    }

    #[async_trait]
    impl MiniChatModelPolicyPluginClientV1 for PoisonPlugin {
        async fn get_current_policy_version(
            &self,
            _user_id: Uuid,
        ) -> Result<PolicyVersionInfo, MiniChatModelPolicyPluginError> {
            unimplemented!("not needed in outbox tests")
        }

        async fn get_policy_snapshot(
            &self,
            _user_id: Uuid,
            _policy_version: u64,
        ) -> Result<PolicySnapshot, MiniChatModelPolicyPluginError> {
            unimplemented!("not needed in outbox tests")
        }

        async fn get_user_limits(
            &self,
            _user_id: Uuid,
            _policy_version: u64,
        ) -> Result<UserLimits, MiniChatModelPolicyPluginError> {
            unimplemented!("not needed in outbox tests")
        }

        async fn check_user_license(
            &self,
            _user_id: Uuid,
        ) -> Result<mini_chat_sdk::UserLicenseStatus, MiniChatModelPolicyPluginError> {
            unimplemented!("not needed in outbox tests")
        }

        async fn publish_usage(&self, payload: UsageEvent) -> Result<(), PublishError> {
            if payload.request_id == self.poisoned {
                return Err(PublishError::Transient("always failing".to_owned()));
            }
            self.delivered.lock().unwrap().push(payload.request_id);
            Ok(())
        }
    }

    // A usage event that keeps failing is dead-lettered after the attempt
    // limit, and the next event in its partition is delivered.
    #[tokio::test]
    async fn poisoned_usage_event_does_not_block_its_partition() {
        use std::time::Duration;
        use toolkit_db::outbox::{
            DeadLetterFilter, DeadLetterScope, Outbox, Partitions, WorkerTuning,
        };
        use toolkit_db::{ConnectOpts, connect_db, migration_runner::run_migrations_for_testing};

        let poisoned = make_usage_event();
        let next = make_usage_event();
        let plugin = Arc::new(PoisonPlugin {
            poisoned: poisoned.request_id,
            delivered: std::sync::Mutex::new(Vec::new()),
        });
        let metrics = Arc::new(crate::domain::service::test_helpers::TestMetrics::new());

        let db = connect_db(
            "sqlite:file:outbox_usage_poison?mode=memory&cache=shared",
            ConnectOpts {
                max_conns: Some(1),
                ..Default::default()
            },
        )
        .await
        .expect("connect");
        run_migrations_for_testing(&db, toolkit_db::outbox::outbox_migrations())
            .await
            .expect("outbox migrations");

        let handle = Outbox::builder(db.clone())
            .processor_tuning(
                WorkerTuning::processor_low_latency()
                    .retry_base(Duration::from_millis(10))
                    .retry_max(Duration::from_millis(20)),
            )
            .queue("test.usage", Partitions::of(1))
            .leased(UsageEventHandler {
                plugin_provider: Arc::new(MockProvider {
                    plugin: plugin.clone(),
                }),
                metrics: Arc::clone(&metrics) as _,
                max_attempts: 3,
            })
            .start()
            .await
            .expect("outbox start");

        let enqueuer = InfraOutboxEnqueuer::new(
            "test.usage".to_owned(),
            "test.cleanup".to_owned(),
            "test.chat_cleanup".to_owned(),
            "test.thread_summary".to_owned(),
            "test.audit".to_owned(),
            1u32,
        );
        enqueuer.set_outbox(Arc::clone(handle.outbox()));
        let conn = db.conn().expect("conn");
        for event in [poisoned.clone(), next.clone()] {
            enqueuer
                .enqueue_usage_event(&conn, event)
                .await
                .expect("enqueue")
                .fire();
        }

        // `next` can be delivered in the same batch as the rejection, before
        // the ack that writes the dead letter commits; wait for both.
        let dead_letters =
            DeadLetterFilter::from_scope(DeadLetterScope::default().queue("test.usage"));
        let dead = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if plugin.delivered.lock().unwrap().contains(&next.request_id) {
                    let dead = handle
                        .outbox()
                        .dead_letter_list(&conn, &dead_letters)
                        .await
                        .expect("dead letters");
                    if !dead.is_empty() {
                        return dead;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the poisoned event should be dead-lettered and the next one delivered");
        assert_eq!(dead.len(), 1);
        let dead_event: UsageEvent = serde_json::from_slice(&dead[0].payload).unwrap();
        assert_eq!(dead_event.request_id, poisoned.request_id);
        assert_eq!(
            *metrics.outbox_dead.lock().unwrap(),
            vec![("usage".to_owned(), "max_attempts".to_owned())]
        );
        assert_eq!(*plugin.delivered.lock().unwrap(), vec![next.request_id]);

        handle.stop().await;
    }
}
