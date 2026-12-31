//! Route registration of [`PlatformTenantResolverApiRest`](crate::PlatformTenantResolverApiRest)
//! for the resolver.
//!
//! These wrappers add `503` (no usable plugin) and `504` (host deadline) to
//! every operation in `OpenAPI`. Routes with a body also document `415` (wrong
//! content type) and `422` (wrong JSON shape). A body limit in the
//! [`RestRouteOptions`] adds `413` (tenant-resolver DESIGN §3.3).

use std::any::Any;
use std::sync::Arc;

use axum::Router;
use http::StatusCode;
use toolkit::api::operation_builder::ResponseSchema;
use toolkit::api::{
    OpenApiRegistry, OperationSpec, ResponseSpec, RestRouteOptions, UnknownOperations,
    ensure_schema,
};
use toolkit_canonical_errors::Problem;
use toolkit_canonical_errors::problem::APPLICATION_PROBLEM_JSON;
use utoipa::openapi::RefOr;
use utoipa::openapi::schema::Schema;

use crate::{MAX_GET_TENANTS_IDS, PlatformTenantResolverApi, rest};

/// Largest compact JSON lookup the SDK sends, with every status selected.
/// Each quoted, hyphenated UUID takes 38 bytes, plus a comma between IDs.
pub const MAX_GET_TENANTS_REQUEST_BYTES: usize =
    r#"{"ids":[],"status":["active","suspended","deleted"]}"#.len() + MAX_GET_TENANTS_IDS * 39 - 1;

/// Register the routes on `router`, documenting the extra problem statuses.
pub fn register_platform_tenant_resolver_api_rest_routes(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    svc: Arc<dyn PlatformTenantResolverApi>,
) -> Router {
    rest::register_platform_tenant_resolver_api_rest_routes(router, &ExtraProblems(openapi), svc)
}

/// As [`register_platform_tenant_resolver_api_rest_routes`], with per-operation options.
///
/// # Errors
///
/// [`UnknownOperations`] if an option names an operation the contract does not
/// register.
pub fn register_platform_tenant_resolver_api_rest_routes_with(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    svc: Arc<dyn PlatformTenantResolverApi>,
    options: &RestRouteOptions,
) -> Result<Router, UnknownOperations> {
    rest::register_platform_tenant_resolver_api_rest_routes_with(
        router,
        &ExtraProblems(openapi),
        svc,
        options,
    )
}

/// Registry decorator: every operation gains the problem responses the
/// generated routes answer but do not document, then goes to the host registry.
struct ExtraProblems<'host>(&'host dyn OpenApiRegistry);

impl ExtraProblems<'_> {
    fn problem(&self, status: StatusCode, description: &str) -> ResponseSpec {
        let schema_name = ensure_schema::<Problem>(self.0);
        ResponseSpec::new(
            status.as_u16(),
            APPLICATION_PROBLEM_JSON,
            description,
            Some(ResponseSchema::Ref { schema_name }),
        )
    }
}

impl OpenApiRegistry for ExtraProblems<'_> {
    fn register_operation(&self, spec: &OperationSpec) {
        let mut spec = spec.clone();
        let mut extra = vec![
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "Service Unavailable: no tenant resolver plugin is usable; retry later",
            ),
            (
                StatusCode::GATEWAY_TIMEOUT,
                "Gateway Timeout: the host's response deadline expired",
            ),
        ];
        if spec.request_body.is_some() {
            extra.push((
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Unsupported Media Type: the body is not `application/json`",
            ));
            extra.push((
                StatusCode::UNPROCESSABLE_ENTITY,
                "Unprocessable Entity: well-formed JSON of the wrong shape",
            ));
        }
        for (status, description) in extra {
            if !spec.responses.iter().any(|r| r.status == status.as_u16()) {
                spec.responses.push(self.problem(status, description));
            }
        }
        self.0.register_operation(&spec);
    }

    fn ensure_schema_raw(&self, root_name: &str, schemas: Vec<(String, RefOr<Schema>)>) -> String {
        self.0.ensure_schema_raw(root_name, schemas)
    }

    fn as_any(&self) -> &dyn Any {
        // Transparent: a downcast wants the host registry, not the wrapper.
        self.0.as_any()
    }
}
