//! The task store as the services see it.

use async_trait::async_trait;
use task_engine_sdk::{CancelMode, TaskEntry, TaskNotes, WaitConditionInfo};
use time::OffsetDateTime;
use toolkit_db::secure::{DBRunner, ScopeError};
use toolkit_macros::domain_model;
use toolkit_security::AccessScope;

use crate::domain::authz::TaskScopes;
use uuid::Uuid;

use crate::domain::error::{DepthDimension, DomainError};
use crate::domain::events::{Actor, EventRecord};
use crate::domain::repos::Departed;
use crate::domain::search::SearchPlan;
use crate::domain::tasks::model::{HeldSession, Placement, Registration, TaskDraft, TaskRecord};

/// Why the store did not do what was asked.
#[domain_model]
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// A depth counter is full. The transaction must be rolled back.
    #[error("the depth limit {} is reached", .0.as_str())]
    DepthLimit(DepthDimension),
    /// The task changed, or its lease ended, between the plan and the
    /// guarded write. The transaction must be rolled back.
    #[error("the task changed under the write")]
    LostRace,
    /// The payload would pass the size limit.
    #[error("the payload is {size} bytes, above the limit of {limit}")]
    TooLarge {
        /// Size in bytes of JSON.
        size: usize,
        /// The limit.
        limit: usize,
    },
    /// The worker session ended while the claim ran. The transaction must
    /// be rolled back.
    #[error("the worker session expired")]
    SessionExpired,
    /// A part of the engine the write needs is not ready yet. The
    /// transaction must be rolled back; the caller may try again.
    #[error("{0} is not ready yet")]
    Unavailable(&'static str),
    /// A concurrency limit of the queue leaves no place for a task that
    /// must run now. The transaction must be rolled back.
    #[error("the queue has no free concurrency slot")]
    NoSlot,
    /// The queue is on hold. The transaction must be rolled back.
    #[error("the queue is on hold")]
    QueueHeld,
    /// The cursor of a page was not made by this engine.
    #[error("the cursor is not valid")]
    InvalidCursor,
    /// The database rolled the transaction back because another
    /// transaction was in its way: a deadlock, a serialization failure, a
    /// busy `SQLite`. Nothing was written, and the whole transaction may
    /// run again.
    #[error("the database gave the transaction up for another writer")]
    Contention,
    /// The database could not be reached: no connection was free in time,
    /// the connection was lost, or the database takes no statement now.
    /// The transaction was rolled back or never opened. Told apart from a
    /// failure by `infra::storage::contention`, which logs the cause.
    #[error("the database could not be reached")]
    Unreachable,
    /// The database failed, or the scope does not allow the statement.
    /// Made from a [`ScopeError`] by `infra::storage::contention`, which
    /// tells [`StoreError::Contention`] apart first.
    #[error("storage: {0}")]
    Scope(#[source] ScopeError),
    /// Stored data cannot be read or written; the source says why.
    #[error("storage: {0}")]
    Failed(#[source] Box<dyn std::error::Error + Send + Sync>),
}

impl From<StoreError> for DomainError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::DepthLimit(dimension) => Self::DepthLimit {
                dimension,
                retry_after_secs: 0,
            },
            StoreError::SessionExpired => Self::SessionExpired,
            StoreError::NoSlot => Self::ConcurrencyLimit {
                retry_after_secs: 0,
            },
            StoreError::QueueHeld => Self::InvalidState(
                "the queue is on hold: a task cannot be registered in it now".to_owned(),
            ),
            StoreError::LostRace => Self::LeaseLost,
            StoreError::TooLarge { size, limit } => Self::PayloadTooLarge {
                field: "output",
                size,
                limit,
            },
            StoreError::InvalidCursor => Self::invalid("cursor", "is not a valid cursor"),
            StoreError::Unavailable(what) => Self::Unavailable(what.to_owned()),
            StoreError::Contention => Self::Contention,
            StoreError::Unreachable => Self::DatabaseUnavailable,
            StoreError::Scope(source) => Self::Internal(format!("storage: {source}")),
            StoreError::Failed(source) => Self::Internal(format!("storage: {source}")),
        }
    }
}

