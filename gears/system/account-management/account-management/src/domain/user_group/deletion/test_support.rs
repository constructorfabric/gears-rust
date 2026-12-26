//! Everything that the deletion of a group asks, in one fake: the store of the
//! deletions and the grant authority. So a test sees the order of the questions.
//!
//! The rules of the store are covered by the tests of the real adapter.

#![allow(clippy::expect_used)]

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use toolkit_macros::domain_model;
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use super::model::{Attempt, Begun, DeletionOutcome, DeletionRequest, GroupDeletion};
use super::model::{GroupDeletionBacklog, IDLE_AFTER};
use super::repo::GroupDeletionRepo;
use crate::domain::error::DomainError;
use crate::domain::user_group::audit::AuditActor;
use crate::domain::user_group::grants::{GrantAuthority, GrantMode};
use crate::domain::user_group::replay::{RequestIdentity, StoredAnswer, Written};

/// What was asked, with the id of the group.
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Begin,
    AskAuthority(Uuid),
    /// Whether the group is blocked, and whether a request with a key waits.
    End(Uuid, bool, bool),
    Postpone(Uuid),
}

/// What the authority says about a group.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Free,
    Blocked,
    NoAnswer,
    /// It never answers.
    Silent,
}

#[domain_model]
#[derive(Default)]
pub struct Surroundings {
    steps: Mutex<Vec<Step>>,
    /// The scopes that the store was given for a request or a read.
    pub scopes: Mutex<Vec<AccessScope>>,
    pub requests: Mutex<Vec<DeletionRequest>>,
    /// How long the store needs for a request.
    pub begin_takes: Mutex<Duration>,
    /// The answers to the next requests. Then each one starts a deletion.
    pub begun: Mutex<VecDeque<Result<Written<Begun>, DomainError>>>,
    /// The stored deletions, in the order of the sweep.
    pub stored: Mutex<Vec<GroupDeletion>>,
    /// What the authority says next. Then every group is free.
    pub verdicts: Mutex<VecDeque<Verdict>>,
    /// The results of the next attempts. Then every one succeeds.
    pub ends: Mutex<VecDeque<Result<Attempt, DomainError>>>,
    /// Whether the store cannot be read.
    pub down: Mutex<bool>,
    pub backlog: Mutex<GroupDeletionBacklog>,
}

pub const TENANT: Uuid = Uuid::from_u128(0xA);
pub const CALLER: Uuid = Uuid::from_u128(0xCAFE);

/// An unfinished deletion of this group.
pub fn deletion_of(group_id: Uuid) -> GroupDeletion {
    GroupDeletion {
        operation_id: Uuid::new_v4(),
        tenant_id: TENANT,
        group_id,
        actor: AuditActor {
            subject_id: CALLER,
            subject_type: None,
            subject_tenant_id: TENANT,
        },
        correlation_id: None,
        outcome: None,
    }
}

impl Surroundings {
    /// The questions since the last time this was asked.
    pub fn take_steps(&self) -> Vec<Step> {
        std::mem::take(&mut *self.steps.lock().expect("lock"))
    }

    fn step(&self, step: Step) {
        self.steps.lock().expect("lock").push(step);
    }

    /// Store an unfinished deletion of a new group and return it.
    pub fn store(&self) -> GroupDeletion {
        let deletion = deletion_of(Uuid::new_v4());
        self.stored.lock().expect("lock").push(deletion.clone());
        deletion
    }

    /// Somebody else ends the deletion.
    pub fn end_elsewhere(&self, operation_id: Uuid, outcome: DeletionOutcome) {
        let mut stored = self.stored.lock().expect("lock");
        let deletion = stored.iter_mut().find(|d| d.operation_id == operation_id);
        deletion.expect("a stored deletion").outcome = Some(outcome);
    }

    pub fn say(&self, verdicts: impl IntoIterator<Item = Verdict>) {
        self.verdicts.lock().expect("lock").extend(verdicts);
    }

    fn demand_up(&self) -> Result<(), DomainError> {
        if *self.down.lock().expect("lock") {
            return Err(DomainError::service_unavailable("no database"));
        }
        Ok(())
    }
}

