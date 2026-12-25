//! Everything that [`UserGroupMembershipService`] asks, in one fake: the store
//! of the links, the identity provider and the grant authority. So a test sees
//! the order of the questions.
//!
//! [`UserGroupMembershipService`]: super::service::UserGroupMembershipService

#![allow(clippy::expect_used)]

use std::collections::VecDeque;
use std::sync::Mutex;

use account_management_sdk::{
    IdpGetUserRequest, IdpPluginClient, IdpUser, IdpUserOperationFailure,
};
use async_trait::async_trait;
use time::OffsetDateTime;
use toolkit_macros::domain_model;
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use super::model::{AdditionOutcome, AdmissionSnapshot};
use super::repo::UserGroupMembershipRepo;
use crate::domain::error::DomainError;
use crate::domain::user_group::grants::{GrantAuthority, GrantMode};
use crate::domain::user_group::replay::{StoredAnswer, Written};
use crate::domain::user_group::repo::ChangeRecord;

/// A question of the service, with the ids of tenant, group and user.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Snapshot([Uuid; 3], GrantMode),
    /// Tenant and user.
    ReadUser([Uuid; 2]),
    /// The last id is the caller.
    AskAuthority([Uuid; 4]),
    Commit([Uuid; 3], GrantMode, AdmissionSnapshot),
    Remove([Uuid; 3]),
}

type Answer<T> = Box<dyn Fn() -> Result<T, DomainError> + Send + Sync>;

/// Says yes to everything until a test sets another answer.
#[domain_model]
pub struct Surroundings {
    steps: Mutex<Vec<Step>>,
    /// What the store was given with each call.
    pub given: Mutex<Vec<(AccessScope, ChangeRecord)>>,
    /// `Ok(None)` is a new snapshot. Each one has another revision.
    pub snapshot: Mutex<Answer<Option<StoredAnswer>>>,
    pub user: Mutex<Result<(), IdpUserOperationFailure>>,
    pub authority: Mutex<Answer<()>>,
    /// The results of the next commits. Then every commit succeeds.
    pub commits: Mutex<VecDeque<Result<AdditionOutcome, DomainError>>>,
}

impl Default for Surroundings {
    fn default() -> Self {
        Self {
            steps: Mutex::default(),
            given: Mutex::default(),
            snapshot: Mutex::new(Box::new(|| Ok(None))),
            user: Mutex::new(Ok(())),
            authority: Mutex::new(Box::new(|| Ok(()))),
            commits: Mutex::default(),
        }
    }
}

/// The `number`th snapshot of a test, counted from 1.
pub fn snapshot(number: i64) -> AdmissionSnapshot {
    AdmissionSnapshot {
        membership_revision: number,
        deadline: OffsetDateTime::UNIX_EPOCH,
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

    fn give(&self, scope: &AccessScope, record: &ChangeRecord) {
        let given = (scope.clone(), record.clone());
        self.given.lock().expect("lock").push(given);
    }
}

#[async_trait]
impl UserGroupMembershipRepo for Surroundings {
    async fn snapshot(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
        mode: GrantMode,
        record: &ChangeRecord,
    ) -> Result<Written<AdmissionSnapshot>, DomainError> {
        self.step(Step::Snapshot([tenant_id, group_id, user_id], mode));
        self.give(scope, record);
        let answer = (*self.snapshot.lock().expect("lock"))()?;
        let steps = self.steps.lock().expect("lock");
        let snapshots = steps
            .iter()
            .filter(|step| matches!(step, Step::Snapshot(..)))
            .count();
        let number = i64::try_from(snapshots).expect("a small number");
        Ok(answer.map_or_else(|| Written::Fresh(snapshot(number)), Written::Replayed))
    }

    async fn commit_addition(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
        mode: GrantMode,
        snapshot: &AdmissionSnapshot,
        record: &ChangeRecord,
    ) -> Result<AdditionOutcome, DomainError> {
        self.step(Step::Commit(
            [tenant_id, group_id, user_id],
            mode,
            *snapshot,
        ));
        self.give(scope, record);
        let next = self.commits.lock().expect("lock").pop_front();
        next.unwrap_or(Ok(AdditionOutcome::Committed))
    }

    async fn remove(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
        record: &ChangeRecord,
    ) -> Result<Written<()>, DomainError> {
        self.step(Step::Remove([tenant_id, group_id, user_id]));
        self.give(scope, record);
        Ok(Written::Fresh(()))
    }
}

#[async_trait]
impl GrantAuthority for Surroundings {
    fn mode(&self) -> GrantMode {
        GrantMode::Required
    }

    async fn admit_addition(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
    ) -> Result<(), DomainError> {
        self.step(Step::AskAuthority([
            tenant_id,
            group_id,
            user_id,
            ctx.subject_id(),
        ]));
        (*self.authority.lock().expect("lock"))()
    }

    async fn blocks_deletion(&self, _: Uuid, _: Uuid) -> Result<bool, DomainError> {
        unreachable!("no group is deleted")
    }
}

#[async_trait]
impl IdpPluginClient for Surroundings {
    async fn get_user(
        &self,
        _ctx: &SecurityContext,
        req: &IdpGetUserRequest,
    ) -> Result<IdpUser, IdpUserOperationFailure> {
        self.step(Step::ReadUser([req.tenant_context.tenant_id, req.user_id]));
        let answer = self.user.lock().expect("lock").clone();
        answer.map(|()| IdpUser::new(req.user_id, "user"))
    }
}