/// How a failed task is put back into its queue by hand.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reenqueue {
    /// Who asked for it.
    pub actor: Actor,
    /// Most queued tasks of the tenant in the queue; zero for no limit.
    pub queued_limit: u64,
    /// The creator's authority, when the retry proved it again.
    pub authority: Option<serde_json::Value>,
    /// Time of the retry.
    pub now: OffsetDateTime,
}

/// How a deferred task enters its queue.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    /// Why the task enters now, for the history.
    pub reason: &'static str,
    /// Who made it enter.
    pub actor: Actor,
    /// Most queued tasks of the tenant in the queue; zero for no limit.
    pub queued_limit: u64,
    /// Whether the pause of the task ends with this move.
    pub clear_pause: bool,
    /// Time of the move.
    pub now: OffsetDateTime,
}

/// A cancel of one task.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cancel {
    /// How hard to cancel.
    pub mode: CancelMode,
    /// Why, in the caller's words.
    pub reason: Option<String>,
    /// Who cancels.
    pub actor: Actor,
    /// Time a graceful cancel gives the worker, in seconds.
    pub grace_secs: u32,
    /// Time of the cancel.
    pub now: OffsetDateTime,
}

/// A pause of one task.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pause {
    /// Why, in the caller's words.
    pub reason: String,
    /// Who pauses.
    pub subject: Uuid,
    /// Most deferred tasks of the tenant; zero for no limit.
    pub deferred_limit: u64,
    /// Time of the pause.
    pub now: OffsetDateTime,
}

/// The end of a pause.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unpause {
    /// Why, in the caller's words.
    pub reason: String,
    /// Who resumes.
    pub actor: Actor,
    /// Most queued tasks of the tenant in the queue; zero for no limit.
    pub queued_limit: u64,
    /// Time of the resume.
    pub now: OffsetDateTime,
}

/// A write of the notes of a task.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotesWrite {
    /// The new text.
    pub text: String,
    /// The version the writer read; zero for a task without notes.
    pub expected_version: u64,
    /// Who writes.
    pub subject: Uuid,
    /// Tenant of the task.
    pub tenant_id: Uuid,
    /// Time of the write.
    pub now: OffsetDateTime,
}

/// An entry a worker adds to its task.
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
pub struct EntryDraft {
    /// GTS identifier of the entry type.
    pub entry_type: String,
    /// Registry reference of the entry type.
    pub type_uuid: Uuid,
    /// The entry itself.
    pub data: serde_json::Value,
    /// Time of the entry.
    pub now: OffsetDateTime,
}

/// The outcome of a create.
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
pub enum Created {
    /// The task was written.
    New(Box<TaskRecord>),
    /// The identity of the create is taken; nothing was written.
    Duplicate {
        /// The task that holds the identity.
        task_id: Uuid,
        /// Fingerprint of the request that created it.
        request_hash: Option<Vec<u8>>,
    },
}

