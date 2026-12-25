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
//! [`UserGroupService::enter`] does both. [`UserGroupService::create`] narrows
//! the scope between them, see [`creation_scope`].
//!
//! The scope then goes to the repository, which applies it to every group the
//! caller names or lists.
//!
//! A create or a rename can carry an `Idempotency-Key`. The repository looks
//! it up inside the transaction of the change, so a repeated request passes
//! the two steps above like any other. A create or a rename that is refused
//! leaves one audit line here. The line of a change comes from the outbox,
//! see [`audit`].

use std::sync::Arc;

use account_management_sdk::{
    CreateUserGroupRequest, USER_GROUP_RESOURCE_TYPE, UpdateUserGroupRequest, UserGroup,
    UserGroupWriteOptions,
};
use authz_resolver_sdk::PolicyEnforcer;
use authz_resolver_sdk::pep::ResourceType;
use toolkit_macros::domain_model;
use toolkit_odata::{ODataQuery, Page, short_filter_hash};
use toolkit_security::{
    AccessScope, InTenantSubtreeScopeFilter, ScopeConstraint, ScopeFilter, ScopeValue,
    SecurityContext, pep_properties,
};
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::tenant::repo::TenantRepo;
use crate::domain::tenant::resolve::find_active_tenant;
use crate::domain::user_group::audit::{self, GroupAuditEvent};
use crate::domain::user_group::model::{NewUserGroup, UserGroupPatch, normalize_group_name};
use crate::domain::user_group::replay::{
    RequestIdentity, StoredAnswer, Written, collection_path, group_path,
};
use crate::domain::user_group::repo::{ChangeRecord, UserGroupRepo};

/// The largest page a caller may ask for.
const MAX_PAGE_SIZE: u64 = 100;

/// The page size when the caller does not ask for one.
const DEFAULT_PAGE_SIZE: u64 = 50;

/// The stored answers that one statement of the sweep deletes at most.
const SWEEP_BATCH: u64 = 256;

