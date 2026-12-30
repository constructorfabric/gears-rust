//! Settings of task types, queues and entry types after validation.

use serde_json::Value;
use task_engine_sdk::{BackoffKind, QueueKind, QueueOrder};
use toolkit_macros::domain_model;
use uuid::Uuid;

use crate::config::{OnWorkerLost, WorkerCancel};

/// A setting of a type, a queue or a request that the engine refuses.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("`{setting}` {problem}")]
pub struct SettingError {
    /// Name of the setting, as the registrant or the caller wrote it.
    pub setting: String,
    /// What is wrong with it.
    pub problem: String,
}

impl SettingError {
    /// A refusal of `setting`.
    #[must_use]
    pub fn new(setting: impl Into<String>, problem: impl Into<String>) -> Self {
        Self {
            setting: setting.into(),
            problem: problem.into(),
        }
    }
}

/// Timeouts in whole seconds; `None` means "not set at this level".
#[domain_model]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(
    clippy::struct_field_names,
    reason = "every timeout is in seconds, and the name says so"
)]
pub struct TimeoutSettings {
    /// Longest time in `queued`.
    pub queue_secs: Option<u32>,
    /// Longest time from claim to start.
    pub assignment_secs: Option<u32>,
    /// Longest time of one run.
    pub execution_secs: Option<u32>,
    /// Lease length: the longest time between two heartbeats.
    pub heartbeat_secs: Option<u32>,
    /// Longest life of the task, from creation.
    pub lifetime_secs: Option<u32>,
}

/// A retry policy.
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
pub struct RetrySettings {
    /// Retryable failures allowed before the task fails for good.
    pub max_retries: u32,
    /// Requeues after a lost lease or a missed start allowed before the task
    /// fails for good.
    pub max_liveness_requeues: u32,
    /// The shape of the delay.
    pub strategy: BackoffKind,
    /// The base delay, in seconds.
    pub base_interval_secs: u32,
    /// The longest delay, in seconds.
    pub max_interval_secs: u32,
    /// Random part of each delay, `0.0..=1.0` of the delay.
    pub jitter_factor: f64,
    /// Error codes that are never retried.
    pub non_retryable_codes: Vec<String>,
}

impl RetrySettings {
    /// Requeues after a lost lease when a policy does not set the number.
    pub const DEFAULT_LIVENESS_REQUEUES: u32 = 20;

    /// The policy of a task whose request, type and queue set none: no
    /// retries of failures, the default number of liveness requeues.
    #[must_use]
    pub fn none() -> Self {
        Self {
            max_retries: 0,
            max_liveness_requeues: Self::DEFAULT_LIVENESS_REQUEUES,
            strategy: BackoffKind::Fixed,
            base_interval_secs: 0,
            max_interval_secs: 0,
            jitter_factor: 0.0,
            non_retryable_codes: Vec::new(),
        }
    }
}

/// Who answers for what a task may do (PRD §5.11 Creator authority).
#[domain_model]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AuthorityMode {
    /// The engine checks the creator at creation; the worker acts within
    /// what was checked.
    #[default]
    CreatorVerified,
    /// The worker acts with its own rights. Platform-owned types only.
    Worker,
}

/// One check of the creator that a task type declares.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatorCheck {
    /// JSON pointer to the field of the input that names the resource.
    pub source: String,
    /// GTS type of the resource.
    pub resource_type: String,
    /// Action the creator must be allowed to do on it.
    pub action: String,
}

/// The `authority` trait of a task type.
#[domain_model]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Authority {
    /// The mode.
    pub mode: AuthorityMode,
    /// The checks, in declaration order.
    pub checks: Vec<CreatorCheck>,
    /// How long a check counts, in seconds; `None` for the default.
    pub max_verification_age_secs: Option<u32>,
}

