//! Registration of the routes, for the resolver. The generated functions stay
//! private, so every way to register the routes hides the request in the errors
//! of the JSON extractor: those would quote the id of a user.

use std::sync::Arc;

use axum::{Extension, Router};
use toolkit::api::rest::extract::RedactJsonErrors;
use toolkit::api::{OpenApiRegistry, RestRouteOptions, UnknownOperations};

use crate::{IdentityDirectoryApi, IdentityResolverApi, rest};

/// Register the routes of [`IdentityResolverApi`] with redacted JSON errors.
pub fn register_identity_resolver_api_rest_routes(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    svc: Arc<dyn IdentityResolverApi>,
) -> Router {
    let identity = rest::register_identity_resolver_api_rest_routes(Router::new(), openapi, svc);
    merge(router, identity)
}

/// Register the routes of [`IdentityResolverApi`] with redacted JSON errors and
/// per-operation options.
///
/// # Errors
///
/// [`UnknownOperations`] if an option names an operation that the contract does
/// not have.
pub fn register_identity_resolver_api_rest_routes_with(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    svc: Arc<dyn IdentityResolverApi>,
    options: &RestRouteOptions,
) -> Result<Router, UnknownOperations> {
    let identity = rest::register_identity_resolver_api_rest_routes_with(
        Router::new(),
        openapi,
        svc,
        options,
    )?;
    Ok(merge(router, identity))
}

/// Register the routes of [`IdentityDirectoryApi`] with redacted JSON errors.
pub fn register_identity_directory_api_rest_routes(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    svc: Arc<dyn IdentityDirectoryApi>,
) -> Router {
    let directory = rest::register_identity_directory_api_rest_routes(Router::new(), openapi, svc);
    merge(router, directory)
}

/// Register the routes of [`IdentityDirectoryApi`] with redacted JSON errors and
/// per-operation options.
///
/// # Errors
///
/// [`UnknownOperations`] if an option names an operation that the contract does
/// not have.
pub fn register_identity_directory_api_rest_routes_with(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    svc: Arc<dyn IdentityDirectoryApi>,
    options: &RestRouteOptions,
) -> Result<Router, UnknownOperations> {
    let directory = rest::register_identity_directory_api_rest_routes_with(
        Router::new(),
        openapi,
        svc,
        options,
    )?;
    Ok(merge(router, directory))
}

fn merge(router: Router, identity: Router) -> Router {
    // The marker is set before the merge: other routes keep their diagnostics.
    router.merge(identity.route_layer(Extension(RedactJsonErrors)))
}
