//! Requests, responses and records of the identity directory. The rules of
//! [`crate::models`] hold here too: all are `#[non_exhaustive]`, a request refuses a
//! field that it does not know, and a response ignores one.
//!
//! The `Debug` form of a record shows no name, no address and no id of a user.

use std::collections::HashSet;
use std::fmt;
use std::hash::Hash;

use serde::Serialize;
use toolkit_canonical_errors::CanonicalError;
use uuid::Uuid;

use crate::ids::{TenantId, UserGroupId, UserId, UserRef};
use crate::json::object_only;
use crate::models::{invalid, no_nil_id};

/// The most different ids that one lookup can have.
pub const MAX_LOOKUP_IDS: usize = 100;

/// The size of the largest request of the directory as compact JSON, with each id
/// once, in bytes. A resolver that serves the directory over REST must accept a body
/// of this size.
pub const MAX_DIRECTORY_REQUEST_BODY_BYTES: usize = 3_966;

/// Checks a list of ids: at least one, not too many different ones, and none nil.
fn check_ids(
    tenant_id: TenantId,
    field: &'static str,
    ids: impl Iterator<Item = Uuid> + Clone,
) -> Result<(), CanonicalError> {
    let all = ids.clone().map(|id| (field, id));
    no_nil_id([("tenant_id", tenant_id.0)].into_iter().chain(all))?;
    match ids.collect::<HashSet<_>>().len() {
        0 => Err(invalid(field, "must have an id", "NO_IDS")),
        1..=MAX_LOOKUP_IDS => Ok(()),
        _ => Err(invalid(
            field,
            "must have at most 100 different ids",
            "TOO_MANY_IDS",
        )),
    }
}

/// `ids` without the repeated ones, in the order of the first ones.
fn unique<Id: Copy + Eq + Hash>(mut ids: Vec<Id>) -> Vec<Id> {
    let mut seen = HashSet::with_capacity(ids.len());
    ids.retain(|id| seen.insert(*id));
    ids
}

/// Why the records of an answer cannot be handed out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum InvalidRecord {
    /// A record that nobody asked for.
    NotAskedFor,
    /// A record of another tenant than the one of the request.
    OfAnotherTenant,
    /// One record is there more than once.
    Repeated,
}

impl InvalidRecord {
    /// A fixed code for logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotAskedFor => "record_not_asked_for",
            Self::OfAnotherTenant => "record_of_another_tenant",
            Self::Repeated => "repeated_record",
        }
    }
}

/// Checks that each of `records` has the tenant `tenant_id`, is one of `asked` and is
/// there once.
fn check_records<Id: Copy + Eq + Hash>(
    tenant_id: TenantId,
    asked: &[Id],
    records: impl Iterator<Item = (TenantId, Id)>,
) -> Result<(), InvalidRecord> {
    let asked: HashSet<_> = asked.iter().copied().collect();
    let mut seen = HashSet::with_capacity(asked.len());
    for (tenant, id) in records {
        if tenant != tenant_id {
            return Err(InvalidRecord::OfAnotherTenant);
        }
        if !asked.contains(&id) {
            return Err(InvalidRecord::NotAskedFor);
        }
        if !seen.insert(id) {
            return Err(InvalidRecord::Repeated);
        }
    }
    Ok(())
}

/// Asks for users of one tenant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[schema(as = IdentityResolverGetUsersRequest)]
pub struct GetUsersRequest {
    /// The home tenant of the users.
    #[schema(value_type = Uuid)]
    pub tenant_id: TenantId,
    /// The users: 1 to [`MAX_LOOKUP_IDS`] different ids. Repeated ones do not count.
    pub user_ids: Vec<UserId>,
}

object_only!(
    "GetUsersRequest",
    GetUsersRequest { tenant_id: TenantId, user_ids: Vec<UserId> },
    deny_unknown_fields
);

impl GetUsersRequest {
    /// Asks for the users `user_ids` of the tenant `tenant_id`.
    pub fn new(tenant_id: TenantId, user_ids: impl IntoIterator<Item = UserId>) -> Self {
        Self {
            tenant_id,
            user_ids: user_ids.into_iter().collect(),
        }
    }

    /// Checks the request before anybody answers it. The resolver and the REST
    /// clients call it.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for no ids, more than [`MAX_LOOKUP_IDS`] different ones, or a
    /// nil tenant or id.
    pub fn validate(&self) -> Result<(), CanonicalError> {
        let ids = self.user_ids.iter().map(|id| id.0);
        check_ids(self.tenant_id, "user_ids", ids)
    }