/// A task type the engine accepts.
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
pub struct TaskTypeSettings {
    /// GTS identifier of the type.
    pub id: String,
    /// Registry reference of the type.
    pub uuid: Uuid,
    /// Revision of the type's schema; recorded on each task at creation.
    pub revision: String,
    /// Whether a tenant owns the type. Tenant-owned types have tighter limits.
    pub tenant_owned: bool,
    /// The type's JSON schema (`input`, `output`, `context`).
    pub schema: Value,
    /// Timeouts the type sets.
    pub timeouts: TimeoutSettings,
    /// Retry policy the type sets.
    pub retry: Option<RetrySettings>,
    /// Queue used when a create request names none.
    pub default_queue: Option<String>,
    /// Retention the type sets, in days; `0` keeps its tasks forever.
    pub retention_days: Option<u32>,
    /// Whether tasks of the type are created by the register call only:
    /// they begin in `running` and never enter a queue.
    pub registered: bool,
    /// What happens when the worker of a task is lost, when the type says.
    pub on_worker_lost: Option<OnWorkerLost>,
    /// Whether a worker may report its own cancel, when the type says.
    pub worker_cancel: Option<WorkerCancel>,
    /// Creator authority.
    pub authority: Authority,
    /// Traits of later phases the type declares. A create of such a type is
    /// refused until the phase is implemented, so a declared protection is
    /// never silently missing.
    pub later_phase_traits: Vec<&'static str>,
    /// Whether the registry still has the type. A removed type takes no
    /// new tasks; its tasks run to the end, so it still resolves.
    pub standing: Standing,
}

/// Whether the registry still has a type or a queue. The registry keeps
/// what was removed from it and answers a read of it.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Standing {
    /// It is in the registry.
    #[default]
    Active,
    /// It was removed from the registry.
    Removed,
}

/// A queue the engine accepts.
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
pub struct QueueSettings {
    /// GTS identifier of the queue.
    pub id: String,
    /// Registry reference of the queue.
    pub uuid: Uuid,
    /// The kind.
    pub kind: QueueKind,
    /// The dispatch order between tenants.
    pub order: QueueOrder,
    /// Whether the platform operates the queue. A tenant-owned type may not
    /// use such a queue.
    pub platform_operated: bool,
    /// Most tasks that may run at once; `None` for no limit.
    pub global_concurrency_limit: Option<u32>,
    /// Most tasks one tenant may run at once; `None` for no limit.
    pub per_tenant_concurrency_limit: Option<u32>,
    /// Priority of a task whose request sets none.
    pub default_priority: u32,
    /// Timeouts the queue sets.
    pub timeouts: TimeoutSettings,
    /// Retry policy the queue sets.
    pub retry: Option<RetrySettings>,
    /// Most queued tasks; `None` when the queue sets no limit of its own.
    pub max_queue_depth: Option<u64>,
    /// Task types the queue accepts; empty for all.
    pub accepted_types: Vec<String>,
    /// Whether the registry still has the queue. A removed queue takes no
    /// new tasks; the tasks in it are still handed to workers.
    pub standing: Standing,
}

impl QueueSettings {
    /// Priority of a task when neither the request nor the queue sets one.
    pub const DEFAULT_PRIORITY: u32 = 100;
    /// Highest (least urgent) priority value.
    pub const MAX_PRIORITY: u32 = 1000;

    /// Whether the queue accepts a task type: the list is empty, or it names
    /// the type or a type it derives from.
    #[must_use]
    pub fn accepts(&self, type_id: &str) -> bool {
        self.accepted_types.is_empty()
            || self
                .accepted_types
                .iter()
                .any(|accepted| type_id.starts_with(accepted.as_str()))
    }
}

/// An entry type the engine accepts.
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
pub struct EntryTypeSettings {
    /// GTS identifier of the entry type.
    pub id: String,
    /// Registry reference of the entry type.
    pub uuid: Uuid,
    /// The type's JSON schema (`payload`).
    pub schema: Value,
}
