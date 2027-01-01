//! Support for tests (feature `test-util`).
//!
//! - [`MockIdentityResolver`]: users in memory, with the rules that a plugin keeps. It
//!   implements [`IdentityResolverApi`] for the tests of consumers, and
//!   [`IdentityResolverPluginBackend`] for those of the resolver;
//! - [`conformance`]: the suite that every plugin runs.
//!
//! ```ignore
//! use identity_resolver_sdk::testing::{MockIdentityResolver, TestRecords, TestViewer};
//!
//! let viewer = TestViewer::new(subject, tenant);
//! let ann = UserInfo::new(user, tenant).with_display_name("Ann");
//! let nobody = TestRecords::new().with_viewers([viewer]);
//! let mock = Arc::new(MockIdentityResolver::new(nobody.clone().with_users([ann])));
//! hub.register::<dyn IdentityResolverApi>(mock.clone());
//! // ... the viewer gets the name ...
//! mock.set(nobody);
//! // ... and none at the next call ...
//! mock.fail_with(CanonicalError::service_unavailable().create());
//! // ... and then the records are not known.
//! ```

pub mod conformance;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use toolkit_canonical_errors::{CanonicalError, resource_error};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::contract::{IdentityResolverApi, IdentityResolverPluginBackend};
use crate::ids::{TenantId, UserId};
use crate::models::{
    GetUsersRequest, GetUsersResponse, IsUserInTenantRequest, IsUserInTenantResponse, UserInfo,
};
use crate::viewer::require_viewer;

/// Error scope of a viewer who may not use an operation.
#[resource_error(toolkit_gts::gts_id!("cf.core.identity_resolver.test_provider.v1~"))]
struct Provider;

/// The answer that a test sets for one operation in place of the records.
type Forced<T> = Option<Result<T, CanonicalError>>;

/// A user that a provider holds in a test.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TestUser {
    /// The user with the names.
    pub info: UserInfo,
    /// The subjects of the viewers who may not see this user. Another viewer of the
    /// same tenant who may look up sees them.
    pub hidden_from: Vec<Uuid>,
}

impl TestUser {
    /// A user whom every viewer of the tenant who may look up sees.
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

/// Somebody who looks at records, with their permissions. All of them are for the own
/// tenant: a viewer may do nothing in another one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct TestViewer {
    /// The subject.
    pub subject_id: Uuid,
    /// The home tenant of the subject.
    pub tenant_id: TenantId,
    /// Whether the viewer has the permission for `get_users`. They then find the users that
    /// are not hidden from them.
    pub may_look_up: bool,
    /// Whether the viewer has the permission of its own for `is_user_in_tenant`.
    pub may_verify: bool,
}

impl TestViewer {
    /// The subject `subject_id` of the tenant `tenant_id`, who may look up users and may
    /// not verify them.
    #[must_use]
    pub const fn new(subject_id: Uuid, tenant_id: TenantId) -> Self {
        Self {
            subject_id,
            tenant_id,
            may_look_up: true,
            may_verify: false,
        }
    }

    /// Takes the permission for `get_users` away. The viewer is still of this tenant.
    #[must_use]
    pub const fn without_lookup(mut self) -> Self {
        self.may_look_up = false;
        self
    }

    /// Gives the viewer the permission for `is_user_in_tenant`.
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

/// What the provider behind the resolver holds in a test: its users, and the viewers
/// with their permissions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TestRecords {
    /// The users of all tenants.
    pub users: Vec<TestUser>,
    /// The viewers with their permissions. Nobody else has one.
    pub viewers: Vec<TestViewer>,
}

impl TestRecords {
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

    /// Sets the viewers.
    #[must_use]
    pub fn with_viewers(mut self, viewers: impl IntoIterator<Item = TestViewer>) -> Self {
        self.viewers = viewers.into_iter().collect();
        self
    }
}

#[derive(Default)]
struct State {
    holds: TestRecords,
    users: Forced<GetUsersResponse>,
    in_tenant: Forced<IsUserInTenantResponse>,
    unreadable: HashMap<UserId, CanonicalError>,
    viewers: Vec<SecurityContext>,
    user_calls: Vec<GetUsersRequest>,
    in_tenant_calls: Vec<IsUserInTenantRequest>,
}

impl State {
    /// The error of the provider for one of `ids`.
    fn failed_part(&self, ids: impl IntoIterator<Item = UserId>) -> Result<(), CanonicalError> {
        let failed = ids.into_iter().find_map(|id| self.unreadable.get(&id));
        failed.map_or(Ok(()), |error| Err(error.clone()))
    }

    /// Refuses the viewer `ctx` in `tenant_id`, unless they are in the records with the
    /// permission that `has` looks at. The refusal is always the same one.
    fn allows(
        &self,
        ctx: &SecurityContext,
        tenant_id: TenantId,
        has: impl Fn(&TestViewer) -> bool,
    ) -> Result<(), CanonicalError> {
        let allowed = self.holds.viewers.iter().any(|known| {
            known.subject_id == ctx.subject_id()
                && known.tenant_id.0 == ctx.subject_tenant_id()
                && known.tenant_id == tenant_id
                && has(known)
        });
        allowed.then_some(()).ok_or_else(denied)
    }
}

