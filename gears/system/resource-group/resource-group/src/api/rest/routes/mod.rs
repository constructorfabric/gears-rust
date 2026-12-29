// Created: 2026-04-16 by Constructor Tech
// Updated: 2026-04-28 by Constructor Tech
// @cpt-dod:cpt-cf-resource-group-dod-sdk-foundation-rest-odata:p1
//! The routes of `ResourceGroupApi`, RG's public REST API.
//!
//! The contract is declared with `server = manual`, so all twelve of its
//! operations are registered here. The host compares them with the contract's
//! HTTP binding at start-up. The platform-plane routes are generated from
//! `PlatformResourceGroupReadApi`.

use crate::api::rest::handlers;
use axum::Router;
use resource_group_sdk::ResourceGroupApi;
use std::sync::Arc;
use toolkit::api::OpenApiRegistry;

mod groups;
mod memberships;

/// Register every operation of `ResourceGroupApi`, served by `api`.
pub fn register_routes(
    mut router: Router,
    openapi: &dyn OpenApiRegistry,
    api: Arc<dyn ResourceGroupApi>,
) -> Router {
    router = groups::register_group_routes(router, openapi);
    router = memberships::register_membership_routes(router, openapi);
    router.layer(axum::Extension(api))
}
