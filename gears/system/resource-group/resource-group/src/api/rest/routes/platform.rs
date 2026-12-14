//! Platform-plane routes of `PlatformResourceGroupReadApiRest`.
//!
//! Internal (not edge-exposed) and `platform_authenticated`: a caller presents
//! the workload's internal credential, never a tenant bearer. The paths and
//! the wire match the SDK projection, so the generated
//! `PlatformResourceGroupReadApiRestClient` calls them.

// @cpt-flow:cpt-cf-resource-group-flow-integration-auth-platform-request:p2
// @cpt-algo:cpt-cf-resource-group-algo-integration-auth-auth-mode-decision:p2
// @cpt-dod:cpt-cf-resource-group-dod-integration-auth-dual-auth:p2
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
    // @cpt-begin:cpt-cf-resource-group-flow-integration-auth-platform-request:p2:inst-platform-2
    // The plane is the one each route declares: every route below is a
    // platform-plane route, so the ToolKit route-auth stack picks the platform credential for it.
    // @cpt-begin:cpt-cf-resource-group-algo-integration-auth-auth-mode-decision:p2:inst-auth-decide-1
    // @cpt-begin:cpt-cf-resource-group-algo-integration-auth-auth-mode-decision:p2:inst-auth-decide-2
    // GET /resource-group/v1/platform/groups
    router = OperationBuilder::get("/resource-group/v1/platform/groups")
        .operation_id("resource_group.platform_list_groups")
        .summary("List resource groups (platform plane)")
        .description("List groups of every tenant, without authorization, for platform workloads")
        .tag(API_TAG)
        // Declared on all five routes; the ToolKit route-auth stack enforces it before the handler runs.
        // @cpt-begin:cpt-cf-resource-group-flow-integration-auth-platform-request:p2:inst-platform-3
        // @cpt-begin:cpt-cf-resource-group-algo-integration-auth-auth-mode-decision:p2:inst-auth-decide-2a
        // @cpt-begin:cpt-cf-resource-group-algo-integration-auth-auth-mode-decision:p2:inst-auth-decide-2b
        // @cpt-begin:cpt-cf-resource-group-algo-integration-auth-auth-mode-decision:p2:inst-auth-decide-2d
        // @cpt-begin:cpt-cf-resource-group-flow-integration-auth-platform-request:p2:inst-platform-4
        .platform_authenticated()
        // @cpt-end:cpt-cf-resource-group-flow-integration-auth-platform-request:p2:inst-platform-4
        // @cpt-end:cpt-cf-resource-group-algo-integration-auth-auth-mode-decision:p2:inst-auth-decide-2d
        // @cpt-end:cpt-cf-resource-group-algo-integration-auth-auth-mode-decision:p2:inst-auth-decide-2b
        // @cpt-end:cpt-cf-resource-group-algo-integration-auth-auth-mode-decision:p2:inst-auth-decide-2a
        // @cpt-end:cpt-cf-resource-group-flow-integration-auth-platform-request:p2:inst-platform-3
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

    // @cpt-end:cpt-cf-resource-group-algo-integration-auth-auth-mode-decision:p2:inst-auth-decide-2
    // @cpt-end:cpt-cf-resource-group-algo-integration-auth-auth-mode-decision:p2:inst-auth-decide-1
    // @cpt-end:cpt-cf-resource-group-flow-integration-auth-platform-request:p2:inst-platform-2

    router
}
