//! The store of worker calls as the services see it.

use async_trait::async_trait;
use serde_json::Value;
use task_engine_sdk::{TaskEntry, TaskError, TaskResultCode, TaskState, TaskWarning};
use time::OffsetDateTime;
use toolkit_db::secure::DBRunner;
use toolkit_macros::domain_model;
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::{EntryDraft, StoreError};
use crate::domain::events::Actor;
use crate::domain::tasks::model::{Placement, TaskRecord};
use crate::domain::waits::Park;

/// A task after a write that ended it or took it from its worker, and what
/// that write means for the claims that wait on its queue.
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
pub struct Departed {
    /// The task as the write left it.
    pub record: TaskRecord,
    /// Whether the write gave a concurrency slot back to the queue. `false`
    /// for a task that held none: a task no worker held, and every task of
    /// a queue without concurrency limits.
    pub slot_freed: bool,
}

impl Departed {
    /// Whether a claim that waits on the queue may now get a task it could
    /// not get before: a slot is free, or the task itself is queued again.
    /// Only then is a ready signal worth its cost (DESIGN §3.2).
    #[must_use]
    pub fn wakes_claims(&self) -> bool {
        self.slot_freed || self.record.state == TaskState::Queued
    }
}

/// What proves that a write comes from the worker that holds the task.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fence {
    /// The task.
    pub task_id: Uuid,
    /// The token of the claim.
    pub lease_token: Uuid,
    /// The subject of the worker.
    pub subject: Uuid,
}

/// How a task ends.
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
pub struct Ending {
    /// The terminal state.
    pub state: TaskState,
    /// The result code.
    pub code: TaskResultCode,
    /// Output.
    pub output: Option<Value>,
    /// The error, for a failure.
    pub error: Option<TaskError>,
    /// Warnings.
    pub warnings: Vec<TaskWarning>,
    /// Who ended the task.
    pub actor: Actor,
    /// The deadline that ended the task, for a timeout.
    pub timed_out: Option<&'static str>,
    /// The worker ended the task as cancelled and nobody had asked for a
    /// cancel.
    pub own_cancel: bool,
    /// Time of the end.
    pub now: OffsetDateTime,
}

/// How a leased task goes back to the queue.
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
pub struct Requeue {
    /// Do not offer the task again before this many seconds passed.
    pub delay_secs: Option<u32>,
    /// Short machine-readable cause, for the history.
    pub cause: &'static str,
    /// The words of the caller, for the history.
    pub reason: Option<String>,
    /// Who gave the task back.
    pub actor: Actor,
    /// `true` when the task is taken from a worker that is gone: it counts
    /// against the budget of such requeues and starts a new attempt.
    pub liveness_failure: bool,
    /// The wait group the task is parked on. The task becomes `waiting`
    /// instead of going back to its queue.
    pub park: Option<Park>,
    /// The failure the task is tried again after. It uses one retry and
    /// starts a new attempt.
    pub retry_error: Option<TaskError>,
    /// Most queued tasks of the tenant in the queue; zero for no limit.
    pub queued_limit: u64,
    /// Most deferred tasks of the tenant; zero for no limit.
    pub deferred_limit: u64,
    /// Time of the release.
    pub now: OffsetDateTime,
}

/// The lease of a task, read without a caller's scope.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseView {
    /// The token of the current claim.
    pub lease_token: Option<Uuid>,
    /// The subject that holds the task.
    pub assignee_subject: Option<Uuid>,
    /// The state.
    pub state: TaskState,
    /// Tenant the task belongs to.
    pub tenant_id: Uuid,
    /// Registry reference of the queue of the task.
    pub queue_id: Uuid,
    /// Registry reference of the type of the task.
    pub type_id: Uuid,
    /// Subject that created the task.
    pub created_by: Uuid,
    /// Owner subject of the task, when it has one.
    pub owner_id: Option<Uuid>,
}

/// What became of a progress report that was to be written.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressSaved {
    /// The report is stored.
    Written,
    /// The task has this report or a later one already. Nothing was
    /// written, and nothing is left to write.
    Superseded,
    /// The fence matches no task the scope covers: the lease is over.
    NotHeld,
}

