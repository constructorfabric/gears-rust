//! `UserGroupService`: create, read, list and rename the user groups of a
//! tenant.
//!
//! Every operation starts with the same two steps:
//!
//! 1. The policy decides on the action and returns the caller's scope. A
//!    caller without the permission is refused before any read.
//! 2. The tenant is read under that scope and must be active. A tenant the
//!    caller cannot see is `NotFound`. This must come before every repository
//!    write, because the repository reports an inactive tenant without a look
//!    at the scope.
//!
//! [`enter`] does both, here and for the members and the deletions of groups.
//! [`UserGroupService::create`] narrows the scope between them, see
//! [`creation_scope`].
//!
//! The scope then goes to the repository, which applies it to every group the
//! caller names or lists.
//!
//! A create or a rename can carry an `Idempotency-Key`. The repository looks
//! it up inside the transaction of the change, so a repeated request passes
//! the two steps above like any other. A create or a rename that is refused
//! leaves one audit line here. The line of a change comes from the outbox,
//! see [`crate::domain::user_group::audit`].

use std::sync::Arc;

use account_management_sdk::{
    CreateUserGroupRequest, USER_GROUP_RESOURCE_TYPE, UpdateUserGroupRequest, UserGroup,
    UserGroupWriteOptions,
};
use authz_resolver_sdk::PolicyEnforcer;
use authz_resolver_sdk::pep::ResourceType;
use tokio_util::sync::CancellationToken;
use toolkit_macros::domain_model;
use toolkit_odata::{ODataQuery, Page, short_filter_hash};
use toolkit_security::{
    AccessScope, InTenantSubtreeScopeFilter, ScopeConstraint, ScopeFilter, SecurityContext,
    pep_properties,
};
use uuid::Uuid;

use crate::domain::authz::authz_scope;
use crate::domain::error::DomainError;
use crate::domain::tenant::repo::TenantRepo;
use crate::domain::tenant::resolve::find_active_tenant;
use crate::domain::user_group::audit::{GroupAuditEvent, Operation};
use crate::domain::user_group::listing::{PageLimit, bind_cursor, refuse_select};
use crate::domain::user_group::model::{GroupName, NewUserGroup, UserGroupModel, UserGroupPatch};
use crate::domain::user_group::replay::{
    KeyedOperation, RequestIdentity, RequestKey, StoredAnswer, Written, name_the_key,
};
use crate::domain::user_group::repo::{ChangeRecord, UserGroupRepo};

/// The rows that one statement of the sweep deletes at most.
const SWEEP_BATCH: u64 = 256;

/// The batches of one sweep at most.
const SWEEP_ROUNDS: u32 = 40;

/// Call `delete` with the size of a batch until a batch is not full. After
/// [`SWEEP_ROUNDS`] batches, and when `stop` is cancelled, the rest waits for the
/// next tick. Returns the number of deleted rows.
pub(super) async fn sweep<F>(
    stop: &CancellationToken,
    delete: impl Fn(u64) -> F + Send,
) -> Result<u64, DomainError>
where
    F: Future<Output = Result<u64, DomainError>> + Send,
{
    let mut deleted = 0;
    for _ in 0..SWEEP_ROUNDS {
        if stop.is_cancelled() {
            break;
        }
        let batch = delete(SWEEP_BATCH).await?;
        deleted += batch;
        if batch < SWEEP_BATCH {
            break;
        }
    }
    Ok(deleted)
}

/// What the policy is asked.
pub(crate) mod pep {
    use super::{ResourceType, USER_GROUP_RESOURCE_TYPE, pep_properties};

    /// A user group. `OWNER_TENANT_ID` is the tenant of the path and
    /// `RESOURCE_ID` is the group, when the operation names one.
    pub const USER_GROUP: ResourceType = ResourceType::from_static(
        USER_GROUP_RESOURCE_TYPE,
        &[pep_properties::OWNER_TENANT_ID, pep_properties::RESOURCE_ID],
    );

    /// One action per operation, so that each can be granted alone.
    pub mod actions {
        /// Create a group.
        pub const CREATE: &str = "create";
        /// Read one group.
        pub const READ: &str = "read";
        /// List the groups of a tenant.
        pub const LIST: &str = "list";
        /// Rename a group.
        pub const UPDATE: &str = "update";
        /// Delete a group and read the outcome, see
        /// [`UserGroupDeletionService`](crate::domain::user_group::deletion::service::UserGroupDeletionService).
        pub const DELETE: &str = "delete";

        /// Every action. The permission catalog test compares it with the
        /// registered permissions.
        #[cfg(test)]
        pub const ALL: &[&str] = &[CREATE, READ, LIST, UPDATE, DELETE];
    }
}

