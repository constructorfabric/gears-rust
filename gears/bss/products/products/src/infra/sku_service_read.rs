//! The SKU service read (P-D-283, P-D-287): the one gate of every in-process read that a platform
//! service subject of another tenant makes in a tenant's catalog of SKUs, the reference
//! registry's SKU heads and the typed derived declaration read alike.
//!
//! A read that offers the path asks [`authz::takes_service_read`] first; when it holds, it asks
//! [`scope`] and nothing else. One decision on `sku × service_read`, with the named tenant as the
//! decision's context tenant and its single target, under `RootOnly` ([`authz::access_scope_in`]).
//! The scope must hold the tenant. A refusal is 403 on `sku`, the resource the PDP was asked
//! about, whichever read asked; an unreachable PDP is 503. The subject type only chose the
//! question: nothing is trusted in-process, and a role that names only `sku:read` does not reach
//! it.
use crate::api::rest::authz_error_to_canonical;
use crate::authz::{self, actions, labels, resource_types};
use crate::infra::error_mapping::permission_denied;
use authz_resolver_sdk::PolicyEnforcer;
use toolkit_canonical_errors::CanonicalError;
use toolkit_db::secure::AccessScope;
use toolkit_security::SecurityContext;
use uuid::Uuid;

/// The decided scope of a SKU service read in `tenant` (module doc).
///
/// # Errors
/// 403 on `sku` when the PDP refuses or its scope does not hold `tenant`; 503 when it cannot
/// answer.
pub async fn scope(
    enforcer: &PolicyEnforcer,
    ctx: &SecurityContext,
    tenant: Uuid,
) -> Result<AccessScope, CanonicalError> {
    authz::access_scope_in(
        enforcer,
        ctx,
        &resource_types::SKU,
        actions::SERVICE_READ,
        tenant,
    )
    .await
    .map_err(|e| authz_error_to_canonical(e, |reason| permission_denied(labels::SKU, reason)))
}
