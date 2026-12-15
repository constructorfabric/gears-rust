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
//! Absence is only a `NotFound` with the tenant resource type: test it with
//! [`is_tenant_not_found`], never by the category alone (a generic `404` from a
//! proxy is not a missing tenant).

use toolkit_canonical_errors::{CanonicalError, resource_error};

use crate::models::TenantId;

/// GTS resource type of a tenant, carried by a tenant `NotFound`.
pub const TENANT_RESOURCE_TYPE: &str = toolkit_gts::gts_id!("cf.core.am.tenant.v1~");

/// Field-violation reason of a cursor that cannot be used for the query.
pub const INVALID_CURSOR: &str = "INVALID_CURSOR";

/// Field-violation reason of a page size out of bounds.
pub const INVALID_LIMIT: &str = "INVALID_LIMIT";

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
    matches!(err, CanonicalError::NotFound { .. })
        && err.resource_type() == Some(TENANT_RESOURCE_TYPE)
        && err
            .resource_name()
            .is_some_and(|name| name.parse::<TenantId>().is_ok())
}

/// The missing tenant of a tenant `NotFound`, `None` for any other error.
#[must_use]
pub fn not_found_tenant_id(err: &CanonicalError) -> Option<TenantId> {
    if is_tenant_not_found(err) {
        err.resource_name().and_then(|name| name.parse().ok())
    } else {
        None
    }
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

/// `DeadlineExceeded` of an operation that ran past the caller's deadline.
#[must_use]
pub fn deadline_exceeded(detail: impl Into<String>) -> CanonicalError {
    TenantResource::deadline_exceeded(detail).create()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "error_tests.rs"]
mod error_tests;
