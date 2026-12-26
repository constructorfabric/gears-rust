//! Lookups of one record, on top of the batch reads.

use async_trait::async_trait;
use toolkit_canonical_errors::{CanonicalError, resource_error};
use toolkit_security::SecurityContext;

use super::contract::IdentityDirectoryApi;
use super::models::{GetGroupsRequest, GetUsersRequest, GroupInfo, UserInfo};
use crate::ids::{TenantId, UserGroupId, UserRef};

/// Error scope of a user who is missing or hidden.
#[resource_error(toolkit_gts::gts_id!("cf.core.identity_resolver.user.v1~"))]
struct User;

/// Error scope of a group that is missing or hidden.
#[resource_error(toolkit_gts::gts_id!("cf.core.identity_resolver.user_group.v1~"))]
struct Group;

/// Lookups of one user or group, for every [`IdentityDirectoryApi`].
///
/// For several records take the batch reads: one call for each record is one request
/// for each record.
#[async_trait]
pub trait IdentityDirectoryApiExt: IdentityDirectoryApi {
    /// One user.
    ///
    /// # Errors
    ///
    /// `NotFound` for a user who is missing **and** for one who is hidden from the
    /// viewer: the two errors are the same, also in their text. It names no id. Any
    /// other error as [`IdentityDirectoryApi::get_users`].
    async fn get_user(
        &self,
        ctx: SecurityContext,
        user: UserRef,
    ) -> Result<UserInfo, CanonicalError> {
        let req = GetUsersRequest::new(user.tenant_id, [user.user_id]);
        let found = self.get_users(ctx, req).await?.users;
        found.into_iter().next().ok_or_else(|| {
            User::not_found("there is no such user, or you may not see them")
                .with_resource("user")
                .create()
        })
    }

    /// One group. `tenant_id` is the tenant that owns it.
    ///
    /// # Errors
    ///
    /// `NotFound` for a group that is missing **and** for one that is hidden from the
    /// viewer: the two errors are the same, also in their text. It names no id. Any
    /// other error as [`IdentityDirectoryApi::get_groups`].
    async fn get_group(
        &self,
        ctx: SecurityContext,
        tenant_id: TenantId,
        group_id: UserGroupId,
    ) -> Result<GroupInfo, CanonicalError> {
        let req = GetGroupsRequest::new(tenant_id, [group_id]);
        let found = self.get_groups(ctx, req).await?.groups;
        found.into_iter().next().ok_or_else(|| {
            Group::not_found("there is no such group, or you may not see it")
                .with_resource("user_group")
                .create()
        })
    }
}

impl<T: IdentityDirectoryApi + ?Sized> IdentityDirectoryApiExt for T {}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "ext_tests.rs"]
mod ext_tests;