    /// The same request with each id once.
    #[must_use]
    pub fn without_repeats(self) -> Self {
        Self {
            user_ids: unique(self.user_ids),
            ..self
        }
    }
}

/// Asks for groups of one tenant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[schema(as = IdentityResolverGetGroupsRequest)]
pub struct GetGroupsRequest {
    /// The tenant that owns the groups.
    #[schema(value_type = Uuid)]
    pub tenant_id: TenantId,
    /// The groups: 1 to [`MAX_LOOKUP_IDS`] different ids. Repeated ones do not count.
    pub group_ids: Vec<UserGroupId>,
}

object_only!(
    "GetGroupsRequest",
    GetGroupsRequest { tenant_id: TenantId, group_ids: Vec<UserGroupId> },
    deny_unknown_fields
);

impl GetGroupsRequest {
    /// Asks for the groups `group_ids` of the tenant `tenant_id`.
    pub fn new(tenant_id: TenantId, group_ids: impl IntoIterator<Item = UserGroupId>) -> Self {
        Self {
            tenant_id,
            group_ids: group_ids.into_iter().collect(),
        }
    }

    /// Checks the request before anybody answers it. The resolver and the REST
    /// clients call it.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for no ids, more than [`MAX_LOOKUP_IDS`] different ones, or a
    /// nil tenant or id.
    pub fn validate(&self) -> Result<(), CanonicalError> {
        let ids = self.group_ids.iter().map(|id| id.0);
        check_ids(self.tenant_id, "group_ids", ids)
    }

    /// The same request with each id once.
    #[must_use]
    pub fn without_repeats(self) -> Self {
        Self {
            group_ids: unique(self.group_ids),
            ..self
        }
    }
}

/// Asks whether a user belongs to a tenant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[schema(as = IdentityResolverIsUserInTenantRequest)]
pub struct IsUserInTenantRequest {
    /// The user and the tenant.
    pub user: UserRef,
}

object_only!(
    "IsUserInTenantRequest",
    IsUserInTenantRequest { user: UserRef },
    deny_unknown_fields
);

impl IsUserInTenantRequest {
    /// Asks whether `user` is a user of the tenant in it.
    #[must_use]
    pub const fn new(user: UserRef) -> Self {
        Self { user }
    }

    /// Checks the request before anybody answers it. The resolver and the REST
    /// clients call it.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a nil tenant or user.
    pub fn validate(&self) -> Result<(), CanonicalError> {
        no_nil_id([
            ("user.tenant_id", self.user.tenant_id.0),
            ("user.user_id", self.user.user_id.0),
        ])
    }
}

/// A user, as far as the viewer may see them and the provider knows them.
///
/// Each name is the one that the provider has. A missing field says that the
/// provider does not have it or that the viewer may not see it. A first or a last name
/// is never made from a display name, but a provider can form the display name from them.
#[derive(Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[non_exhaustive]
#[schema(as = IdentityResolverUserInfo)]
pub struct UserInfo {
    /// The user.
    pub id: UserId,
    /// The home tenant of the user.
    #[schema(value_type = Uuid)]
    pub tenant_id: TenantId,
    /// The name that the user signs in with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// The first name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_name: Option<String>,
    /// The last name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_name: Option<String>,
    /// The name to show. A provider can form it from the first and the last name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// The e-mail address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
}

object_only!(
    "UserInfo",
    UserInfo {
        id: UserId,
        tenant_id: TenantId,
        username: Option<String>,
        first_name: Option<String>,
        last_name: Option<String>,
        display_name: Option<String>,
        email: Option<String>
    }
);

impl fmt::Debug for UserInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UserInfo")
            .field("tenant_id", &self.tenant_id)
            .finish_non_exhaustive()
    }
}

impl UserInfo {
    /// The user `id` of the tenant `tenant_id`, without a name.
    #[must_use]
    pub const fn new(id: UserId, tenant_id: TenantId) -> Self {
        Self {
            id,
            tenant_id,
            username: None,
            first_name: None,
            last_name: None,
            display_name: None,
            email: None,
        }
    }

    /// Sets the name that the user signs in with.
    #[must_use]
    pub fn with_username(mut self, username: impl Into<String>) -> Self {
        self.username = Some(username.into());
        self
    }

    /// Sets the first name.
    #[must_use]
    pub fn with_first_name(mut self, first_name: impl Into<String>) -> Self {
        self.first_name = Some(first_name.into());
        self
    }

    /// Sets the last name.
    #[must_use]
    pub fn with_last_name(mut self, last_name: impl Into<String>) -> Self {
        self.last_name = Some(last_name.into());
        self
    }

