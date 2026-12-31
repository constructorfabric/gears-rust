//! Transport-agnostic models of the Task Engine.
//!
//! No type here has serialization attributes. REST DTOs live in the gear crate
//! and in the REST client.

use std::time::Duration;

use serde_json::Value;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::enums::{
    BackoffKind, CancelMode, DependencyMode, DetailLevel, Fault, PredecessorFailureAction,
    QueueKind, QueueOrder, SearchOrder, TaskEventType, TaskResultCode, TaskState, Urgency,
};

// ---------------------------------------------------------------------------
// Task definition
// ---------------------------------------------------------------------------

/// How a failed task is retried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Retryable failures allowed before the task fails for good.
    pub max_retries: u32,
    /// The shape of the delay.
    pub backoff: BackoffKind,
    /// The base delay.
    pub base_delay: Duration,
    /// The longest delay.
    pub max_delay: Duration,
    /// Add a random part to each delay.
    pub jitter: bool,
}

/// Timeouts of one task. A `None` field takes the value of the task type, then
/// of the queue, then the global default.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Timeouts {
    /// Longest time in `queued`. Paused time and time in a held queue do not count.
    pub queue: Option<Duration>,
    /// Longest time from claim to start.
    pub assignment: Option<Duration>,
    /// Longest time of one run, from start to end.
    pub execution: Option<Duration>,
    /// Longest life of the task, from creation.
    pub lifetime: Option<Duration>,
}

/// The parent of a new task (p2). Only the worker that runs the parent can
/// create its children, so the parent's lease token is required.
///
/// `Debug` does not print the token, so a [`NewTask`] can be printed.
#[derive(Clone, PartialEq, Eq)]
pub struct ParentLink {
    /// The parent task.
    pub parent_task_id: Uuid,
    /// The lease token the caller holds on the parent. Never log it.
    pub parent_lease_token: Uuid,
}

impl std::fmt::Debug for ParentLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParentLink")
            .field("parent_task_id", &self.parent_task_id)
            .field(
                "parent_lease_token",
                &format_args!("{}", crate::lease::REDACTED),
            )
            .finish()
    }
}

/// One predecessor of a new task (p2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Predecessor {
    /// The task that must settle first.
    pub task_id: Uuid,
    /// What happens when it fails.
    pub on_failure: PredecessorFailureAction,
}

/// The predecessors of a new task (p2). They are fixed at creation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Predecessors {
    /// How they combine.
    pub mode: DependencyMode,
    /// The predecessor tasks.
    pub tasks: Vec<Predecessor>,
}

/// A request to create a task.
#[derive(Debug, Clone, PartialEq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent field of the task contract"
)]
pub struct NewTask {
    /// GTS identifier of the task type.
    pub task_type: String,
    /// GTS identifier of the queue; `None` takes the type's default queue.
    pub queue: Option<String>,
    /// The caller's key for a duplicate-safe create. Required unless the task
    /// type derives its own identity.
    pub idempotency_key: Option<String>,
    /// Input of the task; validated against the type's input schema.
    pub input: Value,
    /// A short display name.
    pub name: Option<String>,
    /// The subject the task belongs to, when it is not the creator.
    pub owner_id: Option<Uuid>,
    /// `critical` needs the `expedite` action.
    pub urgency: Urgency,
    /// Lower is served first; `None` takes the default.
    pub priority: Option<i32>,
    /// Do not start before this time.
    pub run_after: Option<OffsetDateTime>,
    /// `false` makes `requested` and `graceful` cancels fail.
    pub cancellable: bool,
    /// Overrides the retry policy of the task type.
    pub retry_policy: Option<RetryPolicy>,
    /// Overrides timeouts of the task type.
    pub timeouts: Timeouts,
    /// Raise `slaBreached` when the task is not finished by this time.
    pub sla_deadline: Option<OffsetDateTime>,
    /// The parent task (p2).
    pub parent: Option<ParentLink>,
    /// The task cannot complete while a child is not terminal (p2).
    pub wait_for_children: bool,
    /// Cancelling the task cancels its children (p2).
    pub propagate_cancel: bool,
    /// Tasks that must settle first (p2).
    pub predecessors: Option<Predecessors>,
    /// The most children that may be active at once (p2).
    pub max_active_children: Option<u32>,
}

