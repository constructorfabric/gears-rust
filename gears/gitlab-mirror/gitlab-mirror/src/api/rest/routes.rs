use std::sync::Arc;

use axum::http::StatusCode;
use axum::{Extension, Router};
use toolkit::api::OpenApiRegistry;
use toolkit::api::operation_builder::{
    CORE_GLOBAL_BASE_LICENSE_FEATURE, LicenseFeature, OperationBuilder,
};

use crate::api::rest::{dto, handlers};
use crate::domain::service::Service;

const API_TAG: &str = "GitLab Mirror";

struct License;

impl AsRef<str> for License {
    fn as_ref(&self) -> &'static str {
        CORE_GLOBAL_BASE_LICENSE_FEATURE
    }
}

impl LicenseFeature for License {}

pub fn register_routes(
    mut router: Router,
    openapi: &dyn OpenApiRegistry,
    service: Arc<Service>,
) -> Router {
    router = OperationBuilder::get("/gitlab-mirror/v1/health")
        .operation_id("gitlab_mirror.health")
        .summary("GitLab Mirror health")
        .description("Name and version of the gear; needs no login")
        .tag(API_TAG)
        .anonymous()
        .handler(handlers::health)
        .json_response_with_schema::<dto::GitlabMirrorHealthDto>(
            openapi,
            StatusCode::OK,
            "The gear is running",
        )
        .register(router, openapi);

    router = OperationBuilder::get("/gitlab-mirror/v1/connections/{connection}")
        .operation_id("gitlab_mirror.get_connection")
        .summary("Get a connection to a GitLab server")
        .tag(API_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("connection", "Name of the connection")
        .handler(handlers::get_connection)
        .json_response_with_schema::<dto::ConnectionDto>(openapi, StatusCode::OK, "The connection")
        .standard_errors(openapi)
        .register(router, openapi);

    router.layer(Extension(service))
}
