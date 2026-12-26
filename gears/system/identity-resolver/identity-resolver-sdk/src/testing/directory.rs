//! The mock of the identity directory.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use toolkit_canonical_errors::{CanonicalError, resource_error};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::Forced;
use crate::directory::{
    GetGroupsRequest, GetGroupsResponse, GetUsersRequest, GetUsersResponse, GroupInfo,
    IdentityDirectoryApi, IdentityDirectoryPluginBackend, IsUserInTenantRequest,
    IsUserInTenantResponse, UserInfo, require_viewer,
};
use crate::ids::TenantId;

/// Error scope of a viewer who may not use an operation.
#[resource_error(toolkit_gts::gts_id!("cf.core.identity_resolver.test_directory.v1~"))]
struct Directory;

/// A user that a provider holds in a test.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TestUser {
    /// The user with the names.
    pub info: UserInfo,
    /// The subjects of the viewers who may not see this user. Another viewer of the
    /// same tenant may.
    pub hidden_from: Vec<Uuid>,
}

/// A group that a provider holds in a test.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TestGroupInfo {
    /// The group with its name.
    pub info: GroupInfo,
    /// The subjects of the viewers who may not see this group. Another viewer of the
    /// same tenant may.
    pub hidden_from: Vec<Uuid>,
}

impl TestUser {
    /// A user whom every viewer of the tenant may see.
    #[must_use]
    pub const fn new(info: UserInfo) -> Self {
        Self {
            info,
            hidden_from: Vec::new(),
        }
    }

    /// Hides the user from these viewers, and from nobody else.
    #[must_use]
    pub fn hidden_from<'a>(mut self, viewers: impl IntoIterator<Item = &'a TestViewer>) -> Self {
        self.hidden_from = subjects(viewers);
        self
    }
}

impl TestGroupInfo {
    /// A group that every viewer of the tenant may see.
    #[must_use]
    pub const fn new(info: GroupInfo) -> Self {
        Self {
            info,
            hidden_from: Vec::new(),
        }
    }

    /// Hides the group from these viewers, and from nobody else.
    #[must_use]
    pub fn hidden_from<'a>(mut self, viewers: impl IntoIterator<Item = &'a TestViewer>) -> Self {
        self.hidden_from = subjects(viewers);
        self
    }
}

fn subjects<'a>(viewers: impl IntoIterator<Item = &'a TestViewer>) -> Vec<Uuid> {
    viewers
        .into_iter()
        .map(|viewer| viewer.subject_id)
        .collect()
}

impl From<UserInfo> for TestUser {
    fn from(info: UserInfo) -> Self {
        Self::new(info)
    }
}

impl From<GroupInfo> for TestGroupInfo {
    fn from(info: GroupInfo) -> Self {
        Self::new(info)
    }
}

/// Somebody who looks at records. A viewer may look up the users and the groups of the
/// own tenant that are not hidden from them, and nothing in another tenant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct TestViewer {
    /// The subject.
    pub subject_id: Uuid,
    /// The home tenant of the subject.
    pub tenant_id: TenantId,
    /// Whether the viewer has the permission of its own for `is_user_in_tenant`, in
    /// the own tenant.
    pub may_verify: bool,
}

impl TestViewer {
    /// The subject `subject_id` of the tenant `tenant_id`, who may not verify users.
    #[must_use]
    pub const fn new(subject_id: Uuid, tenant_id: TenantId) -> Self {
        Self {
            subject_id,
            tenant_id,
            may_verify: false,
        }
    }

    /// Gives the viewer the permission for `is_user_in_tenant`, in the own tenant.
    #[must_use]
    pub const fn with_verification(mut self) -> Self {
        self.may_verify = true;
        self
    }

    /// The context of this viewer, without a token.
    ///
    /// # Panics
    ///
    /// Never: both ids are there.
    #[must_use]
    pub fn context(&self) -> SecurityContext {
        SecurityContext::builder()
            .subject_id(self.subject_id)
            .subject_tenant_id(self.tenant_id.0)
            .build()
            .unwrap_or_else(|err| panic!("a context with both ids: {err}"))
    }
}

/// What the provider behind the directory holds in a test.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TestDirectory {
    /// The users of all tenants.
    pub users: Vec<TestUser>,
    /// The groups of all tenants.
    pub groups: Vec<TestGroupInfo>,
    /// The viewers with their permissions.
    pub viewers: Vec<TestViewer>,
}

impl TestDirectory {
    /// A provider that holds nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the users.
    #[must_use]
    pub fn with_users<T: Into<TestUser>>(mut self, users: impl IntoIterator<Item = T>) -> Self {
        self.users = users.into_iter().map(Into::into).collect();
        self
    }

    /// Sets the groups.
    #[must_use]
    pub fn with_groups<T: Into<TestGroupInfo>>(
        mut self,
        groups: impl IntoIterator<Item = T>,
    ) -> Self {
        self.groups = groups.into_iter().map(Into::into).collect();
        self
    }

