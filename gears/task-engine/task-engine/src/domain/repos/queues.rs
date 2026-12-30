//! What the queue operations keep in the database.

use async_trait::async_trait;
use task_engine_sdk::TaskState;
use time::OffsetDateTime;
use toolkit_db::secure::DBRunner;
use toolkit_macros::domain_model;
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::StoreError;

/// The hold of a queue, as stored.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldRecord {
    /// When the queue was held.
    pub held_at: OffsetDateTime,
    /// Who held it.
    pub held_by: Uuid,
    /// Why.
    pub reason: String,
}

/// A hold or a release of a queue.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldChange {
    /// The queue.
    pub queue_id: Uuid,
    /// GTS identifier of the queue.
    pub queue: String,
    /// Why.
    pub reason: String,
    /// Who does it.
    pub subject: Uuid,
    /// The tenant of the subject.
    pub tenant_id: Uuid,
    /// When.
    pub now: OffsetDateTime,
}

/// The queue operations' view of the database.
#[async_trait]
pub trait QueueStore: Send + Sync {
    /// The hold of a queue, if it is held. A hold belongs to the queue
    /// and to no tenant, so it is read without a scope of the caller.
    async fn hold_of<C: DBRunner>(
        &self,
        conn: &C,
        queue_id: Uuid,
    ) -> Result<Option<HoldRecord>, StoreError>;

    /// Holds a queue: no claim takes a task from it until it is released.
    /// `false` when the queue was held already; the first hold stays.
    ///
    /// `own` is the scope of the caller's own tenant: the event of the
    /// change is written under it, in that tenant.
    async fn hold<C: DBRunner>(
        &self,
        conn: &C,
        own: &AccessScope,
        change: &HoldChange,
    ) -> Result<bool, StoreError>;

    /// Releases a queue. `false` when it was not held. `own` as for a
    /// hold.
    async fn release<C: DBRunner>(
        &self,
        conn: &C,
        own: &AccessScope,
        change: &HoldChange,
    ) -> Result<bool, StoreError>;

    /// How many unfinished tasks of the queue the scope shows, by state.
    /// States without a task are left out.
    async fn states<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        queue_id: Uuid,
    ) -> Result<Vec<(TaskState, u64)>, StoreError>;
}
