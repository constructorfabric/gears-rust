//! Platform-plane read handlers (`/resource-group/v1/platform/...`).
//!
//! They serve `PlatformResourceGroupReadApi` over REST. The reads bypass
//! `PolicyEnforcer`, so the routes are `platform_authenticated`: the route-auth
//! stack admits only a validated internal credential and inserts the
//! `PlatformSecurityContext` extracted here; a tenant bearer never reaches them.

// @cpt-flow:cpt-cf-resource-group-flow-integration-auth-platform-request:p2
use std::sync::Arc;

use axum::Extension;
use axum::extract::Path;
use resource_group_sdk::PlatformResourceGroupReadApi;
use toolkit_security::PlatformSecurityContext;
use tracing::field::Empty;

use toolkit::api::canonical_prelude::*;

use super::{GroupDto, GroupWithDepthDto, MembershipDto};

/// The read service the platform routes call: the gear's local
/// `PlatformResourceGroupReadApi` implementation.
type PlatformReads = Arc<dyn PlatformResourceGroupReadApi>;

// The handlers receive the validated `PlatformSecurityContext`, never a tenant context, and call the
// unscoped read service directly: no `PolicyEnforcer`, so AuthZ is skipped.
// @cpt-begin:cpt-cf-resource-group-algo-integration-auth-auth-mode-decision:p2:inst-auth-decide-2c
// @cpt-begin:cpt-cf-resource-group-flow-integration-auth-platform-request:p2:inst-platform-5
// @cpt-begin:cpt-cf-resource-group-flow-integration-auth-platform-request:p2:inst-platform-6
/// List groups without the caller's scope.
#[tracing::instrument(skip(reads, ctx, query), fields(request_id = Empty))]
pub async fn platform_list_groups(
    Extension(ctx): Extension<PlatformSecurityContext>,
    Extension(reads): Extension<PlatformReads>,
    OData(query): OData,
) -> ApiResult<Json<toolkit_odata::Page<GroupDto>>> {
    let page = reads.list_groups(&ctx, &query).await?;
    Ok(Json(page.map_items(GroupDto::from)))
}

/// Read one group without the caller's scope.
#[tracing::instrument(skip(reads, ctx), fields(group.id = %group_id, request_id = Empty))]
pub async fn platform_get_group(
    Extension(ctx): Extension<PlatformSecurityContext>,
    Extension(reads): Extension<PlatformReads>,
    Path(group_id): Path<uuid::Uuid>,
) -> ApiResult<Json<GroupDto>> {
    let group = reads.get_group(&ctx, group_id).await?;
    Ok(Json(GroupDto::from(group)))
}

/// Descendants of a reference group without the caller's scope.
#[tracing::instrument(skip(reads, ctx, query), fields(group.id = %group_id, request_id = Empty))]
pub async fn platform_get_group_descendants(
    Extension(ctx): Extension<PlatformSecurityContext>,
    Extension(reads): Extension<PlatformReads>,
    Path(group_id): Path<uuid::Uuid>,
    OData(query): OData,
) -> ApiResult<Json<toolkit_odata::Page<GroupWithDepthDto>>> {
    let page = reads.get_group_descendants(&ctx, group_id, &query).await?;
    Ok(Json(page.map_items(GroupWithDepthDto::from)))
}

/// Ancestors of a reference group without the caller's scope.
#[tracing::instrument(skip(reads, ctx, query), fields(group.id = %group_id, request_id = Empty))]
pub async fn platform_get_group_ancestors(
    Extension(ctx): Extension<PlatformSecurityContext>,
    Extension(reads): Extension<PlatformReads>,
    Path(group_id): Path<uuid::Uuid>,
    OData(query): OData,
) -> ApiResult<Json<toolkit_odata::Page<GroupWithDepthDto>>> {
    let page = reads.get_group_ancestors(&ctx, group_id, &query).await?;
    Ok(Json(page.map_items(GroupWithDepthDto::from)))
}

/// List memberships without the caller's scope.
#[tracing::instrument(skip(reads, ctx, query), fields(request_id = Empty))]
pub async fn platform_list_memberships(
    Extension(ctx): Extension<PlatformSecurityContext>,
    Extension(reads): Extension<PlatformReads>,
    OData(query): OData,
) -> ApiResult<Json<toolkit_odata::Page<MembershipDto>>> {
    let page = reads.list_memberships(&ctx, &query).await?;
    Ok(Json(page.map_items(MembershipDto::from)))
}
// @cpt-end:cpt-cf-resource-group-flow-integration-auth-platform-request:p2:inst-platform-6
// @cpt-end:cpt-cf-resource-group-flow-integration-auth-platform-request:p2:inst-platform-5
// @cpt-end:cpt-cf-resource-group-algo-integration-auth-auth-mode-decision:p2:inst-auth-decide-2c
