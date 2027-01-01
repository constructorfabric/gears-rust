//! The configured users, by tenant and id.

use std::collections::{HashMap, HashSet};

use identity_resolver_sdk::{TenantId, UserId, UserInfo, UserRef};
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::config::{HiddenFrom, StaticIdentityPluginConfig, UserConfig, VerifierConfig};

/// A user, and the viewers who do not see them.
#[domain_model]
struct Shown {
    user: UserInfo,
    to_nobody: bool,
    not_to: HashSet<Uuid>,
}

impl Shown {
    /// `place` is where the user is in the configuration.
    fn new(user: UserInfo, hidden_from: HiddenFrom, place: &str) -> anyhow::Result<Self> {
        let mut shown = Self {
            user,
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

    fn to(&self, viewer: &SecurityContext) -> Option<&UserInfo> {
        let hidden = self.to_nobody || self.not_to.contains(&viewer.subject_id());
        (!hidden).then_some(&self.user)
    }
}

/// The users of the configuration. They do not change.
#[domain_model]
#[derive(Default)]
pub struct Service {
    users: HashMap<UserRef, Shown>,
    /// The subjects that may verify users of their tenant.
    verifiers: HashSet<(TenantId, Uuid)>,
}

impl Service {
    /// Checks the configuration and takes it over. The messages name the entry by its
    /// place, and no user and no name.
    ///
    /// # Errors
    ///
    /// For a nil id, and for something that is there twice.
    pub fn from_config(config: StaticIdentityPluginConfig) -> anyhow::Result<Self> {
        let mut service = Self::default();
        service.add_users(config.users)?;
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

    /// Whether `viewer` may look up the users of the tenant: only of the own one.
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