/// The batches of one sweep at most.
const SWEEP_ROUNDS: u32 = 40;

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
        /// Registered as a permission. No operation needs it yet.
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
    /// At most [`MAX_PAGE_SIZE`]. A deployment can lower it.
    max_page_size: u64,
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
            max_page_size: u64::from(listing_max_top).min(MAX_PAGE_SIZE),
            enabled,
        }
    }

    /// Create an active group at version 1.
    ///
    /// # Errors
    ///
    /// * The errors of [`Self::enter`]. A caller whose scope covers only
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
        self.try_create(ctx, tenant_id, input, options)
            .await
            .inspect_err(|err| {
                GroupAuditEvent::new(ctx, audit::CREATE, tenant_id, None)
                    .refused(err)
                    .log();
            })
    }

    async fn try_create(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        input: CreateUserGroupRequest,
        options: UserGroupWriteOptions,
    ) -> Result<Written<UserGroup>, DomainError> {
        let scope = self
            .authorize(ctx, pep::actions::CREATE, tenant_id, None)
            .await?;
        let scope = creation_scope(&scope);
        require_active_tenant(&*self.tenants, &scope, tenant_id).await?;
        let target = collection_path(tenant_id);
        let replay = options
            .idempotency_key
            .map(|key| RequestIdentity::new(ctx.into(), "POST", target, key, &input, None))
            .transpose()?;
        if !self.enabled {
            return answer_while_disabled(&*self.groups, tenant_id, replay.as_ref())
                .await
                .map(Written::Replayed);
        }
        let new = NewUserGroup {
            tenant_id,
            id: Uuid::new_v4(),
            name: normalize_group_name(&input.name)?,
        };
        let record = ChangeRecord {
            event: GroupAuditEvent::new(ctx, audit::CREATE, tenant_id, Some(new.id)),
            replay,
        };
        let written = self.groups.create(&scope, &new, &record).await?;
        Ok(written.map(Into::into))
    }

    /// Read one group in any state.
    ///
    /// # Errors
    ///
    /// * The errors of [`Self::enter`].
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
        self.groups
            .find(&scope, tenant_id, group_id)
            .await?
            .map(Into::into)
            .ok_or_else(|| DomainError::UserGroupNotFound {
                detail: format!("user group {group_id} not found"),
                resource: group_id.to_string(),
            })
    }

    /// Read one page of the groups the caller may see.
    ///
    /// # Errors
    ///
    /// * The errors of [`Self::enter`].
    /// * [`DomainError::Validation`] when the limit is not 1 to 100 or the
    ///   cursor was issued for another list.
    /// * The errors of [`UserGroupRepo::list`].
    pub async fn list(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        mut query: ODataQuery,
    ) -> Result<Page<UserGroup>, DomainError> {
        let scope = self.enter(ctx, pep::actions::LIST, tenant_id, None).await?;
        query.limit = Some(self.page_size(query.limit)?);
        let fingerprint = list_fingerprint(ctx, &scope, tenant_id, &query);
        let query = bind_cursor(query, fingerprint)?;
        let page = self.groups.list(&scope, tenant_id, &query).await?;
        Ok(page.map_items(Into::into))
    }

    /// Rename a group that still has `expected_version`.
    ///
    /// # Errors
    ///
    /// * The errors of [`Self::enter`].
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
        self.try_update(ctx, tenant_id, group_id, expected_version, input, options)
            .await
            .inspect_err(|err| {
                GroupAuditEvent::new(ctx, audit::UPDATE, tenant_id, Some(group_id))
                    .refused(err)
                    .log();
            })
    }

    async fn try_update(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
        expected_version: i64,
        input: UpdateUserGroupRequest,
        options: UserGroupWriteOptions,
    ) -> Result<Written<UserGroup>, DomainError> {
        let scope = self
            .enter(ctx, pep::actions::UPDATE, tenant_id, Some(group_id))
            .await?;
        if input.is_empty() {
            return Err(DomainError::Validation {
                detail: "the request changes no field of the user group".to_owned(),
            });
        }
        let target = group_path(tenant_id, group_id);
        let replay = options
            .idempotency_key
            .map(|key| {
                let version = Some(expected_version);
                RequestIdentity::new(ctx.into(), "PATCH", target, key, &input, version)
            })
            .transpose()?;
        let patch = UserGroupPatch {
            name: input
                .name
                .as_deref()
                .map(normalize_group_name)
                .transpose()?,
        };
        let record = ChangeRecord {
            event: GroupAuditEvent::new(ctx, audit::UPDATE, tenant_id, Some(group_id)),
            replay,
        };
        let written = self
            .groups
            .update(
                &scope,
                tenant_id,
                group_id,
                expected_version,
                &patch,
                &record,
            )
            .await?;
        Ok(written.map(Into::into))
    }

    /// Delete stored answers that have expired, for the background task of the
    /// gear. Returns their number.
    ///
    /// It deletes batch after batch until one is not full, because every change
    /// of a member leaves an answer too. After [`SWEEP_ROUNDS`] batches the rest
    /// waits for the next tick.
    ///
    /// # Errors
    ///
    /// The errors of [`UserGroupRepo::delete_expired_operations`].
    pub async fn delete_expired_operations(&self) -> Result<u64, DomainError> {
        let mut deleted = 0;
        for _ in 0..SWEEP_ROUNDS {
            let batch = self.groups.delete_expired_operations(SWEEP_BATCH).await?;
            deleted += batch;
            if batch < SWEEP_BATCH {
                break;
            }
        }
        Ok(deleted)
    }

    /// Authorize `action` and resolve the tenant. Returns the scope that the
    /// repository applies to `user_groups`.
    ///
    /// # Errors
    ///
    /// * [`DomainError::CrossTenantDenied`] when the policy refuses the action
    ///   or its answer cannot be compiled.
    /// * [`DomainError::NotFound`] when the tenant does not exist or is
    ///   outside the caller's scope.
    /// * [`DomainError::Validation`] when the tenant is not active.
    /// * [`DomainError::ServiceUnavailable`] when the policy service or the
    ///   database is not available.
    async fn enter(
        &self,
        ctx: &SecurityContext,
        action: &str,
        tenant_id: Uuid,
        group_id: Option<Uuid>,
    ) -> Result<AccessScope, DomainError> {
        let scope = self.authorize(ctx, action, tenant_id, group_id).await?;
        require_active_tenant(&*self.tenants, &scope, tenant_id).await?;
        Ok(scope)
    }

    async fn authorize(
        &self,
        ctx: &SecurityContext,
        action: &str,
        tenant_id: Uuid,
        group_id: Option<Uuid>,
    ) -> Result<AccessScope, DomainError> {
        crate::domain::authz::authz_scope(
            &self.enforcer,
            ctx,
            &pep::USER_GROUP,
            action,
            tenant_id,
            group_id,
            |request| request,
        )
        .await
    }

    fn page_size(&self, requested: Option<u64>) -> Result<u64, DomainError> {
        let limit = requested.unwrap_or(DEFAULT_PAGE_SIZE);
        if !(1..=MAX_PAGE_SIZE).contains(&limit) {
            return Err(DomainError::Validation {
                detail: format!("limit must be 1 to {MAX_PAGE_SIZE}, got {limit}"),
            });
        }
        Ok(limit.min(self.max_page_size))
    }
}