#[async_trait]
impl GroupDeletionRepo for Surroundings {
    async fn begin(
        &self,
        scope: &AccessScope,
        request: &DeletionRequest,
    ) -> Result<Written<Begun>, DomainError> {
        self.step(Step::Begin);
        self.scopes.lock().expect("lock").push(scope.clone());
        self.requests.lock().expect("lock").push(request.clone());
        let takes = *self.begin_takes.lock().expect("lock");
        tokio::time::sleep(takes).await;
        if let Some(begun) = self.begun.lock().expect("lock").pop_front() {
            return begun;
        }
        let deletion = deletion_of(request.group_id);
        self.stored.lock().expect("lock").push(deletion.clone());
        Ok(Written::Fresh(Begun::Started(deletion)))
    }

    async fn end(
        &self,
        deletion: &GroupDeletion,
        blocked: bool,
        mode: GrantMode,
        replay: Option<&RequestIdentity>,
    ) -> Result<Attempt, DomainError> {
        assert_eq!(mode, GrantMode::Required, "the mode of this process");
        self.step(Step::End(deletion.group_id, blocked, replay.is_some()));
        if let Some(end) = self.ends.lock().expect("lock").pop_front() {
            return end;
        }
        let mut stored = self.stored.lock().expect("lock");
        let stored = stored
            .iter_mut()
            .find(|d| d.operation_id == deletion.operation_id)
            .expect("a stored deletion");
        let earlier = stored.outcome;
        let outcome = *stored.outcome.get_or_insert(if blocked {
            DeletionOutcome::Blocked
        } else {
            DeletionOutcome::Deleted
        });
        Ok(Attempt::Ended {
            outcome,
            by_this_attempt: earlier.is_none(),
        })
    }

    async fn find(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        operation_id: Uuid,
    ) -> Result<Option<GroupDeletion>, DomainError> {
        self.demand_up()?;
        self.scopes.lock().expect("lock").push(scope.clone());
        let stored = self.stored.lock().expect("lock");
        Ok(stored
            .iter()
            .find(|d| (d.tenant_id, d.operation_id) == (tenant_id, operation_id))
            .cloned())
    }

    async fn unfinished(
        &self,
        idle_for: Duration,
        limit: u64,
    ) -> Result<Vec<GroupDeletion>, DomainError> {
        self.demand_up()?;
        assert_eq!((idle_for, limit), (IDLE_AFTER, 100));
        let stored = self.stored.lock().expect("lock");
        let unfinished = stored.iter().filter(|d| d.outcome.is_none());
        Ok(unfinished.cloned().collect())
    }

    async fn postpone(&self, deletion: &GroupDeletion) -> Result<(), DomainError> {
        self.step(Step::Postpone(deletion.group_id));
        Ok(())
    }

    async fn backlog(&self) -> Result<GroupDeletionBacklog, DomainError> {
        self.demand_up()?;
        Ok(*self.backlog.lock().expect("lock"))
    }
}

#[async_trait]
impl GrantAuthority for Surroundings {
    fn mode(&self) -> GrantMode {
        GrantMode::Required
    }

    fn demand_accepted(&self) -> Result<(), DomainError> {
        Ok(())
    }

    async fn admit_addition(
        &self,
        _: &SecurityContext,
        _: Uuid,
        _: Uuid,
        _: Uuid,
    ) -> Result<(), DomainError> {
        unreachable!("no member is added")
    }

    async fn blocks_deletion(&self, tenant_id: Uuid, group_id: Uuid) -> Result<bool, DomainError> {
        assert_eq!(tenant_id, TENANT);
        self.step(Step::AskAuthority(group_id));
        let verdict = self.verdicts.lock().expect("lock").pop_front();
        match verdict.unwrap_or(Verdict::Free) {
            Verdict::Free => Ok(false),
            Verdict::Blocked => Ok(true),
            Verdict::NoAnswer => Err(DomainError::service_unavailable("no answer")),
            Verdict::Silent => std::future::pending().await,
        }
    }
}

/// The answer that is stored for a request while the deletion is not over.
pub fn accepted(deletion: &GroupDeletion) -> StoredAnswer {
    StoredAnswer::deletion_accepted(deletion).expect("an answer")
}
