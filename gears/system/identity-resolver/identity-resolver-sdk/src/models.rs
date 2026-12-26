//! Requests and responses of [`IdentityResolverApi`](crate::IdentityResolverApi).
//! Those of [`IdentityDirectoryApi`](crate::IdentityDirectoryApi) are in
//! [`crate::directory::models`], with the same rules.
//!
//! All are `#[non_exhaustive]` with a constructor, so a field can be added without
//! breaking a caller. Golden tests pin their JSON form: an object, and never an array
//! with the values in order.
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
//!   `group_ids` or `state`. A client that does not know the field ignores it, and
//!   what it reads must still be true.
//! - A new state of a group is a new value of [`UserGroupState`]. A client that does
//!   not know it cannot read the answer and gives an error.
//! - A state is a JSON string, and nothing else is read as one.

use std::collections::HashSet;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};
use toolkit_canonical_errors::{CanonicalError, resource_error};
use uuid::Uuid;

use crate::ids::{TenantId, UserGroupId, UserRef};
use crate::json::object_only;

/// The most groups one answer of `get_direct_group_ids` can have. A user in more
/// groups gets an error and never a part of the set.
pub const MAX_DIRECT_GROUPS: usize = 10_000;

/// The size of the largest request of the contract as compact JSON, in bytes. A
/// resolver that serves REST must accept a body of this size.
pub const MAX_REQUEST_BODY_BYTES: usize = 110;

/// Error scope of a request that a contract refuses.
#[resource_error(toolkit_gts::gts_id!("cf.core.identity_resolver.request.v1~"))]
struct IdentityResolverRequest;

/// `InvalidArgument` for one field of a request.
pub(crate) fn invalid(field: &str, description: &str, reason: &str) -> CanonicalError {
    IdentityResolverRequest::invalid_argument()
        .with_field_violation(field, description, reason)
        .create()
}

/// Refuses the first of `ids` that is nil, by the name of its field.
pub(crate) fn no_nil_id(
    ids: impl IntoIterator<Item = (&'static str, Uuid)>,
) -> Result<(), CanonicalError> {
    match ids.into_iter().find(|(_, id)| id.is_nil()) {
        None => Ok(()),
        Some((field, _)) => Err(invalid(field, "must not be the nil UUID", "NIL_ID")),
    }
}

/// Asks for the groups of one user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[schema(as = IdentityResolverGetDirectGroupIdsRequest)]
pub struct GetDirectGroupIdsRequest {
    /// The user, in their home tenant.
    pub user: UserRef,
}

object_only!(
    "GetDirectGroupIdsRequest",
    GetDirectGroupIdsRequest { user: UserRef },
    deny_unknown_fields
);

impl GetDirectGroupIdsRequest {
    /// Asks for the groups of `user`.
    #[must_use]
    pub const fn new(user: UserRef) -> Self {
        Self { user }
    }

    /// Checks the request before anybody answers it. The resolver and the REST
    /// clients call it.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a nil tenant or user. An anonymous identity has nil ids,
    /// and that is not a user without groups.
    pub fn validate(&self) -> Result<(), CanonicalError> {
        no_nil_id([
            ("user.tenant_id", self.user.tenant_id.0),
            ("user.user_id", self.user.user_id.0),
        ])
    }
}

/// The groups of one user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[non_exhaustive]
#[schema(as = IdentityResolverGetDirectGroupIdsResponse)]
pub struct GetDirectGroupIdsResponse {
    /// Every group that the user is a direct member of, each one once, in no
    /// particular order. At most [`MAX_DIRECT_GROUPS`], and no nil id.
    // No default: an answer without the field is no answer, and not "no groups".
    pub group_ids: Vec<UserGroupId>,
}

object_only!(
    "GetDirectGroupIdsResponse",
    GetDirectGroupIdsResponse { group_ids: Vec<UserGroupId> }
);

impl GetDirectGroupIdsResponse {
    /// The complete set `group_ids`.
    #[must_use]
    pub const fn new(group_ids: Vec<UserGroupId>) -> Self {
        Self { group_ids }
    }

    /// Checks that the set can be handed out. The resolver checks each answer of
    /// its plugin, and a REST client each answer of its peer. Nobody repairs one.
    ///
    /// # Errors
    ///
    /// What is wrong with the set.
    pub fn check(&self) -> Result<(), InvalidGroupSet> {
        if self.group_ids.len() > MAX_DIRECT_GROUPS {
            return Err(InvalidGroupSet::TooManyGroups);
        }
        if self.group_ids.iter().any(|id| id.0.is_nil()) {
            return Err(InvalidGroupSet::NilGroup);
        }
        let mut seen = HashSet::with_capacity(self.group_ids.len());
        if self.group_ids.iter().all(|id| seen.insert(id)) {
            Ok(())
        } else {
            Err(InvalidGroupSet::RepeatedGroup)
        }
    }
}

/// Why [`GetDirectGroupIdsResponse::check`] refuses a set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum InvalidGroupSet {
    /// More than [`MAX_DIRECT_GROUPS`] ids.
    TooManyGroups,
    /// One id is nil. It names no group.
    NilGroup,
    /// One id is there more than once.
    RepeatedGroup,
}