impl NewTask {
    /// A request with the defaults of every optional field.
    #[must_use]
    pub fn new(task_type: impl Into<String>, input: Value) -> Self {
        Self {
            task_type: task_type.into(),
            queue: None,
            idempotency_key: None,
            input,
            name: None,
            owner_id: None,
            urgency: Urgency::Normal,
            priority: None,
            run_after: None,
            cancellable: true,
            retry_policy: None,
            timeouts: Timeouts::default(),
            sla_deadline: None,
            parent: None,
            wait_for_children: false,
            propagate_cancel: true,
            predecessors: None,
            max_active_children: None,
        }
    }

    /// Sets the idempotency key.
    #[must_use]
    pub fn idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }

    /// Sets the queue.
    #[must_use]
    pub fn queue(mut self, queue: impl Into<String>) -> Self {
        self.queue = Some(queue.into());
        self
    }

    /// `true` if the request uses a field of a later phase. The p1 engine
    /// rejects such a request with `FEATURE_NOT_AVAILABLE`.
    #[must_use]
    pub fn uses_later_phase_fields(&self) -> bool {
        self.parent.is_some() || self.predecessors.is_some() || self.max_active_children.is_some()
    }
}

/// The answer of a create.
#[derive(Debug, Clone, PartialEq)]
pub enum CreateTaskOutcome {
    /// A new task was stored.
    Created(Box<Task>),
    /// The same request was sent before; this is the task it created.
    Existing(Box<Task>),
}

impl CreateTaskOutcome {
    /// The task, new or existing.
    #[must_use]
    pub fn task(&self) -> &Task {
        match self {
            Self::Created(t) | Self::Existing(t) => t,
        }
    }

    /// The task, new or existing.
    #[must_use]
    pub fn into_task(self) -> Task {
        match self {
            Self::Created(t) | Self::Existing(t) => *t,
        }
    }

    /// `true` for a replay of an earlier create.
    #[must_use]
    pub const fn is_replay(&self) -> bool {
        matches!(self, Self::Existing(_))
    }
}

// ---------------------------------------------------------------------------
// Task
// ---------------------------------------------------------------------------

/// A structured error of a task.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskError {
    /// The domain that defines `code`, for example a gear name.
    pub domain: String,
    /// A stable code inside the domain.
    pub code: String,
    /// A text for people.
    pub message: String,
    /// `true` if the task may run again.
    pub retryable: bool,
    /// Whose fault the failure is.
    pub fault: Fault,
    /// More data about the failure.
    pub details: Option<Value>,
}

/// A warning of a task that completed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskWarning {
    /// A stable code.
    pub code: String,
    /// A text for people.
    pub message: String,
}

/// Code of the warning that carries the reason of a cancel a worker
/// reports itself ([`TaskResult::cancelled_by_worker`]).
pub const WORKER_CANCEL_CODE: &str = "CANCELLED_BY_WORKER";

/// The result of a terminal task, and what a worker reports at completion.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskResult {
    /// The result code.
    pub code: TaskResultCode,
    /// Output; validated against the type's output schema.
    pub output: Option<Value>,
    /// The error, for a failure.
    pub error: Option<TaskError>,
    /// Warnings.
    pub warnings: Vec<TaskWarning>,
}

impl TaskResult {
    /// A success with an optional output.
    #[must_use]
    pub const fn success(output: Option<Value>) -> Self {
        Self {
            code: TaskResultCode::Success,
            output,
            error: None,
            warnings: Vec::new(),
        }
    }

    /// A cancel the worker reports itself, when nobody asked the engine
    /// to cancel the task: the work was stopped at its own end. The engine
    /// accepts it only for a task type that sets `worker_cancel: allowed`.
    /// The reason is kept as a warning with the code
    /// [`WORKER_CANCEL_CODE`].
    #[must_use]
    pub fn cancelled_by_worker(reason: impl Into<String>) -> Self {
        Self {
            code: TaskResultCode::Cancelled,
            output: None,
            error: None,
            warnings: vec![TaskWarning {
                code: WORKER_CANCEL_CODE.to_owned(),
                message: reason.into(),
            }],
        }
    }

