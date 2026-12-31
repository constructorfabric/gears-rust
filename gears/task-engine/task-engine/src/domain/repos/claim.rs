//! The claim store as the services see it.

use async_trait::async_trait;
use time::OffsetDateTime;
use toolkit_db::secure::{DBRunner, TxConfig, TxIsolationLevel};
use toolkit_security::AccessScope;

use crate::domain::authz::TaskScopes;
use uuid::Uuid;

use super::StoreError;
use crate::domain::dispatch::{ClaimRound, RoundOutcome};

/// Takes queued tasks for a worker and keeps worker sessions.
///
/// `scope` is the caller's: its policy in full limits which tasks are seen
/// and taken, and its tenants limit the other rows of those tasks (the
/// counters of a tenant, the history). The rows that have no tenant
/// (queue-wide slots, sessions, holds) take no scope of a caller: the
/// store names its own for them (`untenanted_scope`).
#[async_trait]
pub trait ClaimStore: Send + Sync {
    /// Runs one attempt to claim, on the transaction it is given.
    ///
    /// The order of its statements is the lock order of the engine: counter
    /// rows (sorted), then task rows (ascending identifier), then the
    /// session. [`StoreError::SessionExpired`] asks for a rollback.
    ///
    /// The session row is written only when a task is taken: a round
    /// without a session opens one then, and a round that takes nothing
    /// writes nothing.
    /// Ends a queued task whose stored form cannot be read, as failed, on
    /// the transaction it is given. No claim could ever take it, and no
    /// control could end it.
    ///
    /// [`StoreError::LostRace`] when the task is no longer queued: the
    /// caller rolls the transaction back.
    ///
    /// `tenants` is the scope of the claim that found the task, limited
    /// to its tenants.
    async fn end_unreadable<C: DBRunner>(
        &self,
        conn: &C,
        tenants: &AccessScope,
        task_id: Uuid,
        now: OffsetDateTime,
    ) -> Result<(), StoreError>;

    async fn claim_once<C: DBRunner>(
        &self,
        conn: &C,
        scope: &TaskScopes,
        round: &ClaimRound,
    ) -> Result<RoundOutcome, StoreError>;

    /// Whether the queue has a queued task that `scope` may see. One cheap
    /// read; the ready index asks it instead of a claim round.
    async fn has_queued<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        queue_id: Uuid,
    ) -> Result<bool, StoreError>;

    /// Opens a worker session and returns its identifier.
    async fn open_session<C: DBRunner>(
        &self,
        conn: &C,
        worker_subject: Uuid,
        worker_id: &str,
        lease_secs: u32,
        now: OffsetDateTime,
    ) -> Result<Uuid, StoreError>;

    /// Whether the session exists, is live and belongs to this worker.
    async fn session_is_live<C: DBRunner>(
        &self,
        conn: &C,
        session_id: Uuid,
        worker_subject: Uuid,
        worker_id: &str,
        now: OffsetDateTime,
    ) -> Result<bool, StoreError>;
}

/// The transaction of a claim round on the database `db_engine` names
/// (`Db::db_engine`): `READ COMMITTED` (ADR-0008).
///
/// A claim that lost a task must see the row as the winner committed it and
/// go on. `PostgreSQL` has this level by default; `MySQL` and `MariaDB`
/// default to `REPEATABLE READ`, so it is asked for by name on both,
/// whatever the server is set to. `SQLite` has one writer and no such level.
#[must_use]
pub fn claim_tx(db_engine: &str) -> TxConfig {
    match db_engine {
        "postgres" | "mysql" => TxConfig::with_isolation(TxIsolationLevel::ReadCommitted),
        _ => TxConfig::default(),
    }
}
