//! The store of the background work as the services see it.

use async_trait::async_trait;
use time::OffsetDateTime;
use toolkit_db::secure::DBRunner;
use toolkit_macros::domain_model;
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::StoreError;
use crate::domain::timers::{DueTimer, LeaseEndCause};

/// A range of background slots: from the first to the second, both
/// included, as [`bg_slot_range`](crate::domain::slots::bg_slot_range)
/// gives it.
pub type SlotRange = (i16, i16);

/// Which due timers an instance takes.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimerClaim<'a> {
    /// The slot range of the shard.
    pub slots: SlotRange,
    /// The most timers to take.
    pub limit: u64,
    /// The name of the instance.
    pub token: &'a str,
    /// How long the instance may keep them, in seconds.
    pub claim_secs: u32,
}

/// What the background work needs to know about limits.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanRules {
    /// Most queued tasks of a tenant in a queue; zero for no limit.
    pub queued_limit: u64,
    /// Most deferred tasks of a tenant; zero for no limit.
    pub deferred_limit: u64,
}

/// The transaction of the check of one counter on the database
/// `db_engine` names: `READ COMMITTED` (DESIGN §3.7 Counter reconciliation).
///
/// The check takes the row of the counter and then counts the tasks again.
/// That second count must see what was committed up to the lock. Under
/// `REPEATABLE READ`, the default of `MySQL` and `MariaDB`, it would read
/// the picture of the first count of the transaction and write an old
/// number over a counter that was right.
#[must_use]
pub fn reconcile_tx(db_engine: &str) -> toolkit_db::secure::TxConfig {
    super::claim::claim_tx(db_engine)
}

/// The transaction of the statement that removes expired sessions which
/// hold no task: `READ COMMITTED`.
///
/// Under `REPEATABLE READ`, the default of `MySQL` and `MariaDB`, the
/// statement would lock the task rows its condition reads and the part of
/// the session index it scans. A claim that names a session at the moment
/// it expires holds its task rows and waits for the session row: the two
/// would wait for each other until the database ends one of them.
#[must_use]
pub fn sweep_tx(db_engine: &str) -> toolkit_db::secure::TxConfig {
    super::claim::claim_tx(db_engine)
}

/// The kinds of counters. The check of the counters walks each kind on
/// its own.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CounterKind {
    /// Queued or deferred tasks of a tenant.
    Backlog,
    /// Leased tasks of a queue.
    QueueSlots,
    /// Leased tasks of a tenant in a queue.
    TenantQueueSlots,
}

impl CounterKind {
    /// Every kind, in the order they are checked.
    pub const ALL: [Self; 3] = [Self::Backlog, Self::QueueSlots, Self::TenantQueueSlots];

    /// A short name of the kind, for stored state and logs.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Backlog => "backlog",
            Self::QueueSlots => "queue-slots",
            Self::TenantQueueSlots => "tenant-queue-slots",
        }
    }
}

/// One shard of a counter the engine keeps next to the task rows.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CounterRef {
    /// Queued or deferred tasks of a tenant.
    Backlog {
        /// The tenant.
        tenant: Uuid,
        /// Stored code of the counted set.
        dimension: i16,
        /// The queue; nil for the deferred tasks.
        queue: Uuid,
        /// The shard.
        shard: i16,
    },
    /// Leased tasks of a queue.
    QueueSlots {
        /// The queue.
        queue: Uuid,
        /// The shard.
        shard: i16,
    },
    /// Leased tasks of a tenant in a queue.
    TenantQueueSlots {
        /// The tenant.
        tenant: Uuid,
        /// The queue.
        queue: Uuid,
        /// The shard.
        shard: i16,
    },
}

/// What one piece of background work did to a task.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing: the task had moved on.
    Nothing,
    /// The task, or a slot, became ready for a claim.
    Ready,
    /// The task ended.
    Ended,
    /// The task was put back to start later.
    Deferred,
    /// An event was written; the task goes on.
    Noted,
}

/// The engine that does a shard's background work on this instance.
#[async_trait]
pub trait Leadership: Send + Sync {
    /// The shards, out of `shards`, this instance works on now.
    async fn held(&self, shards: u16) -> Vec<u16>;

    /// Gives every shard up, for an instance that stops, so that the
    /// others take them over without waiting for it to be missed.
    async fn resign(&self) {}
}

