//! Shared "resolve the target tenant, then prove it is usable" guard
//! run before every `IdpPluginClient` call that operates on an existing
//! tenant.
//!
//! Both pass-through services — [`crate::domain::user::service::UserService`]
//! and
//! [`crate::domain::service_account::service::ServiceAccountService`]
//! — must apply exactly the same precondition ladder before touching the
//! provider:
//!
//! 1. Read the tenant through the PDP-compiled [`AccessScope`], so an
//!    out-of-subtree target is invisible rather than merely rejected.
//! 2. Reject a miss with [`DomainError::NotFound`] and a non-`Active`
//!    status with [`DomainError::Validation`] — before any provider
//!    round-trip.
//! 3. Resolve the chained `tenant_type` mandatorily, for the request's
//!    caller (types-registry SPEC §8.4); a Types Registry outage is a
//!    [`DomainError::ServiceUnavailable`], not an `Option` leaking
//!    through the plugin contract.
//! 4. Replay the plugin's own opaque per-tenant `metadata`. It is read for
//!    the tenant that step 1 has found, not through the scope again.
//!
//! It lives here as one free function rather than as a private method
//! per service because the ladder is security-critical and reviewers
//! check it once: a second copy is a second thing to keep in step.
//!
//! [`resolve_tenant_for_cleanup`] is the same ladder for a task of AM itself,
//! which has no caller and finishes what was started while the tenant was
//! active.

use account_management_sdk::gts::TENANT_RESOURCE_TYPE;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{AccessScope, SecurityContext};
use types_registry_sdk::{PlatformTypesRegistryApi, TypesRegistryApi};
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::tenant::TenantContext;
use crate::domain::tenant::model::{TenantModel, TenantStatus};
use crate::domain::tenant::repo::TenantRepo;
use crate::domain::types_registry_reader::TypesRegistryReader;

const TENANT_TYPE_RESOLUTION_UNAVAILABLE: &str =
    "tenant type resolution is temporarily unavailable";

/// Steps 1 and 2 of the ladder: read the tenant through `scope` and require
/// it to be [`TenantStatus::Active`]. For a caller that does not go on to the
/// provider, such as [`crate::domain::user_group::service::UserGroupService`].
///
/// # Errors
///
/// * [`DomainError::NotFound`] — `tenant_id` does not resolve within
///   `scope`.
/// * [`DomainError::Validation`] — the tenant exists but is not
///   [`TenantStatus::Active`] (provisioning, suspended, deleted).
/// * [`DomainError::ServiceUnavailable`] — DB transport failure.
pub(crate) async fn find_active_tenant(
    tenant_repo: &dyn TenantRepo,
    scope: &AccessScope,
    tenant_id: Uuid,
) -> Result<TenantModel, DomainError> {
    find_tenant(tenant_repo, scope, tenant_id, &[TenantStatus::Active]).await
}

/// The tenant, if it is in one of these states.
async fn find_tenant(
    tenant_repo: &dyn TenantRepo,
    scope: &AccessScope,
    tenant_id: Uuid,
    accepted: &[TenantStatus],
) -> Result<TenantModel, DomainError> {
    let tenant = tenant_repo
        .find_by_id(scope, tenant_id)
        .await?
        .ok_or_else(|| DomainError::NotFound {
            detail: format!("tenant {tenant_id} not found"),
            resource: tenant_id.to_string(),
        })?;

    if !accepted.contains(&tenant.status) {
        return Err(DomainError::Validation {
            detail: format!(
                "tenant {} is not active (status={})",
                tenant.id,
                tenant.status.as_str()
            ),
        });
    }
    Ok(tenant)
}

