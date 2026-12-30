//! A task as the engine keeps it.

use serde_json::{Value, json};
use task_engine_sdk::{
    Assignment, BackoffKind, Fault, PauseInfo, Progress, Task, TaskError, TaskResult, TaskState,
    TaskWarning, Urgency,
};
use time::OffsetDateTime;
use toolkit_macros::domain_model;
use uuid::Uuid;

use crate::domain::catalog::RetrySettings;
use crate::domain::catalog::resolve::EffectiveSettings;
use crate::domain::error::DepthDimension;

/// The depth counter a new task takes a place in.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DepthReservation {
    /// The counted set: queued tasks of the tenant in the queue, or deferred
    /// tasks of the tenant.
    pub dimension: DepthDimension,
    /// The most tasks of the set. Zero means the set is not limited.
    pub limit: u64,
}

/// Everything the store needs to write a new task.
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
pub struct TaskDraft {
    /// Identifier of the task (UUID v7).
    pub id: Uuid,
    /// Tenant the task belongs to.
    pub tenant_id: Uuid,
    /// Subject the task belongs to, when it is not the creator.
    pub owner_id: Option<Uuid>,
    /// Subject that created the task; set by the engine, never by the caller.
    pub created_by: Uuid,
    /// Type of the creating subject, if the platform told it.
    pub created_by_type: Option<String>,
    /// Registry reference of the task type.
    pub type_id: Uuid,
    /// Revision of the type's schema the input was validated against.
    pub type_revision: String,
    /// Registry reference of the queue.
    pub queue_id: Uuid,
    /// Display name.
    pub name: Option<String>,
    /// The caller's idempotency key.
    pub idempotency_key: String,
    /// Identity of the create: one task per identity.
    pub dedup_key: [u8; 32],
    /// Fingerprint of the request as it was sent.
    pub request_hash: [u8; 32],
    /// Whether soft cancels are allowed.
    pub cancellable: bool,
    /// Whether a cancel reaches the children.
    pub propagate_cancel: bool,
    /// Validated input.
    pub input: Value,
    /// Size of the input in bytes of JSON.
    pub input_bytes: usize,
    /// Urgency.
    pub urgency: Urgency,
    /// Priority; lower runs first.
    pub priority: i32,
    /// First state: `queued` or `scheduled`.
    pub state: TaskState,
    /// Do not start before this time.
    pub run_after: Option<OffsetDateTime>,
    /// Deadline of the service level, if any.
    pub sla_deadline: Option<OffsetDateTime>,
    /// Timeouts, retry policy and retention of this task.
    pub settings: EffectiveSettings,
    /// Record of the creator's authority.
    pub authority: Value,
    /// The depth counter to take a place in.
    pub depth: DepthReservation,
    /// Details of the `taskCreated` event.
    pub event_data: Value,
    /// Time of the create.
    pub now: OffsetDateTime,
}

