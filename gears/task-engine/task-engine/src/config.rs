//! Configuration of the Task Engine (DESIGN §4.1), phase 1 settings.
//!
//! Every setting has a default, so an empty configuration starts the gear.
//! [`TaskEngineConfig::validate`] is called once at start; a value that the
//! engine cannot work with stops the start with a message that names the
//! setting.

use crate::domain::publication::Suppression;
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use task_engine_sdk::wait::MAX_CONDITIONS_PER_GROUP;

/// Number of fixed background slots; a task and a worker session get one at
/// creation and keep it. Background shards own ranges of these slots.
pub const BG_SLOTS: u16 = 1024;

/// A configuration value the engine cannot start with.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("task-engine configuration: `{setting}` {problem}")]
pub struct ConfigError {
    /// Dotted name of the setting, as written in the configuration file.
    pub setting: &'static str,
    /// What is wrong with it.
    pub problem: String,
}

fn check(
    ok: bool,
    setting: &'static str,
    problem: impl FnOnce() -> String,
) -> Result<(), ConfigError> {
    if ok {
        Ok(())
    } else {
        Err(ConfigError {
            setting,
            problem: problem(),
        })
    }
}

/// Length of the column that keeps the name of a task (`te_tasks.name`).
pub const NAME_COLUMN_CHARS: u32 = 1_024;

/// Configuration of the `task-engine` gear.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, toolkit_macros::ExpandVars)]
#[serde(default, deny_unknown_fields)]
pub struct TaskEngineConfig {
    /// Workers that process due timers.
    pub timer_workers: u16,
    /// Default interval between writes of buffered progress, in seconds.
    pub progress_flush_interval_secs: u32,
    /// Lowest interval any type or queue may ask for, in seconds.
    pub progress_min_flush_interval_secs: u32,

    /// Background shards (timers, session scan, deadline scan), `1..=1024`.
    pub bg_shards: u16,
    /// Interval of the session scan and the deadline scans, in milliseconds.
    pub lease_scan_interval_ms: u32,
    /// Most expired sessions or due tasks one shard handles in one scan.
    pub lease_scan_limit: u32,
    /// Longest time one statement or transaction of the background
    /// rounds (a scan, a timer, the end of a lease) may take, in
    /// milliseconds. After it the step is cut off and the round goes on
    /// with the next one, so that one statement that waits for a lock
    /// does not stop the timers and scans of every shard of the instance.
    pub background_step_timeout_ms: u32,
    /// Most tasks of one expired session that one scan gives back; the
    /// rest waits for the next scan.
    pub session_requeue_batch: u32,
    /// Lease of a task that sets no heartbeat timeout, in seconds.
    pub default_lease_duration_secs: u32,
    /// Execution timeout when no level sets one, in seconds.
    pub default_execution_timeout_secs: u32,
    /// Assignment timeout when no level sets one, in seconds.
    pub default_assignment_timeout_secs: u32,

    /// Page size of each keyset read of a claim.
    pub claim_scan_limit: u32,
    /// Most index rows one claim reads.
    pub claim_scan_rows_max: u32,
    /// Most distinct queues in one claim request.
    pub claim_max_queues: u32,
    /// Most "next tenant" probes one claim makes.
    pub claim_candidate_budget: u32,
    /// Most tasks one claim returns.
    pub claim_max_batch: u32,
    /// Most leases one heartbeat may list; a longer one is refused and
    /// renews nothing. A worker that holds more sends the rest in another
    /// heartbeat. At least 500, the number an SDK worker sends at once.
    pub heartbeat_batch_max: u32,
    /// Longest long-poll a claim may ask for, in seconds. At most 60: the
    /// route of a claim and the REST client of the SDK allow for that
    /// wait and no longer one.
    pub claim_max_wait_secs: u32,
    /// Interval of the per-node queue probe that wakes long-polls, in
    /// milliseconds.
    pub claim_poll_interval_ms: u32,
    /// How long a worker should wait after a claim that was answered
    /// empty without waiting, in seconds. `0` gives no such advice. At
    /// most 250: the advice is up to a fifth more, and an SDK worker stays
    /// away for 300 seconds at most.
    pub claim_idle_retry_after_secs: u32,
    /// Most claims one node lets wait for work at one time. A claim above
    /// it is answered at once. The default lets every client of the p1
    /// profile (10,000) wait on one node.
    pub claim_parked_max: u32,
    /// Most claims of one subject one node lets wait for work at one
    /// time, so that one subject cannot take every place from the others.
    /// A claim above it is answered at once. `0` sets no cap.
    pub claim_parked_max_per_subject: u32,
    /// Most entries of the ready index of one node.
    pub ready_index_max_entries: u32,
    /// Most shards of one concurrency or backlog counter.
    pub counter_shards: u16,
    /// Interval of the counter reconciliation, in seconds: every interval
    /// one batch (`retention.cleanup_batch_size`) of the counters of each
    /// kind is compared with the task rows it counts. Zero turns the
    /// reconciliation off.
    pub slot_reconcile_interval_secs: u32,

