//! Error mapping between AM's domain `Result`s and the canonical errors of
//! the tenant resolver plugin contract.
//!
//! The plugin surfaces a tenant `NotFound`
//! ([`tenant_resolver_sdk::tenant_not_found`], built at the call sites that
//! tell "no row" from "transient failure"), the `InvalidArgument` of a bad
//! request (from the SDK's validation), and `Internal` for everything else
//! (DESIGN §3.8 + FEATURE §5).
//!
//! Failures of AM's storage and of the types registry are logged with a
//! fixed reason code, the error's canonical category and the local UUIDs
//! involved -- NEVER the dependency's text (SQL fragments, DSN-shaped
//! strings, registry details), in the logs or in the returned error: the
//! resolver receives only a neutral detail.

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