    /// A failure.
    #[must_use]
    pub const fn error(error: TaskError) -> Self {
        Self {
            code: TaskResultCode::Error,
            output: None,
            error: Some(error),
            warnings: Vec::new(),
        }
    }
}

/// Progress of a running task.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Progress {
    /// 0 to 100.
    pub percent: u8,
    /// The latest milestone.
    pub milestone: Option<String>,
    /// Units done.
    pub completed: Option<u64>,
    /// Units in total.
    pub total: Option<u64>,
    /// The current stage.
    pub stage: Option<String>,
    /// When the worker expects to finish.
    pub eta: Option<OffsetDateTime>,
    /// When the worker reported this.
    pub reported_at: Option<OffsetDateTime>,
}

/// Who paused a task, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PauseInfo {
    /// The task whose pause call set the flag: the task itself or an ancestor.
    pub root_id: Uuid,
    /// When.
    pub paused_at: OffsetDateTime,
    /// By whom.
    pub paused_by: Uuid,
    /// Why.
    pub reason: String,
}

/// The current worker of a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assignment {
    /// The subject that holds the lease.
    pub assignee_subject: Uuid,
    /// The worker process of that subject.
    pub worker_id: String,
    /// When the task was claimed.
    pub claimed_at: OffsetDateTime,
    /// The fence for systems outside the engine.
    pub lease_epoch: i64,
}

/// A task.
#[derive(Debug, Clone, PartialEq)]
#[allow(
    clippy::struct_excessive_bools,
    clippy::struct_field_names,
    reason = "the fields mirror the task contract, `task_type` included"
)]
pub struct Task {
    /// The task ID. Opaque: do not read anything from its bits.
    pub id: Uuid,
    /// GTS identifier of the task type.
    pub task_type: String,
    /// GTS identifier of the queue the task is in now.
    pub queue: String,
    /// The tenant that owns the task.
    pub owner_tenant_id: Uuid,
    /// The owner subject, if set.
    pub owner_id: Option<Uuid>,
    /// The subject that created the task.
    pub created_by: Uuid,
    /// The display name.
    pub name: Option<String>,
    /// The state.
    pub state: TaskState,
    /// The urgency.
    pub urgency: Urgency,
    /// Lower is served first.
    pub priority: i32,
    /// `false` makes `requested` and `graceful` cancels fail.
    pub cancellable: bool,
    /// A cancel was requested and the worker has not ended the task yet.
    pub cancel_requested: bool,
    /// Set while the task is paused, or while a pause waits for its worker.
    pub pause: Option<PauseInfo>,
    /// How many times the task was claimed.
    pub attempt: u32,
    /// Retryable failures used.
    pub retry_count: u32,
    /// Set only in `scheduled`.
    pub run_after: Option<OffsetDateTime>,
    /// The SLA deadline.
    pub sla_deadline: Option<OffsetDateTime>,
    /// The parent task (p2).
    pub parent_task_id: Option<Uuid>,
    /// The task cannot complete while a child is not terminal (p2).
    pub wait_for_children: bool,
    /// Cancelling the task cancels its children (p2).
    pub propagate_cancel: bool,
    /// The child limit (p2).
    pub max_active_children: Option<u32>,
    /// The current worker; `None` when no lease is live.
    pub assignment: Option<Assignment>,
    /// Input; `None` at detail levels that leave payloads out.
    pub input: Option<Value>,
    /// Context saved by the worker.
    pub context: Option<Value>,
    /// The latest progress.
    pub progress: Option<Progress>,
    /// The result; set only for a terminal task.
    pub result: Option<TaskResult>,
    /// When the task was created.
    pub created_at: OffsetDateTime,
    /// When the task last changed.
    pub updated_at: OffsetDateTime,
    /// When the task reached its terminal state.
    pub terminal_at: Option<OffsetDateTime>,
}

// ---------------------------------------------------------------------------
// Owner and admin calls
// ---------------------------------------------------------------------------

/// A cancel request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelRequest {
    /// How to treat a task that a worker holds.
    pub mode: CancelMode,
    /// Why; written to the history.
    pub reason: Option<String>,
}

/// The notes of a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskNotes {
    /// The text.
    pub text: String,
    /// Increases with every edit.
    pub version: u64,
    /// Who wrote the current text.
    pub updated_by: Uuid,
    /// When.
    pub updated_at: OffsetDateTime,
}