/// A stored task: its immutable part and its current state.
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent column of the task"
)]
pub struct TaskRecord {
    /// Identifier.
    pub id: Uuid,
    /// Registry reference of the task type.
    pub type_id: Uuid,
    /// Registry reference of the queue.
    pub queue_id: Uuid,
    /// Tenant.
    pub tenant_id: Uuid,
    /// Owner, when it is not the creator.
    pub owner_id: Option<Uuid>,
    /// Creator.
    pub created_by: Uuid,
    /// What the creator was proved to be allowed to do, as stored.
    pub authority: Value,
    /// Display name.
    pub name: Option<String>,
    /// State.
    pub state: TaskState,
    /// Urgency.
    pub urgency: Urgency,
    /// Priority.
    pub priority: i32,
    /// Whether soft cancels are allowed.
    pub cancellable: bool,
    /// Whether a cancel was asked for.
    pub cancel_requested: bool,
    /// The latest progress report that was written.
    pub progress: Option<Progress>,
    /// The pause, while the task is paused.
    pub pause: Option<PauseInfo>,
    /// Number of the current or last run.
    pub attempt: u32,
    /// Retries used.
    pub retry_count: u32,
    /// Requeues after a lost worker.
    pub liveness_requeues: u32,
    /// Grows with every change of the state row.
    pub revision: i64,
    /// Do not start before this time.
    pub run_after: Option<OffsetDateTime>,
    /// Deadline of the service level.
    pub sla_deadline: Option<OffsetDateTime>,
    /// Parent task.
    pub parent_task_id: Option<Uuid>,
    /// Whether the task waits for its children.
    pub wait_for_children: bool,
    /// Whether a cancel reaches the children.
    pub propagate_cancel: bool,
    /// Most active children.
    pub max_active_children: Option<u32>,
    /// The worker that holds the task.
    pub assignment: Option<Assignment>,
    /// Lease token of the current claim. Never shown to readers.
    pub lease_token: Option<Uuid>,
    /// Lease epoch; grows with every claim.
    pub lease_epoch: i64,
    /// Size of input, context and output together, in bytes of JSON.
    pub payload_bytes: usize,
    /// Input.
    pub input: Value,
    /// Context of the last checkpoint.
    pub context: Option<Value>,
    /// Result of a finished task.
    pub result: Option<TaskResult>,
    /// Timeouts, retry policy and retention. `None` when the stored form
    /// cannot be read.
    pub settings: Option<EffectiveSettings>,
    /// Created.
    pub created_at: OffsetDateTime,
    /// Last change.
    pub updated_at: OffsetDateTime,
    /// When the task reached a terminal state.
    pub terminal_at: Option<OffsetDateTime>,
}

impl TaskRecord {
    /// What the decision point is told about this task.
    #[must_use]
    pub fn placement(&self) -> Placement {
        Placement {
            id: self.id,
            tenant_id: self.tenant_id,
            type_id: self.type_id,
            queue_id: self.queue_id,
            created_by: self.created_by,
            owner_id: self.owner_id,
            assignee_subject: self.assignment.as_ref().map(|held| held.assignee_subject),
        }
    }

    /// The task as the contract shows it. The names of the type and the
    /// queue come from the registry.
    #[must_use]
    pub fn into_task(self, task_type: String, queue: String) -> Task {
        Task {
            id: self.id,
            task_type,
            queue,
            owner_tenant_id: self.tenant_id,
            owner_id: self.owner_id,
            created_by: self.created_by,
            name: self.name,
            state: self.state,
            urgency: self.urgency,
            priority: self.priority,
            cancellable: self.cancellable,
            cancel_requested: self.cancel_requested,
            pause: self.pause,
            attempt: self.attempt,
            retry_count: self.retry_count,
            run_after: self.run_after,
            sla_deadline: self.sla_deadline,
            parent_task_id: self.parent_task_id,
            wait_for_children: self.wait_for_children,
            propagate_cancel: self.propagate_cancel,
            max_active_children: self.max_active_children,
            assignment: self.assignment,
            input: Some(self.input),
            context: self.context,
            progress: self.progress,
            result: self.result,
            created_at: self.created_at,
            updated_at: self.updated_at,
            terminal_at: self.terminal_at,
        }
    }
}

/// The stored form of a task's timeouts and retention.
#[must_use]
pub fn timeouts_to_json(settings: &EffectiveSettings) -> Value {
    json!({
        "queue": settings.queue_timeout_secs,
        "assignment": settings.assignment_timeout_secs,
        "execution": settings.execution_timeout_secs,
        "lease": settings.lease_secs,
        "lifetime": settings.lifetime_timeout_secs,
        "retention_days": settings.retention_days,
        "registered": settings.registered,
        "worker_lost_ends": settings.worker_lost_ends,
        "worker_cancel": settings.worker_cancel,
    })
}

/// The stored form of a task's retry policy.
#[must_use]
pub fn retry_to_json(retry: &RetrySettings) -> Value {
    json!({
        "max_retries": retry.max_retries,
        "max_liveness_requeues": retry.max_liveness_requeues,
        "strategy": retry.strategy.code(),
        "base_interval": retry.base_interval_secs,
        "max_interval": retry.max_interval_secs,
        "jitter": retry.jitter_factor,
        "non_retryable_codes": retry.non_retryable_codes,
    })
}

