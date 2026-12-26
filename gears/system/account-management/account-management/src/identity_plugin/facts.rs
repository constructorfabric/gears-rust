//! Complete facts about users and groups.

use async_trait::async_trait;
use identity_resolver_sdk::{
    GetDirectGroupIdsRequest, GetDirectGroupIdsResponse, GetGroupStateRequest,
    GetGroupStateResponse, IdentityResolverPluginBackend, MAX_DIRECT_GROUPS, UserGroupId,
    UserGroupState as ContractState,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

use super::error_map::to_canonical;
use crate::domain::user_group::membership::model::MAX_GROUPS_PER_USER;
use crate::domain::user_group::model::UserGroupState;
use crate::domain::user_group::reader::{KnownGroup, UserGroupReader};

// The resolver refuses a larger set.
const _: () = assert!(MAX_GROUPS_PER_USER as usize <= MAX_DIRECT_GROUPS);

/// Answers the questions of the Identity Resolver from the user groups of AM.
///
/// The direct groups of a user are all groups that have the user as a member, also
/// while the deletion of a group runs. Groups of AM have no parents.
///
/// # What `role_assignable` means here
///
/// AM asks the grant authority of the deployment before it adds a member to this
/// group. That is so for every group while `user_groups.grants.mode` is
/// `required`, and for none while it is `disabled`. A group has no mark of its
/// own, and the state of the group does not matter.
///
/// # When there is no answer
///
/// `ServiceUnavailable`: AM has not accepted its grant mode yet, or the database
/// is down or too slow (`user_groups.read_timeout_ms`). The state of a group is
/// not known either while another grant mode is stored than the one of this
/// process. `Internal`: the stored data are not as AM writes them, or the call
/// comes from inside a database transaction.
///
/// AM reads its own database and asks nobody else.
pub struct FactsPlugin {
    reader: UserGroupReader,
}

impl FactsPlugin {
    #[must_use]
    pub const fn new(reader: UserGroupReader) -> Self {
        Self { reader }
    }
}

fn contract_state(state: UserGroupState) -> ContractState {
    match state {
        UserGroupState::Active => ContractState::Active,
        UserGroupState::Deleting => ContractState::Deleting,
    }
}

#[async_trait]
impl IdentityResolverPluginBackend for FactsPlugin {
    async fn get_direct_group_ids(
        &self,
        _ctx: PlatformSecurityContext,
        req: GetDirectGroupIdsRequest,
    ) -> Result<GetDirectGroupIdsResponse, CanonicalError> {
        let (tenant_id, user_id) = (req.user.tenant_id.0, req.user.user_id.0);
        let groups = self.reader.direct_group_ids(tenant_id, user_id).await;
        let groups = groups.map_err(to_canonical)?;
        let groups = groups.into_iter().map(UserGroupId).collect();
        Ok(GetDirectGroupIdsResponse::new(groups))
    }

    async fn get_group_state(
        &self,
        _ctx: PlatformSecurityContext,
        req: GetGroupStateRequest,
    ) -> Result<GetGroupStateResponse, CanonicalError> {
        let group = self.reader.group_state(req.tenant_id.0, req.group_id.0);
        Ok(match group.await.map_err(to_canonical)? {
            None => GetGroupStateResponse::new(ContractState::Absent, false),
            Some(KnownGroup {
                state,
                role_assignable,
            }) => GetGroupStateResponse::new(contract_state(state), role_assignable),
        })
    }
}
