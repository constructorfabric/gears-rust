//! In-memory [`PendingDeprovisionRepo`] for service-level tests.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use time::OffsetDateTime;
use uuid::Uuid;

use super::steps::Steps;
use crate::domain::after_commit::{AfterCommit, CommitOutcome};
use crate::domain::error::{DomainError, UnfinishedChange};
use crate::domain::user::pending_deprovision::{
    AttemptId, Confirmation, DeletionBacklog, DeletionPhase, PendingDeletion,
    PendingDeprovisionRepo, SETTLE_AFTER,
};
use crate::domain::user_group::audit::RequestedBy;

type Key = (Uuid, Uuid);

/// Keeps the records in a map and has a clock of its own, which stands still
/// until [`Self::pass`].
pub struct FakePendingDeprovisions {
    rows: Mutex<HashMap<Key, PendingDeletion>>,
    now: Mutex<OffsetDateTime>,
    /// Who was behind each confirmation.
    confirmed_by: Mutex<Vec<Option<RequestedBy>>>,
    /// The tenants whose write row somebody holds.
    blocked: Mutex<HashSet<Uuid>>,
    steps: Arc<Steps>,
}

impl Default for FakePendingDeprovisions {
    fn default() -> Self {
        Self::with_steps(Arc::default())
    }
}

impl FakePendingDeprovisions {
    pub fn with_steps(steps: Arc<Steps>) -> Self {
        Self {
            rows: Mutex::default(),
            now: Mutex::new(OffsetDateTime::UNIX_EPOCH),
            confirmed_by: Mutex::default(),
            blocked: Mutex::default(),
            steps,
        }
    }

    /// The phase of the deletion of the user, if there is a record of it.
    pub fn phase(&self, tenant_id: Uuid, user_id: Uuid) -> Option<DeletionPhase> {
        self.row(tenant_id, user_id).map(|row| row.phase)
    }

    pub fn row(&self, tenant_id: Uuid, user_id: Uuid) -> Option<PendingDeletion> {
        let rows = self.rows.lock().expect("lock");
        rows.get(&(tenant_id, user_id)).cloned()
    }

    /// Store a record that another process has left behind.
    pub fn insert(&self, tenant_id: Uuid, user_id: Uuid, phase: DeletionPhase) {
        let now = self.now();
        let row = PendingDeletion {
            tenant_id,
            user_id,
            phase,
            attempt_id: None,
            requested_by: None,
            created_at: now,
            updated_at: now,
            confirmed_at: (phase != DeletionPhase::Pending).then_some(now),
        };
        let mut rows = self.rows.lock().expect("lock");
        rows.insert((tenant_id, user_id), row);
    }

    /// Let this much time go by.
    pub fn pass(&self, time: Duration) {
        *self.now.lock().expect("lock") += time;
    }

    /// Hold the write row of the tenant from now on, or give it back.
    pub fn block(&self, tenant_id: Uuid, blocked: bool) {
        let mut tenants = self.blocked.lock().expect("lock");
        if blocked {
            tenants.insert(tenant_id);
        } else {
            tenants.remove(&tenant_id);
        }
    }

    pub fn confirmed_by(&self) -> Vec<Option<RequestedBy>> {
        self.confirmed_by.lock().expect("lock").clone()
    }

    fn now(&self) -> OffsetDateTime {
        *self.now.lock().expect("lock")
    }

    /// Change the record of the user, as one transaction. All but the postponement
    /// need the write row of the tenant.
    async fn change<T>(
        &self,
        step: &'static str,
        key: Key,
        change: impl FnOnce(&mut Option<PendingDeletion>, OffsetDateTime) -> T + Send,
    ) -> Result<T, DomainError> {
        if step != "postpone" && self.blocked.lock().expect("lock").contains(&key.0) {
            return Err(DomainError::ServiceUnavailable {
                detail: "too many changes in this tenant are waiting".to_owned(),
                retry_after: Some(Duration::from_secs(10)),
                cause: Some(Box::new(UnfinishedChange::TenantBusy)),
            });
        }
        let effect = || {
            let mut rows = self.rows.lock().expect("lock");
            let mut row = rows.remove(&key);
            let result = change(&mut row, self.now());
            if let Some(row) = row {
                rows.insert(key, row);
            }
            result
        };
        let result = self.steps.run(step, effect).await;
        result.ok_or_else(|| DomainError::service_unavailable("the store is down"))
    }
}

#[async_trait]
impl PendingDeprovisionRepo for FakePendingDeprovisions {
    async fn begin(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
        attempt: AttemptId,
        requested_by: &RequestedBy,
    ) -> Result<(), DomainError> {
        self.change("begin", (tenant_id, user_id), |row, now| {
            let earlier = row.take();
            *row = Some(PendingDeletion {
                tenant_id,
                user_id,
                phase: DeletionPhase::Pending,
                attempt_id: Some(attempt),
                requested_by: Some(requested_by.clone()),
                created_at: earlier.map_or(now, |row| row.created_at),
                updated_at: now,
                confirmed_at: None,
            });
        })
        .await
    }