/// Why the stored settings of a task cannot be read: the value that is
/// wrong, by its place in the stored form (`timeouts.lease`,
/// `retry.strategy`).
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SettingsError {
    /// A value every task has is not there.
    #[error("`{0}` is missing")]
    Missing(String),
    /// A value is there and is not what it must be.
    #[error("`{0}` is not {1}")]
    Malformed(String, &'static str),
}

/// One of the two stored documents of a task's settings.
struct Stored<'a> {
    name: &'static str,
    value: &'a Value,
}

impl Stored<'_> {
    fn place(&self, field: &str) -> String {
        format!("{}.{field}", self.name)
    }

    /// The value of a field; `None` when it is absent or `null`.
    fn get(&self, field: &str) -> Option<&Value> {
        self.value.get(field).filter(|value| !value.is_null())
    }

    fn required(&self, field: &str) -> Result<&Value, SettingsError> {
        self.get(field)
            .ok_or_else(|| SettingsError::Missing(self.place(field)))
    }

    fn as_number(&self, field: &str, value: &Value) -> Result<u32, SettingsError> {
        value
            .as_u64()
            .and_then(|number| u32::try_from(number).ok())
            .ok_or_else(|| SettingsError::Malformed(self.place(field), "a whole number from 0"))
    }

    /// A number every task has.
    fn number(&self, field: &str) -> Result<u32, SettingsError> {
        self.as_number(field, self.required(field)?)
    }

    /// A number a task may be without.
    fn optional(&self, field: &str) -> Result<Option<u32>, SettingsError> {
        self.get(field)
            .map(|value| self.as_number(field, value))
            .transpose()
    }

    /// A rule that is off for a task stored before the rule existed.
    fn flag(&self, field: &str) -> Result<bool, SettingsError> {
        self.get(field).map_or(Ok(false), |value| {
            value
                .as_bool()
                .ok_or_else(|| SettingsError::Malformed(self.place(field), "true or false"))
        })
    }
}

/// Reads the stored settings of a task back.
///
/// # Errors
///
/// [`SettingsError`], naming the value, when a value every task has is
/// missing or a value is not of its kind. The caller decides what a task
/// without readable settings does; nothing is filled in here.
pub fn settings_from_json(
    timeouts: &Value,
    retry: &Value,
    priority: i32,
) -> Result<EffectiveSettings, SettingsError> {
    let timeouts = Stored {
        name: "timeouts",
        value: timeouts,
    };
    let retry = Stored {
        name: "retry",
        value: retry,
    };
    let strategy = u8::try_from(retry.number("strategy")?)
        .map(BackoffKind::from_code)
        .map_err(|_| SettingsError::Malformed(retry.place("strategy"), "a strategy code"))?;
    let jitter_factor = retry
        .required("jitter")?
        .as_f64()
        .ok_or_else(|| SettingsError::Malformed(retry.place("jitter"), "a number"))?;
    let non_retryable_codes = retry
        .required("non_retryable_codes")?
        .as_array()
        .and_then(|codes| {
            codes
                .iter()
                .map(|code| code.as_str().map(str::to_owned))
                .collect::<Option<Vec<String>>>()
        })
        .ok_or_else(|| {
            SettingsError::Malformed(retry.place("non_retryable_codes"), "a list of texts")
        })?;
    Ok(EffectiveSettings {
        queue_timeout_secs: timeouts.optional("queue")?,
        assignment_timeout_secs: timeouts.number("assignment")?,
        execution_timeout_secs: timeouts.number("execution")?,
        lease_secs: timeouts.number("lease")?,
        lifetime_timeout_secs: timeouts.optional("lifetime")?,
        retry: RetrySettings {
            max_retries: retry.number("max_retries")?,
            max_liveness_requeues: retry.number("max_liveness_requeues")?,
            strategy,
            base_interval_secs: retry.number("base_interval")?,
            max_interval_secs: retry.number("max_interval")?,
            jitter_factor,
            non_retryable_codes,
        },
        retention_days: timeouts.number("retention_days")?,
        priority: u32::try_from(priority).unwrap_or(0),
        // Tasks stored before these rules existed have none of them.
        registered: timeouts.flag("registered")?,
        worker_lost_ends: timeouts.flag("worker_lost_ends")?,
        worker_cancel: timeouts.flag("worker_cancel")?,
    })
}