    /// Limit of one task's payloads (uncompressed JSON of input, context and
    /// output together) and of one entry, in bytes.
    pub max_payload_size_bytes: u32,
    /// Limit of one HTTP request body, in bytes.
    pub max_request_body_bytes: u32,
    /// Body size from which a warning is logged, in bytes.
    pub request_body_warn_bytes: u32,
    /// Payloads larger than this are stored compressed, in bytes.
    pub compression_threshold_bytes: u32,

    /// Largest page of a task's events.
    pub events_page_max: u32,
    /// Largest page of a task's entries.
    pub entries_page_max: u32,
    /// Creation-time window added to a search that names none, in days.
    pub search_default_window_days: u32,
    /// Widest creation-time window a search may ask for, in days; `0` for
    /// no limit.
    pub search_max_window_days: u32,
    /// Counting is exact up to this number.
    pub search_max_count: u32,
    /// Largest search page.
    pub search_max_top: u32,
    /// Largest search page at the `full` detail level.
    pub search_max_top_full: u32,

    /// How long a caller's idempotency key is held after creation, in days.
    pub idempotency_key_window_days: u32,
    /// Time after which a graceful cancel becomes forced, in seconds.
    pub cancel_grace_period_secs: u32,
    /// Longest task name, in characters.
    pub name_max_chars: u32,
    /// Longest notes text, in characters.
    pub notes_max_chars: u32,

    /// Queue holds.
    pub queue_holds: QueueHoldsConfig,
    /// Ready signals between the nodes (DESIGN §3.2 Signal System).
    pub cross_node_signals: CrossNodeSignalsConfig,
    /// Requests one node works on at once (DESIGN §3.9).
    pub admission: AdmissionConfig,
    /// Wait groups.
    pub waits: WaitsConfig,
    /// Retention of finished tasks and the history ring.
    pub retention: RetentionConfig,
    /// Queue depth limits.
    pub queue_depth: QueueDepthConfig,
    /// Publishing of task events.
    #[expand_vars]
    pub event_producer: EventProducerConfig,
    /// Creator checks.
    pub creator_authority: CreatorAuthorityConfig,
    /// Limits on what a task type or a queue may declare.
    pub trust_limits: TrustLimitsConfig,
    /// Settings of task types set by the operator, by type pattern. They
    /// win over the traits of the type (PRD §5.12 *Config overrides per
    /// task type*).
    pub task_types: Vec<TaskTypeOverride>,
}

impl Default for TaskEngineConfig {
    fn default() -> Self {
        Self {
            timer_workers: 4,
            progress_flush_interval_secs: 5,
            progress_min_flush_interval_secs: 1,
            bg_shards: 16,
            lease_scan_interval_ms: 1_000,
            lease_scan_limit: 1_000,
            background_step_timeout_ms: 30_000,
            session_requeue_batch: 500,
            default_lease_duration_secs: 30,
            default_execution_timeout_secs: 3_600,
            default_assignment_timeout_secs: 300,
            claim_scan_limit: 32,
            claim_scan_rows_max: 1_024,
            claim_max_queues: 16,
            claim_candidate_budget: 256,
            claim_max_batch: 32,
            heartbeat_batch_max: 500,
            claim_max_wait_secs: 50,
            claim_poll_interval_ms: 1_000,
            claim_idle_retry_after_secs: 5,
            claim_parked_max: 10_000,
            claim_parked_max_per_subject: 5_000,
            ready_index_max_entries: 100_000,
            counter_shards: 8,
            slot_reconcile_interval_secs: 300,
            max_payload_size_bytes: 65_536,
            max_request_body_bytes: 1_048_576,
            request_body_warn_bytes: 262_144,
            compression_threshold_bytes: 1_024,
            events_page_max: 200,
            entries_page_max: 200,
            search_default_window_days: 7,
            search_max_window_days: 90,
            search_max_count: 10_000,
            search_max_top: 100,
            search_max_top_full: 20,
            idempotency_key_window_days: 7,
            cancel_grace_period_secs: 60,
            name_max_chars: 256,
            notes_max_chars: 4_096,
            queue_holds: QueueHoldsConfig::default(),
            cross_node_signals: CrossNodeSignalsConfig::default(),
            admission: AdmissionConfig::default(),
            waits: WaitsConfig::default(),
            retention: RetentionConfig::default(),
            queue_depth: QueueDepthConfig::default(),
            event_producer: EventProducerConfig::default(),
            creator_authority: CreatorAuthorityConfig::default(),
            trust_limits: TrustLimitsConfig::default(),
            task_types: Vec::new(),
        }
    }
}

/// Admission permits of one node (DESIGN §3.9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AdmissionConfig {
    /// Requests in work at once, all classes together.
    pub max_inflight_requests: u32,
    /// Permits on top of those, for the execution path only: heartbeat,
    /// complete, fail, release, cancel and the other calls of a lease holder.
    pub execution_reserved_permits: u32,
    /// How long a request waits for a permit before it is refused, in
    /// milliseconds.
    pub acquire_timeout_ms: u32,
    /// The retry hint sent with a refusal, in seconds.
    pub retry_after_secs: u32,
    /// Requests of one subject in work at once, so that one subject
    /// cannot take every permit from the others. `0` sets no cap.
    pub max_inflight_per_subject: u32,
}

