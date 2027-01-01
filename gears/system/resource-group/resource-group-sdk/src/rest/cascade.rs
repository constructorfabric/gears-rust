//! `register_resource_group_api_rest_routes` and its `_with` form, as released.
//!
//! `#[toolkit::rest_contract]` generated them while the cascade deletion was
//! the only tenant route it registered. The contract now has a manual server
//! and generates none, so they are written out here for the callers they have.
//! A test in the gear compares the operation with the one the gear registers.

use std::sync::Arc;

use axum::extract::Path;
use axum::http::StatusCode;
use axum::{Extension, Json, Router};
use toolkit::api::{OpenApiRegistry, OperationBuilder, RestRouteOptions, UnknownOperations};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::api::ResourceGroupApi;

/// The contract method, which is how `RestRouteOptions` names the operation.
const OPERATION: &str = "delete_group_cascade";

/// Register `DELETE /resource-group/v1/groups/{group_id}/cascade` on the given
/// router, served by `svc`.
///
/// This is the only route it registers. The resource-group gear does not use
/// it: the gear registers every operation of [`ResourceGroupApi`] itself.
pub fn register_resource_group_api_rest_routes(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    svc: Arc<dyn ResourceGroupApi>,
) -> Router {
    register(router, openapi, svc, &RestRouteOptions::default())
}

/// Like [`register_resource_group_api_rest_routes`], with runtime
/// [`RestRouteOptions`] for the operation `delete_group_cascade`.
///
/// # Errors
///
/// [`UnknownOperations`] when `options` name any other operation.
pub fn register_resource_group_api_rest_routes_with(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    svc: Arc<dyn ResourceGroupApi>,
    options: &RestRouteOptions,
) -> Result<Router, UnknownOperations> {
    options.check_operations(&[OPERATION])?;
    Ok(register(router, openapi, svc, options))
}

fn register(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    svc: Arc<dyn ResourceGroupApi>,
    options: &RestRouteOptions,
) -> Router {
    OperationBuilder::delete("/resource-group/v1/groups/{group_id}/cascade")
        .operation_id("resource_group_api_rest_delete_group_cascade")
        .authenticated()
        .no_license_required()
        .path_param("group_id", "")
        .handler(
            move |Extension(ctx): Extension<SecurityContext>, Path(group_id): Path<Uuid>| {
                let svc = Arc::clone(&svc);
                async move { svc.delete_group_cascade(&ctx, group_id).await.map(Json) }
            },
        )
        .json_null_response(StatusCode::OK, "")
        .standard_errors(openapi)
        .route_options(OPERATION, options, openapi)
        .register(router, openapi)
}
