// Created: 2026-04-16 by Constructor Tech
// Updated: 2026-04-28 by Constructor Tech
// @cpt-dod:cpt-cf-resource-group-dod-sdk-foundation-rest-odata:p1
//! REST API route definitions using `OperationBuilder`.
//!
//! The routes are the server side of the SDK's REST projections
//! (`resource_group_sdk::rest`): the hand-written routes here serve the
//! methods marked `#[server_manual]`, and the SDK's generated
//! `register_resource_group_api_rest_routes` adds the rest.

use crate::api::rest::{dto, handlers};
use crate::domain::read_service::RgReadService;
use crate::domain::rg_service::RgService;
use crate::gear::{ConcreteGroupService, ConcreteMembershipService};
use axum::Router;
use resource_group_sdk::{PlatformResourceGroupReadApi, ResourceGroupApi};
use std::sync::Arc;
use toolkit::api::OpenApiRegistry;

mod groups;
mod memberships;
mod platform;

/// Register all routes for the resource-group gear.
///
/// The contract routes are served by the local services built here from
/// `group_service` and `membership_service`, never by a `ClientHub` lookup: a
/// hub entry wired to a remote provider would forward the request instead of
/// serving it.
#[allow(clippy::needless_pass_by_value)]
pub fn register_routes(
    mut router: Router,
    openapi: &dyn OpenApiRegistry,
    group_service: Arc<ConcreteGroupService>,
    membership_service: Arc<ConcreteMembershipService>,
) -> Router {
    router = groups::register_group_routes(router, openapi);
    router = memberships::register_membership_routes(router, openapi);
    router = platform::register_platform_routes(router, openapi);

    // `DELETE /groups/{group_id}/cascade`, generated from the projection.
    let api: Arc<dyn ResourceGroupApi> = Arc::new(RgService::new(
        group_service.clone(),
        membership_service.clone(),
    ));
    router =
        resource_group_sdk::rest::register_resource_group_api_rest_routes(router, openapi, api);

    let platform_reads: Arc<dyn PlatformResourceGroupReadApi> = Arc::new(RgReadService::new(
        group_service.clone(),
        membership_service.clone(),
    ));

    router = router
        .layer(axum::Extension(group_service))
        .layer(axum::Extension(membership_service))
        .layer(axum::Extension(platform_reads));

    router
}
