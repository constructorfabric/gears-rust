//! The configured users and groups, by id.

use std::collections::{HashMap, HashSet};

use identity_resolver_sdk::{
    GetGroupStateResponse, GroupInfo, TenantId, UserGroupId, UserGroupState, UserId, UserInfo,
    UserRef,
};
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::config::{
    GroupConfig, GroupState, HiddenFrom, StaticIdentityPluginConfig, UserConfig, VerifierConfig,
};

/// A record, and the viewers who do not see it.
#[domain_model]
struct Shown<T> {
    record: T,
    to_nobody: bool,
    not_to: HashSet<Uuid>,
}

impl<T> Shown<T> {
    /// `place` is where the record is in the configuration.
    fn new(record: T, hidden_from: HiddenFrom, place: &str) -> anyhow::Result<Self> {
        let mut shown = Self {
            record,
            to_nobody: hidden_from == HiddenFrom::Everyone,
            not_to: HashSet::new(),
        };
        if let HiddenFrom::Subjects(subjects) = hidden_from {
            for (at, subject) in subjects.into_iter().enumerate() {
                not_nil(subject, || format!("{place}.hidden_from[{at}]"))?;
                anyhow::ensure!(
                    shown.not_to.insert(subject),
                    "{place}.hidden_from[{at}] is there twice"
                );
            }
        }
        Ok(shown)
    }

    fn to(&self, viewer: &SecurityContext) -> Option<&T> {
        let hidden = self.to_nobody || self.not_to.contains(&viewer.subject_id());
        (!hidden).then_some(&self.record)
    }
}

/// The users and groups of the configuration. They do not change.
#[domain_model]
#[derive(Default)]
pub struct Service {
    users: HashMap<UserRef, Shown<UserInfo>>,
    groups: HashMap<(TenantId, UserGroupId), Shown<GroupInfo>>,
    by_user: HashMap<UserRef, Vec<UserGroupId>>,
    states: HashMap<(TenantId, UserGroupId), GetGroupStateResponse>,
    /// The subjects that may verify users of their tenant.
    verifiers: HashSet<(TenantId, Uuid)>,
}

impl Service {
    /// Checks the configuration and takes it over. The messages name the entry by its
    /// place, and no user and no name.
    ///
    /// # Errors
    ///
    /// For a nil id, for something that is there twice, and for a member who is not
    /// one of the users.
    pub fn from_config(config: StaticIdentityPluginConfig) -> anyhow::Result<Self> {
        let mut service = Self::default();
        service.add_users(config.users)?;
        service.add_groups(config.groups)?;
        service.add_verifiers(&config.verifiers)?;
        Ok(service)
    }

    fn add_users(&mut self, users: Vec<UserConfig>) -> anyhow::Result<()> {
        let mut places = HashMap::new();
        for (at, user) in users.into_iter().enumerate() {
            not_nil(user.tenant_id.0, || format!("users[{at}].tenant_id"))?;
            not_nil(user.id.0, || format!("users[{at}].id"))?;
            let key = UserRef::new(user.tenant_id, user.id);
            if let Some(first) = places.insert(key, at) {
                anyhow::bail!("users[{at}] is the user of users[{first}]");
            }
            let mut info = UserInfo::new(user.id, user.tenant_id);
            info.username = user.username;
            info.first_name = user.first_name;
            info.last_name = user.last_name;
            info.display_name = user.display_name;
            info.email = user.email;
            let shown = Shown::new(info, user.hidden_from, &format!("users[{at}]"))?;
            self.users.insert(key, shown);
        }
        Ok(())
    }

