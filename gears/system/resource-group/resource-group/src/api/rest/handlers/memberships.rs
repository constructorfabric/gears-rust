// Created: 2026-04-16 by Constructor Tech
// Updated: 2026-04-28 by Constructor Tech
// @cpt-begin:cpt-cf-resource-group-dod-membership-rest-handlers:p1:inst-full
// @cpt-dod:cpt-cf-resource-group-dod-membership-rest-handlers:p1

use std::sync::Arc;

use axum::Extension;
use axum::extract::Path;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use tracing::field::Empty;

use toolkit::api::canonical_prelude::*;

use resource_group_sdk::MAX_MEMBERSHIP_RESOURCE_ID_BYTES;

use super::{MembershipDto, SecurityContext, debug, info};
use crate::domain::error::DomainError;
use crate::gear::ConcreteMembershipService;

/// Path parameters for membership add/remove endpoints.
#[derive(Debug, serde::Deserialize)]
pub struct MembershipPathParams {
    pub group_id: uuid::Uuid,
    pub resource_type: String,
    pub resource_id: String,
}

/// Path parameters for the type-family membership removal endpoint.
#[derive(Debug, serde::Deserialize)]
pub struct ResourceFamilyPathParams {
    pub group_id: uuid::Uuid,
    pub type_family: String,
    pub resource_id: String,
}

/// List memberships with optional `OData` filtering and pagination.
#[tracing::instrument(
    skip(svc, ctx, query),
    fields(request_id = Empty)
)]
pub async fn list_memberships(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteMembershipService>>,
    OData(query): OData,
) -> ApiResult<Json<toolkit_odata::Page<MembershipDto>>> {
    info!("Listing memberships");

    let page = svc.list_memberships(&ctx, &query).await?;
    let dto_page = page.map_items(MembershipDto::from);

    Ok(Json(dto_page))
}

/// Add a membership link between a group and a resource.
#[tracing::instrument(
    skip(svc, ctx),
    fields(
        membership.group_id = %params.group_id,
        membership.resource_type = %params.resource_type,
        request_id = Empty,
    )
)]
// @cpt-begin:cpt-cf-resource-group-flow-membership-add:p1:inst-add-memb-1
pub async fn add_membership(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteMembershipService>>,
    Path(params): Path<MembershipPathParams>,
) -> ApiResult<impl IntoResponse> {
    debug!(
        resource_id = %params.resource_id,
        "Adding membership"
    );

    let membership = svc
        .add_membership(
            &ctx,
            params.group_id,
            &params.resource_type,
            &params.resource_id,
        )
        .await?;
    let dto = MembershipDto::from(membership);

    Ok((StatusCode::CREATED, Json(dto)).into_response())
}
// @cpt-end:cpt-cf-resource-group-flow-membership-add:p1:inst-add-memb-1

/// Remove a membership link.
#[tracing::instrument(
    skip(svc, ctx),
    fields(
        membership.group_id = %params.group_id,
        membership.resource_type = %params.resource_type,
        request_id = Empty,
    )
)]
pub async fn remove_membership(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteMembershipService>>,
    Path(params): Path<MembershipPathParams>,
) -> ApiResult<impl IntoResponse> {
    debug!(
        resource_id = %params.resource_id,
        "Removing membership"
    );

    svc.remove_membership(
        &ctx,
        params.group_id,
        &params.resource_type,
        &params.resource_id,
    )
    .await?;
    Ok(no_content().into_response())
}
// @cpt-end:cpt-cf-resource-group-dod-membership-rest-handlers:p1:inst-full

/// Remove one resource's links in one group whose type is `type_family` or
/// derives from it (`ResourceGroupApi::remove_resource_memberships`).
#[tracing::instrument(
    skip(svc, ctx),
    fields(
        membership.group_id = %params.group_id,
        membership.type_family = %params.type_family,
        request_id = Empty,
    )
)]
pub async fn remove_resource_memberships(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteMembershipService>>,
    Path(params): Path<ResourceFamilyPathParams>,
) -> ApiResult<impl IntoResponse> {
    // The bound and the error `add_membership` applies: no stored link has a
    // longer id, and an unbounded path segment is neither logged nor queried.
    if params.resource_id.len() > MAX_MEMBERSHIP_RESOURCE_ID_BYTES {
        return Err(DomainError::validation(format!(
            "Membership resource_id must be at most \
             {MAX_MEMBERSHIP_RESOURCE_ID_BYTES} UTF-8 bytes"
        ))
        .into());
    }
    debug!(
        resource_id = %params.resource_id,
        "Removing resource memberships by type family"
    );

    svc.remove_resource_memberships(
        &ctx,
        params.group_id,
        &params.type_family,
        &params.resource_id,
    )
    .await?;
    Ok(no_content().into_response())
}
