//! Platform-plane routes of `PlatformResourceGroupReadApiRest`.
//!
//! Internal (not edge-exposed) and `platform_authenticated`: a caller presents
//! the workload's internal credential, never a tenant bearer. The paths and
//! the wire match the SDK projection, so the generated
//! `PlatformResourceGroupReadApiRestClient` calls them.

use super::{dto, handlers};
use axum::Router;
use resource_group_sdk::odata::{GroupFilterField, HierarchyFilterField, MembershipFilterField};
use toolkit::api::OpenApiRegistry;
use toolkit::api::operation_builder::{OperationBuilder, OperationBuilderODataExt};

const API_TAG: &str = "Resource Groups (platform)";

pub(super) fn register_platform_routes(
    mut router: Router,
    openapi: &dyn OpenApiRegistry,
) -> Router {
    // GET /resource-group/v1/platform/groups
    router = OperationBuilder::get("/resource-group/v1/platform/groups")
        .operation_id("resource_group.platform_list_groups")
        .summary("List resource groups (platform plane)")
        .description("List groups of every tenant, without authorization, for platform workloads")
        .tag(API_TAG)
        .platform_authenticated()
        .no_license_required()
        .query_param_typed(
            "limit",
            false,
            "Maximum number of groups to return",
            "integer",
        )
        .query_param("cursor", false, "Cursor for pagination")
        .handler(handlers::platform_list_groups)
        .json_response_with_schema::<toolkit_odata::Page<dto::GroupDto>>(
            openapi,
            http::StatusCode::OK,
            "Paginated list of resource groups",
        )
        .with_odata_filter::<GroupFilterField>()
        .standard_errors(openapi)
        .register(router, openapi);

    // GET /resource-group/v1/platform/groups/{group_id}
    router = OperationBuilder::get("/resource-group/v1/platform/groups/{group_id}")
        .operation_id("resource_group.platform_get_group")
        .summary("Get resource group by ID (platform plane)")
        .description("Read a group of any tenant, without authorization, for platform workloads")
        .tag(API_TAG)
        .platform_authenticated()
        .no_license_required()
        .path_param("group_id", "Group UUID")
        .handler(handlers::platform_get_group)
        .json_response_with_schema::<dto::GroupDto>(
            openapi,
            http::StatusCode::OK,
            "Resource group found",
        )
        .standard_errors(openapi)
        .register(router, openapi);

    // GET /resource-group/v1/platform/groups/{group_id}/descendants
    router = OperationBuilder::get("/resource-group/v1/platform/groups/{group_id}/descendants")
        .operation_id("resource_group.platform_get_group_descendants")
        .summary("Get group descendants (platform plane)")
        .description("Descendants of a reference group (depth >= 0), without authorization")
        .tag(API_TAG)
        .platform_authenticated()
        .no_license_required()
        .path_param("group_id", "Reference group UUID")
        .query_param_typed("limit", false, "Maximum entries to return", "integer")
        .query_param("cursor", false, "Cursor for pagination")
        .handler(handlers::platform_get_group_descendants)
        .json_response_with_schema::<toolkit_odata::Page<dto::GroupWithDepthDto>>(
            openapi,
            http::StatusCode::OK,
            "Paginated descendants with relative depth",
        )
        .with_odata_filter::<HierarchyFilterField>()
        .standard_errors(openapi)
        .register(router, openapi);

    // GET /resource-group/v1/platform/groups/{group_id}/ancestors
    router = OperationBuilder::get("/resource-group/v1/platform/groups/{group_id}/ancestors")
        .operation_id("resource_group.platform_get_group_ancestors")
        .summary("Get group ancestors (platform plane)")
        .description("Ancestors of a reference group (depth <= 0), without authorization")
        .tag(API_TAG)
        .platform_authenticated()
        .no_license_required()
        .path_param("group_id", "Reference group UUID")
        .query_param_typed("limit", false, "Maximum entries to return", "integer")
        .query_param("cursor", false, "Cursor for pagination")
        .handler(handlers::platform_get_group_ancestors)
        .json_response_with_schema::<toolkit_odata::Page<dto::GroupWithDepthDto>>(
            openapi,
            http::StatusCode::OK,
            "Paginated ancestors with relative depth",
        )
        .with_odata_filter::<HierarchyFilterField>()
        .standard_errors(openapi)
        .register(router, openapi);

    // GET /resource-group/v1/platform/memberships
    router = OperationBuilder::get("/resource-group/v1/platform/memberships")
        .operation_id("resource_group.platform_list_memberships")
        .summary("List memberships (platform plane)")
        .description(
            "List memberships of every tenant, without authorization; the caller supplies \
             the subject filter",
        )
        .tag(API_TAG)
        .platform_authenticated()
        .no_license_required()
        .query_param_typed(
            "limit",
            false,
            "Maximum number of memberships to return",
            "integer",
        )
        .query_param("cursor", false, "Cursor for pagination")
        .handler(handlers::platform_list_memberships)
        .json_response_with_schema::<toolkit_odata::Page<dto::MembershipDto>>(
            openapi,
            http::StatusCode::OK,
            "Paginated list of memberships",
        )
        .with_odata_filter::<MembershipFilterField>()
        .standard_errors(openapi)
        .register(router, openapi);

    router
}
