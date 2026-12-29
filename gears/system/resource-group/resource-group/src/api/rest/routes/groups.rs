// Created: 2026-04-16 by Constructor Tech
// Updated: 2026-04-28 by Constructor Tech
// @cpt-dod:cpt-cf-resource-group-dod-entity-hier-rest-handlers:p1
// @cpt-dod:cpt-cf-resource-group-dod-sdk-foundation-rest-odata:p1
use super::handlers;
use axum::Router;
use resource_group_sdk::odata::{GroupFilterField, HierarchyFilterField};
use resource_group_sdk::rest::wire::{GroupDto, GroupWithDepthDto};
use resource_group_sdk::{CreateGroupRequest, UpdateGroupRequest};
use toolkit::api::OpenApiRegistry;
use toolkit::api::operation_builder::{OperationBuilder, OperationBuilderODataExt};

const API_TAG: &str = "Resource Groups";

pub(super) fn register_group_routes(mut router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    // GET /resource-group/v1/groups - List groups with cursor-based pagination
    router = OperationBuilder::get("/resource-group/v1/groups")
        .operation_id("resource_group.list_groups")
        .summary("List resource groups")
        .description("Retrieve a paginated list of resource groups with OData filtering")
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .query_param_typed(
            "limit",
            false,
            "Maximum number of groups to return",
            "integer",
        )
        .query_param("cursor", false, "Cursor for pagination")
        .handler(handlers::list_groups)
        .json_response_with_schema::<toolkit_odata::Page<GroupDto>>(
            openapi,
            http::StatusCode::OK,
            "Paginated list of resource groups",
        )
        .with_odata_filter::<GroupFilterField>()
        .error_400(openapi)
        .error_500(openapi)
        .register(router, openapi);

    // POST /resource-group/v1/groups - Create a new group
    router = OperationBuilder::post("/resource-group/v1/groups")
        .operation_id("resource_group.create_group")
        .summary("Create a new resource group")
        .description(
            "Create a new resource group with the provided type, name, and optional parent",
        )
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .json_request::<CreateGroupRequest>(openapi, "Group creation data")
        .handler(handlers::create_group)
        .json_response_with_schema::<GroupDto>(
            openapi,
            http::StatusCode::CREATED,
            "Created resource group",
        )
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_409(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi);

    // GET /resource-group/v1/groups/{group_id} - Get a specific group
    router = OperationBuilder::get("/resource-group/v1/groups/{group_id}")
        .operation_id("resource_group.get_group")
        .summary("Get resource group by ID")
        .description("Retrieve a specific resource group by its UUID")
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .path_param("group_id", "Group UUID")
        .handler(handlers::get_group)
        .json_response_with_schema::<GroupDto>(
            openapi,
            http::StatusCode::OK,
            "Resource group found",
        )
        .error_400(openapi)
        .error_404(openapi)
        .error_500(openapi)
        .register(router, openapi);

    // PUT /resource-group/v1/groups/{group_id} - Update a group
    router = OperationBuilder::put("/resource-group/v1/groups/{group_id}")
        .operation_id("resource_group.update_group")
        .summary("Update resource group")
        .description("Update a resource group (full replacement via PUT, including parent move)")
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .path_param("group_id", "Group UUID")
        .json_request::<UpdateGroupRequest>(openapi, "Group update data")
        .handler(handlers::update_group)
        .json_response_with_schema::<GroupDto>(
            openapi,
            http::StatusCode::OK,
            "Updated resource group",
        )
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_409(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi);

    // DELETE /resource-group/v1/groups/{group_id} - Delete a group
    router = OperationBuilder::delete("/resource-group/v1/groups/{group_id}")
        .operation_id("resource_group.delete_group")
        .summary("Delete resource group")
        .description(
            "Delete a resource group. Use ?force=true to cascade delete subtree and memberships.",
        )
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .path_param("group_id", "Group UUID")
        .query_param_typed(
            "force",
            false,
            "Force cascade delete of subtree and memberships",
            "boolean",
        )
        .handler(handlers::delete_group)
        .no_content_response(http::StatusCode::NO_CONTENT, "Group deleted successfully")
        .error_400(openapi)
        .error_404(openapi)
        .error_409(openapi)
        .error_500(openapi)
        .register(router, openapi);

    // DELETE /resource-group/v1/groups/{group_id}/cascade - Delete a group with its subtree.
    // The operation id and the empty texts are the published ones: the route
    // used to be generated from a projection without documentation settings.
    router = OperationBuilder::delete("/resource-group/v1/groups/{group_id}/cascade")
        .operation_id("resource_group_api_rest_delete_group_cascade")
        .authenticated()
        .no_license_required()
        .path_param("group_id", "")
        .handler(handlers::delete_group_cascade)
        .json_null_response(http::StatusCode::OK, "")
        .standard_errors(openapi)
        .register(router, openapi);

    // GET /resource-group/v1/groups/{group_id}/descendants
    router = OperationBuilder::get("/resource-group/v1/groups/{group_id}/descendants")
        .operation_id("resource_group.get_group_descendants")
        .summary("Get group descendants")
        .description("Get descendants of a reference group (depth >= 0) with OData filtering")
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .path_param("group_id", "Reference group UUID")
        .query_param_typed("limit", false, "Maximum entries to return", "integer")
        .query_param("cursor", false, "Cursor for pagination")
        .handler(handlers::get_group_descendants)
        .json_response_with_schema::<toolkit_odata::Page<GroupWithDepthDto>>(
            openapi,
            http::StatusCode::OK,
            "Paginated descendants with relative depth",
        )
        .with_odata_filter::<HierarchyFilterField>()
        .error_400(openapi)
        .error_404(openapi)
        .error_500(openapi)
        .register(router, openapi);

    // GET /resource-group/v1/groups/{group_id}/ancestors
    router = OperationBuilder::get("/resource-group/v1/groups/{group_id}/ancestors")
        .operation_id("resource_group.get_group_ancestors")
        .summary("Get group ancestors")
        .description("Get ancestors of a reference group (depth <= 0) with OData filtering")
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .path_param("group_id", "Reference group UUID")
        .query_param_typed("limit", false, "Maximum entries to return", "integer")
        .query_param("cursor", false, "Cursor for pagination")
        .handler(handlers::get_group_ancestors)
        .json_response_with_schema::<toolkit_odata::Page<GroupWithDepthDto>>(
            openapi,
            http::StatusCode::OK,
            "Paginated ancestors with relative depth",
        )
        .with_odata_filter::<HierarchyFilterField>()
        .error_400(openapi)
        .error_404(openapi)
        .error_500(openapi)
        .register(router, openapi);

    router
}
