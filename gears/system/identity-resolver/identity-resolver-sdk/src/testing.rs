//! Support for tests (feature `test-util`).
//!
//! - [`MockIdentityResolver`]: groups in memory with the real semantics. It
//!   implements [`IdentityResolverApi`] for the tests of consumers, and
//!   [`IdentityResolverPluginBackend`] for those of the resolver;
//! - [`conformance`]: the suite that every plugin of that contract runs;
//! - [`MockIdentityDirectory`] and [`directory_conformance`]: the same for the contract
//!   that gives what one viewer may see.
//!
//! ```ignore
//! use identity_resolver_sdk::testing::{MockIdentityResolver, TestGroup};
//!
//! let mock = Arc::new(MockIdentityResolver::new([TestGroup::new(tenant, group, [user])]));
//! hub.register::<dyn IdentityResolverApi>(mock.clone());
//! // ... the user has one group ...
//! mock.set_groups([]);
//! // ... and none at the next call ...
//! mock.fail_with(CanonicalError::service_unavailable().create());
//! // ... and then the groups are not known.
//! ```

pub mod conformance;
mod directory;
pub mod directory_conformance;

use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

pub use directory::{MockIdentityDirectory, TestDirectory, TestGroupInfo, TestUser, TestViewer};

use crate::contract::{IdentityResolverApi, IdentityResolverPluginBackend};
use crate::ids::{TenantId, UserGroupId, UserId};
use crate::models::{
    GetDirectGroupIdsRequest, GetDirectGroupIdsResponse, GetGroupStateRequest,
    GetGroupStateResponse, MAX_DIRECT_GROUPS, UserGroupState,
};

/// One group that a provider holds in a test.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TestGroup {
    /// The tenant that owns the group.
    pub tenant_id: TenantId,
    /// The group.
    pub group_id: UserGroupId,
    /// The direct members: users of the same tenant.
    pub members: Vec<UserId>,
    /// Whether the deletion of the group has begun. Otherwise the group is active.
    pub deleting: bool,
    /// Whether the provider has marked the group as one for roles.
    pub role_assignable: bool,
}

impl TestGroup {
    /// The active group `group_id` of `tenant_id` with these members, without the mark
    /// for roles.
    pub fn new(
        tenant_id: TenantId,
        group_id: UserGroupId,
        members: impl IntoIterator<Item = UserId>,
    ) -> Self {
        Self {
            tenant_id,
            group_id,
            members: members.into_iter().collect(),
            deleting: false,
            role_assignable: false,
        }
    }

    /// The same group while its deletion runs.
    #[must_use]
    pub fn deleting(mut self) -> Self {
        self.deleting = true;
        self
    }

    /// The same group with the mark for roles.
    #[must_use]
    pub fn role_assignable(mut self) -> Self {
        self.role_assignable = true;
        self
    }
}

/// The answer that a test sets for one operation in place of the groups.
type Forced<T> = Option<Result<T, CanonicalError>>;

#[derive(Default)]
struct State {
    groups: Vec<TestGroup>,
    direct_groups: Forced<GetDirectGroupIdsResponse>,
    one_group: Forced<GetGroupStateResponse>,
    direct_group_calls: Vec<GetDirectGroupIdsRequest>,
    group_state_calls: Vec<GetGroupStateRequest>,
}

/// An identity resolver in memory. See the [module docs](self).
///
/// It answers from its groups, or with an answer that the test sets, and
/// records every call. It refuses a nil id as the resolver does. Its `Debug` form
/// shows only counts.
#[derive(Default)]
pub struct MockIdentityResolver(Mutex<State>);

