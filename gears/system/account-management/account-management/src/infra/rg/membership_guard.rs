//! AM's say in who joins a group of Resource Group, see
//! [`resource_group_sdk::membership_guard`].
//!
//! A deployment has one source of user groups. While it uses the groups of AM
//! (`user_groups.enabled`), nobody may be added to a group of the type that AM
//! publishes in Resource Group. A gear that still reads those groups would
//! otherwise give roles to people whom AM has never checked.
//!
//! Resource Group asks about additions only. So whoever is in such a group from
//! before can still be removed, and the cleanup of AM goes on.
//!
//! The guard works where Resource Group runs in the process of AM. In another
//! service nobody asks it. What keeps the deployment to one source there is that
//! authorization reads only one.
//!
//! The answer follows from the type of the group and the setting. The guard
//! reads no database and calls nobody.

use account_management_sdk::gts::USER_GROUP_RG_TYPE_CODE;
use account_management_sdk::reason::permission::NATIVE_USER_GROUPS_ENABLED;
use async_trait::async_trait;
use resource_group_sdk::{
    MembershipChange, MembershipGuardError, MembershipGuardSpecV1, MembershipGuardV1,
};
use serde_json::Value;
use toolkit::gts::PluginV1;
use toolkit_security::SecurityContext;
use types_registry_sdk::GtsId;

/// The GTS segment of the published instance.
const SEGMENT: &str = "cf.core.am.rg_user_group_guard.v1";

/// See the module docs.
pub struct RgUserGroupGuard {
    native_groups: bool,
}

impl RgUserGroupGuard {
    /// `native_groups` is `user_groups.enabled` of the configuration.
    #[must_use]
    pub const fn new(native_groups: bool) -> Self {
        Self { native_groups }
    }

    /// The instance to publish. It does not depend on the configuration, and
    /// neither does the client: Resource Group does not start with a published
    /// guard that has none.
    ///
    /// # Errors
    ///
    /// When the instance has no valid id or cannot be serialized.
    pub fn registration() -> anyhow::Result<(GtsId, Value)> {
        // Resource Group asks every guard, whatever its vendor and priority are.
        let (id, document) =
            PluginV1::<MembershipGuardSpecV1>::build_registration(SEGMENT, "constructorfabric", 0)?;
        Ok((GtsId::try_new(id.as_ref())?, document))
    }
}

/// Whether the group has the type of AM or one that is derived from it.
fn is_user_group(group_type: &str) -> bool {
    GtsId::try_new(group_type).is_ok_and(|id| {
        id.chain_ids()
            .iter()
            .any(|id| id == USER_GROUP_RG_TYPE_CODE)
    })
}

#[async_trait]
impl MembershipGuardV1 for RgUserGroupGuard {
    async fn check(
        &self,
        _ctx: &SecurityContext,
        change: &MembershipChange,
    ) -> Result<(), MembershipGuardError> {
        match change {
            MembershipChange::Add { group_type, .. }
                if self.native_groups && is_user_group(group_type) =>
            {
                Err(MembershipGuardError::Refused {
                    reason: NATIVE_USER_GROUPS_ENABLED.to_owned(),
                    detail: "this deployment uses the user groups of account management \
                             (`user_groups.enabled`), and members are added there"
                        .to_owned(),
                })
            }
            // Also a change of a kind that this version does not know, as the
            // contract demands.
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "membership_guard_tests.rs"]
mod membership_guard_tests;