    /// Sets the viewers.
    #[must_use]
    pub fn with_viewers(mut self, viewers: impl IntoIterator<Item = TestViewer>) -> Self {
        self.viewers = viewers.into_iter().collect();
        self
    }
}

#[derive(Default)]
struct State {
    holds: TestDirectory,
    users: Forced<GetUsersResponse>,
    groups: Forced<GetGroupsResponse>,
    in_tenant: Forced<IsUserInTenantResponse>,
    unreadable: HashMap<Uuid, CanonicalError>,
    viewers: Vec<SecurityContext>,
    user_calls: Vec<GetUsersRequest>,
    group_calls: Vec<GetGroupsRequest>,
    in_tenant_calls: Vec<IsUserInTenantRequest>,
}

impl State {
    /// The error of the source for one of `ids`.
    fn failed_part(&self, ids: impl IntoIterator<Item = Uuid>) -> Result<(), CanonicalError> {
        let failed = ids.into_iter().find_map(|id| self.unreadable.get(&id));
        failed.map_or(Ok(()), |error| Err(error.clone()))
    }
}

/// A provider of records in memory, with the real semantics.
///
/// It implements [`IdentityDirectoryApi`] for the tests of consumers, and
/// [`IdentityDirectoryPluginBackend`] for those of the resolver. Every viewer may
/// look up the own tenant and does not find what is hidden from them. Only one in
/// [`TestDirectory::viewers`] with `may_verify` may use `is_user_in_tenant`.
///
/// It refuses what the resolver refuses, and it records every call. Its `Debug` form
/// shows only counts.
///
/// ```ignore
/// let ann = UserInfo::new(user, tenant).with_display_name("Ann");
/// let mock = Arc::new(MockIdentityDirectory::new(TestDirectory::new().with_users([ann])));
/// hub.register::<dyn IdentityDirectoryApi>(mock.clone());
/// // ... the viewer gets the name ...
/// mock.fail_with(CanonicalError::service_unavailable().create());
/// // ... and then the records are not known.
/// ```
#[derive(Default)]
pub struct MockIdentityDirectory(Mutex<State>);