/// Background reads and writes. All of them run with the engine's own
/// scope: no caller stands behind them.
#[async_trait]
pub trait BackgroundStore: Send + Sync {
    /// Takes due timers of a slot range for this instance. A timer an
    /// instance took and did not finish in time is taken again.
    async fn claim_due_timers<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        claim: TimerClaim<'_>,
        now: OffsetDateTime,
    ) -> Result<Vec<DueTimer>, StoreError>;

    /// Does what a due timer asks for, on the transaction it is given.
    async fn fire_timer<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        timer: &DueTimer,
        token: &str,
        rules: &ScanRules,
        now: OffsetDateTime,
    ) -> Result<Outcome, StoreError>;

    /// Lets a timer this instance took and could not fire be taken again
    /// from `at` on, by any instance. Changes nothing when the timer is
    /// gone or no longer taken by `token`.
    async fn retry_timer<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        timer_id: Uuid,
        token: &str,
        at: OffsetDateTime,
    ) -> Result<(), StoreError>;

    /// Marks the sessions of a slot range that got no heartbeat in time as
    /// expired. A heartbeat that committed first wins.
    async fn expire_sessions<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        slots: SlotRange,
        limit: u64,
        now: OffsetDateTime,
    ) -> Result<u64, StoreError>;

    /// Expired sessions of a slot range that are still stored.
    async fn expired_sessions<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        slots: SlotRange,
        limit: u64,
    ) -> Result<Vec<Uuid>, StoreError>;

    /// Tasks a session still holds.
    async fn session_tasks<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        session_id: Uuid,
        limit: u64,
    ) -> Result<Vec<Uuid>, StoreError>;

    /// Removes every expired session of a slot range that holds no task,
    /// in one statement, and says how many. Most sessions end this way:
    /// each registered task has a session of its own, and each worker
    /// process that stops leaves one.
    async fn drop_empty_sessions<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        slots: SlotRange,
    ) -> Result<u64, StoreError>;

    /// Removes an expired session that holds no task.
    async fn drop_session<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        session_id: Uuid,
    ) -> Result<(), StoreError>;

    /// Leased tasks of a slot range past their assignment or execution
    /// deadline.
    async fn overdue_tasks<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        slots: SlotRange,
        limit: u64,
        now: OffsetDateTime,
    ) -> Result<Vec<(Uuid, LeaseEndCause)>, StoreError>;

    /// Ended tasks whose retention is over, oldest first.
    async fn expired_tasks<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        now: OffsetDateTime,
        limit: u64,
    ) -> Result<Vec<Uuid>, StoreError>;

    /// Removes ended tasks whose retention is over, with everything kept
    /// about them, on the transaction it is given. A task that became live
    /// again in the meantime is left alone. Returns how many were removed.
    async fn purge_tasks<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        task_ids: &[Uuid],
        now: OffsetDateTime,
    ) -> Result<u64, StoreError>;

    /// Unfinished tasks created before a time, oldest first.
    async fn stale_tasks<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        created_before: OffsetDateTime,
        limit: u64,
    ) -> Result<Vec<Uuid>, StoreError>;

    /// Ends an unfinished task that is older than any retention allows, on
    /// the transaction it is given.
    ///
    /// # Errors
    ///
    /// [`StoreError::LostRace`] when the task changed first or is gone:
    /// the caller rolls the transaction back, because counters of the
    /// task may be changed already.
    async fn end_stale<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        task_id: Uuid,
        now: OffsetDateTime,
    ) -> Result<bool, StoreError>;

    /// When the last daily cleanup finished, on any instance; `None` when
    /// none ever did.
    async fn last_cleanup<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
    ) -> Result<Option<OffsetDateTime>, StoreError>;

    /// Notes that a daily cleanup finished at `now`.
    async fn finish_cleanup<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        now: OffsetDateTime,
    ) -> Result<(), StoreError>;

    /// Removes idempotency keys whose window is over. Returns how many.
    async fn purge_keys<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        now: OffsetDateTime,
        limit: u64,
    ) -> Result<u64, StoreError>;

    /// The next counters of a kind to check: up to `limit`, in the order
    /// of their keys, after the one the last check stopped at. Every
    /// counter has its turn, however often the others are written.
    async fn next_counters<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        kind: CounterKind,
        limit: u64,
    ) -> Result<Vec<CounterRef>, StoreError>;

    /// What the clock of the database `db_engine` names says now; `None`
    /// when the database has no clock of its own, as `SQLite`. The
    /// engine corrects the clock of its node by it
    /// ([`Clock`](crate::domain::clock::Clock)).
    async fn database_now<C: DBRunner>(
        &self,
        _conn: &C,
        _engine: &AccessScope,
        _db_engine: &str,
    ) -> Result<Option<OffsetDateTime>, StoreError> {
        Ok(None)
    }

    /// Notes where the check of a kind stopped, for the next one and for
    /// another instance: after `last`, or at the start again for `None`.
    async fn counters_checked<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        kind: CounterKind,
        last: Option<CounterRef>,
        now: OffsetDateTime,
    ) -> Result<(), StoreError>;

    /// Compares a counter with the rows it counts and corrects it, on the
    /// transaction it is given. `true` when the counter was wrong.
    async fn reconcile<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        counter: &CounterRef,
        now: OffsetDateTime,
    ) -> Result<bool, StoreError>;

    /// Ends the lease of a task whose worker is gone or late, on the
    /// transaction it is given. Checks the cause again first.
    async fn end_lease<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        task_id: Uuid,
        cause: LeaseEndCause,
        rules: &ScanRules,
        now: OffsetDateTime,
    ) -> Result<Outcome, StoreError>;
}
