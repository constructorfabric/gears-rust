//! Handlers of the tenant access restriction surface.

use std::sync::Arc;
use toolkit_db::legacy::DbExt;

use axum::extract::{Path, Query};
use axum::http::{HeaderMap, header};
use axum::{Extension, Json};
use settings_service_sdk::SettingKey;
use toolkit::api::canonical_prelude::*;
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use crate::api::authz::{Permission, PermissionEnforcer};
use crate::api::rest::access_dto::{
    AccessReadDto, RestrictionDto, SetRestrictionRequest, render_listing, render_readout,
};
use crate::api::rest::if_match;
use crate::api::rest::setting_dto::Reader;
use crate::api::rest::setting_handlers::{TenantParam, may_read_pii};
use crate::domain::access::{AccessActor, AccessReadout, TenantAccess};
use crate::domain::category::domain_visibility;
use crate::domain::error::DomainError;
use crate::domain::ports::SecurityMetrics;
use crate::field;
use crate::infra::storage::access_repo::AccessRepo;
use crate::infra::storage::audit_store::AuditStore;
use crate::infra::storage::declaration_repo::DeclarationRepo;

/// The service over the concrete repositories and the audit store.
pub type ConcreteAccessService =
    crate::domain::access::AccessService<DeclarationRepo, AccessRepo, AuditStore>;

fn parse_key(raw: &str) -> Result<SettingKey, DomainError> {
    SettingKey::parse(raw).map_err(|e| DomainError::Validation {
        field: "key".to_owned(),
        code: field::VALIDATION,
        message: e.to_string(),
    })
}

/// `tenant` is the tenant being restricted or asked about, never the caller;
/// on this surface it is required.
fn parse_target(raw: Option<&str>) -> Result<Uuid, DomainError> {
    raw.filter(|s| !s.is_empty())
        .ok_or_else(|| DomainError::Validation {
            field: "tenant".to_owned(),
            code: field::TENANT_PARAM,
            message: "`tenant` names the tenant the restriction is about and is required"
                .to_owned(),
        })
        .and_then(|raw| {
            Uuid::parse_str(raw).map_err(|_| DomainError::Validation {
                field: "tenant".to_owned(),
                code: field::TENANT_PARAM,
                message: format!("`{raw}` is not a tenant id"),
            })
        })
}

/// The caller, with the administrative domains its authorization lets it see.
fn actor(ctx: &SecurityContext, headers: &HeaderMap, scope: &AccessScope) -> AccessActor {
    AccessActor {
        ctx: ctx.clone(),
        request_id: super::audit_request_id(headers),
        visibility: domain_visibility(scope),
    }
}

fn conn_error(err: &toolkit_db::DbError) -> DomainError {
    DomainError::Internal {
        diagnostic: err.to_string(),
    }
}

/// The readout with its tag in `ETag`. The stored row names who recorded it,
/// an administrator's identity, shown unmasked only when `pii` is true (the
/// caller holds that entitlement and there is such a row).
fn with_etag(
    readout: &AccessReadout,
    ctx: &SecurityContext,
    pii: bool,
) -> ([(header::HeaderName, String); 1], Json<AccessReadDto>) {
    // The reader is the caller's own tenant: the root for a platform
    // administrator.
    let reader = Reader::new(ctx.subject_tenant_id(), readout.root);
    let dto = render_readout(readout, pii, reader);
    ([(header::ETAG, super::etag_header(&dto.etag))], Json(dto))
}

/// `GET /settings-service/v1/settings/{key}/permissions?tenant={tenant_id}`
///
/// # Errors
/// 400 for a malformed key or a missing `tenant`; 403 when the caller may not
/// read or the target is outside its subtree or standalone; 404 when the
/// declaration is absent or hidden from the caller.
#[allow(
    clippy::too_many_arguments,
    reason = "one extractor per extension the handler reads"
)]
pub async fn read_access(
    Extension(ctx): Extension<SecurityContext>,
    Extension(service): Extension<Arc<ConcreteAccessService>>,
    Extension(db): Extension<Arc<toolkit_db::legacy::DBProvider<toolkit_db::DbError>>>,
    Extension(enforcer): Extension<Arc<PermissionEnforcer>>,
    Extension(security): Extension<Arc<dyn SecurityMetrics>>,
    Path(key): Path<String>,
    Query(params): Query<TenantParam>,
    headers: HeaderMap,
) -> ApiResult<impl IntoResponse> {
    // @cpt-begin:cpt-cf-settings-service-flow-tenant-access-read:p1:inst-ta-read-1
    let key = parse_key(&key)?;
    let target = parse_target(params.tenant.as_deref())?;
    // @cpt-end:cpt-cf-settings-service-flow-tenant-access-read:p1:inst-ta-read-1
    // @cpt-begin:cpt-cf-settings-service-flow-tenant-access-read:p1:inst-ta-read-2
    let scope = enforcer
        .access_scope(security.as_ref(), &ctx, Permission::ValueRead, None)
        .await?;
    // @cpt-end:cpt-cf-settings-service-flow-tenant-access-read:p1:inst-ta-read-2
    let conn = db.conn().map_err(|e| conn_error(&e))?;
    let readout = service
        .read(&conn, &actor(&ctx, &headers, &scope), &key, target)
        .await?;
    // The entitlement is asked only when there is a stored row to unmask.
    let pii = readout.stored.is_some() && may_read_pii(&enforcer, &ctx).await?;
    Ok(with_etag(&readout, &ctx, pii))
}