/// What the engine reads of one task **before** the decision about it
/// (DESIGN §2.1 and §3.3, prefetch): whose task it is, of which type, in
/// which queue, who created it, who owns it and who holds it. It is what
/// the decision point is told, and nothing more is read: no input, no
/// context and no result of the task.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    /// The task.
    pub id: Uuid,
    /// Tenant the task belongs to.
    pub tenant_id: Uuid,
    /// Registry reference of the type of the task.
    pub type_id: Uuid,
    /// Registry reference of the queue the task is in.
    pub queue_id: Uuid,
    /// Subject that created the task.
    pub created_by: Uuid,
    /// Owner subject of the task, when it has one.
    pub owner_id: Option<Uuid>,
    /// The subject that holds the task, or held it when it ended.
    pub assignee_subject: Option<Uuid>,
}

/// What a register call adds to a draft: the task is written as running,
/// held by the caller, in a worker session of its own (PRD §5.6 Registered
/// Tasks).
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    /// The name of the worker process; with the creator of the draft it is
    /// the worker identity.
    pub worker_id: String,
    /// The session to open. It holds this task only.
    pub session_id: Uuid,
    /// The lease token of the task.
    pub lease_token: Uuid,
    /// Most tasks of the queue that run at once; zero for no limit.
    pub global_limit: u64,
    /// Most tasks of one tenant in the queue that run at once; zero for no
    /// limit.
    pub tenant_limit: u64,
}

/// The session that keeps the lease of a leased task alive.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeldSession {
    /// The session.
    pub session_id: Uuid,
    /// Until when it lives without another heartbeat.
    pub lease_until: OffsetDateTime,
}

/// How a depth limit is spread over counter rows.
///
/// One row per limit would make every create of a tenant wait for the same
/// row. A large limit is therefore split into shards; the shares add up to
/// the limit exactly, so the limit stays exact.
#[must_use]
pub fn shard_shares(limit: u64, max_shards: u16) -> Vec<u32> {
    /// A shard is worth its row only above this many places.
    const MIN_SHARE: u64 = 64;
    let shards = limit
        .div_euclid(MIN_SHARE)
        .clamp(1, u64::from(max_shards.max(1)));
    let base = limit.div_euclid(shards);
    let extra = limit.rem_euclid(shards);
    (0..shards)
        .map(|index| u32::try_from(base + u64::from(index < extra)).unwrap_or(u32::MAX))
        .collect()
}

#[cfg(test)]
#[path = "model_tests.rs"]
mod model_tests;

/// The stored form of a task error.
#[must_use]
pub fn error_to_json(error: &TaskError) -> Value {
    serde_json::json!({
        "domain": error.domain,
        "code": error.code,
        "message": error.message,
        "retryable": error.retryable,
        "fault": error.fault.as_str(),
        "details": error.details,
    })
}

/// Reads a stored task error; `None` when the stored form cannot be read.
#[must_use]
pub fn error_from_json(stored: &Value) -> Option<TaskError> {
    let text = |key: &str| stored.get(key).and_then(Value::as_str).map(str::to_owned);
    Some(TaskError {
        domain: text("domain")?,
        code: text("code")?,
        message: text("message").unwrap_or_default(),
        retryable: stored
            .get("retryable")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        fault: Fault::parse(
            stored
                .get("fault")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        ),
        details: stored
            .get("details")
            .filter(|details| !details.is_null())
            .cloned(),
    })
}

/// The stored form of the warnings of a result.
#[must_use]
pub fn warnings_to_json(warnings: &[TaskWarning]) -> Value {
    warnings
        .iter()
        .map(|warning| serde_json::json!({"code": warning.code, "message": warning.message}))
        .collect()
}

/// Reads stored warnings; entries that cannot be read are left out.
#[must_use]
pub fn warnings_from_json(stored: &Value) -> Vec<TaskWarning> {
    let text = |entry: &Value, key: &str| entry.get(key).and_then(Value::as_str).map(str::to_owned);
    stored
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    Some(TaskWarning {
                        code: text(entry, "code")?,
                        message: text(entry, "message").unwrap_or_default(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}