/// A provider of records in memory. It keeps the rules that a plugin keeps.
///
/// It implements [`IdentityResolverApi`] for the tests of consumers, and
/// [`IdentityResolverPluginBackend`] for those of the resolver. It answers only a viewer
/// in [`TestRecords::viewers`], for their own tenant: `get_users` with `may_look_up`, and
/// `is_user_in_tenant` with `may_verify`. Everybody else gets the same
/// `PermissionDenied`. A lookup does not find what is hidden from the viewer.
///
/// It refuses what the resolver refuses, and it records every call. Its `Debug` form
/// shows only counts.
///
/// As [`IdentityResolverApi`] it does not normalize an error, as the resolver does: a
/// test gets the error of [`Self::fail_with`] as it is, and the refusal of the mock has
/// a reason of its own. So set only the categories that a consumer can get from the
/// resolver, and assert the category and not the reason.
#[derive(Default)]
pub struct MockIdentityResolver(Mutex<State>);

impl MockIdentityResolver {
    /// A provider that holds exactly `records`.
    #[must_use]
    pub fn new(records: TestRecords) -> Self {
        let mock = Self::default();
        mock.set(records);
        mock
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Each critical section is a single push, insert or read.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Holds exactly `records` from now on. Answers that were set stay.
    pub fn set(&self, records: TestRecords) {
        self.state().holds = records;
    }

    /// Answers every `get_users` with `answer`, also with one that the contract does
    /// not allow.
    pub fn users_returns(&self, answer: Result<GetUsersResponse, CanonicalError>) {
        self.state().users = Some(answer);
    }

    /// Answers every `is_user_in_tenant` with `answer`.
    pub fn in_tenant_returns(&self, answer: Result<IsUserInTenantResponse, CanonicalError>) {
        self.state().in_tenant = Some(answer);
    }

    /// Answers both operations with `error`.
    pub fn fail_with(&self, error: CanonicalError) {
        let mut state = self.state();
        state.users = Some(Err(error.clone()));
        state.in_tenant = Some(Err(error));
    }

    /// The provider cannot read the user `id` and fails with `error`. A call that asks
    /// for them fails, also when it asks for other users too.
    pub fn fail_for(&self, id: UserId, error: CanonicalError) {
        self.state().unreadable.insert(id, error);
    }

    /// The `get_users` requests so far, in order.
    #[must_use]
    pub fn user_calls(&self) -> Vec<GetUsersRequest> {
        self.state().user_calls.clone()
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

    /// How many calls of both operations there were.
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
        let allowed = state.allows(&ctx, req.tenant_id, |known| known.may_look_up);
        let viewer = ctx.subject_id();
        state.viewers.push(ctx);
        state.user_calls.push(req.clone());
        valid?;
        if let Some(forced) = &state.users {
            return forced.clone();
        }
        allowed?;
        state.failed_part(req.user_ids.iter().copied())?;
        let asked: HashSet<_> = req.user_ids.into_iter().collect();
        let users = state.holds.users.iter();
        let found = users.filter(|user| user.info.tenant_id == req.tenant_id);
        let found = found.filter(|user| !user.hidden_from.contains(&viewer));
        let found = found.filter(|user| asked.contains(&user.info.id));
        Ok(GetUsersResponse::new(
            found.map(|user| user.info.clone()).collect(),
        ))
    }

    fn in_tenant(
        &self,
        ctx: SecurityContext,
        req: IsUserInTenantRequest,
    ) -> Result<IsUserInTenantResponse, CanonicalError> {
        let mut state = self.state();
        let valid = require_viewer(&ctx).and_then(|()| req.validate());
        let allowed = state.allows(&ctx, req.tenant_id, |known| known.may_verify);
        let (asked_tenant, asked_user) = (req.tenant_id, req.user_id);
        state.viewers.push(ctx);
        state.in_tenant_calls.push(req);
        valid?;
        if let Some(forced) = &state.in_tenant {
            return forced.clone();
        }
        // Before anything is looked up: the refusal says nothing about the user.
        allowed?;
        state.failed_part([asked_user])?;
        let in_tenant = state
            .holds
            .users
            .iter()
            .any(|known| known.info.tenant_id == asked_tenant && known.info.id == asked_user);
        Ok(IsUserInTenantResponse::new(in_tenant))
    }
}

fn denied() -> CanonicalError {
    Provider::permission_denied()
        .with_reason("NOT_ALLOWED")
        .create()
}

impl fmt::Debug for MockIdentityResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state();
        f.debug_struct("MockIdentityResolver")
            .field("users", &state.holds.users.len())
            .field("calls", &state.viewers.len())
            .finish()
    }
}

/// Implements the contract of consumers, or the one of plugins, for the mock.
macro_rules! answers {
    ($contract:ident) => {
        #[async_trait]
        impl $contract for MockIdentityResolver {
            async fn get_users(
                &self,
                ctx: SecurityContext,
                req: GetUsersRequest,
            ) -> Result<GetUsersResponse, CanonicalError> {
                self.users(ctx, req)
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

answers!(IdentityResolverApi);
answers!(IdentityResolverPluginBackend);

#[cfg(test)]
#[path = "testing_tests.rs"]
mod testing_tests;