/// The answer to a request that the switch `user_groups.enabled` stops: the
/// first answer for a repeated request, and a refusal for a new one. Only for a
/// caller who has passed the policy and the tenant check.
///
/// # Errors
///
/// * [`DomainError::UserGroupsDisabled`] for a new request.
/// * The errors of [`UserGroupRepo::find_answer`].
pub(crate) async fn answer_while_disabled(
    groups: &dyn UserGroupRepo,
    tenant_id: Uuid,
    replay: Option<&RequestIdentity>,
) -> Result<StoredAnswer, DomainError> {
    let Some(request) = replay else {
        return Err(DomainError::UserGroupsDisabled);
    };
    groups
        .find_answer(tenant_id, request)
        .await?
        .ok_or(DomainError::UserGroupsDisabled)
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

/// Accept only a cursor with this fingerprint, and give it to the cursors of
/// the next page.
///
/// A cursor without a fingerprint is refused too. The pagination helper would
/// accept it, but no cursor of this list is issued without one.
fn bind_cursor(mut query: ODataQuery, fingerprint: String) -> Result<ODataQuery, DomainError> {
    if let Some(cursor) = &query.cursor
        && cursor.f.as_ref() != Some(&fingerprint)
    {
        return Err(DomainError::Validation {
            detail: "list_user_groups query rejected: FILTER_MISMATCH (the cursor was issued \
                     for another filter, tenant or caller)"
                .to_owned(),
        });
    }
    query.filter_hash = Some(fingerprint);
    Ok(query)
}

/// What a cursor depends on: the caller, what the caller may see, the tenant
/// and the filter. It is a hash, because the client can read its cursor and
/// must not learn the scope from it.
fn list_fingerprint(
    ctx: &SecurityContext,
    scope: &AccessScope,
    tenant_id: Uuid,
    query: &ODataQuery,
) -> String {
    let source = format!(
        "{}|{tenant_id}|{}|{}",
        ctx.subject_id(),
        short_filter_hash(query.filter()).unwrap_or_default(),
        visibility(scope)
    );
    Uuid::new_v5(&Uuid::NAMESPACE_OID, source.as_bytes())
        .simple()
        .to_string()
}

/// The scope as text. The same constraints give the same text, whatever the
/// order in which the policy returned them.
fn visibility(scope: &AccessScope) -> String {
    let filter_text = |filter: &ScopeFilter| match filter {
        ScopeFilter::In(set) => {
            let values = sorted(set.values().iter().map(ScopeValue::to_string));
            format!("{} in {values:?}", set.property())
        }
        other => format!("{other:?}"),
    };
    let constraints = scope
        .constraints()
        .iter()
        .map(|constraint| format!("{:?}", sorted(constraint.filters().iter().map(filter_text))));
    format!("{} {:?}", scope.is_unconstrained(), sorted(constraints))
}

fn sorted(texts: impl Iterator<Item = String>) -> Vec<String> {
    let mut texts: Vec<_> = texts.collect();
    texts.sort_unstable();
    texts
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "service_tests.rs"]
mod service_tests;
