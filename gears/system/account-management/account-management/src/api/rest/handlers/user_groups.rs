//! REST handlers for tenant-owned user groups. Authorization, the tenant
//! check and every rule live in [`UserGroupService`] and in
//! [`UserGroupDeletionService`], which the SDK client uses too. The handlers
//! translate the headers and the body.
//!
//! The version of a group travels in headers: `ETag: "3"` on an answer and
//! `If-Match: "3"` on a change or a deletion. A create, a rename and a deletion
//! also take an `Idempotency-Key`. The answer to a repeated request is the
//! stored one with `Idempotency-Replayed: true`.

use std::sync::Arc;

use axum::Extension;
use axum::extract::Path;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::Response;
use tracing::field::Empty;
use uuid::Uuid;

use account_management_sdk::{UserGroup, UserGroupWriteOptions, field};
use toolkit::api::canonical_prelude::*;
use toolkit_canonical_errors::InvalidArgument;
use toolkit_odata::Page;
use toolkit_security::SecurityContext;

use crate::api::rest::dto::{
    UserGroupCreateRequestDto, UserGroupDeletionDto, UserGroupDto, UserGroupUpdateRequestDto,
};
use crate::domain::error::DomainError;
use crate::domain::user_group::audit::{self, GroupAuditEvent};
use crate::domain::user_group::deletion::model::{
    DeletionOutcome, GroupDeletion, RETRY_AFTER_SECS,
};
use crate::domain::user_group::deletion::service::UserGroupDeletionService;
use crate::domain::user_group::replay::{
    StoredAnswer, Written, deletion_path, group_etag, group_path,
};
use crate::domain::user_group::service::UserGroupService;

const IDEMPOTENCY_KEY: HeaderName = HeaderName::from_static("idempotency-key");
const IDEMPOTENCY_REPLAYED: HeaderName = HeaderName::from_static("idempotency-replayed");

/// `POST /account-management/v1/tenants/{tenant_id}/user-groups`
///
/// # Errors
///
/// Canonical `Problem`: `invalid_argument` (400 -- bad name, body or
/// `Idempotency-Key`, inactive tenant), `permission_denied` (403),
/// `not_found` (404 -- the tenant), `aborted` (409 -- `GROUP_NAME_TAKEN`,
/// `IDEMPOTENCY_KEY_REUSED`, or contention), `service_unavailable` (503).
#[tracing::instrument(
    skip(svc, ctx, headers, body),
    fields(tenant_id = %tenant_id, request_id = Empty)
)]
pub async fn create_user_group(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<UserGroupService>>,
    Path(tenant_id): Path<Uuid>,
    headers: HeaderMap,
    body: Result<extract::Json<UserGroupCreateRequestDto>, CanonicalError>,
) -> ApiResult<Response> {
    let input = read_body(body).inspect_err(|_| {
        GroupAuditEvent::new(&ctx, audit::CREATE, tenant_id, None)
            .denied(field::VALIDATION)
            .log();
    })?;
    match svc
        .create(&ctx, tenant_id, input.into(), write_options(&headers))
        .await?
    {
        Written::Fresh(group) => {
            let location = [(header::LOCATION, group_path(group.tenant_id, group.id))];
            let etag = etag(&group);
            let body = Json(UserGroupDto::from(group));
            Ok((StatusCode::CREATED, location, etag, body).into_response())
        }
        Written::Replayed(answer) => replayed(answer),
    }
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
/// outside 1 to 100, bad `$filter` or `$orderby`, `$select`, a cursor of another list),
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
/// 412 -- a stale one), `invalid_argument` (400 -- bad name, body or
/// `Idempotency-Key`, nothing to change, inactive tenant),
/// `permission_denied` (403), `not_found` (404), `aborted` (409 --
/// `GROUP_NAME_TAKEN`, `GROUP_DELETING`, `IDEMPOTENCY_KEY_REUSED`, or
/// contention), `service_unavailable` (503).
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
) -> ApiResult<Response> {
    let event = || GroupAuditEvent::new(&ctx, audit::UPDATE, tenant_id, Some(group_id));
    let expected_version =
        expected_version(&headers).inspect_err(|err| event().refused(err).log())?;
    let input = read_body(body).inspect_err(|_| event().denied(field::VALIDATION).log())?;
    let options = write_options(&headers);
    match svc
        .update(
            &ctx,
            tenant_id,
            group_id,
            expected_version,
            input.into(),
            options,
        )
        .await?
    {
        Written::Fresh(group) => {
            Ok((etag(&group), Json(UserGroupDto::from(group))).into_response())
        }
        Written::Replayed(answer) => replayed(answer),
    }
}