impl MockIdentityResolver {
    /// A provider that holds exactly `groups`.
    pub fn new(groups: impl IntoIterator<Item = TestGroup>) -> Self {
        let mock = Self::default();
        mock.set_groups(groups);
        mock
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Each critical section is a single push, insert or read.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Holds exactly `groups` from now on. Answers that were set stay.
    pub fn set_groups(&self, groups: impl IntoIterator<Item = TestGroup>) {
        let groups = groups.into_iter().collect();
        self.state().groups = groups;
    }

    /// Answers every `get_direct_group_ids` with `answer`, also with one that
    /// the contract does not allow.
    pub fn direct_groups_returns(&self, answer: Result<GetDirectGroupIdsResponse, CanonicalError>) {
        self.state().direct_groups = Some(answer);
    }

    /// Answers every `get_group_state` with `answer`, also with one that the contract
    /// does not allow.
    pub fn group_state_returns(&self, answer: Result<GetGroupStateResponse, CanonicalError>) {
        self.state().one_group = Some(answer);
    }

    /// Answers both operations with `error`.
    pub fn fail_with(&self, error: CanonicalError) {
        let mut state = self.state();
        state.direct_groups = Some(Err(error.clone()));
        state.one_group = Some(Err(error));
    }

    /// The `get_direct_group_ids` requests so far, in order.
    #[must_use]
    pub fn direct_group_calls(&self) -> Vec<GetDirectGroupIdsRequest> {
        self.state().direct_group_calls.clone()
    }

    /// The `get_group_state` requests so far, in order.
    #[must_use]
    pub fn group_state_calls(&self) -> Vec<GetGroupStateRequest> {
        self.state().group_state_calls.clone()
    }

    /// How many calls of both operations there were.
    #[must_use]
    pub fn call_count(&self) -> usize {
        let state = self.state();
        state.direct_group_calls.len() + state.group_state_calls.len()
    }

    fn direct_groups(
        &self,
        req: GetDirectGroupIdsRequest,
    ) -> Result<GetDirectGroupIdsResponse, CanonicalError> {
        let mut state = self.state();
        let (user, valid) = (req.user, req.validate());
        state.direct_group_calls.push(req);
        valid?;
        if let Some(forced) = &state.direct_groups {
            return forced.clone();
        }
        let of_user = state
            .groups
            .iter()
            .filter(|group| group.tenant_id == user.tenant_id)
            .filter(|group| group.members.contains(&user.user_id));
        let group_ids: Vec<_> = of_user.map(|group| group.group_id).collect();
        if group_ids.len() > MAX_DIRECT_GROUPS {
            return Err(CanonicalError::internal("the user has too many groups").create());
        }
        Ok(GetDirectGroupIdsResponse::new(group_ids))
    }

    fn group_state(
        &self,
        req: GetGroupStateRequest,
    ) -> Result<GetGroupStateResponse, CanonicalError> {
        let mut state = self.state();
        let (tenant_id, group_id, valid) = (req.tenant_id, req.group_id, req.validate());
        state.group_state_calls.push(req);
        valid?;
        if let Some(forced) = &state.one_group {
            return forced.clone();
        }
        let mut groups = state.groups.iter();
        let group = groups.find(|g| g.tenant_id == tenant_id && g.group_id == group_id);
        Ok(match group {
            None => GetGroupStateResponse::new(UserGroupState::Absent, false),
            Some(group) if group.deleting => {
                GetGroupStateResponse::new(UserGroupState::Deleting, group.role_assignable)
            }
            Some(group) => {
                GetGroupStateResponse::new(UserGroupState::Active, group.role_assignable)
            }
        })
    }
}

impl fmt::Debug for MockIdentityResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state();
        f.debug_struct("MockIdentityResolver")
            .field("groups", &state.groups.len())
            .field("direct_group_calls", &state.direct_group_calls.len())
            .field("group_state_calls", &state.group_state_calls.len())
            .finish()
    }
}

#[async_trait]
impl IdentityResolverApi for MockIdentityResolver {
    async fn get_direct_group_ids(
        &self,
        _ctx: PlatformSecurityContext,
        req: GetDirectGroupIdsRequest,
    ) -> Result<GetDirectGroupIdsResponse, CanonicalError> {
        self.direct_groups(req)
    }

    async fn get_group_state(
        &self,
        _ctx: PlatformSecurityContext,
        req: GetGroupStateRequest,
    ) -> Result<GetGroupStateResponse, CanonicalError> {
        self.group_state(req)
    }
}

#[async_trait]
impl IdentityResolverPluginBackend for MockIdentityResolver {
    async fn get_direct_group_ids(
        &self,
        _ctx: PlatformSecurityContext,
        req: GetDirectGroupIdsRequest,
    ) -> Result<GetDirectGroupIdsResponse, CanonicalError> {
        self.direct_groups(req)
    }

    async fn get_group_state(
        &self,
        _ctx: PlatformSecurityContext,
        req: GetGroupStateRequest,
    ) -> Result<GetGroupStateResponse, CanonicalError> {
        self.group_state(req)
    }
}

#[cfg(test)]
#[path = "testing_tests.rs"]
mod testing_tests;