/// Reads and writes tasks.
///
/// Every method runs on the connection it is given, so the caller decides
/// the transaction; every statement is limited by `scope`.
#[async_trait]
pub trait TaskStore: Send + Sync {
    /// Writes a new task with its first event, in this order: identity,
    /// depth counter, task rows, event. A taken identity writes nothing.
    /// `engine` is the scope for the depth counters of the tenant: a
    /// request path gives the tenants of its caller (`tenant_rows`). The
    /// hold of the queue, read for the queue timeout of the task, has no
    /// tenant and is read under the store's own scope.
    async fn create<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        draft: &TaskDraft,
    ) -> Result<Created, StoreError>;

    /// Writes a new task that already runs, held by its creator: identity,
    /// concurrency slots, task rows, the session of the task, and the
    /// events created, claimed and started. A taken identity writes
    /// nothing. [`StoreError::QueueHeld`] and [`StoreError::NoSlot`] when
    /// the task may not run now; the transaction must then be rolled back.
    async fn register<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        draft: &TaskDraft,
        registration: &Registration,
    ) -> Result<Created, StoreError>;

    /// The session that keeps the lease of a task alive; `None` for a task
    /// that holds no lease, or whose session is over.
    async fn held_session<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        task_id: Uuid,
        now: OffsetDateTime,
    ) -> Result<Option<HeldSession>, StoreError>;

    /// Whose task it is and where, live or finished, for the question to
    /// the decision point. Only the columns of [`Placement`] are read: no
    /// payload leaves the database.
    async fn placement<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        id: Uuid,
    ) -> Result<Option<Placement>, StoreError>;

    /// Reads a task, live or finished.
    async fn find<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        id: Uuid,
    ) -> Result<Option<TaskRecord>, StoreError>;

    /// Reads one page of a task's history, oldest first, with the cursor
    /// of the next page and the size of a page it read with.
    async fn events<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<(Vec<EventRecord>, Option<String>, u32), StoreError>;

    /// Cancels a live task. [`StoreError::LostRace`] when the task is not
    /// live or changed meanwhile; the transaction must then be rolled back.
    async fn cancel<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        task_id: Uuid,
        cancel: &Cancel,
    ) -> Result<Departed, StoreError>;

    /// Pauses a live task. Errors as for [`TaskStore::cancel`], and
    /// [`StoreError::DepthLimit`] when the deferred set is full.
    async fn pause<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        task_id: Uuid,
        pause: &Pause,
    ) -> Result<TaskRecord, StoreError>;

    /// Ends the pause of a live task. The flag tells whether the task
    /// became ready for a claim. Errors as for [`TaskStore::cancel`].
    async fn unpause<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        task_id: Uuid,
        unpause: &Unpause,
    ) -> Result<(TaskRecord, bool), StoreError>;

    /// Sets or clears the name of a task, live or ended. `None` when the
    /// scope shows no such task.
    async fn rename<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
        name: Option<&str>,
        subject: Uuid,
        now: OffsetDateTime,
    ) -> Result<Option<TaskRecord>, StoreError>;

    /// The notes of a task; `None` when nobody wrote any.
    async fn notes<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
    ) -> Result<Option<TaskNotes>, StoreError>;

    /// Writes the notes of a task. [`StoreError::LostRace`] when they are
    /// at another version than the writer read; the transaction must then
    /// be rolled back.
    async fn set_notes<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
        write: &NotesWrite,
    ) -> Result<TaskNotes, StoreError>;

    /// One page of the entries of a task, oldest first, with the cursor
    /// of the next page and the size of a page it read with.
    async fn entries<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<(Vec<TaskEntry>, Option<String>, u32), StoreError>;

    /// One entry of a task.
    async fn entry<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
        entry_id: Uuid,
    ) -> Result<Option<TaskEntry>, StoreError>;

    /// The tasks a search finds, in its order, at most `plan.limit`.
    async fn search<C: DBRunner>(
        &self,
        conn: &C,
        scope: &TaskScopes,
        plan: &SearchPlan,
    ) -> Result<Vec<TaskRecord>, StoreError>;

    /// How many tasks a search finds, counted up to `plan.limit`.
    async fn count<C: DBRunner>(
        &self,
        conn: &C,
        scope: &TaskScopes,
        plan: &SearchPlan,
    ) -> Result<u64, StoreError>;

    /// The wait conditions of a task, oldest first.
    async fn wait_conditions<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
    ) -> Result<Vec<WaitConditionInfo>, StoreError>;

    /// `failed` to `queued` by hand. [`StoreError::LostRace`] when the task
    /// is not `failed`; the transaction must then be rolled back.
    async fn reenqueue<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        task_id: Uuid,
        plan: &Reenqueue,
    ) -> Result<TaskRecord, StoreError>;

    /// Counts queued tasks of one queue, or of all queues.
    async fn queued_count<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        queue_id: Option<Uuid>,
    ) -> Result<u64, StoreError>;
}
