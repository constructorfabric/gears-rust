//! Canonical errors of the tenant resolver contracts.
//!
//! Both contracts return [`CanonicalError`]:
//!
//! | Case | Category |
//! |---|---|
//! | the tenant does not exist | `NotFound`, resource type [`TENANT_RESOURCE_TYPE`], resource name = id |
//! | bad `limit`, bad cursor, too many ids | `InvalidArgument` |
//! | no plugin, plugin not ready, registry unavailable | `ServiceUnavailable` |
//! | anything else | `Internal`, neutral detail |
//!
//! [`get_all_descendants`](crate::PlatformTenantResolverApiExt::get_all_descendants)
//! adds `FailedPrecondition` with the violation type [`MAX_DESCENDANTS_EXCEEDED`]
//! for a subtree above the caller's own bound.
//!
//! The resolver and its clients check that the operation can report this id
//! missing with [`check_tenant_not_found`]. Consumers can then use
//! [`is_tenant_not_found`] to distinguish absence from a generic HTTP `404`.
//! They check a success answer with [`check_answered_tenants`]: an answer
//! about a tenant that was not asked for is `Internal`.

use std::collections::HashSet;

use toolkit_canonical_errors::{CanonicalError, resource_error};

use crate::models::TenantId;

/// GTS resource type of a tenant, carried by a tenant `NotFound`.
pub const TENANT_RESOURCE_TYPE: &str = toolkit_gts::gts_id!("cf.core.am.tenant.v1~");

/// Field-violation reason of a cursor that cannot be used for the query.
pub const INVALID_CURSOR: &str = "INVALID_CURSOR";

/// Field-violation reason of a page size out of bounds.
pub const INVALID_LIMIT: &str = "INVALID_LIMIT";

/// Precondition-violation type of a subtree with more descendants than the
/// caller accepts
/// ([`GetAllDescendantsOptions::bounded`](crate::GetAllDescendantsOptions::bounded)).
pub const MAX_DESCENDANTS_EXCEEDED: &str = "MAX_DESCENDANTS_EXCEEDED";

#[resource_error(gts_id!("cf.core.am.tenant.v1~"))]
struct TenantResource;

/// `NotFound` for the tenant `id`: resource type [`TENANT_RESOURCE_TYPE`],
/// resource name = the id.
#[must_use]
pub fn tenant_not_found(id: TenantId) -> CanonicalError {
    TenantResource::not_found("tenant not found")
        .with_resource(id.to_string())
        .create()
}

/// `true` only for the `NotFound` of a tenant: the tenant resource type and a
/// resource name that is a tenant id.
#[must_use]
pub fn is_tenant_not_found(err: &CanonicalError) -> bool {
    not_found_tenant_id(err).is_some()
}

/// The missing tenant of a tenant `NotFound`, `None` for any other error.
#[must_use]
pub fn not_found_tenant_id(err: &CanonicalError) -> Option<TenantId> {
    if !matches!(err, CanonicalError::NotFound { .. })
        || err.resource_type() != Some(TENANT_RESOURCE_TYPE)
    {
        return None;
    }
    err.resource_name()?.parse().ok()
}

/// Rejects a tenant `NotFound` that cannot answer this request.
///
/// Pass the starting id for a single-tenant read, both ids for `is_ancestor`,
/// and an empty slice for root and batch reads. A batch omits missing ids,
/// and a missing root violates the single-root invariant. Other errors pass
/// through unchanged. Apply this after normalizing plugin or peer errors.
#[must_use]
pub fn check_tenant_not_found(err: CanonicalError, allowed: &[TenantId]) -> CanonicalError {
    if not_found_tenant_id(&err).is_some_and(|id| !allowed.contains(&id)) {
        return CanonicalError::internal("unexpected tenant absence in the resolver response")
            .create();
    }
    err
}

/// Rejects a success answer about a tenant that was not asked for.
///
/// Pass the asked id and the answer's own tenant for `get_tenant`,
/// `get_ancestors` and `get_descendants`, and the ids of the request and
/// every returned tenant for `get_tenants`. A caller would otherwise mix
/// another tenant into the chain, subtree or cache of the asked one. Apply
/// this to every plugin or peer answer, as [`check_tenant_not_found`] is
/// applied to every error.
///
/// # Errors
///
/// `Internal` with a fixed text.
pub fn check_answered_tenants(
    asked: &[TenantId],
    answered: impl IntoIterator<Item = TenantId>,
) -> Result<(), CanonicalError> {
    let mut answered = answered.into_iter();
    let unasked = if let [one] = asked {
        answered.any(|id| id != *one)
    } else {
        let asked: HashSet<TenantId> = asked.iter().copied().collect();
        answered.any(|id| !asked.contains(&id))
    };
    if unasked {
        return Err(
            CanonicalError::internal("the tenant resolver answered for another tenant").create(),
        );
    }
    Ok(())
}

/// `InvalidArgument` with one field violation.
#[must_use]
pub fn invalid_argument(
    field: impl Into<String>,
    description: impl Into<String>,
    reason: impl Into<String>,
) -> CanonicalError {
    TenantResource::invalid_argument()
        .with_field_violation(field, description, reason)
        .create()
}

/// `InvalidArgument` for a cursor that does not decode, is too large or
/// belongs to another query (reason [`INVALID_CURSOR`]).
#[must_use]
pub fn invalid_cursor() -> CanonicalError {
    invalid_argument(
        "cursor",
        "the cursor is not a cursor of this query",
        INVALID_CURSOR,
    )
}

/// `FailedPrecondition` for a subtree of `id` with more than `max_descendants`
/// descendants (violation type [`MAX_DESCENDANTS_EXCEEDED`]).
#[must_use]
pub(crate) fn max_descendants_exceeded(id: TenantId, max_descendants: usize) -> CanonicalError {
    TenantResource::failed_precondition()
        .with_resource(id.to_string())
        .with_precondition_violation(
            "max_descendants",
            format!("the subtree has more than {max_descendants} descendants"),
            MAX_DESCENDANTS_EXCEEDED,
        )
        .create()
}

/// `DeadlineExceeded` of an operation that ran past the caller's deadline.
#[must_use]
pub fn deadline_exceeded(detail: impl Into<String>) -> CanonicalError {
    TenantResource::deadline_exceeded(detail).create()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "error_tests.rs"]
mod error_tests;
