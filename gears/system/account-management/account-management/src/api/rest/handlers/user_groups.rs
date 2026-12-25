//! REST handlers for tenant-owned user groups. Authorization, the tenant
//! check and every rule live in [`UserGroupService`], which the SDK client
//! uses too. The handlers translate the headers and the body.
//!
//! The version of a group travels in headers: `ETag: "3"` on an answer and
//! `If-Match: "3"` on a change.

use std::sync::Arc;

use axum::Extension;
use axum::extract::Path;
use axum::http::{HeaderMap, Uri, header};
use tracing::field::Empty;
use uuid::Uuid;

use account_management_sdk::UserGroup;
use toolkit::api::canonical_prelude::*;
use toolkit_canonical_errors::InvalidArgument;
use toolkit_odata::Page;
use toolkit_security::SecurityContext;

use crate::api::rest::dto::{UserGroupCreateRequestDto, UserGroupDto, UserGroupUpdateRequestDto};
use crate::domain::error::DomainError;
use crate::domain::user_group::service::UserGroupService;

/// `POST /account-management/v1/tenants/{tenant_id}/user-groups`
///
/// # Errors
///
/// Canonical `Problem`: `invalid_argument` (400 -- bad name or body, inactive
/// tenant), `permission_denied` (403), `not_found` (404 -- the tenant),
/// `aborted` (409 -- `GROUP_NAME_TAKEN`, or contention),
/// `service_unavailable` (503).
#[tracing::instrument(
    skip(svc, ctx, uri, body),
    fields(tenant_id = %tenant_id, request_id = Empty)
)]
pub async fn create_user_group(
    uri: Uri,
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<UserGroupService>>,
    Path(tenant_id): Path<Uuid>,
    body: Result<extract::Json<UserGroupCreateRequestDto>, CanonicalError>,
) -> ApiResult<impl IntoResponse> {
    let group = svc.create(&ctx, tenant_id, read_body(body)?.into()).await?;
    let id = group.id.to_string();
    Ok((
        etag(&group),
        created_json(UserGroupDto::from(group), &uri, &id),
    ))
}

/// `GET /account-management/v1/tenants/{tenant_id}/user-groups/{group_id}`
///
/// # Errors
///
/// Canonical `Problem`: `invalid_argument` (400 -- inactive tenant),
/// `permission_denied` (403), `not_found` (404 -- the tenant, or a group that
/// is absent or hidden from the caller), `service_unavailable` (503).
#[tracing::instrument(
    skip(svc, ctx),
    fields(tenant_id = %tenant_id, group_id = %group_id, request_id = Empty)
)]
pub async fn get_user_group(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<UserGroupService>>,
    Path((tenant_id, group_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<impl IntoResponse> {
    let group = svc.get(&ctx, tenant_id, group_id).await?;
    Ok((etag(&group), Json(UserGroupDto::from(group))))
}

/// `GET /account-management/v1/tenants/{tenant_id}/user-groups`
///
/// # Errors
///
/// Canonical `Problem`: `invalid_argument` (400 -- inactive tenant, limit
/// outside 1 to 100, bad `$filter` or `$orderby`, a cursor of another list),
/// `permission_denied` (403), `not_found` (404 -- the tenant),
/// `service_unavailable` (503).
#[tracing::instrument(
    skip(svc, ctx, query),
    fields(tenant_id = %tenant_id, request_id = Empty)
)]
pub async fn list_user_groups(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<UserGroupService>>,
    Path(tenant_id): Path<Uuid>,
    OData(query): OData,
) -> ApiResult<Json<Page<UserGroupDto>>> {
    let page = svc.list(&ctx, tenant_id, query).await?;
    Ok(Json(page.map_items(UserGroupDto::from)))
}

/// `PATCH /account-management/v1/tenants/{tenant_id}/user-groups/{group_id}`
///
/// # Errors
///
/// Canonical `Problem`: `failed_precondition` (428 -- no usable `If-Match`,
/// 412 -- a stale one), `invalid_argument` (400 -- bad name or body, nothing
/// to change, inactive tenant), `permission_denied` (403), `not_found` (404),
/// `aborted` (409 -- `GROUP_NAME_TAKEN`, `GROUP_DELETING`, or contention),
/// `service_unavailable` (503).
#[tracing::instrument(
    skip(svc, ctx, headers, body),
    fields(tenant_id = %tenant_id, group_id = %group_id, request_id = Empty)
)]
pub async fn update_user_group(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<UserGroupService>>,
    Path((tenant_id, group_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    body: Result<extract::Json<UserGroupUpdateRequestDto>, CanonicalError>,
) -> ApiResult<impl IntoResponse> {
    let expected_version = expected_version(&headers)?;
    let group = svc
        .update(
            &ctx,
            tenant_id,
            group_id,
            expected_version,
            read_body(body)?.into(),
        )
        .await?;
    Ok((etag(&group), Json(UserGroupDto::from(group))))
}

/// The strong tag of the version.
fn etag(group: &UserGroup) -> [(header::HeaderName, String); 1] {
    [(header::ETAG, format!("\"{}\"", group.version))]
}

/// The version in `If-Match`. Only one strong tag as [`etag`] writes it can
/// name a version. A missing header, `*`, a weak tag, several tags and any
/// other value are refused in the same way.
fn expected_version(headers: &HeaderMap) -> Result<i64, DomainError> {
    let mut values = headers.get_all(header::IF_MATCH).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return Err(if_match_required());
    };
    value
        .to_str()
        .ok()
        .and_then(|tag| tag.strip_prefix('"')?.strip_suffix('"'))
        .and_then(|digits| {
            let version: i64 = digits.parse().ok()?;
            // `parse` also reads `+1` and `01`, which are other tags.
            (version > 0 && version.to_string() == digits).then_some(version)
        })
        .ok_or_else(if_match_required)
}

fn if_match_required() -> DomainError {
    DomainError::UserGroupPreconditionRequired {
        detail: "send the ETag of the user group as one strong tag in If-Match".to_owned(),
    }
}

/// The parsed body. The extractor limits the length of the parser text and
/// gives an oversized body and a wrong content type their own status. It
/// answers a body with a wrong or unknown field with 422, but the contract of
/// this API says 400.
fn read_body<T>(body: Result<extract::Json<T>, CanonicalError>) -> ApiResult<T> {
    match body {
        Ok(extract::Json(body)) => Ok(body),
        Err(rejection) if rejection.status_code() == 422 => Err(DomainError::Validation {
            detail: rejection_text(&rejection),
        }
        .into()),
        Err(rejection) => Err(rejection),
    }
}

/// What the parser said about the body.
fn rejection_text(rejection: &CanonicalError) -> String {
    match rejection {
        CanonicalError::InvalidArgument {
            ctx: InvalidArgument::FieldViolations { field_violations },
            ..
        } => field_violations
            .iter()
            .map(|violation| violation.description.as_str())
            .collect::<Vec<_>>()
            .join("; "),
        other => other.detail().to_owned(),
    }
}
