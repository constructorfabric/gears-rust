//! @cpt-dod:cpt-cf-bss-products-dod-derived-declaration-read:p1
//! P-D-287: the `ClientHub`'s typed read of a stored derived usage declaration,
//! `DerivedUsageTypeReadV1`, over the same store and PDP the REST doors use.
//!
//! - **The order** (P-D-202): the caller and the tenant it names, the PDP, the store.
//! - **The gate.** A caller with a nil subject or subject tenant is 401, as Pricing's reads answer
//!   it. A platform service subject of another tenant ([`authz::takes_service_read`]) is judged
//!   once, on `sku × service_read` in the named tenant, through the gate the reference registry's
//!   service read shares ([`sku_service_read::scope`], P-D-283). A caller of the named tenant asks
//!   `sku:read` there, as every read of a derived usage type does (O-3, P-D-231). Both PDP
//!   questions are about `sku`, and so is their 403. Any other caller of another tenant, and a nil
//!   named tenant, is refused before the PDP is asked: that 403 is on `derived_usage_type`, and it
//!   is logged with the caller, the named tenant and the meter. The subject type only selects the
//!   question: nothing is trusted in-process.
//! - **The tenant pin.** The named tenant is the store's key, beside `tenant_only()` of the decided
//!   scope: a SKU `resource_id` does not filter a derived row (P-D-231).
//! - **The answer.** The stored version the meter names, its exact code and version, with the
//!   STORED digest (decision 3), or `None` when the tenant holds no such code or version. A store
//!   failure is 503; a stored row that does not read is a data-loss 500, as the meter-semantics
//!   provider answers them; both are logged with the named tenant and the meter.
use crate::api::rest::{ApiState, derived_usage_types, unauthenticated};
use crate::authz::{self, labels};
use crate::infra::error_mapping::permission_denied;
use crate::infra::meter_semantics::{decode_digest, store_failure};
use crate::infra::sku_service_read;
use crate::infra::storage::RepoError;
use async_trait::async_trait;
use authz_resolver_sdk::PolicyEnforcer;
use bss_products_sdk::derived::MeterId;
use bss_products_sdk::derived_read::{DerivedDeclarationVersion, DerivedUsageTypeReadV1};
use std::sync::Arc;
use toolkit_canonical_errors::CanonicalError;
use toolkit_db::secure::AccessScope;
use toolkit_security::SecurityContext;
use uuid::Uuid;

/// The `ClientHub`'s `dyn DerivedUsageTypeReadV1`.
pub struct ProductsDerivedUsageTypeRead {
    state: Arc<ApiState>,
    enforcer: Arc<PolicyEnforcer>,
}

/// The runtime and the policy enforcer are not shown.
impl std::fmt::Debug for ProductsDerivedUsageTypeRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProductsDerivedUsageTypeRead")
            .finish_non_exhaustive()
    }
}

impl ProductsDerivedUsageTypeRead {
    /// The read over the gear's runtime: the same database and PDP the REST doors use.
    #[must_use]
    pub fn new(state: Arc<ApiState>, enforcer: Arc<PolicyEnforcer>) -> Self {
        Self { state, enforcer }
    }

    /// The decided scope of a read of `meter` in `tenant` (module doc: the gate).
    async fn scope(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        meter: &MeterId,
    ) -> Result<AccessScope, CanonicalError> {
        if ctx.subject_id().is_nil() || ctx.subject_tenant_id().is_nil() {
            return Err(unauthenticated());
        }
        if authz::takes_service_read(ctx, tenant) {
            return sku_service_read::scope(&self.enforcer, ctx, tenant).await;
        }
        if tenant == ctx.subject_tenant_id() {
            return derived_usage_types::read_scope(&self.enforcer, ctx).await;
        }
        Err(refused(
            ctx,
            tenant,
            meter,
            if tenant.is_nil() {
                "a declaration is read in a named tenant"
            } else {
                "a declaration of another tenant is read only by a platform service subject"
            },
        ))
    }
}

/// The 403 of a declaration read refused before the PDP is asked, with its reason, logged as the
/// PDP's refusals are (`bss_products.authz.deny`).
fn refused(
    ctx: &SecurityContext,
    tenant: Uuid,
    meter: &MeterId,
    reason: &'static str,
) -> CanonicalError {
    tracing::warn!(
        target: "bss_products.authz.deny",
        subject_id = %ctx.subject_id(),
        subject_tenant_id = %ctx.subject_tenant_id(),
        subject_type = ctx.subject_type().unwrap_or_default(),
        tenant = %tenant,
        meter = %meter,
        reason,
        "bss-products: a derived declaration read refused before the PDP"
    );
    permission_denied(labels::DERIVED_USAGE_TYPE, reason.to_owned())
}

/// A store failure of a read of `meter` in `tenant`, logged with both, then mapped as the
/// meter-semantics provider maps it ([`store_failure`]).
fn failed(tenant: Uuid, meter: &MeterId, error: &RepoError) -> CanonicalError {
    tracing::error!(
        tenant = %tenant,
        meter = %meter,
        error = %error,
        "bss-products: a derived declaration read failed in the store"
    );
    store_failure(error)
}

#[async_trait]
impl DerivedUsageTypeReadV1 for ProductsDerivedUsageTypeRead {
    async fn declaration(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        meter: &MeterId,
    ) -> Result<Option<DerivedDeclarationVersion>, CanonicalError> {
        let scope = self.scope(ctx, tenant, meter).await?.tenant_only();
        let conn = self.state.db.conn().map_err(|e| {
            failed(
                tenant,
                meter,
                &RepoError::Db(format!("derived declaration connection: {e}")),
            )
        })?;
        let Some((version, declaration)) =
            derived_usage_types::parsed_version(&conn, &scope, tenant, meter)
                .await
                .map_err(|e| failed(tenant, meter, &e))?
        else {
            return Ok(None);
        };
        let digest = decode_digest(&version.digest).ok_or_else(|| {
            failed(
                tenant,
                meter,
                &RepoError::CorruptRow(format!(
                    "derived usage type {} version {} digest is not 64 lowercase hex digits",
                    version.type_id, version.version
                )),
            )
        })?;
        Ok(Some(DerivedDeclarationVersion {
            meter: meter.clone(),
            declaration,
            digest,
        }))
    }
}

#[cfg(test)]
#[path = "derived_read_tests.rs"]
mod derived_read_tests;
