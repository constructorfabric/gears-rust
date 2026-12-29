//! AM plugin errors (DESIGN §3.8, FEATURE §5). Missing rows use
//! [`tenant_resolver_sdk::tenant_not_found`], SDK validation returns `InvalidArgument`,
//! and other failures become `Internal`.
//!
//! Log only fixed reasons, canonical categories and local UUIDs. Keep storage and
//! registry diagnostics out of both logs and responses.

use toolkit_canonical_errors::CanonicalError;

use crate::domain::error::DomainError;

/// `Internal` with a neutral detail. The cause is logged by the caller.
#[must_use]
pub(super) fn internal(detail: &'static str) -> CanonicalError {
    CanonicalError::internal(detail).create()
}

/// Convert a `DomainError` returned by the `TenantHierarchyReadPort` adapter
/// into `Internal`. Logged with a reason code and the error's category
/// only; only a neutral detail is returned to the resolver.
#[must_use]
pub(super) fn domain_err_to_tr_err(err: DomainError) -> CanonicalError {
    tracing::warn!(
        target: "tr_plugin",
        reason = "storage_read_failed",
        category = CanonicalError::from(err).title(),
        "tr-plugin domain port read failed"
    );
    internal("tenant resolver storage failure")
}
