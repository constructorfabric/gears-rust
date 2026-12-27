//! Fakes for the tests of the services: a policy and an in-memory
//! [`UserGroupRepo`].
//!
//! The repository records every call and applies the rules the service relies
//! on: the scope, the version, and nothing else. Unique names, replay and the
//! tenant write transaction are covered by the tests of the real adapter.

#![allow(clippy::expect_used, clippy::missing_panics_doc)]

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use account_management_sdk::UserGroup;
use async_trait::async_trait;
use authz_resolver_sdk::constraints::{Constraint, EqPredicate, InPredicate, Predicate};
use authz_resolver_sdk::models::{
    Capability, EvaluationRequest, EvaluationResponse, EvaluationResponseContext,
};
use authz_resolver_sdk::{AuthZResolverApi, PolicyEnforcer};
use time::OffsetDateTime;
use toolkit::api::canonical_prelude::CanonicalError;
use toolkit_gts::gts_id;
use toolkit_macros::domain_model;
use toolkit_odata::{ODataQuery, Page, PageInfo};
use toolkit_security::{AccessScope, PlatformSecurityContext, ScopeFilter, pep_properties};
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::tenant::model::{TenantModel, TenantStatus};
use crate::domain::tenant::test_support::FakeTenantRepo;
use crate::domain::user_group::model::{
    NewUserGroup, UserGroupModel, UserGroupPatch, UserGroupState,
};
use crate::domain::user_group::replay::{RequestIdentity, StoredAnswer, Written};
use crate::domain::user_group::repo::{ChangeRecord, UserGroupRepo};

/// Grants the listed actions with the same constraints and records what it is
/// asked.
#[domain_model]
pub struct Policy {
    actions: Vec<&'static str>,
    pub constraints: Mutex<Vec<Constraint>>,
    pub asked: Mutex<Vec<EvaluationRequest>>,
    /// Whether the policy service says that it cannot answer.
    pub down: AtomicBool,
    /// How long each answer takes.
    pub takes: Mutex<Duration>,
    /// The resource types about which it takes a question and never answers.
    pub hangs_about: Mutex<Vec<&'static str>>,
}