/// The operations on tenant-owned user groups.
#[domain_model]
pub struct UserGroupService {
    tenants: Arc<dyn TenantRepo>,
    groups: Arc<dyn UserGroupRepo>,
    enforcer: PolicyEnforcer,
    page_limit: PageLimit,
    /// Whether the deployment uses the user groups of AM. While it does not,
    /// no group is created, and everything else works.
    enabled: bool,
}

impl UserGroupService {
    /// `listing_max_top` is the page size limit of the deployment for all
    /// lists. A page of user groups never has more than 100 groups. `enabled`
    /// is `user_groups.enabled` of the configuration.
    #[must_use]
    pub fn new(
        tenants: Arc<dyn TenantRepo>,
        groups: Arc<dyn UserGroupRepo>,
        enforcer: PolicyEnforcer,
        listing_max_top: u32,
        enabled: bool,
    ) -> Self {
        Self {
            tenants,
            groups,
            enforcer,
            page_limit: PageLimit::new(listing_max_top),
            enabled,
        }
    }

    /// Create an active group at version 1.
    ///
    /// # Errors
    ///
    /// * The errors of [`enter`]. A caller whose scope covers only
    ///   single groups of the tenant gets [`DomainError::NotFound`] for the
    ///   tenant.
    /// * [`DomainError::Validation`] when the name or the idempotency key is
    ///   not valid.
    /// * [`DomainError::UserGroupsDisabled`] when the deployment does not use
    ///   the user groups of AM. A repeated request still gets its first answer.
    /// * The errors of [`UserGroupRepo::create`].
    pub async fn create(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        input: CreateUserGroupRequest,
        options: UserGroupWriteOptions,
    ) -> Result<Written<UserGroup>, DomainError> {
        let event = GroupAuditEvent::new(ctx, Operation::CreateGroup, tenant_id, None);
        self.try_create(ctx, tenant_id, input, options, event.event_id)
            .await
            .inspect_err(|err| event.refused(err).log())
            .map_err(name_the_key)
    }

    async fn try_create(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        input: CreateUserGroupRequest,
        options: UserGroupWriteOptions,
        event_id: Uuid,
    ) -> Result<Written<UserGroup>, DomainError> {
        let scope = authz_scope(
            &self.enforcer,
            ctx,
            &pep::USER_GROUP,
            pep::actions::CREATE,
            tenant_id,
            None,
            |request| request,
        )
        .await?;
        let scope = creation_scope(&scope);
        require_active_tenant(&*self.tenants, &scope, tenant_id).await?;
        // Before the key: its hash covers the name, which can be very long until here.
        let name = GroupName::normalize(&input.name)?;
        let operation = KeyedOperation::CreateGroup;
        let key = options
            .idempotency_key
            .map(|key| RequestKey::new(operation, key, &input, None))
            .transpose()?;
        let record = ChangeRecord {
            event_id,
            requested_by: ctx.into(),
            key,
        };
        if !self.enabled {
            let request = record.request(operation);
            let answer = answer_while_disabled(&*self.groups, &scope, tenant_id, request.as_ref());
            return answer.await?.into_group().map(Written::Replayed);
        }
        let new = NewUserGroup {
            tenant_id,
            id: Uuid::new_v4(),
            name,
        };
        self.groups.create(&scope, &new, &record).await
    }

    /// Read one group in any state.
    ///
    /// # Errors
    ///
    /// * The errors of [`enter`].
    /// * [`DomainError::UserGroupNotFound`] when the group is absent or
    ///   outside the caller's scope.
    pub async fn get(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
    ) -> Result<UserGroup, DomainError> {
        let scope = self
            .enter(ctx, pep::actions::READ, tenant_id, Some(group_id))
            .await?;
        find_group(&*self.groups, &scope, tenant_id, group_id)
            .await
            .map(Into::into)
    }

    /// Read one page of the groups the caller may see.
    ///
    /// # Errors
    ///
    /// * The errors of [`enter`].
    /// * [`DomainError::Validation`] when the limit is not 1 to 100, `query`
    ///   selects fields, or the cursor was issued for another list.
    /// * The errors of [`UserGroupRepo::list`].
    pub async fn list(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        mut query: ODataQuery,
    ) -> Result<Page<UserGroup>, DomainError> {
        let scope = self.enter(ctx, pep::actions::LIST, tenant_id, None).await?;
        let list = "list_user_groups";
        refuse_select(&query, list)?;
        query.limit = Some(self.page_limit.size(query.limit)?);
        let filter = short_filter_hash(query.filter()).unwrap_or_default();
        let query = bind_cursor(query, list, ctx, &scope, tenant_id, &filter)?;
        let page = self.groups.list(&scope, tenant_id, &query).await?;
        Ok(page.map_items(Into::into))
    }