/// Resolve `tenant_id` to an [`TenantStatus::Active`] tenant and build
/// the [`TenantContext`] forwarded to the `IdP` plugin.
///
/// `tenant_type` on the returned context is mandatory: AM resolves the
/// chained GTS identifier via [`TypesRegistryApi`] and surfaces an
/// outage as [`DomainError::service_unavailable`] rather than leaking an
/// `Option` through the plugin contract — plugins may route on the type
/// (Keycloak realm name, Zitadel organization selection, vendor-side org
/// id derivation). The opaque `metadata` blob is loaded from
/// `tenant_idp_metadata` (whatever the plugin returned at
/// `provision_tenant` time and AM persisted via `activate_tenant`) so
/// every `IdP` call receives the plugin's own per-tenant state inline.
///
/// `ctx` is the request's caller, for whom the tenant type is read;
/// `scope` is the PDP row filter compiled for that caller, which bounds
/// the tenant reads and names no registry caller.
///
/// # Errors
///
/// * [`DomainError::NotFound`] — `tenant_id` does not resolve within
///   `scope`.
/// * [`DomainError::Validation`] — the tenant exists but is not
///   [`TenantStatus::Active`] (provisioning, suspended, deleted).
/// * [`DomainError::ServiceUnavailable`] — Types Registry or DB
///   transport failure, or an unregistered tenant type.
/// * [`DomainError::RegistryRefusedCaller`] — Types Registry refused
///   the request's credential; its 401 / 403 is preserved.
pub(crate) async fn resolve_active_tenant(
    tenant_repo: &dyn TenantRepo,
    types_registry: &dyn TypesRegistryApi,
    ctx: &SecurityContext,
    scope: &AccessScope,
    tenant_id: Uuid,
) -> Result<TenantContext, DomainError> {
    let tenant = find_active_tenant(tenant_repo, scope, tenant_id).await?;
    let types_registry = TypesRegistryReader::caller(types_registry, ctx);
    tenant_context(tenant_repo, types_registry, tenant).await
}

/// As [`resolve_active_tenant`], for a task of AM itself that finishes what was
/// started while the tenant was active. The tenant can be suspended by now. No
/// caller stands behind the task, so no scope applies, and the type is read
/// through the platform API.
///
/// # Errors
///
/// * [`DomainError::NotFound`] — the tenant does not exist.
/// * [`DomainError::Validation`] — it is deleted or not provisioned yet.
/// * [`DomainError::ServiceUnavailable`] — Types Registry or DB transport
///   failure, or an unregistered tenant type.
/// * [`DomainError::Internal`] — the registry refused AM itself.
pub(crate) async fn resolve_tenant_for_cleanup(
    tenant_repo: &dyn TenantRepo,
    types_registry: &dyn PlatformTypesRegistryApi,
    tenant_id: Uuid,
) -> Result<TenantContext, DomainError> {
    let scope = AccessScope::allow_all();
    let accepted = [TenantStatus::Active, TenantStatus::Suspended];
    let tenant = find_tenant(tenant_repo, &scope, tenant_id, &accepted).await?;
    let types_registry = TypesRegistryReader::Platform(types_registry);
    tenant_context(tenant_repo, types_registry, tenant).await
}

/// Steps 3 and 4 of the ladder, for a tenant that step 1 has found.
async fn tenant_context(
    tenant_repo: &dyn TenantRepo,
    types_registry: TypesRegistryReader<'_>,
    tenant: TenantModel,
) -> Result<TenantContext, DomainError> {
    // `resolve_type_id` returns the typed `GtsTypeId` directly so no
    // string round-trip is needed; an unknown type is as fatal as a
    // failed read.
    let tenant_type = match types_registry
        .resolve_type_id(tenant.tenant_type_uuid)
        .await
    {
        Ok(type_id) => type_id,
        Err(err) => {
            tracing::warn!(
                target: "am.tenant.resolve",
                resource_type = TENANT_RESOURCE_TYPE,
                tenant_type_uuid = %tenant.tenant_type_uuid,
                error = %err,
                "tenant_type uuid -> chained-id resolution failed"
            );
            // A missing mandatory identifier is catalog drift, not a missing
            // tenant. Preserve the fixed public outage message while classifying
            // caller refusals and other faults through the shared boundary.
            let classified = match err {
                CanonicalError::NotFound { .. } => {
                    DomainError::service_unavailable(TENANT_TYPE_RESOLUTION_UNAVAILABLE)
                }
                other => types_registry.failure(other, "tenant type resolution"),
            };
            return Err(match classified {
                DomainError::ServiceUnavailable { .. } => {
                    DomainError::service_unavailable(TENANT_TYPE_RESOLUTION_UNAVAILABLE)
                }
                other => other,
            });
        }
    };

    // AM does not interpret the plugin-private blob; the value flows
    // verbatim into `TenantContext::metadata` so the plugin sees its own
    // state.
    //
    // Step 1 has let the caller see this tenant, and the blob belongs to
    // it. A scope for the `tenants` table filters on the id of the resource,
    // which the table of the blobs does not have, so the row would be hidden
    // and the plugin told that the tenant has no state.
    let own = AccessScope::for_tenant(tenant.id);
    let metadata = tenant_repo.find_idp_metadata(&own, tenant.id).await?;
    Ok(TenantContext::new(
        tenant.id,
        tenant.name,
        tenant_type,
        metadata,
    ))
}
