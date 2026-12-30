//! Requests, responses and records of [`IdentityResolverApi`](crate::IdentityResolverApi).
//!
//! All are `#[non_exhaustive]` with a constructor, so a field can be added without
//! breaking a caller. Golden tests pin their JSON form: an object, and never an array
//! with the values in order. A request refuses a field that it does not know, and a
//! response ignores one.
//!
//! Rules for a field that is added later:
//!
//! - A new input is a field of a request. A resolver that does not know it
//!   refuses the request with `InvalidArgument`. It does not answer the question
//!   without the new input, because that is another question.
//! - A new input is optional, and it is left out of the JSON when it is not set.
//!   Otherwise an older resolver refuses every call of a newer consumer.
//! - A plugin that does not know a new input still compiles, and would ignore it.
//!   So the input comes together with a way for a plugin to say that it does not
//!   support it.
//! - A new field of a response never changes what the other fields mean, such as
//!   `users` or `in_tenant`. A client that does not know the field ignores it, and
//!   what it reads must still be true.
//!
//! The `Debug` form of a record shows no name, no address and no id of a user.

use std::collections::HashSet;
use std::fmt;

use serde::Serialize;
use toolkit_canonical_errors::{CanonicalError, resource_error};
use uuid::Uuid;

use crate::ids::{TenantId, UserId};
use crate::json::object_only;

/// The largest number of different ids in one lookup.
pub const MAX_LOOKUP_IDS: usize = 100;

/// The size of the largest request of the contract as compact JSON, with each id once,
/// in bytes. A resolver that serves REST must accept a body of this size.
pub const MAX_REQUEST_BODY_BYTES: usize = 3_965;

/// Error scope of a request that the contract refuses.
#[resource_error(toolkit_gts::gts_id!("cf.core.identity_resolver.request.v1~"))]
struct IdentityResolverRequest;

/// `InvalidArgument` for one field of a request.
fn invalid(field: &str, description: &str, reason: &str) -> CanonicalError {
    IdentityResolverRequest::invalid_argument()
        .with_field_violation(field, description, reason)
        .create()
}

/// Refuses the first of `ids` that is nil, by the name of its field.
fn no_nil_id(ids: impl IntoIterator<Item = (&'static str, Uuid)>) -> Result<(), CanonicalError> {
    match ids.into_iter().find(|(_, id)| id.is_nil()) {
        None => Ok(()),
        Some((field, _)) => Err(invalid(field, "must not be the nil UUID", "NIL_ID")),
    }
}

/// Checks the ids of a lookup: at least one, not too many different ones, and none nil.
fn check_user_ids(tenant_id: TenantId, user_ids: &[UserId]) -> Result<(), CanonicalError> {
    let field = "user_ids";
    let all = user_ids.iter().map(|id| (field, id.0));
    no_nil_id([("tenant_id", tenant_id.0)].into_iter().chain(all))?;
    match user_ids.iter().collect::<HashSet<_>>().len() {
        0 => Err(invalid(field, "must have an id", "NO_IDS")),
        1..=MAX_LOOKUP_IDS => Ok(()),
        _ => Err(invalid(
            field,
            "must have at most 100 different ids",
            "TOO_MANY_IDS",
        )),
    }
}

/// `user_ids` without the repeated ones, in the order of the first ones.
fn unique(mut user_ids: Vec<UserId>) -> Vec<UserId> {
    let mut seen = HashSet::with_capacity(user_ids.len());
    user_ids.retain(|id| seen.insert(*id));
    user_ids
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

/// Checks that each of `users` has the tenant `tenant_id`, is one of `asked` and is
/// there once.
fn check_users(
    tenant_id: TenantId,
    asked: &[UserId],
    users: &[UserInfo],
) -> Result<(), InvalidRecord> {
    let asked: HashSet<_> = asked.iter().collect();
    let mut seen = HashSet::with_capacity(asked.len());
    for user in users {
        if user.tenant_id != tenant_id {
            return Err(InvalidRecord::OfAnotherTenant);
        }
        if !asked.contains(&user.id) {
            return Err(InvalidRecord::NotAskedFor);
        }
        if !seen.insert(user.id) {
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
        check_user_ids(self.tenant_id, &self.user_ids)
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

/// Asks whether a user belongs to a tenant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[schema(as = IdentityResolverIsUserInTenantRequest)]
pub struct IsUserInTenantRequest {
    /// The tenant that is asked about.
    #[schema(value_type = Uuid)]
    pub tenant_id: TenantId,
    /// The user that is asked about.
    pub user_id: UserId,
}

object_only!(
    "IsUserInTenantRequest",
    IsUserInTenantRequest {
        tenant_id: TenantId,
        user_id: UserId
    },
    deny_unknown_fields
);

impl IsUserInTenantRequest {
    /// Asks whether `user_id` is a user of the tenant `tenant_id`.
    #[must_use]
    pub const fn new(tenant_id: TenantId, user_id: UserId) -> Self {
        Self { tenant_id, user_id }
    }

    /// Checks the request before anybody answers it. The resolver and the REST
    /// clients call it.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a nil tenant or user.
    pub fn validate(&self) -> Result<(), CanonicalError> {
        no_nil_id([("tenant_id", self.tenant_id.0), ("user_id", self.user_id.0)])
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
        check_users(req.tenant_id, &req.user_ids, &self.users)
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
    impl RequestApiDto for super::IsUserInTenantRequest {}
    impl ResponseApiDto for super::IsUserInTenantResponse {}
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "models_tests.rs"]
mod models_tests;