    /// Rename a group that still has `expected_version`.
    ///
    /// # Errors
    ///
    /// * The errors of [`enter`].
    /// * [`DomainError::Validation`] when `input` sets no field, or the name
    ///   or the idempotency key is not valid.
    /// * The errors of [`UserGroupRepo::update`].
    pub async fn update(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
        expected_version: i64,
        input: UpdateUserGroupRequest,
        options: UserGroupWriteOptions,
    ) -> Result<Written<UserGroup>, DomainError> {
        let event = GroupAuditEvent::new(ctx, Operation::RenameGroup, tenant_id, Some(group_id));
        let id = event.event_id;
        self.try_update(
            ctx,
            tenant_id,
            group_id,
            expected_version,
            input,
            options,
            id,
        )
        .await
        .inspect_err(|err| event.refused(err).log())
        .map_err(name_the_key)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the request of the caller, and the id of its event"
    )]
    async fn try_update(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
        expected_version: i64,
        input: UpdateUserGroupRequest,
        options: UserGroupWriteOptions,
        event_id: Uuid,
    ) -> Result<Written<UserGroup>, DomainError> {
        let scope = self
            .enter(ctx, pep::actions::UPDATE, tenant_id, Some(group_id))
            .await?;
        if input.is_empty() {
            return Err(DomainError::Validation {
                detail: "the request changes no field of the user group".to_owned(),
            });
        }
        // Before the key, as in `try_create`.
        let name = input
            .name
            .as_deref()
            .map(GroupName::normalize)
            .transpose()?;
        let key = options
            .idempotency_key
            .map(|key| {
                let operation = KeyedOperation::RenameGroup(group_id);
                RequestKey::new(operation, key, &input, Some(expected_version))
            })
            .transpose()?;
        let patch = UserGroupPatch { name };
        let record = ChangeRecord {
            event_id,
            requested_by: ctx.into(),
            key,
        };
        self.groups
            .update(
                &scope,
                tenant_id,
                group_id,
                expected_version,
                &patch,
                &record,
            )
            .await
    }

    /// Delete stored answers and finished deletions of groups that have expired,
    /// for the background task of the gear, until `stop` is cancelled. Returns
    /// their number.
    ///
    /// One batch would not be enough, because every change of a member leaves an
    /// answer too.
    ///
    /// # Errors
    ///
    /// The errors of [`UserGroupRepo::delete_expired_operations`].
    pub async fn delete_expired_operations(
        &self,
        stop: &CancellationToken,
    ) -> Result<u64, DomainError> {
        sweep(stop, |limit| self.groups.delete_expired_operations(limit)).await
    }

    /// See [`enter`].
    async fn enter(
        &self,
        ctx: &SecurityContext,
        action: &str,
        tenant_id: Uuid,
        group_id: Option<Uuid>,
    ) -> Result<AccessScope, DomainError> {
        let (enforcer, tenants) = (&self.enforcer, &*self.tenants);
        let resource = &pep::USER_GROUP;
        enter(
            enforcer, tenants, ctx, resource, action, tenant_id, group_id,
        )
        .await
    }
}

/// The two steps before every operation on user groups: authorize `action` on
/// `resource`, and resolve the tenant. Returns the scope that the repository applies
/// to the groups and to their members. `group_id` is `None` when the request does not
/// name a group.
///
/// # Errors
///
/// * [`DomainError::CrossTenantDenied`] when the policy refuses the action
///   or its answer cannot be compiled.
/// * [`DomainError::NotFound`] when the tenant does not exist or is
///   outside the caller's scope.
/// * [`DomainError::TenantNotActive`] when the tenant is not active.
/// * [`DomainError::ServiceUnavailable`] when the policy service or the
///   database is not available.
pub(crate) async fn enter(
    enforcer: &PolicyEnforcer,
    tenants: &dyn TenantRepo,
    ctx: &SecurityContext,
    resource: &ResourceType,
    action: &str,
    tenant_id: Uuid,
    group_id: Option<Uuid>,
) -> Result<AccessScope, DomainError> {
    let as_it_is = |request| request;
    let scope = authz_scope(
        enforcer, ctx, resource, action, tenant_id, group_id, as_it_is,
    )
    .await?;
    require_active_tenant(tenants, &scope, tenant_id).await?;
    Ok(scope)
}