impl Default for AdmissionConfig {
    fn default() -> Self {
        Self {
            max_inflight_requests: 512,
            execution_reserved_permits: 64,
            acquire_timeout_ms: 100,
            retry_after_secs: 1,
            max_inflight_per_subject: 256,
        }
    }
}

/// Ready signals between the nodes, through the cache of the cluster gear
/// (DESIGN §3.2 Signal System).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CrossNodeSignalsConfig {
    /// Whether a node tells the other nodes about tasks that became ready
    /// on it. Without it, and without a cluster gear, a parked claim finds
    /// the work of another node on its timer (`claim_poll_interval_ms`).
    pub enabled: bool,
    /// A node writes one signal per queue in this interval, in
    /// milliseconds, however many tasks became ready.
    pub merge_interval_ms: u32,
    /// How long the key of a signal lives in the cluster cache, in seconds.
    pub key_ttl_secs: u32,
}

impl Default for CrossNodeSignalsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            merge_interval_ms: 50,
            key_ttl_secs: 60,
        }
    }
}

/// Queue holds (DESIGN §3.7 `te_queue_holds`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QueueHoldsConfig {
    /// The tenants whose subjects may hold and release a queue, on top of
    /// the queue action `configure`.
    ///
    /// A hold stops a queue for every tenant, and a decision point answers
    /// `configure` with the tenants the caller may act in, which cannot say
    /// "for all tenants". So the deployment names its operator tenants
    /// here. Empty (the default): nobody may hold or release a queue.
    pub operator_tenant_ids: Vec<uuid::Uuid>,
}

/// Wait groups (PRD §5.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WaitsConfig {
    /// Most conditions in one wait group; never above the contract's limit.
    pub max_conditions_per_group: u32,
}

impl Default for WaitsConfig {
    fn default() -> Self {
        Self {
            max_conditions_per_group: 16,
        }
    }
}

/// The fixed ring of history slots (ADR-0009). Fixed at installation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RingConfig {
    /// Width of the time bucket of one slot, in days.
    pub bucket_days: u32,
    /// Number of slots: `ceil(drop_horizon_days / bucket_days) + 2`.
    pub ring_slots: u32,
}

impl Default for RingConfig {
    fn default() -> Self {
        Self {
            bucket_days: 7,
            ring_slots: 28,
        }
    }
}

/// Retention of finished tasks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetentionConfig {
    /// Default retention, measured from the time a task finished, in days;
    /// `0` keeps finished tasks forever.
    pub global_retention_days: u32,
    /// Lowest age (by creation time) at which history may be recycled, in
    /// days.
    pub drop_horizon_days: u32,
    /// The history ring.
    pub ring: RingConfig,
    /// Daily start time of the cleanup, `HH:MM` in UTC.
    pub cleanup_time: String,
    /// Rows one cleanup statement handles.
    pub cleanup_batch_size: u32,
    /// Longest retention any setting may ask for, in days; `0` for no
    /// upper limit.
    pub hard_retention_days: u32,
    /// Age, from creation, at which a task that is still unfinished is
    /// cancelled by force, in days; `0` turns the check off.
    pub max_unfinished_age_days: u32,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            global_retention_days: 180,
            drop_horizon_days: 180,
            ring: RingConfig::default(),
            cleanup_time: "02:00".to_owned(),
            cleanup_batch_size: 1_000,
            hard_retention_days: 365,
            max_unfinished_age_days: 365,
        }
    }
}

/// Queue depth limits (PRD §5.2); `0` means no limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QueueDepthConfig {
    /// Queued tasks per queue, when the queue sets no limit of its own.
    pub queue_max_queue_depth: u64,
    /// Queued tasks per queue and tenant.
    pub tenant_max_queue_depth: u64,
    /// Queued tasks in all queues together.
    pub global_max_queue_depth: u64,
    /// Scheduled, blocked, waiting and paused tasks per tenant.
    pub tenant_max_deferred_tasks: u64,
    /// Base of the retry delay returned with a depth-limit error, in seconds.
    pub retry_after_secs: u32,
    /// Sampling interval of the queue-wide and engine-wide depth, in seconds.
    pub sample_secs: u32,
}

impl Default for QueueDepthConfig {
    fn default() -> Self {
        Self {
            queue_max_queue_depth: 1_000_000,
            tenant_max_queue_depth: 100_000,
            global_max_queue_depth: 5_000_000,
            tenant_max_deferred_tasks: 100_000,
            retry_after_secs: 30,
            sample_secs: 5,
        }
    }
}

/// Publishing of task events through the Event Broker outbox.
///
/// Off by default: events are then written to the task history only. When
/// it is on, the Event Broker must run in the same process, and the engine
/// publishes its topic and event types to the Types Registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, toolkit_macros::ExpandVars)]
#[serde(default, deny_unknown_fields)]
pub struct EventProducerConfig {
    /// Whether task events are published.
    pub enabled: bool,
    /// The subject the engine publishes as. The engine publishes events of
    /// every tenant under this one identity, so the policy of the deployment
    /// must allow it to publish to the topic for all of them.
    pub producer_subject_id: uuid::Uuid,
    /// The tenant of that subject. The nil tenant, the default, marks an
    /// identity of the platform; a policy that knows only tenant subjects
    /// (the static development policy) needs a real tenant here.
    pub producer_tenant_id: uuid::Uuid,
    /// Topic of task events. Every event type goes to this one topic.
    pub topic: String,
    /// Event types that are not published. Each entry is the GTS identifier
    /// of an event type of the engine, or the start of such identifiers
    /// followed by `*`. A suppressed event stays in the history of its
    /// task; only the Event Broker does not get it.
    pub suppressed_event_types: Vec<String>,
    /// Name of the outbox queue.
    pub outbox_queue: String,
    /// Outbox partitions; this is the delivery parallelism.
    pub partitions: u16,
    /// The Event Broker when it runs in another process. Without it the
    /// engine publishes to the broker of its own process.
    #[expand_vars]
    pub broker: Option<RemoteBrokerConfig>,
}