impl InvalidGroupSet {
    /// A fixed code for logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TooManyGroups => "too_many_groups",
            Self::NilGroup => "nil_group",
            Self::RepeatedGroup => "repeated_group",
        }
    }
}

/// Asks for the state of one group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[schema(as = IdentityResolverGetGroupStateRequest)]
pub struct GetGroupStateRequest {
    /// The tenant whose group it is.
    #[schema(value_type = Uuid)]
    pub tenant_id: TenantId,
    /// The group.
    pub group_id: UserGroupId,
}

object_only!(
    "GetGroupStateRequest",
    GetGroupStateRequest {
        tenant_id: TenantId,
        group_id: UserGroupId
    },
    deny_unknown_fields
);

impl GetGroupStateRequest {
    /// Asks about the group `group_id` of the tenant `tenant_id`.
    #[must_use]
    pub const fn new(tenant_id: TenantId, group_id: UserGroupId) -> Self {
        Self {
            tenant_id,
            group_id,
        }
    }

    /// Checks the request before anybody answers it. The resolver and the REST
    /// clients call it.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a nil tenant or group.
    pub fn validate(&self) -> Result<(), CanonicalError> {
        no_nil_id([
            ("tenant_id", self.tenant_id.0),
            ("group_id", self.group_id.0),
        ])
    }
}

/// Whether a group is there. In JSON it is a string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
#[schema(as = IdentityResolverUserGroupState)]
pub enum UserGroupState {
    /// The tenant has no group with this id. A group of another tenant is absent too, and
    /// so is every group of a tenant that the provider does not know.
    Absent,
    /// The group exists.
    Active,
    /// The deletion of the group has begun and is not over. Its members are still
    /// members.
    Deleting,
}

impl<'de> Deserialize<'de> for UserGroupState {
    /// The derived code would also read `{"absent": null}`.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match String::deserialize(deserializer)?.as_str() {
            "absent" => Ok(Self::Absent),
            "active" => Ok(Self::Active),
            "deleting" => Ok(Self::Deleting),
            _ => Err(D::Error::custom("not a known state of a group")),
        }
    }
}

/// The state of one group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[non_exhaustive]
#[schema(as = IdentityResolverGetGroupStateResponse)]
pub struct GetGroupStateResponse {
    /// Whether the group is there.
    pub state: UserGroupState,
    /// `true` says that the provider has marked this group as one for roles. `false` says
    /// that it has not, or that it has no such mark. The documentation of the plugin says
    /// what the mark means at its provider. A role is a named set of permissions; some
    /// providers can give one to a group.
    ///
    /// It does not depend on `state`. For an absent group it is `false`.
    pub role_assignable: bool,
}

object_only!(
    "GetGroupStateResponse",
    GetGroupStateResponse {
        state: UserGroupState,
        role_assignable: bool
    }
);

impl GetGroupStateResponse {
    /// A group in the state `state`.
    #[must_use]
    pub const fn new(state: UserGroupState, role_assignable: bool) -> Self {
        Self {
            state,
            role_assignable,
        }
    }

    /// Checks that the answer can be handed out. The resolver checks each answer of
    /// its plugin, and a REST client each answer of its peer. Nobody repairs one.
    ///
    /// # Errors
    ///
    /// What is wrong with the answer.
    pub fn check(&self) -> Result<(), InvalidGroupState> {
        if self.state == UserGroupState::Absent && self.role_assignable {
            return Err(InvalidGroupState::AbsentAndRoleAssignable);
        }
        Ok(())
    }
}

/// Why [`GetGroupStateResponse::check`] refuses an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum InvalidGroupState {
    /// The group is absent, and it has the mark for roles.
    AbsentAndRoleAssignable,
}

impl InvalidGroupState {
    /// A fixed code for logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AbsentAndRoleAssignable => "absent_and_role_assignable",
        }
    }
}

#[cfg(feature = "rest-server")]
mod api_dto_markers {
    //! Tag traits that `OperationBuilder` requires of request and response bodies.
    use toolkit::api::api_dto::{RequestApiDto, ResponseApiDto};

    impl RequestApiDto for super::GetDirectGroupIdsRequest {}
    impl ResponseApiDto for super::GetDirectGroupIdsResponse {}
    impl RequestApiDto for super::GetGroupStateRequest {}
    impl ResponseApiDto for super::GetGroupStateResponse {}
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "models_tests.rs"]
mod models_tests;