impl LeaseView {
    /// Whether the lease is still the one the fence names.
    #[must_use]
    pub fn held_by(&self, fence: &Fence) -> bool {
        self.state.is_leased()
            && self.lease_token == Some(fence.lease_token)
            && self.assignee_subject == Some(fence.subject)
    }
}

/// What a worker is asked to do with a task it holds.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseFlags {
    /// A pause waits for the worker.
    pub pause_requested: bool,
    /// A cancel waits for the worker.
    pub cancel_requested: bool,
}

/// The answer of the store to a heartbeat.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Beat {
    /// Until when the session and its leases live without another heartbeat.
    pub lease_until: OffsetDateTime,
    /// The lease of the session, in seconds.
    pub lease_secs: u32,
    /// Per lease of the request, in request order: its flags, or `None`
    /// when the lease is lost.
    pub leases: Vec<(Uuid, Option<LeaseFlags>)>,
}

/// Writes of a worker on the tasks it holds.
///
/// `scope` is the caller's and is part of every guarded write. `engine` is
/// the scope for the rows around the task that the task does not choose:
/// the counters of its tenant and its history. A request path gives the
/// tenants of its caller there (`tenant_rows`); the engine's own work
/// (timers, scans, the path that takes a task from a worker without
/// access) gives the engine scope. The tables without a tenant (worker
/// sessions, the queue-wide slots) take no scope of a caller: the store
/// names its own for them (`untenanted_scope`).
#[async_trait]
pub trait WorkStore: Send + Sync {
    /// The task, as the scope shows it.
    async fn task<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
    ) -> Result<Option<TaskRecord>, StoreError>;

    /// `claimed` to `running`. `None` when the fence matches no task. A
    /// task the same lease already started is returned as it is.
    async fn start<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        fence: &Fence,
        default_execution_secs: u32,
        now: OffsetDateTime,
    ) -> Result<Option<TaskRecord>, StoreError>;

    /// Ends a leased task. [`StoreError::LostRace`] when the fence matches
    /// no task; the transaction must then be rolled back.
    async fn finish<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        fence: &Fence,
        ending: &Ending,
    ) -> Result<Departed, StoreError>;

    /// Gives a leased task back. [`StoreError::LostRace`] when the fence
    /// matches no task; the transaction must then be rolled back.
    async fn release<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        fence: &Fence,
        requeue: &Requeue,
    ) -> Result<Departed, StoreError>;

    /// Adds an entry to a task the fence holds. `None` when the fence
    /// matches no task.
    async fn add_entry<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        fence: &Fence,
        draft: &EntryDraft,
    ) -> Result<Option<TaskEntry>, StoreError>;

    /// Writes a progress report of a task the fence holds, made at
    /// `reported_at`. A report is written only over an earlier one: the
    /// nodes of a cluster each hold the reports that came through them,
    /// and none of them may put an older report over a later one.
    async fn save_progress<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        fence: &Fence,
        progress: &Value,
        reported_at: OffsetDateTime,
    ) -> Result<ProgressSaved, StoreError>;

    /// Whose task it is and where, live or finished, for the question to
    /// the decision point. Only the columns of [`Placement`] are read.
    async fn placement<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        task_id: Uuid,
    ) -> Result<Option<Placement>, StoreError>;

    /// Whether the type of the task says that it must not run again when
    /// its worker is lost (`worker_lost_ends`). Read from the settings in
    /// the row of the task alone: no payload leaves the database. `false`
    /// for a task that is not there or whose settings cannot be read.
    async fn ends_when_worker_lost<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        task_id: Uuid,
    ) -> Result<bool, StoreError>;

    /// The lease of a task, whatever the caller may see.
    async fn lease_view<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        task_id: Uuid,
    ) -> Result<Option<LeaseView>, StoreError>;

    /// Renews a session and reports the state of the leases listed. `None`
    /// when the session expired or belongs to another worker.
    async fn heartbeat<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        session_id: Uuid,
        worker_subject: Uuid,
        leases: &[Fence],
        now: OffsetDateTime,
    ) -> Result<Option<Beat>, StoreError>;
}