/// An edit of the notes of a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotesUpdate {
    /// The new text.
    pub text: String,
    /// The version the caller read; a mismatch gives `CONCURRENT_MODIFICATION`.
    pub expected_version: u64,
}

/// What a resource gear asks about a task (action `lookup`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookupRequest {
    /// The task.
    pub task_id: Uuid,
    /// The lease epoch the worker presented.
    pub lease_epoch: i64,
    /// The subject of the worker that made the call.
    pub worker_subject: Uuid,
}

/// One creator check and its verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedAction {
    /// The resource type (GTS identifier).
    pub resource_type: String,
    /// The resource ID.
    pub resource_id: String,
    /// The action the creator may perform on it.
    pub action: String,
}

/// The answer to a lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskLookup {
    /// `true` if the task is running, the worker holds its lease, and the epoch matches.
    pub active: bool,
    /// The subject that created the task.
    pub created_by: Uuid,
    /// The owner subject, if set.
    pub owner_id: Option<Uuid>,
    /// The tenant that owns the task.
    pub owner_tenant_id: Uuid,
    /// What the creator was verified to be allowed to do.
    pub verified_actions: Vec<VerifiedAction>,
    /// Until when the creator checks count.
    pub verified_until: Option<OffsetDateTime>,
}

// ---------------------------------------------------------------------------
// Entries, events, paging
// ---------------------------------------------------------------------------

/// A new task entry.
#[derive(Debug, Clone, PartialEq)]
pub struct NewEntry {
    /// GTS identifier of the entry type.
    pub entry_type: String,
    /// The data; validated against the entry type's schema.
    pub data: Value,
}

/// An immutable record of the execution of a task.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskEntry {
    /// The entry ID.
    pub id: Uuid,
    /// The task.
    pub task_id: Uuid,
    /// GTS identifier of the entry type.
    pub entry_type: String,
    /// The data.
    pub data: Value,
    /// The attempt the entry was written in.
    pub attempt: u32,
    /// Who wrote it.
    pub created_by: Uuid,
    /// When.
    pub created_at: OffsetDateTime,
}

/// One event in the history of a task.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskEvent {
    /// A stable unique ID of the event.
    pub id: Uuid,
    /// The task.
    pub task_id: Uuid,
    /// The position of the event in the history of the task.
    pub sequence: u64,
    /// The type.
    pub event_type: TaskEventType,
    /// Who caused it; `None` for the engine.
    pub actor: Option<Uuid>,
    /// When.
    pub occurred_at: OffsetDateTime,
    /// The payload of the event type.
    pub data: Value,
}

/// A page request with a keyset cursor.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PageRequest {
    /// The cursor of the previous page; `None` for the first page. A
    /// cursor of a search reads on in the order and under the filter of
    /// the search that made it.
    pub cursor: Option<String>,
    /// The most items wanted; `None` takes the default. The engine cuts
    /// it to its own limit, see [`Page::limit`]; a search refuses zero.
    pub limit: Option<u32>,
}

/// One page of a list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page<T> {
    /// The items.
    pub items: Vec<T>,
    /// The cursor of the next page; `None` on the last page.
    pub next_cursor: Option<String>,
    /// The size of a page the engine read with: what the request asked
    /// for, cut to the limit of the engine, or its default.
    pub limit: u32,
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

/// A search for tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchQuery {
    /// An `OData` `$filter` on standard task fields.
    pub filter: Option<String>,
    /// The sort order of the first page. A page after it is read in the
    /// order of its cursor, whatever is named here.
    pub order: SearchOrder,
    /// Start of the time range; `None` takes the default window.
    pub from: Option<OffsetDateTime>,
    /// End of the time range; `None` means now.
    pub to: Option<OffsetDateTime>,
    /// How much of each task to return.
    pub detail: DetailLevel,
    /// Paging.
    pub page: PageRequest,
}

impl Default for SearchQuery {
    fn default() -> Self {
        Self {
            filter: None,
            order: SearchOrder::CreatedDesc,
            from: None,
            to: None,
            detail: DetailLevel::Short,
            page: PageRequest::default(),
        }
    }
}