impl Policy {
    /// Grants `actions` in these tenants.
    pub fn granting(actions: &[&'static str], tenants: &[Uuid]) -> Arc<Self> {
        Arc::new(Self {
            actions: actions.to_vec(),
            constraints: Mutex::new(vec![all_of(vec![owner_in(tenants)])]),
            asked: Mutex::default(),
            down: AtomicBool::default(),
            takes: Mutex::default(),
            hangs_about: Mutex::default(),
        })
    }

    pub fn enforcer(self: &Arc<Self>) -> PolicyEnforcer {
        PolicyEnforcer::new(Arc::clone(self) as Arc<dyn AuthZResolverApi>)
            .with_capabilities(vec![Capability::TenantHierarchy])
    }
}

#[async_trait]
impl AuthZResolverApi for Policy {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        let decision = self.actions.contains(&request.action.name.as_str());
        let hangs = {
            let hangs_about = self.hangs_about.lock().expect("lock");
            hangs_about.contains(&request.resource.resource_type.as_str())
        };
        // The text belongs to the policy service, and it can say anything.
        let failure = format!("no rule for {}", request.subject.id);
        self.asked.lock().expect("lock").push(request);
        if hangs {
            std::future::pending::<()>().await;
        }
        let takes = *self.takes.lock().expect("lock");
        tokio::time::sleep(takes).await;
        if self.down.load(Ordering::SeqCst) {
            return Err(CanonicalError::internal(failure).create());
        }
        Ok(EvaluationResponse {
            decision,
            context: EvaluationResponseContext {
                constraints: if decision {
                    self.constraints.lock().expect("lock").clone()
                } else {
                    Vec::new()
                },
                deny_reason: None,
            },
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

pub fn all_of(predicates: Vec<Predicate>) -> Constraint {
    Constraint { predicates }
}

pub fn owner_in(tenants: &[Uuid]) -> Predicate {
    Predicate::In(InPredicate::new(
        pep_properties::OWNER_TENANT_ID,
        tenants.iter().copied(),
    ))
}

pub fn group_is(group_id: Uuid) -> Predicate {
    Predicate::Eq(EqPredicate::new(pep_properties::RESOURCE_ID, group_id))
}

/// The type of every seeded tenant.
pub const TENANT_TYPE: &str = gts_id!("cf.core.am.tenant_type.v1~cf.core.am.customer.v1~");

pub fn seed_tenant(tenants: &FakeTenantRepo, id: Uuid, status: TenantStatus) {
    tenants.insert_tenant_raw(TenantModel {
        id,
        parent_id: None,
        name: "tenant".to_owned(),
        status,
        self_managed: false,
        tenant_type_uuid: gts::GtsId::try_new(TENANT_TYPE)
            .expect("a type id")
            .to_uuid(),
        depth: 0,
        created_at: OffsetDateTime::UNIX_EPOCH,
        updated_at: OffsetDateTime::UNIX_EPOCH,
        deleted_at: None,
    });
}

/// One call of the service to the repository.
#[domain_model]
#[derive(Debug, Clone)]
pub enum RepoCall {
    Create(NewUserGroup, ChangeRecord),
    FindAnswer(AccessScope, RequestIdentity),
    Find,
    FindMany(BTreeSet<Uuid>),
    List(ODataQuery),
    Update(Uuid, i64, UserGroupPatch, ChangeRecord),
    DeleteExpired(u64),
}

#[domain_model]
#[derive(Default)]
pub struct FakeUserGroupRepo {
    groups: Mutex<Vec<UserGroupModel>>,
    calls: Mutex<Vec<RepoCall>>,
    /// The stored answer to every request with a key.
    pub answer: Mutex<Option<StoredAnswer>>,
    /// How many expired answers there are.
    pub expired: Mutex<u64>,
    /// Whether the database does not answer a read of several groups.
    pub down: AtomicBool,
    /// Whether the answer to the COMMIT of a write gets lost.
    pub loses_answers: AtomicBool,
}

impl FakeUserGroupRepo {
    /// Store an active group at version 1 and return its id.
    pub fn seed(&self, tenant_id: Uuid, name: &str) -> Uuid {
        let id = Uuid::new_v4();
        self.seed_as(tenant_id, id, name);
        id
    }

    /// Like [`Self::seed`], with a given id.
    pub fn seed_as(&self, tenant_id: Uuid, id: Uuid, name: &str) {
        let group = model(tenant_id, id, name);
        self.groups.lock().expect("lock").push(group);
    }

    /// The calls since the last time this was asked.
    pub fn take_calls(&self) -> Vec<RepoCall> {
        std::mem::take(&mut *self.calls.lock().expect("lock"))
    }

    fn demand_answer(&self) -> Result<(), DomainError> {
        if self.loses_answers.load(Ordering::SeqCst) {
            return Err(DomainError::outcome_unknown());
        }
        Ok(())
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
    ) -> Result<Written<UserGroup>, DomainError> {
        self.record(RepoCall::Create(new.clone(), record.clone()));
        self.demand_answer()?;
        let group = model(new.tenant_id, new.id, new.name.as_str());
        self.groups.lock().expect("lock").push(group.clone());
        Ok(Written::Fresh(group.into()))
    }

    async fn find_answer(
        &self,
        scope: &AccessScope,
        _tenant_id: Uuid,
        request: &RequestIdentity,
    ) -> Result<Option<StoredAnswer>, DomainError> {
        self.record(RepoCall::FindAnswer(scope.clone(), request.clone()));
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

    async fn find_many(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        group_ids: &BTreeSet<Uuid>,
    ) -> Result<Vec<UserGroupModel>, DomainError> {
        self.record(RepoCall::FindMany(group_ids.clone()));
        if self.down.load(Ordering::SeqCst) {
            return Err(DomainError::service_unavailable("no database"));
        }
        let groups = self.groups.lock().expect("lock");
        let found = groups
            .iter()
            .filter(|g| g.tenant_id == tenant_id && group_ids.contains(&g.id) && visible(scope, g));
        Ok(found.cloned().collect())
    }

    async fn list(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Page<UserGroupModel>, DomainError> {
        self.record(RepoCall::List(query.clone()));
        if self.down.load(Ordering::SeqCst) {
            return Err(DomainError::service_unavailable("no database"));
        }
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
    ) -> Result<Written<UserGroup>, DomainError> {
        self.record(RepoCall::Update(
            group_id,
            expected_version,
            patch.clone(),
            record.clone(),
        ));
        self.demand_answer()?;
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
            name.as_str().clone_into(&mut group.name);
            group.version += 1;
        }
        Ok(Written::Fresh(group.clone().into()))
    }

    async fn delete_expired_operations(&self, limit: u64) -> Result<u64, DomainError> {
        self.record(RepoCall::DeleteExpired(limit));
        let mut expired = self.expired.lock().expect("lock");
        let deleted = limit.min(*expired);
        *expired -= deleted;
        Ok(deleted)
    }
}
