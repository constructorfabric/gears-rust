//! P-D-287: the `ClientHub`'s typed read of a stored derived usage declaration,
//! `DerivedUsageTypeReadV1`, over the same store and PDP the REST doors use.
//!
//! - **The order** (P-D-202): the caller and the tenant it names, the PDP, the store.
//! - **The gate.** A caller of the named tenant asks `sku:read` there, as every read of a derived
//!   usage type does (O-3, P-D-231). A platform service subject ([`authz::is_service_subject`]) of
//!   another tenant is judged once, on `sku × service_read` with the named tenant as the decision's
//!   context tenant and as its single target ([`authz::access_scope_in`]), the permission of
//!   Products' other service reads (P-D-283); the scope must hold the tenant, else 403. Any other
//!   caller of another tenant is refused before the PDP is asked, and so is a nil subject, subject
//!   tenant or named tenant. The subject type only selects the question: nothing is trusted
//!   in-process.
//! - **The tenant pin.** The named tenant is the store's key, beside `tenant_only()` of the decided
//!   scope: a SKU `resource_id` does not filter a derived row (P-D-231).
//! - **The answer.** The stored version the meter names, its exact code and version, with the
//!   STORED digest (decision 3), or `None` when the tenant holds no such code or version. A store
//!   failure is 503; a stored row that does not read is a data-loss 500, as the meter-semantics
//!   provider answers them.
use crate::api::rest::{ApiState, authz_error_to_canonical, derived_usage_types};
use crate::authz;
use crate::infra::meter_semantics::{decode_digest, store_failure};
use crate::infra::storage::RepoError;
use async_trait::async_trait;
use authz_resolver_sdk::PolicyEnforcer;
use bss_products_sdk::derived::{DerivedUsageDeclaration, MeterId};
use bss_products_sdk::derived_read::{DerivedDeclarationVersion, DerivedUsageTypeReadV1};
use std::sync::Arc;
use toolkit_canonical_errors::{CanonicalError, resource_error};
use toolkit_db::secure::AccessScope;
use toolkit_security::SecurityContext;
use uuid::Uuid;

#[resource_error(gts_id!("cf.bss.products.derived_usage_type.v1~"))]
struct DerivedUsageTypeResource;

/// The `ClientHub`'s `dyn DerivedUsageTypeReadV1`.
pub struct ProductsDerivedUsageTypeRead {
    state: Arc<ApiState>,
    enforcer: Arc<PolicyEnforcer>,
}

impl ProductsDerivedUsageTypeRead {
    /// The read over the gear's runtime: the same database and PDP the REST doors use.
    #[must_use]
    pub fn new(state: Arc<ApiState>, enforcer: Arc<PolicyEnforcer>) -> Self {
        Self { state, enforcer }
    }

    /// The decided scope of a read in `tenant` (module doc: the gate).
    async fn scope(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
    ) -> Result<AccessScope, CanonicalError> {
        if tenant.is_nil() || ctx.subject_id().is_nil() || ctx.subject_tenant_id().is_nil() {
            return Err(refused(
                "a declaration is read for an identified caller of a tenant",
            ));
        }
        if tenant == ctx.subject_tenant_id() {
            return derived_usage_types::read_scope(&self.enforcer, ctx).await;
        }
        if !authz::is_service_subject(ctx) {
            return Err(refused(
                "a declaration of another tenant is read only by a platform service subject",
            ));
        }
        authz::access_scope_in(
            &self.enforcer,
            ctx,
            &authz::resource_types::SKU,
            authz::actions::SERVICE_READ,
            tenant,
        )
        .await
        .map_err(|e| authz_error_to_canonical(e, refused))
    }
}

/// The 403 of a refused declaration read, with its reason.
fn refused(reason: impl Into<String>) -> CanonicalError {
    DerivedUsageTypeResource::permission_denied()
        .with_reason(reason.into())
        .create()
}

#[async_trait]
impl DerivedUsageTypeReadV1 for ProductsDerivedUsageTypeRead {
    async fn declaration(
        &self,
        ctx: &SecurityContext,
        tenant: Uuid,
        meter: &MeterId,
    ) -> Result<Option<DerivedDeclarationVersion>, CanonicalError> {
        let scope = self.scope(ctx, tenant).await?.tenant_only();
        let conn = self.state.db.conn().map_err(|e| {
            store_failure(&RepoError::Db(format!(
                "derived declaration connection: {e}"
            )))
        })?;
        let Some((version, stored)) =
            derived_usage_types::stored_version(&conn, &scope, tenant, meter)
                .await
                .map_err(|e| store_failure(&e))?
        else {
            return Ok(None);
        };
        let corrupt = |what: String| {
            store_failure(&RepoError::CorruptRow(format!(
                "derived usage type {} version {} {what}",
                version.type_id, version.version
            )))
        };
        let declaration = DerivedUsageDeclaration::try_from(&stored)
            .map_err(|e| corrupt(format!("declaration: {e}")))?;
        let digest = decode_digest(&version.digest)
            .ok_or_else(|| corrupt("digest is not 64 lowercase hex digits".to_owned()))?;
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
