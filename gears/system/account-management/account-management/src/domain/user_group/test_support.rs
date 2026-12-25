//! In-memory [`UserGroupRepo`] for the service tests.
//!
//! It records every call and applies the rules the service relies on: the
//! scope, the version, and nothing else. Unique names, replay and the tenant
//! write transaction are covered by the tests of the real adapter.

#![allow(clippy::expect_used, clippy::missing_panics_doc)]

use std::sync::Mutex;

use async_trait::async_trait;
use time::OffsetDateTime;
use toolkit_macros::domain_model;
use toolkit_odata::{ODataQuery, Page, PageInfo};
use toolkit_security::{AccessScope, ScopeFilter, pep_properties};
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::user_group::model::{
    NewUserGroup, UserGroupModel, UserGroupPatch, UserGroupState,
};
use crate::domain::user_group::replay::{RequestIdentity, StoredAnswer, Written};
use crate::domain::user_group::repo::{ChangeRecord, UserGroupRepo};

/// One call of the service to the repository.
#[domain_model]
#[derive(Debug, Clone)]
pub enum RepoCall {
    Create(NewUserGroup, ChangeRecord),
    FindAnswer(RequestIdentity),
    Find,
    List(ODataQuery),
    Update(Uuid, i64, UserGroupPatch, ChangeRecord),
}

#[domain_model]
#[derive(Default)]
pub struct FakeUserGroupRepo {
    groups: Mutex<Vec<UserGroupModel>>,
    calls: Mutex<Vec<RepoCall>>,
    /// The stored answer to every request with a key.
    pub answer: Mutex<Option<StoredAnswer>>,
}

impl FakeUserGroupRepo {
    /// Store an active group at version 1 and return its id.
    pub fn seed(&self, tenant_id: Uuid, name: &str) -> Uuid {
        let id = Uuid::new_v4();
        self.groups
            .lock()
            .expect("lock")
            .push(model(tenant_id, id, name));
        id
    }

    /// The calls since the last time this was asked.
    pub fn take_calls(&self) -> Vec<RepoCall> {
        std::mem::take(&mut *self.calls.lock().expect("lock"))
    }

    fn record(&self, call: RepoCall) {
        self.calls.lock().expect("lock").push(call);
    }
}

fn model(tenant_id: Uuid, id: Uuid, name: &str) -> UserGroupModel {
    UserGroupModel {
        tenant_id,
        id,
        name: name.to_owned(),
        state: UserGroupState::Active,
        version: 1,
        membership_revision: 0,
        created_at: OffsetDateTime::UNIX_EPOCH,
        updated_at: OffsetDateTime::UNIX_EPOCH,
    }
}

/// Whether `scope` lets the caller see `group`. A tenant subtree contains only
/// its root here, because the fake has no hierarchy.
fn visible(scope: &AccessScope, group: &UserGroupModel) -> bool {
    let matches = |filter: &ScopeFilter| {
        let value = match filter.property() {
            pep_properties::OWNER_TENANT_ID => group.tenant_id,
            pep_properties::RESOURCE_ID => group.id,
            _ => return false,
        };
        match filter {
            ScopeFilter::InTenantSubtree(subtree) => {
                subtree.root_tenant_id().as_uuid() == Some(value)
            }
            other => other.uuid_values().contains(&value),
        }
    };
    scope.is_unconstrained()
        || scope
            .constraints()
            .iter()
            .any(|constraint| constraint.filters().iter().all(matches))
}

#[async_trait]
impl UserGroupRepo for FakeUserGroupRepo {
    async fn create(
        &self,
        _scope: &AccessScope,
        new: &NewUserGroup,
        record: &ChangeRecord,
    ) -> Result<Written<UserGroupModel>, DomainError> {
        self.record(RepoCall::Create(new.clone(), record.clone()));
        let group = model(new.tenant_id, new.id, &new.name);
        self.groups.lock().expect("lock").push(group.clone());
        Ok(Written::Fresh(group))
    }

    async fn find_answer(
        &self,
        _tenant_id: Uuid,
        request: &RequestIdentity,
    ) -> Result<Option<StoredAnswer>, DomainError> {
        self.record(RepoCall::FindAnswer(request.clone()));
        Ok(self.answer.lock().expect("lock").clone())
    }

    async fn find(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        group_id: Uuid,
    ) -> Result<Option<UserGroupModel>, DomainError> {
        self.record(RepoCall::Find);
        let groups = self.groups.lock().expect("lock");
        Ok(groups
            .iter()
            .find(|g| g.tenant_id == tenant_id && g.id == group_id && visible(scope, g))
            .cloned())
    }

    async fn list(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Page<UserGroupModel>, DomainError> {
        self.record(RepoCall::List(query.clone()));
        let groups = self.groups.lock().expect("lock");
        let items = groups
            .iter()
            .filter(|g| g.tenant_id == tenant_id && visible(scope, g))
            .cloned()
            .collect();
        let page_info = PageInfo {
            next_cursor: None,
            prev_cursor: None,
            limit: query.limit.expect("the service sets the page size"),
        };
        Ok(Page { items, page_info })
    }

    async fn update(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        group_id: Uuid,
        expected_version: i64,
        patch: &UserGroupPatch,
        record: &ChangeRecord,
    ) -> Result<Written<UserGroupModel>, DomainError> {
        self.record(RepoCall::Update(
            group_id,
            expected_version,
            patch.clone(),
            record.clone(),
        ));
        let mut groups = self.groups.lock().expect("lock");
        let group = groups
            .iter_mut()
            .find(|g| g.tenant_id == tenant_id && g.id == group_id && visible(scope, g))
            .ok_or_else(|| DomainError::UserGroupNotFound {
                detail: format!("user group {group_id} not found"),
                resource: group_id.to_string(),
            })?;
        if group.version != expected_version {
            return Err(DomainError::UserGroupPreconditionFailed {
                detail: "stale".to_owned(),
            });
        }
        if let Some(name) = &patch.name {
            group.name.clone_from(name);
            group.version += 1;
        }
        Ok(Written::Fresh(group.clone()))
    }

    async fn delete_expired_operations(&self) -> Result<u64, DomainError> {
        Ok(0)
    }
}
