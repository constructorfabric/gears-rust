//! Everything that [`UserGroupMembershipService`] asks, in one fake: the store
//! of the links, the identity provider and the grant authority. So a test sees
//! the order of the questions.
//!
//! [`UserGroupMembershipService`]: super::service::UserGroupMembershipService

#![allow(clippy::expect_used)]

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use account_management_sdk::{
    IdpGetUserRequest, IdpPluginClient, IdpUser, IdpUserOperationFailure,
};
use async_trait::async_trait;
use time::OffsetDateTime;
use toolkit_macros::domain_model;
use toolkit_odata::{ODataQuery, Page, PageInfo};
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use super::model::{AdmissionSnapshot, LinkFilter, MembershipLink};
use super::repo::UserGroupMembershipRepo;
use crate::domain::error::DomainError;
use crate::domain::user_group::grants::{GrantAuthority, GrantMode};
use crate::domain::user_group::replay::{RequestIdentity, Written};
use crate::domain::user_group::repo::ChangeRecord;

/// A question of the service, with the ids of tenant, group and user.
#[domain_model]
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Snapshot([Uuid; 3], GrantMode),
    /// Tenant and user.
    ReadUser([Uuid; 2]),
    /// The last id is the caller.
    AskAuthority([Uuid; 4]),
    Commit([Uuid; 3], GrantMode, AdmissionSnapshot),
    Remove([Uuid; 3]),
    /// Tenant, selection and page.
    List(Uuid, LinkFilter, ODataQuery),
}

type Answer<T> = Box<dyn Fn() -> Result<T, DomainError> + Send + Sync>;

/// Says yes to everything until a test sets another answer.
#[domain_model]
pub struct Surroundings {
    steps: Mutex<Vec<Step>>,
    /// The scope of each call to the store.
    pub scopes: Mutex<Vec<AccessScope>>,
    /// The record of each write to the store.
    pub records: Mutex<Vec<ChangeRecord>>,
    /// The request that each snapshot was asked about.
    pub requests: Mutex<Vec<Option<RequestIdentity>>>,
    /// `Ok(None)` is what a repeated request gets.
    pub snapshot: Mutex<Answer<Option<AdmissionSnapshot>>>,
    pub user: Mutex<Result<(), IdpUserOperationFailure>>,
    pub authority: Mutex<Answer<()>>,
    /// The results of the next commits. Then every commit succeeds.
    pub commits: Mutex<VecDeque<Result<Written<()>, DomainError>>>,
    /// The rows of every lookup.
    pub links: Mutex<Vec<MembershipLink>>,
    /// Whether the identity provider never answers.
    pub hangs: AtomicBool,
}

impl Default for Surroundings {
    fn default() -> Self {
        Self {
            steps: Mutex::default(),
            scopes: Mutex::default(),
            records: Mutex::default(),
            requests: Mutex::default(),
            snapshot: Mutex::new(Box::new(|| Ok(Some(SNAPSHOT)))),
            user: Mutex::new(Ok(())),
            authority: Mutex::new(Box::new(|| Ok(()))),
            commits: Mutex::default(),
            links: Mutex::default(),
            hangs: AtomicBool::default(),
        }
    }
}

/// Every new snapshot.
pub const SNAPSHOT: AdmissionSnapshot = AdmissionSnapshot {
    membership_revision: 7,
    write_revision: 70,
    deadline: OffsetDateTime::UNIX_EPOCH,
};

impl Surroundings {
    /// The questions since the last time this was asked.
    pub fn take_steps(&self) -> Vec<Step> {
        std::mem::take(&mut *self.steps.lock().expect("lock"))
    }

    fn step(&self, step: Step) {
        self.steps.lock().expect("lock").push(step);
    }

    fn give(&self, scope: &AccessScope, record: &ChangeRecord) {
        self.scopes.lock().expect("lock").push(scope.clone());
        self.records.lock().expect("lock").push(record.clone());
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
        replay: Option<&RequestIdentity>,
    ) -> Result<Option<AdmissionSnapshot>, DomainError> {
        self.step(Step::Snapshot([tenant_id, group_id, user_id], mode));
        self.scopes.lock().expect("lock").push(scope.clone());
        self.requests.lock().expect("lock").push(replay.cloned());
        (*self.snapshot.lock().expect("lock"))()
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
    ) -> Result<Written<()>, DomainError> {
        self.step(Step::Commit(
            [tenant_id, group_id, user_id],
            mode,
            *snapshot,
        ));
        self.give(scope, record);
        let next = self.commits.lock().expect("lock").pop_front();
        next.unwrap_or(Ok(Written::Fresh(())))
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

    async fn delete_old_removals(&self, _limit: u64) -> Result<u64, DomainError> {
        unreachable!("no request does that")
    }

    /// Answers with [`Surroundings::links`], whatever is asked.
    async fn list(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        filter: &LinkFilter,
        query: &ODataQuery,
    ) -> Result<Page<MembershipLink>, DomainError> {
        self.step(Step::List(tenant_id, filter.clone(), query.clone()));
        self.scopes.lock().expect("lock").push(scope.clone());
        let items = self.links.lock().expect("lock").clone();
        let page_info = PageInfo {
            next_cursor: None,
            prev_cursor: None,
            limit: query.limit.expect("the service sets the page size"),
        };
        Ok(Page { items, page_info })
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
        if self.hangs.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        let answer = self.user.lock().expect("lock").clone();
        answer.map(|()| IdpUser::new(req.user_id, "user"))
    }
}