/// The answer of a count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskCount {
    /// The number of tasks, at most the count cap.
    pub count: u64,
    /// `true` if there are more tasks than the cap.
    pub capped: bool,
}

// ---------------------------------------------------------------------------
// Queues
// ---------------------------------------------------------------------------

/// A hold on a queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueHold {
    /// When the queue was held.
    pub held_at: OffsetDateTime,
    /// By whom.
    pub held_by: Uuid,
    /// Why.
    pub reason: String,
}

/// The number of tasks of a queue in one state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StateCount {
    /// The state.
    pub state: TaskState,
    /// How many tasks.
    pub count: u64,
}

/// What a queue looks like now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueInfo {
    /// GTS identifier of the queue.
    pub id: String,
    /// The kind.
    pub kind: QueueKind,
    /// The dispatch order.
    pub order: QueueOrder,
    /// Tasks in `queued`.
    pub depth: u64,
    /// Tasks in `claimed` or `running`.
    pub running: u64,
    /// The most tasks that may run at once; `None` for no limit.
    pub max_concurrency: Option<u32>,
    /// The most tasks one tenant may run at once.
    pub max_concurrency_per_tenant: Option<u32>,
    /// The most queued tasks; `None` for no limit.
    pub max_depth: Option<u64>,
    /// The most queued tasks of one tenant.
    pub max_depth_per_tenant: Option<u64>,
    /// Tasks per state.
    pub states: Vec<StateCount>,
    /// The hold, if the queue is held.
    pub hold: Option<QueueHold>,
    /// The task domains the queue has tasks in.
    pub domains: Vec<String>,
}

// ---------------------------------------------------------------------------
// Worker calls
// ---------------------------------------------------------------------------

/// A voluntary release of a task.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReleaseRequest {
    /// Do not offer the task again before this delay passed.
    pub delay: Option<Duration>,
    /// Why; written to the history.
    pub reason: Option<String>,
}

/// What a heartbeat says about one lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseStatus {
    /// The lease is live.
    Active {
        /// A pause waits for the worker: give the task back when it is safe.
        pause_requested: bool,
        /// A cancel waits for the worker: stop and complete with `cancelled`.
        cancel_requested: bool,
    },
    /// The lease is gone. Stop the work.
    Lost,
}

/// The lease of one task in a heartbeat answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseHeartbeat {
    /// The task.
    pub task_id: Uuid,
    /// Its state.
    pub status: LeaseStatus,
}

/// The longest time a claim can wait at the engine for a task.
///
/// The engine cannot be set to let a claim wait longer
/// (`claim_max_wait_secs`), and the route of a claim gives it this time and
/// a margin. The REST client of the SDK gives a claim its own timeout and
/// this time on top, so the two ends agree on how long a claim may take.
pub const CLAIM_WAIT_MAX: std::time::Duration = std::time::Duration::from_mins(1);

/// The longest time an engine can tell a worker to stay away after a claim
/// that found nothing (`retry_after`). The engine cannot be set to advise
/// more: its setting `claim_idle_retry_after_secs` is at most 250, and
/// the advice is that time and up to a fifth more. A worker of the SDK
/// waits no longer than this whatever an answer says.
pub const CLAIM_RETRY_AFTER_MAX: std::time::Duration = std::time::Duration::from_mins(5);

/// The most leases a worker of the SDK sends in one heartbeat by default.
/// The engine takes at least this many: its `heartbeat_batch_max` cannot
/// be set lower.
///
/// It is here and not in the worker module because the engine checks its
/// own limit against it, and the engine is built without the worker.
pub const HEARTBEAT_BATCH: usize = 500;

/// The answer of a heartbeat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeartbeatOutcome {
    /// Until when the session and its leases live without another heartbeat.
    pub session_deadline: OffsetDateTime,
    /// How often the engine wants a heartbeat of this session: a third of
    /// its lease, and at least one second. A worker beats at least that
    /// often. It is a length of time, so it does not depend on the clocks
    /// of the worker and the engine showing the same time, as
    /// `session_deadline` does. `None` only from an engine that does not
    /// say; this engine always does.
    pub heartbeat_interval: Option<std::time::Duration>,
    /// One entry per lease in the request.
    pub leases: Vec<LeaseHeartbeat>,
}
