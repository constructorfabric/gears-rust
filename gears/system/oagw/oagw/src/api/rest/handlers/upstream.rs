use axum::Json;
use axum::extract::{Extension, Path};
use axum::response::IntoResponse;
use http::{HeaderMap, StatusCode};
use toolkit_canonical_errors::Problem;
use toolkit_security::SecurityContext;

use crate::api::rest::dto::{CreateUpstreamRequest, UpdateUpstreamRequest, UpstreamResponse};
use crate::api::rest::error::domain_error_to_problem;
use crate::api::rest::extractors::{
    PaginationQuery, etag, parse_gts_id, parse_if_match, parse_list_query,
};
use crate::domain::gts_helpers as gts;
use crate::domain::model::{self as domain, Upstream};
use crate::gear::AppState;

fn to_response(u: Upstream) -> UpstreamResponse {
    UpstreamResponse {
        id: gts::format_upstream_gts(u.id),
        tenant_id: u.tenant_id,
        revision: u.revision.get(),
        alias: u.alias,
        server: u.server.into(),
        protocol: u.protocol,
        enabled: u.enabled,
        auth: u.auth.map(Into::into),
        headers: u.headers.map(Into::into),
        plugins: u.plugins.map(Into::into),
        rate_limit: u.rate_limit.map(Into::into),
        circuit_breaker: u.circuit_breaker.map(Into::into),
        cors: u.cors.map(Into::into),
        tags: u.tags,
    }
}

pub async fn create_upstream(
    Extension(state): Extension<AppState>,
    Extension(ctx): Extension<SecurityContext>,
    Json(req): Json<CreateUpstreamRequest>,
) -> Result<impl IntoResponse, Box<Problem>> {
    let upstream = state
        .cp
        .create_upstream(&ctx, req.into())
        .await
        .map_err(|e| domain_error_to_problem(e, "/oagw/v1/upstreams"))?;
    // Defensive no-op: new IDs have no cache entry, but keeps CRUD handlers uniform.
    state.backend_selector.invalidate(upstream.id);
    Ok((
        StatusCode::CREATED,
        etag(upstream.revision),
        Json(to_response(upstream)),
    ))
}

pub async fn get_upstream(
    Extension(state): Extension<AppState>,
    Extension(ctx): Extension<SecurityContext>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, Box<Problem>> {
    let instance = format!("/oagw/v1/upstreams/{id}");
    let uuid = parse_gts_id(&id, gts::UPSTREAM_SCHEMA, &instance)?;
    let upstream = state
        .cp
        .get_upstream(&ctx, uuid)
        .await
        .map_err(|e| domain_error_to_problem(e, &instance))?;
    Ok((etag(upstream.revision), Json(to_response(upstream))))
}

pub async fn list_upstreams(
    Extension(state): Extension<AppState>,
    Extension(ctx): Extension<SecurityContext>,
    uri: http::Uri,
) -> Result<impl IntoResponse, Box<Problem>> {
    let pagination: PaginationQuery = parse_list_query(&uri, "/oagw/v1/upstreams")?;
    let query = pagination.to_list_query();
    let upstreams = state
        .cp
        .list_upstreams(&ctx, &query)
        .await
        .map_err(|e| domain_error_to_problem(e, "/oagw/v1/upstreams"))?;
    let response: Vec<UpstreamResponse> = upstreams.into_iter().map(to_response).collect();
    Ok(Json(response))
}

pub async fn update_upstream(
    Extension(state): Extension<AppState>,
    Extension(ctx): Extension<SecurityContext>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<UpdateUpstreamRequest>,
) -> Result<impl IntoResponse, Box<Problem>> {
    let instance = format!("/oagw/v1/upstreams/{id}");
    let uuid = parse_gts_id(&id, gts::UPSTREAM_SCHEMA, &instance)?;
    let mut req = domain::UpdateUpstreamRequest::from(req);
    req.precondition = parse_if_match(&headers, &instance)?;
    let upstream = state
        .cp
        .update_upstream(&ctx, uuid, req)
        .await
        .map_err(|e| domain_error_to_problem(e, &instance))?;
    state.backend_selector.invalidate(upstream.id);
    Ok((etag(upstream.revision), Json(to_response(upstream))))
}

pub async fn delete_upstream(
    Extension(state): Extension<AppState>,
    Extension(ctx): Extension<SecurityContext>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, Box<Problem>> {
    let instance = format!("/oagw/v1/upstreams/{id}");
    let uuid = parse_gts_id(&id, gts::UPSTREAM_SCHEMA, &instance)?;
    let precondition = parse_if_match(&headers, &instance)?;
    state
        .cp
        .delete_upstream(&ctx, uuid, precondition)
        .await
        .map_err(|e| domain_error_to_problem(e, &instance))?;
    state.backend_selector.invalidate(uuid);
    Ok(StatusCode::NO_CONTENT)
}