/// An Event Broker in another process, and how the engine signs in there.
///
/// The broker knows the engine by the token of this client, so
/// `producer_subject_id` and `producer_tenant_id` must name the subject and
/// the tenant of the client. All fields take `${NAME}` from the environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, toolkit_macros::ExpandVars)]
#[serde(deny_unknown_fields)]
pub struct RemoteBrokerConfig {
    /// Base URL of the broker, without `/event-broker/v1`.
    #[expand_vars]
    pub url: String,
    /// Token endpoint of the identity provider.
    #[expand_vars]
    pub token_url: String,
    /// `OAuth2` client identifier of the engine.
    #[expand_vars]
    pub client_id: String,
    /// The secret of that client.
    #[expand_vars]
    pub client_secret: Secret,
    /// Scopes to ask for; empty asks for the defaults of the client.
    #[serde(default)]
    pub scopes: Vec<String>,
}

impl RemoteBrokerConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        for (setting, value) in [
            ("event_producer.broker.url", &self.url),
            ("event_producer.broker.token_url", &self.token_url),
        ] {
            let url = url::Url::parse(value);
            check(
                url.is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host()),
                setting,
                || "must be an http or https URL".to_owned(),
            )?;
        }
        check(
            !self.client_id.trim().is_empty(),
            "event_producer.broker.client_id",
            || "must not be empty".to_owned(),
        )?;
        check(
            !self.client_secret.expose().trim().is_empty(),
            "event_producer.broker.client_secret",
            || "must not be empty".to_owned(),
        )
    }
}

/// A secret of the configuration. It is never printed and never written
/// back.
#[derive(Clone, Deserialize)]
#[serde(transparent)]
pub struct Secret(SecretString);

impl Secret {
    /// A secret with this text.
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self(SecretString::from(text.into()))
    }

    /// The text of the secret.
    #[must_use]
    pub fn expose(&self) -> &str {
        self.0.expose_secret()
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl PartialEq for Secret {
    fn eq(&self, other: &Self) -> bool {
        toolkit_security::crypto::constant_time_eq(
            self.expose().as_bytes(),
            other.expose().as_bytes(),
        )
    }
}

impl Eq for Secret {}

impl Serialize for Secret {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("[REDACTED]")
    }
}

impl toolkit::var_expand::ExpandVars for Secret {
    fn expand_vars(&mut self) -> Result<(), toolkit::var_expand::ExpandVarsError> {
        self.0.expand_vars()
    }
}

impl Default for EventProducerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            producer_subject_id: uuid::uuid!("00000000-0000-0f01-0000-7461736b656e"),
            producer_tenant_id: uuid::Uuid::nil(),
            topic: task_engine_sdk::gts::TASK_EVENTS_TOPIC.to_owned(),
            suppressed_event_types: Vec::new(),
            outbox_queue: "task-engine-events".to_owned(),
            partitions: 16,
            broker: None,
        }
    }
}

/// Creator checks (DESIGN §3.3 Creator authority).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CreatorAuthorityConfig {
    /// How long a creator check counts when the type sets no age, in seconds.
    pub default_verification_age_secs: u32,
}

impl Default for CreatorAuthorityConfig {
    fn default() -> Self {
        Self {
            default_verification_age_secs: 86_400,
        }
    }
}

/// Limits for one class of task types and queues.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[allow(
    clippy::struct_field_names,
    reason = "every setting of this group is a maximum"
)]
pub struct TrustClassLimits {
    /// Most retries a type may declare.
    pub max_retries: u32,
    /// Most requeues after a lost lease a type may declare.
    pub max_liveness_requeues: u32,
    /// Longest effective execution timeout, in seconds.
    pub max_execution_timeout_secs: u32,
    /// Longest lease a type or a queue may declare, in seconds.
    pub max_lease_secs: u32,
    /// Longest retention a type may declare, in days; `0` for no upper
    /// limit. Only then a type may ask to be kept forever.
    pub max_retention_days: u32,
    /// Longest age of a creator check a type may declare, in seconds.
    pub max_verification_age_secs: u32,
}

/// Limits on what a task type or a queue may declare (PRD §5.12).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TrustLimitsConfig {
    /// Shortest effective lease of any type or queue, in seconds.
    pub min_lease_secs: u32,
    /// Most creator checks of one task type.
    pub max_creator_checks: u32,
    /// Types and queues owned by the platform.
    pub global: TrustClassLimits,
    /// Types owned by a tenant.
    pub tenant_owned: TrustClassLimits,
}