/// `DELETE /account-management/v1/tenants/{tenant_id}/user-groups/{group_id}`
///
/// 204 when the group is gone. 202 with the address of the deletion while it is
/// not known whether the group can go.
///
/// # Errors
///
/// Canonical `Problem`: `failed_precondition` (428 -- no usable `If-Match`,
/// 412 -- a stale one), `invalid_argument` (400 -- bad `Idempotency-Key`,
/// inactive tenant), `permission_denied` (403), `not_found` (404), `aborted`
/// (409 -- `USER_GROUP_HAS_ASSIGNMENTS`, `IDEMPOTENCY_KEY_REUSED`, or
/// contention), `service_unavailable` (503).
#[tracing::instrument(
    skip(svc, ctx, headers),
    fields(tenant_id = %tenant_id, group_id = %group_id, request_id = Empty)
)]
pub async fn delete_user_group(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<UserGroupDeletionService>>,
    Path((tenant_id, group_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let expected_version = expected_version(&headers).inspect_err(|err| {
        GroupAuditEvent::new(&ctx, audit::DELETE, tenant_id, Some(group_id))
            .refused(err)
            .log();
    })?;
    let options = write_options(&headers);
    match svc
        .delete(&ctx, tenant_id, group_id, expected_version, options)
        .await?
    {
        Written::Fresh(GroupDeletion {
            outcome: Some(DeletionOutcome::Deleted),
            ..
        }) => Ok(no_content().into_response()),
        Written::Fresh(deletion) => {
            let headers = [
                (
                    header::LOCATION,
                    deletion_path(tenant_id, deletion.operation_id),
                ),
                (header::RETRY_AFTER, RETRY_AFTER_SECS.to_string()),
            ];
            let body = Json(UserGroupDeletionDto::from(deletion));
            Ok((StatusCode::ACCEPTED, headers, body).into_response())
        }
        Written::Replayed(answer) => replayed(answer),
    }
}

/// `GET /account-management/v1/tenants/{tenant_id}/user-group-deletions/{operation_id}`
///
/// # Errors
///
/// Canonical `Problem`: `invalid_argument` (400 -- inactive tenant),
/// `permission_denied` (403), `not_found` (404 -- the tenant, or a deletion that
/// is absent, hidden from the caller or was over more than 24 hours ago),
/// `service_unavailable` (503).
#[tracing::instrument(
    skip(svc, ctx),
    fields(tenant_id = %tenant_id, operation_id = %operation_id, request_id = Empty)
)]
pub async fn get_user_group_deletion(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<UserGroupDeletionService>>,
    Path((tenant_id, operation_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<UserGroupDeletionDto>> {
    let deletion = svc.get(&ctx, tenant_id, operation_id).await?;
    Ok(Json(deletion.into()))
}

/// The options in the headers.
///
/// Several `Idempotency-Key` lines are joined as HTTP defines it, and a byte
/// that is not text becomes U+FFFD. Both results have a character that no key
/// may have, so the service refuses them like any other bad key.
pub(super) fn write_options(headers: &HeaderMap) -> UserGroupWriteOptions {
    let lines: Vec<_> = headers
        .get_all(IDEMPOTENCY_KEY)
        .iter()
        .map(|line| String::from_utf8_lossy(line.as_bytes()))
        .collect();
    let options = UserGroupWriteOptions::default();
    if lines.is_empty() {
        return options;
    }
    options.with_idempotency_key(lines.join(", "))
}

/// The answer that the first of the repeated requests got.
pub(super) fn replayed(answer: StoredAnswer) -> ApiResult<Response> {
    let mut response = answer
        .body
        .map_or_else(|| ().into_response(), |body| Json(body).into_response());
    *response.status_mut() = StatusCode::from_u16(answer.status).map_err(bad_answer)?;
    let headers = response.headers_mut();
    for (name, value) in [
        (header::ETAG, answer.etag),
        (header::LOCATION, answer.location),
        (
            header::RETRY_AFTER,
            answer.retry_after.map(|seconds| seconds.to_string()),
        ),
    ] {
        if let Some(value) = value {
            headers.insert(name, HeaderValue::try_from(value).map_err(bad_answer)?);
        }
    }
    headers.insert(IDEMPOTENCY_REPLAYED, HeaderValue::from_static("true"));
    Ok(response)
}

fn bad_answer(err: impl std::fmt::Display) -> DomainError {
    DomainError::internal(format!("a stored answer cannot be sent: {err}"))
}

/// The strong tag of the version.
fn etag(group: &UserGroup) -> [(header::HeaderName, String); 1] {
    [(header::ETAG, group_etag(group.version))]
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