/// The answer to a request that the switch `user_groups.enabled` stops: the
/// first answer for a repeated request, and a refusal for a new one. Only for a
/// caller who has passed the policy and the tenant check. `scope` is what the
/// policy has given for this request.
///
/// # Errors
///
/// * [`DomainError::UserGroupsDisabled`] for a new request.
/// * The errors of [`UserGroupRepo::find_answer`].
pub(crate) async fn answer_while_disabled(
    groups: &dyn UserGroupRepo,
    scope: &AccessScope,
    tenant_id: Uuid,
    replay: Option<&RequestIdentity>,
) -> Result<StoredAnswer, DomainError> {
    let Some(request) = replay else {
        return Err(DomainError::UserGroupsDisabled);
    };
    groups
        .find_answer(scope, tenant_id, request)
        .await?
        .ok_or(DomainError::UserGroupsDisabled)
}

/// A group in any state that `scope` lets the caller see. `scope` is a scope
/// for groups or for their members.
///
/// # Errors
///
/// * [`DomainError::UserGroupNotFound`] when the group is absent or outside
///   `scope`.
/// * The errors of [`UserGroupRepo::find`].
pub(crate) async fn find_group(
    groups: &dyn UserGroupRepo,
    scope: &AccessScope,
    tenant_id: Uuid,
    group_id: Uuid,
) -> Result<UserGroupModel, DomainError> {
    groups
        .find(scope, tenant_id, group_id)
        .await?
        .ok_or_else(|| DomainError::UserGroupNotFound {
            detail: format!("user group {group_id} not found"),
            resource: group_id.to_string(),
        })
}

/// Require the tenant to exist in the caller's scope and to be active. `scope`
/// is a scope for groups or for their members.
///
/// # Errors
///
/// The errors of [`find_active_tenant`].
pub(crate) async fn require_active_tenant(
    tenants: &dyn TenantRepo,
    scope: &AccessScope,
    tenant_id: Uuid,
) -> Result<(), DomainError> {
    find_active_tenant(tenants, &tenant_scope(scope), tenant_id)
        .await
        .map(drop)
}

/// The part of a scope that can cover a group that does not exist yet.
///
/// The server issues the id of a new group, so a constraint with a filter on
/// the group never covers it. Without this step a grant for one group would
/// be a grant to create groups in its tenant, because the insert itself is
/// not filtered.
fn creation_scope(groups: &AccessScope) -> AccessScope {
    if groups.is_unconstrained() {
        return AccessScope::allow_all();
    }
    let names_a_group = |filter: &ScopeFilter| filter.property() == pep_properties::RESOURCE_ID;
    let constraints = groups
        .constraints()
        .iter()
        .filter(|constraint| !constraint.filters().iter().any(names_a_group))
        .cloned()
        .collect();
    AccessScope::from_constraints(constraints)
}

/// The scope for the `tenants` table that follows from a scope for groups or
/// for their members: the filters on the owner tenant apply to the tenant's own
/// id, and the filters on the group are dropped.
///
/// A constraint shows no tenant when it has no filter on the owner tenant or
/// has a filter that this function does not know.
pub(crate) fn tenant_scope(groups: &AccessScope) -> AccessScope {
    if groups.is_unconstrained() {
        return AccessScope::allow_all();
    }
    let constraints = groups
        .constraints()
        .iter()
        .filter_map(tenant_constraint)
        .collect();
    AccessScope::from_constraints(constraints)
}

fn tenant_constraint(constraint: &ScopeConstraint) -> Option<ScopeConstraint> {
    let mut filters = Vec::new();
    for filter in constraint.filters() {
        match filter.property() {
            pep_properties::OWNER_TENANT_ID => filters.push(on_tenant_id(filter)?),
            pep_properties::RESOURCE_ID => {}
            _ => return None,
        }
    }
    ScopeConstraint::try_new(filters).ok()
}

/// The same filter on the id of a row of `tenants`. `None` for a Resource
/// Group filter, which AM cannot evaluate, and for a kind added later.
fn on_tenant_id(filter: &ScopeFilter) -> Option<ScopeFilter> {
    let property = pep_properties::RESOURCE_ID;
    match filter {
        ScopeFilter::Eq(eq) => Some(ScopeFilter::eq(property, eq.value().clone())),
        ScopeFilter::In(set) => Some(ScopeFilter::r#in(property, set.values().to_vec())),
        ScopeFilter::InTenantSubtree(subtree) => Some(ScopeFilter::InTenantSubtree(
            InTenantSubtreeScopeFilter::with_descendant_status(
                property,
                subtree.root_tenant_id().clone(),
                subtree.respect_barriers(),
                subtree.descendant_status().to_vec(),
            ),
        )),
        _ => None,
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "service_tests.rs"]
mod service_tests;