    async fn find(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<Option<PendingDeletion>, DomainError> {
        Ok(self.row(tenant_id, user_id))
    }

    async fn refused(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
        attempt: AttemptId,
    ) -> Result<bool, DomainError> {
        self.change("refused", (tenant_id, user_id), |row, _| {
            row.take_if(|row| {
                row.phase == DeletionPhase::Pending && row.attempt_id == Some(attempt)
            })
            .is_some()
        })
        .await
    }

    async fn confirmed(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
        requested_by: Option<RequestedBy>,
        after_commit: AfterCommit,
    ) -> Result<Confirmation, DomainError> {
        self.change("confirmed", (tenant_id, user_id), |row, now| {
            let mut confirmed_by = self.confirmed_by.lock().expect("lock");
            confirmed_by.push(requested_by.clone());
            let completed = row
                .as_ref()
                .is_some_and(|row| row.phase == DeletionPhase::Completed);
            if completed {
                return Confirmation::CompletedBefore;
            }
            let earlier = row.take();
            let confirmed = |row: &PendingDeletion| row.phase == DeletionPhase::Confirmed;
            if !earlier.as_ref().is_some_and(confirmed) {
                after_commit(CommitOutcome::Done);
            }
            *row = Some(PendingDeletion {
                tenant_id,
                user_id,
                phase: DeletionPhase::Confirmed,
                attempt_id: earlier.as_ref().and_then(|row| row.attempt_id),
                requested_by: match &earlier {
                    Some(row) => row.requested_by.clone(),
                    None => requested_by,
                },
                created_at: earlier.as_ref().map_or(now, |row| row.created_at),
                updated_at: now,
                confirmed_at: earlier.and_then(|row| row.confirmed_at).or(Some(now)),
            });
            Confirmation::CleanupFollows
        })
        .await
    }

    async fn completed(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
        after_commit: AfterCommit,
    ) -> Result<bool, DomainError> {
        self.change("completed", (tenant_id, user_id), |row, now| {
            let confirmed = row
                .as_mut()
                .filter(|row| row.phase == DeletionPhase::Confirmed);
            let Some(row) = confirmed else {
                return false;
            };
            row.phase = DeletionPhase::Completed;
            row.updated_at = now;
            after_commit(CommitOutcome::Done);
            true
        })
        .await
    }

    async fn unfinished(
        &self,
        phase: DeletionPhase,
        idle_for: Duration,
        limit: u64,
    ) -> Result<Vec<PendingDeletion>, DomainError> {
        let since = self.now() - idle_for;
        let rows = self.rows.lock().expect("lock");
        let idle = rows
            .values()
            .filter(|row| row.phase == phase && row.updated_at <= since);
        let mut idle: Vec<_> = idle.cloned().collect();
        idle.sort_by_key(|row| (row.updated_at, row.user_id));
        idle.truncate(usize::try_from(limit).expect("a small limit"));
        Ok(idle)
    }

    async fn not_deleted(
        &self,
        read: &PendingDeletion,
        after_commit: AfterCommit,
    ) -> Result<bool, DomainError> {
        self.change("not_deleted", (read.tenant_id, read.user_id), |row, _| {
            let forgotten = row.take_if(|row| row == read).is_some();
            if forgotten {
                after_commit(CommitOutcome::Done);
            }
            forgotten
        })
        .await
    }

    async fn postpone(&self, read: &PendingDeletion) -> Result<(), DomainError> {
        self.change("postpone", (read.tenant_id, read.user_id), |row, now| {
            if let Some(row) = row
                && row == read
            {
                row.updated_at = now;
            }
        })
        .await
    }

    async fn delete_expired(&self, _limit: u64) -> Result<u64, DomainError> {
        let since = self.now() - SETTLE_AFTER;
        let mut rows = self.rows.lock().expect("lock");
        let before = rows.len();
        rows.retain(|_, row| {
            row.phase != DeletionPhase::Completed || row.confirmed_at.is_none_or(|at| at > since)
        });
        Ok(u64::try_from(before - rows.len()).expect("a small number"))
    }

    async fn backlog(&self) -> Result<DeletionBacklog, DomainError> {
        let rows = self.rows.lock().expect("lock");
        let count = |phase| {
            let rows = rows.values().filter(|row| row.phase == phase);
            u64::try_from(rows.count()).expect("a small number")
        };
        let unfinished = rows
            .values()
            .filter(|row| row.phase != DeletionPhase::Completed);
        Ok(DeletionBacklog {
            pending: count(DeletionPhase::Pending),
            confirmed: count(DeletionPhase::Confirmed),
            completed: count(DeletionPhase::Completed),
            oldest_unfinished: unfinished.map(|row| row.created_at).min(),
        })
    }
}