impl Default for TrustClassLimits {
    fn default() -> Self {
        TrustLimitsConfig::default().global
    }
}

impl Default for TrustLimitsConfig {
    fn default() -> Self {
        Self {
            min_lease_secs: 10,
            max_creator_checks: 16,
            global: TrustClassLimits {
                max_retries: 100,
                max_liveness_requeues: 100,
                max_execution_timeout_secs: 86_400,
                max_lease_secs: 86_400,
                max_retention_days: 365,
                max_verification_age_secs: 2_592_000,
            },
            tenant_owned: TrustClassLimits {
                max_retries: 20,
                max_liveness_requeues: 20,
                max_execution_timeout_secs: 3_600,
                max_lease_secs: 300,
                max_retention_days: 180,
                max_verification_age_secs: 604_800,
            },
        }
    }
}

/// What happens to a task whose worker was lost: its lease expired, it was
/// not started in time, or its worker lost the right to work on it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnWorkerLost {
    /// The task goes back to its queue while its budget of such requeues
    /// lasts.
    #[default]
    Requeue,
    /// The task ends as timed out. For work that must not run twice.
    End,
}

/// Whether a worker may end a task as cancelled when nobody asked for a
/// cancel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerCancel {
    /// Only after a cancel was requested.
    #[default]
    Forbidden,
    /// At any time, with a reason.
    Allowed,
}

/// Timeouts an operator sets for task types, in seconds. The names are
/// those of the `timeouts` trait.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[allow(
    clippy::struct_field_names,
    reason = "every timeout is in seconds, and the name says so"
)]
pub struct TypeTimeoutsOverride {
    /// Longest time in `queued`.
    pub queue_timeout_secs: Option<u32>,
    /// Longest time from claim to start.
    pub assignment_timeout_secs: Option<u32>,
    /// Longest time of one run.
    pub execution_timeout_secs: Option<u32>,
    /// Lease length.
    pub heartbeat_timeout_secs: Option<u32>,
    /// Longest life of the task.
    pub lifetime_timeout_secs: Option<u32>,
}

/// Settings of the task types a pattern matches. A setting that is not
/// given is left to less specific patterns, and then to the type.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TaskTypeOverride {
    /// A GTS identifier of a task type, or the start of such identifiers
    /// followed by `*`.
    pub pattern: String,
    /// Whether tasks of the type are created by the register call only.
    pub registered: Option<bool>,
    /// What happens when the worker of a task is lost.
    pub on_worker_lost: Option<OnWorkerLost>,
    /// Whether a worker may report its own cancel.
    pub worker_cancel: Option<WorkerCancel>,
    /// Timeouts.
    pub timeouts: TypeTimeoutsOverride,
    /// Retention after a task finished, in days; `0` keeps it forever.
    pub retention_days: Option<u32>,
    /// Creation-time window of a search that names this type and no
    /// window, in days.
    pub search_default_window_days: Option<u32>,
    /// Widest window of a search that names this type, in days; `0` for
    /// no limit.
    pub search_max_window_days: Option<u32>,
}

impl TaskTypeOverride {
    /// Whether the pattern covers a task type.
    #[must_use]
    pub fn matches(&self, type_id: &str) -> bool {
        match self.pattern.strip_suffix('*') {
            Some(start) => type_id.starts_with(start),
            None => type_id == self.pattern,
        }
    }

    /// How specific the pattern is: an exact identifier beats any
    /// wildcard, a longer wildcard beats a shorter one.
    fn rank(&self) -> (bool, usize) {
        (!self.pattern.ends_with('*'), self.pattern.len())
    }

    /// Takes every setting `other` gives.
    fn overlay(&mut self, other: &Self) {
        fn take<T: Copy>(slot: &mut Option<T>, value: Option<T>) {
            if value.is_some() {
                *slot = value;
            }
        }
        take(&mut self.registered, other.registered);
        take(&mut self.on_worker_lost, other.on_worker_lost);
        take(&mut self.worker_cancel, other.worker_cancel);
        take(&mut self.retention_days, other.retention_days);
        take(
            &mut self.search_default_window_days,
            other.search_default_window_days,
        );
        take(
            &mut self.search_max_window_days,
            other.search_max_window_days,
        );
        let (mine, theirs) = (&mut self.timeouts, &other.timeouts);
        take(&mut mine.queue_timeout_secs, theirs.queue_timeout_secs);
        take(
            &mut mine.assignment_timeout_secs,
            theirs.assignment_timeout_secs,
        );
        take(
            &mut mine.execution_timeout_secs,
            theirs.execution_timeout_secs,
        );
        take(
            &mut mine.heartbeat_timeout_secs,
            theirs.heartbeat_timeout_secs,
        );
        take(
            &mut mine.lifetime_timeout_secs,
            theirs.lifetime_timeout_secs,
        );
    }
}

/// Whether `days` is inside `limit`, where `0` means "no limit" on both
/// sides: forever fits only an unlimited limit.
#[must_use]
pub const fn days_within(days: u32, limit: u32) -> bool {
    limit == 0 || (days != 0 && days <= limit)
}

