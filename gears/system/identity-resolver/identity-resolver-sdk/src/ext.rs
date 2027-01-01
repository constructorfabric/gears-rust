//! The lookup of one user, on top of the batch read.

use async_trait::async_trait;
use toolkit_canonical_errors::{CanonicalError, resource_error};
use toolkit_security::SecurityContext;

use crate::contract::IdentityResolverApi;
use crate::ids::UserRef;
use crate::models::{GetUsersRequest, UserInfo};

/// Error scope of a user who is missing or hidden.
#[resource_error(toolkit_gts::gts_id!("cf.core.identity_resolver.user.v1~"))]
struct User;

/// The lookup of one user, for every [`IdentityResolverApi`].
///
/// For several users take the batch read: one call for each user is one request for
/// each user.
#[async_trait]
pub trait IdentityResolverApiExt: IdentityResolverApi {
    /// One user.
    ///
    /// # Errors
    ///
    /// `NotFound` for a user who is missing **and** for one who is hidden from the
    /// viewer: the two errors are the same, also in their text. It names no id. Any
    /// other error as [`IdentityResolverApi::get_users`].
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
}

impl<T: IdentityResolverApi + ?Sized> IdentityResolverApiExt for T {}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "ext_tests.rs"]
mod ext_tests;
