//! What one viewer may see of users and groups.

use account_management_sdk::IdpUser;
use async_trait::async_trait;
use identity_resolver_sdk::{
    GetGroupsRequest, GetGroupsResponse, GetUsersRequest, GetUsersResponse, GroupInfo,
    IdentityDirectoryPluginBackend, IsUserInTenantRequest, IsUserInTenantResponse, TenantId,
    UserGroupId, UserId, UserInfo,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;

use super::error_map::to_canonical_for_viewer;
use crate::domain::directory::service::DirectoryService;

/// Answers the questions of the Identity Resolver about what a viewer may see.
///
/// The users come from the identity provider and the groups from the database of AM.
/// Every question asks the policy first, with the viewer as the subject. AM keeps no
/// answer.
///
/// # What a viewer may see
///
/// | Question | Permission in the tenant |
/// |---|---|
/// | `get_users` | `user_list` |
/// | `get_groups` | `user_group_read` |
/// | `is_user_in_tenant` | `user_tenant_verify` |
///
/// **No single user can be hidden.** AM has one permission for all users of a tenant.
/// A viewer who has it sees each of them, and one who does not is refused. A group can
/// be hidden, because the policy can limit `user_group_read` to some of the groups. A
/// group is shown in every state, also while its deletion runs.
///
/// # Names
///
/// Each name is the one that the plugin of the identity provider gives, and a missing
/// or an empty one stays empty. AM makes up none. The display name can come from other
/// names all the same: `IdpUser` lets every such plugin derive it, and the one for
/// Keycloak joins the first and the last name.
///
/// # When there is no answer
///
/// `PermissionDenied`: the viewer may not ask this in the tenant, or there is no such
/// active tenant. `Unauthenticated`: the types registry, which AM asks for the type of
/// the tenant, does not accept the credential of the viewer. `ServiceUnavailable`: the
/// policy, the identity provider, the database or the types registry does not answer,
/// or the question took more than four seconds. `Internal`: the identity provider has
/// no point read or has a record that it cannot vouch for, a stored value cannot be
/// read, or the database reports an error that AM cannot classify.
pub struct DirectoryPlugin {
    directory: DirectoryService,
}

impl DirectoryPlugin {
    #[must_use]
    pub const fn new(directory: DirectoryService) -> Self {
        Self { directory }
    }
}

fn user_info(tenant_id: TenantId, user: IdpUser) -> UserInfo {
    let known = |name: Option<String>| name.filter(|name| !name.is_empty());
    let mut info = UserInfo::new(UserId(user.id), tenant_id);
    info.username = known(Some(user.username));
    info.first_name = known(user.first_name);
    info.last_name = known(user.last_name);
    info.display_name = known(user.display_name);
    info.email = known(user.email);
    info
}

#[async_trait]
impl IdentityDirectoryPluginBackend for DirectoryPlugin {
    async fn get_users(
        &self,
        ctx: SecurityContext,
        req: GetUsersRequest,
    ) -> Result<GetUsersResponse, CanonicalError> {
        let tenant_id = req.tenant_id;
        let ids = req.user_ids.into_iter().map(|user| user.0).collect();
        let users = self.directory.users(&ctx, tenant_id.0, ids).await;
        let users = users.map_err(to_canonical_for_viewer)?.into_iter();
        let users = users.map(|user| user_info(tenant_id, user));
        Ok(GetUsersResponse::new(users.collect()))
    }

    async fn get_groups(
        &self,
        ctx: SecurityContext,
        req: GetGroupsRequest,
    ) -> Result<GetGroupsResponse, CanonicalError> {
        let tenant_id = req.tenant_id;
        let ids = req.group_ids.into_iter().map(|group| group.0).collect();
        let groups = self.directory.groups(&ctx, tenant_id.0, ids).await;
        let groups = groups.map_err(to_canonical_for_viewer)?.into_iter();
        let groups = groups.map(|group| {
            let owner = TenantId(group.tenant_id);
            GroupInfo::new(UserGroupId(group.id), owner, group.name)
        });
        Ok(GetGroupsResponse::new(groups.collect()))
    }

    async fn is_user_in_tenant(
        &self,
        ctx: SecurityContext,
        req: IsUserInTenantRequest,
    ) -> Result<IsUserInTenantResponse, CanonicalError> {
        let (tenant_id, user_id) = (req.user.tenant_id.0, req.user.user_id.0);
        let in_tenant = self.directory.is_user_in_tenant(&ctx, tenant_id, user_id);
        let in_tenant = in_tenant.await.map_err(to_canonical_for_viewer)?;
        Ok(IsUserInTenantResponse::new(in_tenant))
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "directory_tests.rs"]
mod directory_tests;
