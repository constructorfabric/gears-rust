//! REST handlers for tenant-owned user groups. Authorization, the tenant
//! check and every rule live in [`UserGroupService`] and in
//! [`UserGroupDeletionService`], which the SDK client uses too. The handlers
//! translate the headers and the body.
//!
//! The version of a group travels in headers: `ETag: "3"` on an answer and
//! `If-Match: "3"` on a change or a deletion. A create, a rename and a deletion
//! also take an `Idempotency-Key`. The answer to a repeated request is made from
//! what the first one was told, in the same way, and has `Idempotency-Replayed:
//! true` in addition.
//!
//! An address in `Location` has the prefix of the gateway, see [`address_of`].

use std::sync::Arc;

use axum::Extension;
use axum::extract::{OriginalUri, Path};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::Response;
use tracing::field::Empty;
use uuid::Uuid;

use account_management_sdk::{UserGroup, UserGroupWriteOptions, field, precondition};
use toolkit::api::canonical_prelude::*;
use toolkit_canonical_errors::{Http, InvalidArgument};
use toolkit_odata::Page;
use toolkit_security::SecurityContext;

use crate::api::rest::address::address_of;
use crate::api::rest::dto::{
    UserGroupCreateRequestDto, UserGroupDeletionDto, UserGroupDto, UserGroupUpdateRequestDto,
};
use crate::domain::error::DomainError;
use crate::domain::user_group::audit::{GroupAuditEvent, Operation};
use crate::domain::user_group::deletion::model::DeletionResult;
use crate::domain::user_group::deletion::service::UserGroupDeletionService;
use crate::domain::user_group::replay::Written;
use crate::domain::user_group::service::UserGroupService;
use crate::infra::sdk_error_mapping::UserGroupResource;

const IDEMPOTENCY_KEY: HeaderName = HeaderName::from_static("idempotency-key");
const IDEMPOTENCY_REPLAYED: HeaderName = HeaderName::from_static("idempotency-replayed");

/// The route of one group. The `Location` of a new group leads there.
pub(crate) const ENTRY_PATH: &str =
    "/account-management/v1/tenants/{tenant_id}/user-groups/{group_id}";
/// The route of one deletion. The `Location` of a deletion that is not over leads there.
pub(crate) const DELETION_PATH: &str =
    "/account-management/v1/tenants/{tenant_id}/user-group-deletions/{operation_id}";

/// The seconds after which a client should read the outcome of a deletion that is not
/// over.
const RETRY_AFTER_SECS: u32 = 30;

/// `POST /account-management/v1/tenants/{tenant_id}/user-groups`
///
/// # Errors
///
/// Canonical `Problem`: `invalid_argument` (400 -- bad name, body or
/// `Idempotency-Key`, inactive tenant), `permission_denied` (403),
/// `not_found` (404 -- the tenant), `aborted` (409 -- `GROUP_NAME_TAKEN`,
/// `IDEMPOTENCY_KEY_REUSED`, or contention), `service_unavailable` (503).
#[tracing::instrument(
    skip(svc, ctx, uri, headers, body),
    fields(tenant_id = %tenant_id, request_id = Empty)
)]
pub async fn create_user_group(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<UserGroupService>>,
    OriginalUri(uri): OriginalUri,
    Path(tenant_id): Path<Uuid>,
    headers: HeaderMap,
    body: Result<extract::Json<UserGroupCreateRequestDto>, CanonicalError>,
) -> ApiResult<Response> {
    let input = read_body(body).inspect_err(|_| {
        GroupAuditEvent::new(&ctx, Operation::CreateGroup, tenant_id, None)
            .denied(field::VALIDATION)
            .log();
    })?;
    let created = svc
        .create(&ctx, tenant_id, input.into(), write_options(&headers))
        .await?;
    Ok(answer(created, |group| {
        let ids = [("tenant_id", tenant_id), ("group_id", group.id)];
        let location = [(header::LOCATION, address_of(&uri, ENTRY_PATH, &ids))];
        let etag = etag(&group);
        let body = Json(UserGroupDto::from(group));
        (StatusCode::CREATED, location, etag, body).into_response()
    }))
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
    let event = || GroupAuditEvent::new(&ctx, Operation::RenameGroup, tenant_id, Some(group_id));
    let expected_version = expected_version(&headers).inspect_err(|_| {
        let reason = precondition::PRECONDITION_REQUIRED_TYPE;
        event().denied(reason).log();
    })?;
    let input = read_body(body).inspect_err(|_| event().denied(field::VALIDATION).log())?;
    let options = write_options(&headers);
    let changed = svc
        .update(
            &ctx,
            tenant_id,
            group_id,
            expected_version,
            input.into(),
            options,
        )
        .await?;
    Ok(answer(changed, |group| {
        (etag(&group), Json(UserGroupDto::from(group))).into_response()
    }))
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
    skip(svc, ctx, uri, headers),
    fields(tenant_id = %tenant_id, group_id = %group_id, request_id = Empty)
)]
pub async fn delete_user_group(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<UserGroupDeletionService>>,
    OriginalUri(uri): OriginalUri,
    Path((tenant_id, group_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let expected_version = expected_version(&headers).inspect_err(|_| {
        GroupAuditEvent::new(&ctx, Operation::DeleteGroup, tenant_id, Some(group_id))
            .denied(precondition::PRECONDITION_REQUIRED_TYPE)
            .log();
    })?;
    let options = write_options(&headers);
    let result = svc
        .delete(&ctx, tenant_id, group_id, expected_version, options)
        .await?;
    Ok(answer(result, |result| match result {
        DeletionResult::Deleted { .. } => no_content().into_response(),
        DeletionResult::Unfinished { operation_id } => {
            let ids = [("tenant_id", tenant_id), ("operation_id", operation_id)];
            let headers = [
                (header::LOCATION, address_of(&uri, DELETION_PATH, &ids)),
                (header::RETRY_AFTER, RETRY_AFTER_SECS.to_string()),
            ];
            let body = Json(UserGroupDeletionDto::pending(operation_id, group_id));
            (StatusCode::ACCEPTED, headers, body).into_response()
        }
    }))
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

/// The response to a first or a repeated request. Both come from `build`, and only
/// the header tells them apart.
pub(super) fn answer<T>(written: Written<T>, build: impl FnOnce(T) -> Response) -> Response {
    let is_replayed = matches!(written, Written::Replayed(_));
    let mut response = build(written.into_inner());
    if is_replayed {
        let headers = response.headers_mut();
        headers.insert(IDEMPOTENCY_REPLAYED, HeaderValue::from_static("true"));
    }
    response
}

/// The strong tag of the version.
fn etag(group: &UserGroup) -> [(header::HeaderName, String); 1] {
    [(header::ETAG, format!("\"{}\"", group.version))]
}

/// The version in `If-Match`. Only one strong tag as [`etag`] writes it can
/// name a version. A missing header, `*`, a weak tag, several tags and any
/// other value are refused in the same way.
fn expected_version(headers: &HeaderMap) -> ApiResult<i64> {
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

/// The SDK takes the version as an argument, so only a request over REST can lack it.
/// RFC 6585 answers it with 428.
fn if_match_required() -> CanonicalError {
    UserGroupResource::failed_precondition()
        .with_precondition_violation(
            precondition::REQUEST_SUBJECT,
            "send the ETag of the user group as one strong tag in If-Match",
            precondition::PRECONDITION_REQUIRED_TYPE,
        )
        .with_override(Http::status_code(428))
        .create()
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
