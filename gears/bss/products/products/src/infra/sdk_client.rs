//! Authorized SKU head reads for in-process consumers.
use crate::{
    api::rest::{authz_error_to_canonical, repo_error_to_canonical},
    authz::{access_scope, access_scope_in, actions, is_service_subject, resource_types},
    infra::storage::repo,
};
use async_trait::async_trait;
use authz_resolver_sdk::PolicyEnforcer;
use bss_products_sdk::{ProductsClient, models::Sku};
use std::sync::Arc;
use toolkit_canonical_errors::{CanonicalError, resource_error};
use toolkit_db::Db;
use toolkit_security::SecurityContext;
use uuid::Uuid;

#[resource_error(gts_id!("cf.bss.products.sku.v1~"))]
struct SkuResource;

/// Reads any SKU lifecycle, with PDP constraints applied by the repository.
///
/// **The service read (P-D-284).** A platform service subject ([`is_service_subject`]) whose
/// tenant is not the named tenant is judged by the PDP once, on `sku × service_read` with the
/// named tenant as the decision's context tenant, `RootOnly`, the named tenant the single target
/// ([`access_scope_in`]); the scope must hold that tenant, else 403. It is the permission the
/// registry's SKU-head reads ask (P-D-283). Every other caller asks `sku:read` with no context
/// tenant, so the PDP scopes it to its own tenant (P-D-265) and a SKU of another tenant is not
/// found.
pub struct LocalProductsClient {
    db: Db,
    enforcer: Arc<PolicyEnforcer>,
}
impl LocalProductsClient {
    /// Use the same database and enforcer as the REST doors.
    pub fn new(db: Db, enforcer: Arc<PolicyEnforcer>) -> Self {
        Self { db, enforcer }
    }
}
#[async_trait]
impl ProductsClient for LocalProductsClient {
    async fn get_sku(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        sku_id: Uuid,
    ) -> Result<Sku, CanonicalError> {
        // The subject type only chooses which question the PDP is asked; it grants nothing. A
        // nil tenant, subject or subject tenant never takes the service path: it keeps the
        // caller's own `read`, which cannot reach another tenant.
        let service = tenant_id != ctx.subject_tenant_id()
            && is_service_subject(ctx)
            && !tenant_id.is_nil()
            && !ctx.subject_id().is_nil()
            && !ctx.subject_tenant_id().is_nil();
        let scope = if service {
            access_scope_in(
                &self.enforcer,
                ctx,
                &resource_types::SKU,
                actions::SERVICE_READ,
                tenant_id,
            )
            .await
        } else {
            access_scope(
                &self.enforcer,
                ctx,
                &resource_types::SKU,
                actions::READ,
                None,
            )
            .await
        }
        .map_err(|e| {
            authz_error_to_canonical(e, |reason| {
                SkuResource::permission_denied()
                    .with_reason(reason)
                    .create()
            })
        })?;
        let conn = self
            .db
            .conn()
            .map_err(|e| CanonicalError::internal(e.to_string()).create())?;
        repo::find_sku(&conn, &scope, tenant_id, sku_id)
            .await
            .map_err(|e| repo_error_to_canonical(&e))?
            .ok_or_else(|| {
                SkuResource::not_found("SKU not found")
                    .with_resource(sku_id.to_string())
                    .create()
            })
    }
}
