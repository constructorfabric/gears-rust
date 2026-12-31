use std::sync::Arc;

use axum::Extension;
use toolkit::api::canonical_prelude::*;
use toolkit_security::SecurityContext;

use super::dto::{ConnectionDto, GitlabMirrorHealthDto};
use crate::domain::service::Service;
use crate::gear::GitlabMirrorGear;

pub async fn health() -> JsonBody<GitlabMirrorHealthDto> {
    Json(GitlabMirrorHealthDto {
        gear: GitlabMirrorGear::MODULE_NAME.to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
    })
}

pub async fn get_connection(
    Extension(ctx): Extension<SecurityContext>,
    Extension(service): Extension<Arc<Service>>,
    extract::Path(name): extract::Path<String>,
) -> ApiResult<JsonBody<ConnectionDto>> {
    let connection = service.get_connection(&ctx, &name)?;
    Ok(Json(connection.into()))
}