/// The smaller of two numbers of days, where `0` means "no limit".
#[must_use]
pub const fn fewer_days(left: u32, right: u32) -> u32 {
    match (left, right) {
        (0, days) | (days, 0) => days,
        (left, right) if left < right => left,
        (_, right) => right,
    }
}

impl RingConfig {
    /// Slots a ring needs for a drop horizon: one per bucket of the horizon,
    /// one for the bucket being written, and one being recycled.
    #[must_use]
    pub fn slots_for(drop_horizon_days: u32, bucket_days: u32) -> u32 {
        drop_horizon_days.div_ceil(bucket_days.max(1)) + 2
    }
}

/// Parses `HH:MM` into minutes after midnight.
#[must_use]
pub fn parse_time_of_day(value: &str) -> Option<u16> {
    let (hours, minutes) = value.split_once(':')?;
    let two_digits = |part: &str| part.len() == 2 && part.bytes().all(|b| b.is_ascii_digit());
    if !two_digits(hours) || !two_digits(minutes) {
        return None;
    }
    let hours: u16 = hours.parse().ok()?;
    let minutes: u16 = minutes.parse().ok()?;
    (hours < 24 && minutes < 60).then_some(hours * 60 + minutes)
}

impl TaskEngineConfig {
    /// What the operator set for a task type: every setting comes from the
    /// most specific pattern that gives it. The `pattern` of the result is
    /// empty.
    #[must_use]
    pub fn type_override(&self, type_id: &str) -> TaskTypeOverride {
        let mut matching: Vec<&TaskTypeOverride> = self
            .task_types
            .iter()
            .filter(|entry| entry.matches(type_id))
            .collect();
        matching.sort_by_key(|entry| entry.rank());
        let mut merged = TaskTypeOverride::default();
        for entry in matching {
            merged.overlay(entry);
        }
        merged
    }

    /// The default and the widest creation-time window of a search, in
    /// days. `task_type` is the one type the search names, when it names
    /// exactly one. A widest window of `0` is no limit.
    #[must_use]
    pub fn search_window_days(&self, task_type: Option<&str>) -> (u32, u32) {
        let set = task_type.map(|type_id| self.type_override(type_id));
        let max = set
            .as_ref()
            .and_then(|set| set.search_max_window_days)
            .unwrap_or(self.search_max_window_days);
        let default = set
            .and_then(|set| set.search_default_window_days)
            .unwrap_or(self.search_default_window_days);
        // A default the limit does not allow would refuse every search
        // that names no window.
        (fewer_days(default, max).max(1), max)
    }

