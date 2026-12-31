//! Keep the generated registration functions private so every public entry
//! point protects credentials in JSON extraction errors.

use std::sync::Arc;

use axum::{Extension, Router};
use toolkit::api::rest::extract::RedactJsonErrors;
use toolkit::api::{OpenApiRegistry, RestRouteOptions, UnknownOperations};

use crate::{AuthNResolverApi, MAX_PRESENTED_TOKEN_BYTES, rest};

const AUTHENTICATION_REQUEST_ENVELOPE_BYTES: usize = r#"{"bearer_token":"","fresh":false}"#.len();

/// Largest compact JSON body the SDK sends for an accepted bearer.
/// Quotes and backslashes can double the token size. The bearer rule
/// excludes control bytes, which would need longer JSON escapes.
pub const MAX_AUTHENTICATION_REQUEST_BYTES: usize =
    2 * MAX_PRESENTED_TOKEN_BYTES + AUTHENTICATION_REQUEST_ENVELOPE_BYTES;

/// Register the internal `AuthN` routes with redacted JSON errors.
pub fn register_auth_n_resolver_api_rest_routes(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    svc: Arc<dyn AuthNResolverApi>,
) -> Router {
    let authn = rest::register_auth_n_resolver_api_rest_routes(Router::new(), openapi, svc);
    merge_authn_routes(router, authn)
}

/// Register the internal `AuthN` routes with redacted JSON errors and per-operation options.
///
/// # Errors
///
/// Returns [`UnknownOperations`] if an option names an unknown operation.
pub fn register_auth_n_resolver_api_rest_routes_with(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    svc: Arc<dyn AuthNResolverApi>,
    options: &RestRouteOptions,
) -> Result<Router, UnknownOperations> {
    let authn =
        rest::register_auth_n_resolver_api_rest_routes_with(Router::new(), openapi, svc, options)?;
    Ok(merge_authn_routes(router, authn))
}

fn merge_authn_routes(router: Router, authn: Router) -> Router {
    // Apply the marker before merging so other routes keep their field diagnostics.
    router.merge(authn.route_layer(Extension(RedactJsonErrors)))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "rest_server_tests.rs"]
mod rest_server_tests;
