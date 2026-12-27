//! Wire `reason` vocabulary for the single-valued AM canonical
//! categories — [`CanonicalError::Aborted`],
//! [`CanonicalError::PermissionDenied`] and
//! [`CanonicalError::ServiceUnavailable`].
//!
//! These categories each carry a `ctx.reason` discriminator, but AM
//! itself emits only a fixed handful of values per category, so — unlike the
//! multi-valued [`crate::field`] / [`crate::precondition`] families —
//! they stay **plain constants** with no typed sub-enum (ADR 0005:
//! single-value reasons stay consts). Consumers match the projection's
//! `reason: String` field against these constants.
//!
//! The impl crate's single `From<DomainError> for CanonicalError` ladder
//! references the same constants; the round-trip tests in
//! [`crate::error`] pin each to its `Problem` JSON path.
//!
//! [`CanonicalError::Aborted`]: toolkit_canonical_errors::CanonicalError::Aborted
//! [`CanonicalError::PermissionDenied`]: toolkit_canonical_errors::CanonicalError::PermissionDenied
//! [`CanonicalError::ServiceUnavailable`]: toolkit_canonical_errors::CanonicalError::ServiceUnavailable

/// Wire `reason` values for [`CanonicalError::Aborted`] (HTTP 409).
///
/// [`CanonicalError::Aborted`]: toolkit_canonical_errors::CanonicalError::Aborted
pub mod aborted {
    /// `upsert_metadata` optimistic-lock precondition (the supplied
    /// `expected_version` did not match the stored row). The caller
    /// must re-read and re-issue with the updated `expected_version`.
    pub const METADATA_VERSION_MISMATCH: &str = "METADATA_VERSION_MISMATCH";

    /// Storage serializable-transaction retry budget was exhausted; the
    /// operation may succeed on a fresh retry.
    pub const SERIALIZATION_CONFLICT: &str = "SERIALIZATION_CONFLICT";

    /// A service-account call ended with the `IdP` outcome uncertain —
    /// the provider may have retained state. Unlike
    /// [`SERIALIZATION_CONFLICT`] this is **not** a retry-the-same
    /// signal: the caller reconciles by listing the tenant's accounts
    /// and matching the name it submitted, then either rotates that
    /// entry's secret or revokes it and provisions again.
    pub const AMBIGUOUS_OUTCOME: &str = "AMBIGUOUS_OUTCOME";

    /// The user group is being deleted and accepts no edit.
    pub const GROUP_DELETING: &str = "GROUP_DELETING";

    /// A role is assigned to the user group, or is about to be, so the group
    /// was not deleted. It is active again and has a new version. The caller
    /// may not be allowed to see the role, so the error does not name it.
    pub const USER_GROUP_HAS_ASSIGNMENTS: &str = "USER_GROUP_HAS_ASSIGNMENTS";

    /// Another user group of the tenant has the same name, compared without
    /// regard to case. The caller may not be allowed to see that group, so
    /// the error says nothing about it.
    pub const GROUP_NAME_TAKEN: &str = "GROUP_NAME_TAKEN";

    /// The new member of a user group was checked, but the checks were out of
    /// date when the member was to be stored: in the meantime somebody removed
    /// the same user from the group, or a deletion of the group began and was
    /// blocked, or the checks took too long. Nothing was changed. The same
    /// request, with the same idempotency key, can be sent again. AM does not do
    /// it by itself, because a removal that was confirmed must stay. Removals of
    /// other users do not lead to it.
    pub const GROUP_CHANGED: &str = "GROUP_CHANGED";

    /// The deletion of the user has started and is not finished, so the user
    /// cannot join a user group.
    pub const USER_DELETION_PENDING: &str = "USER_DELETION_PENDING";

    /// The caller has used this idempotency key for a request with another
    /// body or another expected version. Send the new request with a new key.
    pub const IDEMPOTENCY_KEY_REUSED: &str = "IDEMPOTENCY_KEY_REUSED";
}

/// Wire `reason` values for [`CanonicalError::PermissionDenied`]
/// (HTTP 403).
///
/// A caller who may not hand out the roles of a user group usually gets a
/// reason that is not listed here: the one that the grant authority gave, see
/// [`crate::UserGroupGrantGuardError::Refused`].
///
/// [`CanonicalError::PermissionDenied`]: toolkit_canonical_errors::CanonicalError::PermissionDenied
pub mod permission {
    /// PEP denied cross-tenant access (or the AM-side ancestry walk
    /// rejected the call). The single denial reason of AM itself.
    pub const CROSS_TENANT_DENIED: &str = "CROSS_TENANT_DENIED";

    /// The grant authority refused a new member of a user group and gave a
    /// reason that AM does not pass on, see
    /// [`crate::UserGroupGrantGuardError::Refused`].
    pub const REFUSED_BY_GRANT_AUTHORITY: &str = "REFUSED_BY_GRANT_AUTHORITY";

    /// The deployment uses the user groups of AM (`user_groups.enabled`), so
    /// nobody can be added to a user group in Resource Group
    /// ([`crate::gts::USER_GROUP_RG_TYPE_CODE`] or a type derived from it). Add
    /// the user to a group of AM instead, see
    /// [`crate::AccountManagementClient::add_user_group_member`].
    ///
    /// Resource Group gives this reason, for its own addition of a member. AM
    /// itself never answers with it.
    pub const NATIVE_USER_GROUPS_ENABLED: &str = "NATIVE_USER_GROUPS_ENABLED";
}

/// Wire `reason` values for [`CanonicalError::ServiceUnavailable`] (HTTP 503). Most
/// errors of this category have none.
///
/// The projection [`AccountManagementError::Unavailable`] does not carry the reason.
/// Read it from `ctx.reason` of the [`CanonicalError`].
///
/// [`AccountManagementError::Unavailable`]: crate::AccountManagementError::Unavailable
/// [`CanonicalError`]: toolkit_canonical_errors::CanonicalError
/// [`CanonicalError::ServiceUnavailable`]: toolkit_canonical_errors::CanonicalError::ServiceUnavailable
pub mod unavailable {
    /// The identity provider has deleted the user, and the cleanup that follows in
    /// the platform is not finished: the links to user groups, the cleanup in
    /// Resource Group or a hook of another gear. AM goes on with it by itself, also
    /// when a hook refuses for good. The same request can be repeated.
    ///
    /// No other error of [`crate::AccountManagementClient::delete_user`] says for
    /// certain that the user is deleted.
    pub const USER_DELETED_CLEANUP_PENDING: &str = "USER_DELETED_CLEANUP_PENDING";
}