// Axum extractors, one per dependency; bundling them would hide what the
// handler needs.
#[allow(clippy::too_many_arguments)]
/// `PUT /settings-service/v1/settings/{key}/permissions?tenant={tenant_id}`
///
/// # Errors
/// 400 for a malformed key, a missing `tenant` or an `access` other than
/// `read_only` or `hidden`; 403 when the caller lacks `delegate` or the target
/// is not a reachable strict descendant; 404 when the declaration is absent or
/// hidden; 410 when it is retired; 428 without `If-Match`, 412 when it is
/// stale.
pub async fn set_access(
    Extension(ctx): Extension<SecurityContext>,
    Extension(service): Extension<Arc<ConcreteAccessService>>,
    Extension(db): Extension<Arc<toolkit_db::legacy::DBProvider<toolkit_db::DbError>>>,
    Extension(enforcer): Extension<Arc<PermissionEnforcer>>,
    Extension(security): Extension<Arc<dyn SecurityMetrics>>,
    Path(key): Path<String>,
    Query(params): Query<TenantParam>,
    headers: HeaderMap,
    Json(body): Json<SetRestrictionRequest>,
) -> ApiResult<impl IntoResponse> {
    // @cpt-begin:cpt-cf-settings-service-flow-tenant-access-set:p1:inst-ta-set-1
    let key = parse_key(&key)?;
    let target = parse_target(params.tenant.as_deref())?;
    let access = TenantAccess::parse(&body.access).ok_or_else(|| DomainError::Validation {
        field: "access".to_owned(),
        code: field::VALIDATION,
        message: format!("`{}` is not `read_only` or `hidden`", body.access),
    })?;
    // @cpt-end:cpt-cf-settings-service-flow-tenant-access-set:p1:inst-ta-set-1
    // @cpt-begin:cpt-cf-settings-service-flow-tenant-access-set:p1:inst-ta-set-2
    // @cpt-begin:cpt-cf-settings-service-flow-tenant-access-set:p1:inst-ta-set-3
    let scope = enforcer
        .access_scope(security.as_ref(), &ctx, Permission::ValueDelegate, None)
        .await?;
    // @cpt-end:cpt-cf-settings-service-flow-tenant-access-set:p1:inst-ta-set-3
    // @cpt-end:cpt-cf-settings-service-flow-tenant-access-set:p1:inst-ta-set-2
    let actor = actor(&ctx, &headers, &scope);
    // The target check and the hierarchy lookups ask the tenant resolver,
    // which opens its own connection and so cannot run inside the
    // transaction below.
    // @cpt-begin:cpt-cf-settings-service-flow-tenant-access-set:p1:inst-ta-set-4
    let chains = service.authorized_hierarchy_chains(&actor, target).await?;
    // @cpt-end:cpt-cf-settings-service-flow-tenant-access-set:p1:inst-ta-set-4
    // Asked before the write: a failure to decide must not follow a committed
    // change. A known refusal masks; any other failure stops here.
    let may_unmask = may_read_pii(&enforcer, &ctx).await?;
    let if_match = if_match(&headers).map(str::to_owned);
    // The checks that refuse without contending come first; the key's lock is
    // then taken around the transaction that stores the restriction.
    {
        let conn = db.conn().map_err(|e| conn_error(&e))?;
        service
            .precheck_set(&conn, &actor, &chains, &key, target, access)
            .await?;
    }
    let readout = service
        .locked(&key, || {
            let service = Arc::clone(&service);
            let actor = actor.clone();
            let key = key.clone();
            let db = Arc::clone(&db);
            async move {
                db.db()
                    .transaction_ref_mapped::<_, AccessReadout, DomainError>(move |tx| {
                        Box::pin(async move {
                            service
                                .set(
                                    tx,
                                    &actor,
                                    &chains,
                                    &key,
                                    target,
                                    access,
                                    if_match.as_deref(),
                                )
                                .await
                        })
                    })
                    .await
            }
        })
        .await?;
    service.evict(&key, target).await?;
    // @cpt-begin:cpt-cf-settings-service-flow-tenant-access-set:p1:inst-ta-set-13
    let pii = readout.stored.is_some() && may_unmask;
    Ok(with_etag(&readout, &ctx, pii))
    // @cpt-end:cpt-cf-settings-service-flow-tenant-access-set:p1:inst-ta-set-13
}

