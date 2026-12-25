//! REST handlers for the members of user groups. Authorization, the tenant
//! check and every rule live in [`UserGroupMembershipService`], which the SDK
//! client uses too. The handlers translate the headers and the query.

use std::sync::Arc;

use axum::Extension;
use axum::extract::Path;
use axum::http::HeaderMap;
use axum::response::Response;
use tracing::field::Empty;
use uuid::Uuid;

use toolkit::api::canonical_prelude::*;
use toolkit_odata::Page;
use toolkit_security::SecurityContext;

use crate::api::rest::dto::{UserGroupMemberDto, UserGroupMembershipDto};
use crate::api::rest::handlers::user_groups::{replayed, write_options};
use crate::domain::user_group::membership::query::parse_selector;
use crate::domain::user_group::membership::service::UserGroupMembershipService;
use crate::domain::user_group::replay::Written;

/// `PUT /account-management/v1/tenants/{tenant_id}/user-groups/{group_id}/members/{user_id}`
///
/// # Errors
///
/// Canonical `Problem`: `invalid_argument` (400 -- no usable
/// `Idempotency-Key`, inactive tenant), `failed_precondition` (400 --
/// `USER_GROUPS_DISABLED`), `permission_denied` (403 -- the policy or the
/// grant authority refuses), `not_found` (404 -- the tenant, the group or the
/// user), `aborted` (409 -- `GROUP_CHANGED`, `GROUP_DELETING`,
/// `USER_DELETION_PENDING`, or contention), `resource_exhausted` (429 --
/// `user_group_memberships`), `internal` (500 -- an identity record that
/// cannot be verified), `unimplemented` (501 -- the provider has no point
/// read), `service_unavailable` (503).
#[tracing::instrument(
    skip(svc, ctx, headers),
    fields(tenant_id = %tenant_id, group_id = %group_id, user_id = %user_id, request_id = Empty)
)]
pub async fn add_user_group_member(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<UserGroupMembershipService>>,
    Path((tenant_id, group_id, user_id)): Path<(Uuid, Uuid, Uuid)>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    // The service refuses a missing key as an empty one, and records that.
    let key = write_options(&headers).idempotency_key.unwrap_or_default();
    let added = svc.add(&ctx, tenant_id, group_id, user_id, &key).await?;
    changed(added)
}

/// `DELETE /account-management/v1/tenants/{tenant_id}/user-groups/{group_id}/members/{user_id}`
///
/// # Errors
///
/// Canonical `Problem`: `invalid_argument` (400 -- bad `Idempotency-Key`,
/// inactive tenant), `permission_denied` (403), `not_found` (404 -- the tenant
/// or the group, never the user), `aborted` (409 -- contention),
/// `service_unavailable` (503).
#[tracing::instrument(
    skip(svc, ctx, headers),
    fields(tenant_id = %tenant_id, group_id = %group_id, user_id = %user_id, request_id = Empty)
)]
pub async fn remove_user_group_member(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<UserGroupMembershipService>>,
    Path((tenant_id, group_id, user_id)): Path<(Uuid, Uuid, Uuid)>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let key = write_options(&headers).idempotency_key;
    let removed = svc
        .remove(&ctx, tenant_id, group_id, user_id, key.as_deref())
        .await?;
    changed(removed)
}

/// `GET /account-management/v1/tenants/{tenant_id}/user-groups/{group_id}/members`
///
/// # Errors
///
/// Canonical `Problem`: `invalid_argument` (400 -- inactive tenant, limit
/// outside 1 to 100, `$filter`, `$orderby` or `$select`, a cursor of another list),
/// `permission_denied` (403), `not_found` (404 -- the tenant, or a group that
/// is absent or hidden from the caller), `service_unavailable` (503).
#[tracing::instrument(
    skip(svc, ctx, query),
    fields(tenant_id = %tenant_id, group_id = %group_id, request_id = Empty)
)]
pub async fn list_user_group_members(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<UserGroupMembershipService>>,
    Path((tenant_id, group_id)): Path<(Uuid, Uuid)>,
    OData(query): OData,
) -> ApiResult<Json<Page<UserGroupMemberDto>>> {
    let page = svc.list_members(&ctx, tenant_id, group_id, query).await?;
    Ok(Json(page.map_items(UserGroupMemberDto::from)))
}

/// `GET /account-management/v1/tenants/{tenant_id}/user-group-memberships`
///
/// # Errors
///
/// Canonical `Problem`: `invalid_argument` (400 -- inactive tenant, a
/// `$filter` that names neither 1 to 100 users nor one group, limit outside 1
/// to 100, `$orderby` or `$select`, a cursor of another list), `permission_denied` (403),
/// `not_found` (404 -- the tenant, or the group that `$filter` names),
/// `service_unavailable` (503).
#[tracing::instrument(
    skip(svc, ctx, query),
    fields(tenant_id = %tenant_id, request_id = Empty)
)]
pub async fn list_user_group_memberships(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<UserGroupMembershipService>>,
    Path(tenant_id): Path<Uuid>,
    OData(mut query): OData,
) -> ApiResult<Json<Page<UserGroupMembershipDto>>> {
    let selector = parse_selector(query.filter.take().as_deref())?;
    let page = svc
        .list_memberships(&ctx, tenant_id, selector, query)
        .await?;
    Ok(Json(page.map_items(UserGroupMembershipDto::from)))
}

/// The answer to a change of a member. It has no body.
fn changed(written: Written<()>) -> ApiResult<Response> {
    match written {
        Written::Fresh(()) => Ok(no_content().into_response()),
        Written::Replayed(answer) => replayed(answer),
    }
}