    /// Sets the name to show.
    #[must_use]
    pub fn with_display_name(mut self, display_name: impl Into<String>) -> Self {
        self.display_name = Some(display_name.into());
        self
    }

    /// Sets the e-mail address.
    #[must_use]
    pub fn with_email(mut self, email: impl Into<String>) -> Self {
        self.email = Some(email.into());
        self
    }
}

/// A group that the viewer may see.
#[derive(Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[non_exhaustive]
#[schema(as = IdentityResolverGroupInfo)]
pub struct GroupInfo {
    /// The group.
    pub id: UserGroupId,
    /// The tenant that owns the group.
    #[schema(value_type = Uuid)]
    pub tenant_id: TenantId,
    /// The name of the group.
    pub name: String,
}

object_only!(
    "GroupInfo",
    GroupInfo {
        id: UserGroupId,
        tenant_id: TenantId,
        name: String
    }
);

impl fmt::Debug for GroupInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GroupInfo")
            .field("id", &self.id)
            .field("tenant_id", &self.tenant_id)
            .finish_non_exhaustive()
    }
}

impl GroupInfo {
    /// The group `id` of the tenant `tenant_id` with the name `name`.
    pub fn new(id: UserGroupId, tenant_id: TenantId, name: impl Into<String>) -> Self {
        Self {
            id,
            tenant_id,
            name: name.into(),
        }
    }
}

/// The users that were found and that the viewer may see.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[non_exhaustive]
#[schema(as = IdentityResolverGetUsersResponse)]
pub struct GetUsersResponse {
    /// The records, each one once, in no particular order. A user who is not here is
    /// missing or hidden.
    // No default: an answer without the field is no answer, and not "nobody".
    pub users: Vec<UserInfo>,
}

object_only!("GetUsersResponse", GetUsersResponse { users: Vec<UserInfo> });

impl GetUsersResponse {
    /// The records `users`.
    #[must_use]
    pub const fn new(users: Vec<UserInfo>) -> Self {
        Self { users }
    }

    /// Checks that this is an answer to `req`. The resolver checks each answer of its
    /// plugin, and a REST client each answer of its peer. Nobody repairs one.
    ///
    /// # Errors
    ///
    /// What is wrong with a record.
    pub fn check(&self, req: &GetUsersRequest) -> Result<(), InvalidRecord> {
        let records = self.users.iter().map(|user| (user.tenant_id, user.id));
        check_records(req.tenant_id, &req.user_ids, records)
    }
}

/// The groups that were found and that the viewer may see.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[non_exhaustive]
#[schema(as = IdentityResolverGetGroupsResponse)]
pub struct GetGroupsResponse {
    /// The records, each one once, in no particular order. A group that is not here
    /// is missing or hidden.
    pub groups: Vec<GroupInfo>,
}

object_only!("GetGroupsResponse", GetGroupsResponse { groups: Vec<GroupInfo> });

impl GetGroupsResponse {
    /// The records `groups`.
    #[must_use]
    pub const fn new(groups: Vec<GroupInfo>) -> Self {
        Self { groups }
    }

    /// Checks that this is an answer to `req`, as [`GetUsersResponse::check`].
    ///
    /// # Errors
    ///
    /// What is wrong with a record.
    pub fn check(&self, req: &GetGroupsRequest) -> Result<(), InvalidRecord> {
        let records = self.groups.iter().map(|group| (group.tenant_id, group.id));
        check_records(req.tenant_id, &req.group_ids, records)
    }
}

/// Whether the user belongs to the tenant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[non_exhaustive]
#[schema(as = IdentityResolverIsUserInTenantResponse)]
pub struct IsUserInTenantResponse {
    /// `false` only when the authority says that the user is not there.
    pub in_tenant: bool,
}

object_only!(
    "IsUserInTenantResponse",
    IsUserInTenantResponse { in_tenant: bool }
);

impl IsUserInTenantResponse {
    /// The answer `in_tenant`.
    #[must_use]
    pub const fn new(in_tenant: bool) -> Self {
        Self { in_tenant }
    }
}

#[cfg(feature = "rest-server")]
mod api_dto_markers {
    //! Tag traits that `OperationBuilder` requires of request and response bodies.
    use toolkit::api::api_dto::{RequestApiDto, ResponseApiDto};

    impl RequestApiDto for super::GetUsersRequest {}
    impl ResponseApiDto for super::GetUsersResponse {}
    impl RequestApiDto for super::GetGroupsRequest {}
    impl ResponseApiDto for super::GetGroupsResponse {}
    impl RequestApiDto for super::IsUserInTenantRequest {}
    impl ResponseApiDto for super::IsUserInTenantResponse {}
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "models_tests.rs"]
mod models_tests;