impl MockIdentityDirectory {
    /// A provider that holds exactly `directory`.
    #[must_use]
    pub fn new(directory: TestDirectory) -> Self {
        let mock = Self::default();
        mock.set(directory);
        mock
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Each critical section is a single push, insert or read.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Holds exactly `directory` from now on. Answers that were set stay.
    pub fn set(&self, directory: TestDirectory) {
        self.state().holds = directory;
    }

    /// Answers every `get_users` with `answer`, also with one that the contract does
    /// not allow.
    pub fn users_returns(&self, answer: Result<GetUsersResponse, CanonicalError>) {
        self.state().users = Some(answer);
    }

    /// Answers every `get_groups` with `answer`, also with one that the contract does
    /// not allow.
    pub fn groups_returns(&self, answer: Result<GetGroupsResponse, CanonicalError>) {
        self.state().groups = Some(answer);
    }

    /// Answers every `is_user_in_tenant` with `answer`.
    pub fn in_tenant_returns(&self, answer: Result<IsUserInTenantResponse, CanonicalError>) {
        self.state().in_tenant = Some(answer);
    }

    /// Answers all operations with `error`.
    pub fn fail_with(&self, error: CanonicalError) {
        let mut state = self.state();
        state.users = Some(Err(error.clone()));
        state.groups = Some(Err(error.clone()));
        state.in_tenant = Some(Err(error));
    }

    /// The source cannot read the record `id` and fails with `error`. A call that asks
    /// for it fails, also when it asks for other records too.
    pub fn fail_for(&self, id: Uuid, error: CanonicalError) {
        self.state().unreadable.insert(id, error);
    }

    /// The `get_users` requests so far, in order.
    #[must_use]
    pub fn user_calls(&self) -> Vec<GetUsersRequest> {
        self.state().user_calls.clone()
    }

    /// The `get_groups` requests so far, in order.
    #[must_use]
    pub fn group_calls(&self) -> Vec<GetGroupsRequest> {
        self.state().group_calls.clone()
    }

    /// The `is_user_in_tenant` requests so far, in order.
    #[must_use]
    pub fn in_tenant_calls(&self) -> Vec<IsUserInTenantRequest> {
        self.state().in_tenant_calls.clone()
    }

    /// The viewers of all calls so far, in order.
    #[must_use]
    pub fn viewers(&self) -> Vec<SecurityContext> {
        self.state().viewers.clone()
    }

    /// How many calls of all operations there were.
    #[must_use]
    pub fn call_count(&self) -> usize {
        self.state().viewers.len()
    }

    fn users(
        &self,
        ctx: SecurityContext,
        req: GetUsersRequest,
    ) -> Result<GetUsersResponse, CanonicalError> {
        let mut state = self.state();
        let valid = require_viewer(&ctx).and_then(|()| req.validate());
        let allowed = may_look_up(&ctx, req.tenant_id);
        let viewer = ctx.subject_id();
        state.viewers.push(ctx);
        state.user_calls.push(req.clone());
        valid?;
        if let Some(forced) = &state.users {
            return forced.clone();
        }
        allowed?;
        state.failed_part(req.user_ids.iter().map(|id| id.0))?;
        let asked: HashSet<_> = req.user_ids.into_iter().collect();
        let users = state.holds.users.iter();
        let found = users.filter(|user| user.info.tenant_id == req.tenant_id);
        let found = found.filter(|user| !user.hidden_from.contains(&viewer));
        let found = found.filter(|user| asked.contains(&user.info.id));
        Ok(GetUsersResponse::new(
            found.map(|user| user.info.clone()).collect(),
        ))
    }

    fn groups(
        &self,
        ctx: SecurityContext,
        req: GetGroupsRequest,
    ) -> Result<GetGroupsResponse, CanonicalError> {
        let mut state = self.state();
        let valid = require_viewer(&ctx).and_then(|()| req.validate());
        let allowed = may_look_up(&ctx, req.tenant_id);
        let viewer = ctx.subject_id();
        state.viewers.push(ctx);
        state.group_calls.push(req.clone());
        valid?;
        if let Some(forced) = &state.groups {
            return forced.clone();
        }
        allowed?;
        state.failed_part(req.group_ids.iter().map(|id| id.0))?;
        let asked: HashSet<_> = req.group_ids.into_iter().collect();
        let groups = state.holds.groups.iter();
        let found = groups.filter(|group| group.info.tenant_id == req.tenant_id);
        let found = found.filter(|group| !group.hidden_from.contains(&viewer));
        let found = found.filter(|group| asked.contains(&group.info.id));
        Ok(GetGroupsResponse::new(
            found.map(|group| group.info.clone()).collect(),
        ))
    }

    fn in_tenant(
        &self,
        ctx: SecurityContext,
        req: IsUserInTenantRequest,
    ) -> Result<IsUserInTenantResponse, CanonicalError> {
        let mut state = self.state();
        let valid = require_viewer(&ctx).and_then(|()| req.validate());
        let (viewer, tenant) = (ctx.subject_id(), ctx.subject_tenant_id());
        let user = req.user;
        state.viewers.push(ctx);
        state.in_tenant_calls.push(req);
        valid?;
        if let Some(forced) = &state.in_tenant {
            return forced.clone();
        }
        // Before anything is looked up: the refusal says nothing about the user.
        let may_verify = state.holds.viewers.iter().any(|known| {
            known.may_verify && known.subject_id == viewer && known.tenant_id.0 == tenant
        });
        if !may_verify || user.tenant_id.0 != tenant {
            return Err(denied());
        }
        state.failed_part([user.user_id.0])?;
        let in_tenant =
            state.holds.users.iter().any(|known| {
                known.info.tenant_id == user.tenant_id && known.info.id == user.user_id
            });
        Ok(IsUserInTenantResponse::new(in_tenant))
    }
}

fn denied() -> CanonicalError {
    Directory::permission_denied()
        .with_reason("NOT_ALLOWED")
        .create()
}

fn may_look_up(ctx: &SecurityContext, tenant_id: TenantId) -> Result<(), CanonicalError> {
    if ctx.subject_tenant_id() == tenant_id.0 {
        return Ok(());
    }
    Err(denied())
}

impl fmt::Debug for MockIdentityDirectory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state();
        f.debug_struct("MockIdentityDirectory")
            .field("users", &state.holds.users.len())
            .field("groups", &state.holds.groups.len())
            .field("calls", &state.viewers.len())
            .finish()
    }
}

/// Implements a contract of the directory for the mock.
macro_rules! answers {
    ($contract:ident) => {
        #[async_trait]
        impl $contract for MockIdentityDirectory {
            async fn get_users(
                &self,
                ctx: SecurityContext,
                req: GetUsersRequest,
            ) -> Result<GetUsersResponse, CanonicalError> {
                self.users(ctx, req)
            }

            async fn get_groups(
                &self,
                ctx: SecurityContext,
                req: GetGroupsRequest,
            ) -> Result<GetGroupsResponse, CanonicalError> {
                self.groups(ctx, req)
            }

            async fn is_user_in_tenant(
                &self,
                ctx: SecurityContext,
                req: IsUserInTenantRequest,
            ) -> Result<IsUserInTenantResponse, CanonicalError> {
                self.in_tenant(ctx, req)
            }
        }
    };
}

answers!(IdentityDirectoryApi);
answers!(IdentityDirectoryPluginBackend);

#[cfg(test)]
#[path = "directory_tests.rs"]
mod directory_tests;