    /// Checks the values the engine cannot work without.
    ///
    /// # Errors
    ///
    /// Returns the first setting that is out of range or contradicts another
    /// setting.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let at_least_one: [(&'static str, u64); 24] = [
            ("timer_workers", self.timer_workers.into()),
            (
                "progress_min_flush_interval_secs",
                self.progress_min_flush_interval_secs.into(),
            ),
            ("lease_scan_interval_ms", self.lease_scan_interval_ms.into()),
            ("lease_scan_limit", self.lease_scan_limit.into()),
            (
                "background_step_timeout_ms",
                self.background_step_timeout_ms.into(),
            ),
            ("entries_page_max", self.entries_page_max.into()),
            ("session_requeue_batch", self.session_requeue_batch.into()),
            (
                "default_execution_timeout_secs",
                self.default_execution_timeout_secs.into(),
            ),
            (
                "default_assignment_timeout_secs",
                self.default_assignment_timeout_secs.into(),
            ),
            ("claim_scan_limit", self.claim_scan_limit.into()),
            ("claim_max_queues", self.claim_max_queues.into()),
            ("claim_candidate_budget", self.claim_candidate_budget.into()),
            ("claim_max_batch", self.claim_max_batch.into()),
            ("claim_poll_interval_ms", self.claim_poll_interval_ms.into()),
            ("claim_parked_max", self.claim_parked_max.into()),
            (
                "ready_index_max_entries",
                self.ready_index_max_entries.into(),
            ),
            ("counter_shards", self.counter_shards.into()),
            ("max_payload_size_bytes", self.max_payload_size_bytes.into()),
            ("search_max_top", self.search_max_top.into()),
            ("search_max_top_full", self.search_max_top_full.into()),
            ("name_max_chars", self.name_max_chars.into()),
            (
                "retention.ring.bucket_days",
                self.retention.ring.bucket_days.into(),
            ),
            (
                "retention.cleanup_batch_size",
                self.retention.cleanup_batch_size.into(),
            ),
            (
                "event_producer.partitions",
                self.event_producer.partitions.into(),
            ),
        ];
        check(
            self.cross_node_signals.merge_interval_ms >= 1
                && self.cross_node_signals.key_ttl_secs >= 1,
            "cross_node_signals",
            || "`merge_interval_ms` and `key_ttl_secs` must be at least 1".to_owned(),
        )?;
        for (setting, value) in at_least_one {
            check(value >= 1, setting, || "must be at least 1".to_owned())?;
        }

        // A worker cannot ask the engine for this limit, and a heartbeat
        // that is refused renews no session. So the limit is never under
        // what the SDK worker sends unless it is told otherwise.
        let sdk_batch = u32::try_from(task_engine_sdk::HEARTBEAT_BATCH).unwrap_or(u32::MAX);
        check(
            self.heartbeat_batch_max >= sdk_batch,
            "heartbeat_batch_max",
            || {
                format!(
                    "must be at least {sdk_batch}, the number of leases an SDK worker sends in one heartbeat"
                )
            },
        )?;
        // The route of a claim has a deadline that is made for this wait
        // and no longer one, and so has the REST client of the SDK. A
        // claim that waits longer is cut off by the gateway with `504`.
        let longest_wait = task_engine_sdk::CLAIM_WAIT_MAX.as_secs();
        check(
            u64::from(self.claim_max_wait_secs) <= longest_wait,
            "claim_max_wait_secs",
            || {
                format!(
                    "must be at most {longest_wait}, the wait the claim route and the SDK client allow for"
                )
            },
        )?;
        // A worker of the SDK stays away no longer than
        // `CLAIM_RETRY_AFTER_MAX`, whatever the advice says. The advice is
        // this setting and up to a fifth more, so the setting ends a sixth
        // below: advice cut off at the top would bring that part of a
        // fleet back at the same moment.
        let longest_advice = task_engine_sdk::CLAIM_RETRY_AFTER_MAX
            .as_secs()
            .saturating_mul(5)
            .div_euclid(6);
        check(
            u64::from(self.claim_idle_retry_after_secs) <= longest_advice,
            "claim_idle_retry_after_secs",
            || {
                format!(
                    "must be at most {longest_advice}: the advice is up to a fifth more, and an SDK worker follows none above {} s",
                    task_engine_sdk::CLAIM_RETRY_AFTER_MAX.as_secs()
                )
            },
        )?;
        check(
            self.name_max_chars <= NAME_COLUMN_CHARS,
            "name_max_chars",
            || format!("must be at most {NAME_COLUMN_CHARS}, the length of the column"),
        )?;
        check(
            (1..=BG_SLOTS).contains(&self.bg_shards),
            "bg_shards",
            || format!("must be between 1 and {BG_SLOTS}, got {}", self.bg_shards),
        )?;
        check(
            self.progress_flush_interval_secs >= self.progress_min_flush_interval_secs,
            "progress_flush_interval_secs",
            || "must not be below `progress_min_flush_interval_secs`".to_owned(),
        )?;
        check(
            self.default_lease_duration_secs >= self.trust_limits.min_lease_secs
                && self.trust_limits.min_lease_secs >= 1,
            "default_lease_duration_secs",
            || {
                "must not be below `trust_limits.min_lease_secs`, which must be at least 1"
                    .to_owned()
            },
        )?;
        check(
            self.claim_scan_rows_max >= self.claim_scan_limit,
            "claim_scan_rows_max",
            || "must not be below `claim_scan_limit`".to_owned(),
        )?;
        check(
            self.compression_threshold_bytes <= self.max_payload_size_bytes,
            "compression_threshold_bytes",
            || "must not be above `max_payload_size_bytes`".to_owned(),
        )?;
        check(
            self.max_request_body_bytes >= self.max_payload_size_bytes,
            "max_request_body_bytes",
            || "must not be below `max_payload_size_bytes`".to_owned(),
        )?;
        check(
            self.request_body_warn_bytes <= self.max_request_body_bytes,
            "request_body_warn_bytes",
            || "must not be above `max_request_body_bytes`".to_owned(),
        )?;
        check(
            self.search_max_top_full <= self.search_max_top,
            "search_max_top_full",
            || "must not be above `search_max_top`".to_owned(),
        )?;
        check(
            self.search_default_window_days >= 1
                && days_within(self.search_default_window_days, self.search_max_window_days),
            "search_default_window_days",
            || "must be between 1 and `search_max_window_days`".to_owned(),
        )?;
        let group_limit = u32::try_from(MAX_CONDITIONS_PER_GROUP).unwrap_or(u32::MAX);
        check(
            (1..=group_limit).contains(&self.waits.max_conditions_per_group),
            "waits.max_conditions_per_group",
            || format!("must be between 1 and {group_limit}"),
        )?;
        self.validate_retention()?;
        check(
            self.event_producer.partitions <= 64
                && self.event_producer.partitions.is_power_of_two(),
            "event_producer.partitions",
            || "must be a power of two between 1 and 64".to_owned(),
        )?;
        if let Some(broker) = &self.event_producer.broker {
            broker.validate()?;
        }
        if let Err(problem) = Suppression::of(&self.event_producer.suppressed_event_types) {
            return Err(ConfigError {
                setting: "event_producer.suppressed_event_types",
                problem,
            });
        }
        self.validate_admission()?;
        self.validate_trust_limits()?;
        self.validate_task_types()
    }

    fn validate_task_types(&self) -> Result<(), ConfigError> {
        let base = task_engine_sdk::gts::TASK_TYPE;
        for entry in &self.task_types {
            let pattern = entry.pattern.as_str();
            let start = pattern.strip_suffix('*').unwrap_or(pattern);
            check(
                start.starts_with(base) && !start.contains('*'),
                "task_types.pattern",
                || {
                    format!(
                        "`{pattern}` must be a task type identifier (it starts with `{base}`), \
                         or the start of such identifiers followed by `*`"
                    )
                },
            )?;
            let timeouts = &entry.timeouts;
            let set = [
                timeouts.queue_timeout_secs,
                timeouts.assignment_timeout_secs,
                timeouts.execution_timeout_secs,
                timeouts.heartbeat_timeout_secs,
                timeouts.lifetime_timeout_secs,
            ];
            check(
                set.iter().all(|secs| *secs != Some(0)),
                "task_types.timeouts",
                || format!("of `{pattern}`: every timeout must be at least 1"),
            )?;
            check(
                timeouts
                    .heartbeat_timeout_secs
                    .is_none_or(|secs| secs >= self.trust_limits.min_lease_secs),
                "task_types.timeouts.heartbeat_timeout_secs",
                || format!("of `{pattern}` must not be below `trust_limits.min_lease_secs`"),
            )?;
            check(
                entry
                    .retention_days
                    .is_none_or(|days| days_within(days, self.retention.hard_retention_days)),
                "task_types.retention_days",
                || format!("of `{pattern}` must not be above `retention.hard_retention_days`"),
            )?;
            check(
                entry.search_default_window_days != Some(0),
                "task_types.search_default_window_days",
                || format!("of `{pattern}` must be at least 1"),
            )?;
            check(
                !(entry.registered == Some(true)
                    && entry.on_worker_lost == Some(OnWorkerLost::Requeue)),
                "task_types.on_worker_lost",
                || format!("of `{pattern}` must be `end` for a registered type"),
            )?;
        }
        Ok(())
    }

    fn validate_admission(&self) -> Result<(), ConfigError> {
        check(
            self.admission.max_inflight_requests >= 1,
            "admission.max_inflight_requests",
            || "must be at least 1".to_owned(),
        )?;
        check(
            self.admission.acquire_timeout_ms >= 1,
            "admission.acquire_timeout_ms",
            || "must be at least 1".to_owned(),
        )
    }

    fn validate_retention(&self) -> Result<(), ConfigError> {
        let retention = &self.retention;
        check(
            days_within(
                retention.global_retention_days,
                retention.hard_retention_days,
            ),
            "retention.global_retention_days",
            || "must not be above `retention.hard_retention_days`".to_owned(),
        )?;
        check(
            retention.drop_horizon_days >= 1
                && retention.drop_horizon_days >= retention.global_retention_days,
            "retention.drop_horizon_days",
            || "must not be below `retention.global_retention_days`".to_owned(),
        )?;
        let needed = RingConfig::slots_for(retention.drop_horizon_days, retention.ring.bucket_days);
        check(
            retention.ring.ring_slots == needed && needed <= u32::from(i16::MAX.unsigned_abs()),
            "retention.ring.ring_slots",
            || {
                format!(
                    "must be ceil(drop_horizon_days / bucket_days) + 2 = {needed}, got {}",
                    retention.ring.ring_slots
                )
            },
        )?;
        check(
            parse_time_of_day(&retention.cleanup_time).is_some(),
            "retention.cleanup_time",
            || format!("must be `HH:MM`, got `{}`", retention.cleanup_time),
        )?;
        check(
            u64::from(self.idempotency_key_window_days) >= 1,
            "idempotency_key_window_days",
            || "must be at least 1".to_owned(),
        )
    }

    fn validate_trust_limits(&self) -> Result<(), ConfigError> {
        let limits = &self.trust_limits;
        check(
            days_within(
                limits.global.max_retention_days,
                self.retention.hard_retention_days,
            ),
            "trust_limits.global.max_retention_days",
            || "must not be above `retention.hard_retention_days`".to_owned(),
        )?;
        check(
            days_within(
                self.retention.global_retention_days,
                limits.tenant_owned.max_retention_days,
            ) && days_within(
                limits.tenant_owned.max_retention_days,
                limits.global.max_retention_days,
            ),
            "trust_limits.tenant_owned.max_retention_days",
            || {
                "must be between `retention.global_retention_days` and \
                 `trust_limits.global.max_retention_days`"
                    .to_owned()
            },
        )?;
        check(
            limits.global.max_lease_secs >= self.default_lease_duration_secs
                && limits.tenant_owned.max_lease_secs >= limits.min_lease_secs
                && limits.tenant_owned.max_lease_secs <= limits.global.max_lease_secs,
            "trust_limits.global.max_lease_secs",
            || {
                "must not be below `default_lease_duration_secs`, and \
                 `trust_limits.tenant_owned.max_lease_secs` must be between \
                 `trust_limits.min_lease_secs` and it"
                    .to_owned()
            },
        )?;
        check(
            self.default_execution_timeout_secs <= limits.global.max_execution_timeout_secs,
            "default_execution_timeout_secs",
            || "must not be above `trust_limits.global.max_execution_timeout_secs`".to_owned(),
        )?;
        check(
            limits.tenant_owned.max_execution_timeout_secs
                <= limits.global.max_execution_timeout_secs
                && limits.tenant_owned.max_retries <= limits.global.max_retries
                && limits.tenant_owned.max_liveness_requeues <= limits.global.max_liveness_requeues
                && limits.tenant_owned.max_verification_age_secs
                    <= limits.global.max_verification_age_secs,
            "trust_limits.tenant_owned",
            || "must not allow more than `trust_limits.global`".to_owned(),
        )
    }
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod config_tests;