/// `DELETE /settings-service/v1/settings/{key}/permissions?tenant={tenant_id}`
///
/// # Errors
/// As [`set_access`], without the access validation.
#[allow(
    clippy::too_many_arguments,
    reason = "one extractor per extension the handler reads"
)]
pub async fn clear_access(
    Extension(ctx): Extension<SecurityContext>,
    Extension(service): Extension<Arc<ConcreteAccessService>>,
    Extension(db): Extension<Arc<toolkit_db::legacy::DBProvider<toolkit_db::DbError>>>,
    Extension(enforcer): Extension<Arc<PermissionEnforcer>>,
    Extension(security): Extension<Arc<dyn SecurityMetrics>>,
    Path(key): Path<String>,
    Query(params): Query<TenantParam>,
    headers: HeaderMap,
) -> ApiResult<impl IntoResponse> {
    // @cpt-begin:cpt-cf-settings-service-flow-tenant-access-clear:p1:inst-ta-clear-1
    let key = parse_key(&key)?;
    let target = parse_target(params.tenant.as_deref())?;
    // @cpt-end:cpt-cf-settings-service-flow-tenant-access-clear:p1:inst-ta-clear-1
    // @cpt-begin:cpt-cf-settings-service-flow-tenant-access-clear:p1:inst-ta-clear-2
    let scope = enforcer
        .access_scope(security.as_ref(), &ctx, Permission::ValueDelegate, None)
        .await?;
    // @cpt-end:cpt-cf-settings-service-flow-tenant-access-clear:p1:inst-ta-clear-2
    let actor = actor(&ctx, &headers, &scope);
    // Outside the transaction for the same reason as in `set_access`.
    // @cpt-begin:cpt-cf-settings-service-flow-tenant-access-clear:p1:inst-ta-clear-3
    let chains = service.authorized_hierarchy_chains(&actor, target).await?;
    // @cpt-end:cpt-cf-settings-service-flow-tenant-access-clear:p1:inst-ta-clear-3
    let if_match = if_match(&headers).map(str::to_owned);
    {
        let conn = db.conn().map_err(|e| conn_error(&e))?;
        service
            .precheck_clear(&conn, &actor, &chains, &key, target)
            .await?;
    }
    let readout = service
        .locked(&key, || {
            let service = Arc::clone(&service);
            let actor = actor.clone();
            let key = key.clone();
            let db = Arc::clone(&db);
            async move {
                db.db()
                    .transaction_ref_mapped::<_, AccessReadout, DomainError>(move |tx| {
                        Box::pin(async move {
                            service
                                .clear(tx, &actor, &chains, &key, target, if_match.as_deref())
                                .await
                        })
                    })
                    .await
            }
        })
        .await?;
    service.evict(&key, target).await?;
    // @cpt-begin:cpt-cf-settings-service-flow-tenant-access-clear:p1:inst-ta-clear-9
    // Clearing removes the stored row, so there is no setter identity to unmask.
    Ok(with_etag(&readout, &ctx, false))
    // @cpt-end:cpt-cf-settings-service-flow-tenant-access-clear:p1:inst-ta-clear-9
}

/// `GET /settings-service/v1/settings/{key}/permissions/all`
///
/// # Errors
/// 400 for a malformed key; 403 when the caller may not read; 404 when the
/// declaration is absent or hidden from the caller.
pub async fn list_access(
    Extension(ctx): Extension<SecurityContext>,
    Extension(service): Extension<Arc<ConcreteAccessService>>,
    Extension(db): Extension<Arc<toolkit_db::legacy::DBProvider<toolkit_db::DbError>>>,
    Extension(enforcer): Extension<Arc<PermissionEnforcer>>,
    Extension(security): Extension<Arc<dyn SecurityMetrics>>,
    Path(key): Path<String>,
    headers: HeaderMap,
) -> ApiResult<impl IntoResponse> {
    // @cpt-begin:cpt-cf-settings-service-flow-tenant-access-list:p1:inst-ta-list-1
    let key = parse_key(&key)?;
    // @cpt-end:cpt-cf-settings-service-flow-tenant-access-list:p1:inst-ta-list-1
    // @cpt-begin:cpt-cf-settings-service-flow-tenant-access-list:p1:inst-ta-list-2
    let scope = enforcer
        .access_scope(security.as_ref(), &ctx, Permission::ValueRead, None)
        .await?;
    // @cpt-end:cpt-cf-settings-service-flow-tenant-access-list:p1:inst-ta-list-2
    let conn = db.conn().map_err(|e| conn_error(&e))?;
    let listing = service
        .list(&conn, &actor(&ctx, &headers, &scope), &key)
        .await?;
    // @cpt-begin:cpt-cf-settings-service-flow-tenant-access-list:p1:inst-ta-list-5
    // Every row names who recorded it; asked once for the page.
    let pii = !listing.rows.is_empty() && may_read_pii(&enforcer, &ctx).await?;
    let items: Vec<RestrictionDto> = render_listing(&listing, pii);
    // The whole list in one page, by design: at most one row per descendant
    // tenant, the subtree walked under the shared budget and refused past it,
    // so there is nothing to continue from. The page envelope is the
    // published contract; its cursor is never set here and its total is the
    // list's length.
    Ok(Json(crate::api::rest::page_dto::PageDto::whole(items)))
    // @cpt-end:cpt-cf-settings-service-flow-tenant-access-list:p1:inst-ta-list-5
}

#[cfg(test)]
#[path = "access_handlers_tests.rs"]
mod access_handlers_tests;