    fn add_groups(&mut self, groups: Vec<GroupConfig>) -> anyhow::Result<()> {
        let mut places = HashMap::new();
        for (at, group) in groups.into_iter().enumerate() {
            not_nil(group.tenant_id.0, || format!("groups[{at}].tenant_id"))?;
            not_nil(group.id.0, || format!("groups[{at}].id"))?;
            if let Some(first) = places.insert(group.id, at) {
                anyhow::bail!("groups[{at}].id is the id of groups[{first}]");
            }
            let mut members = HashMap::new();
            for (member_at, user_id) in group.members.into_iter().enumerate() {
                let place = || format!("groups[{at}].members[{member_at}]");
                not_nil(user_id.0, place)?;
                if let Some(first) = members.insert(user_id, member_at) {
                    anyhow::bail!("{} is the user of members[{first}]", place());
                }
                let user = UserRef::new(group.tenant_id, user_id);
                // Otherwise one contract knows the user and the other one does not.
                anyhow::ensure!(
                    self.users.contains_key(&user),
                    "{} is not in `users` with the tenant of the group",
                    place()
                );
                self.by_user.entry(user).or_default().push(group.id);
            }
            let key = (group.tenant_id, group.id);
            let state = match group.state {
                GroupState::Active => UserGroupState::Active,
                GroupState::Deleting => UserGroupState::Deleting,
            };
            let state = GetGroupStateResponse::new(state, group.role_assignable);
            self.states.insert(key, state);
            let info = GroupInfo::new(group.id, group.tenant_id, group.name);
            let shown = Shown::new(info, group.hidden_from, &format!("groups[{at}]"))?;
            self.groups.insert(key, shown);
        }
        Ok(())
    }

    fn add_verifiers(&mut self, verifiers: &[VerifierConfig]) -> anyhow::Result<()> {
        for (at, verifier) in verifiers.iter().enumerate() {
            not_nil(verifier.tenant_id.0, || {
                format!("verifiers[{at}].tenant_id")
            })?;
            not_nil(verifier.subject_id, || {
                format!("verifiers[{at}].subject_id")
            })?;
            let key = (verifier.tenant_id, verifier.subject_id);
            anyhow::ensure!(self.verifiers.insert(key), "verifiers[{at}] is there twice");
        }
        Ok(())
    }

    /// The groups of `user`, each one once. None for a user who is in no group.
    #[must_use]
    pub fn groups_of(&self, user: &UserRef) -> Vec<UserGroupId> {
        self.by_user.get(user).cloned().unwrap_or_default()
    }

    /// The state of the group of the tenant. One that is not there is absent.
    #[must_use]
    pub fn state_of(&self, tenant_id: TenantId, group_id: UserGroupId) -> GetGroupStateResponse {
        let state = self.states.get(&(tenant_id, group_id)).cloned();
        state.unwrap_or(GetGroupStateResponse::new(UserGroupState::Absent, false))
    }

    /// Whether `viewer` may look up the users and groups of the tenant: only of the
    /// own one.
    #[must_use]
    pub fn may_look_up(viewer: &SecurityContext, tenant_id: TenantId) -> bool {
        viewer.subject_tenant_id() == tenant_id.0
    }

    /// Whether `viewer` may verify users of the tenant.
    #[must_use]
    pub fn may_verify(&self, viewer: &SecurityContext, tenant_id: TenantId) -> bool {
        let key = (tenant_id, viewer.subject_id());
        Self::may_look_up(viewer, tenant_id) && self.verifiers.contains(&key)
    }

    /// Those of `ids` that are users of the tenant and that `viewer` may see.
    pub fn users(
        &self,
        viewer: &SecurityContext,
        tenant_id: TenantId,
        ids: impl IntoIterator<Item = UserId>,
    ) -> Vec<UserInfo> {
        let ids = ids.into_iter();
        ids.filter_map(|id| self.users.get(&UserRef::new(tenant_id, id)))
            .filter_map(|user| user.to(viewer).cloned())
            .collect()
    }

    /// Those of `ids` that are groups of the tenant and that `viewer` may see.
    pub fn groups(
        &self,
        viewer: &SecurityContext,
        tenant_id: TenantId,
        ids: impl IntoIterator<Item = UserGroupId>,
    ) -> Vec<GroupInfo> {
        let ids = ids.into_iter();
        ids.filter_map(|id| self.groups.get(&(tenant_id, id)))
            .filter_map(|group| group.to(viewer).cloned())
            .collect()
    }

    /// Whether the user is there, also a hidden one.
    #[must_use]
    pub fn is_user(&self, user: &UserRef) -> bool {
        self.users.contains_key(user)
    }
}

fn not_nil(id: Uuid, place: impl FnOnce() -> String) -> anyhow::Result<()> {
    anyhow::ensure!(!id.is_nil(), "{} must not be the nil UUID", place());
    Ok(())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "service_tests.rs"]
mod service_tests;
