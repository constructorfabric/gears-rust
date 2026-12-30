//! Queues as operators see them.

use super::{ApiResult, Caller, Engine, Json, JsonBody, extract};
use crate::api::rest::dto::{QueueDto, QueueListDto, ReasonReq};
use axum::Extension;

#[tracing::instrument(skip_all)]
pub async fn list_queues(
    Extension(ctx): Caller,
    Extension(engine): Engine,
) -> ApiResult<JsonBody<QueueListDto>> {
    let queues = engine.queues.list(&ctx).await?;
    Ok(Json(QueueListDto {
        items: queues.into_iter().map(QueueDto::from).collect(),
    }))
}

#[tracing::instrument(skip_all, fields(queue.id = %queue))]
pub async fn get_queue(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path(queue): extract::Path<String>,
) -> ApiResult<JsonBody<QueueDto>> {
    Ok(Json(engine.queues.get(&ctx, &queue).await?.into()))
}

#[tracing::instrument(skip_all, fields(queue.id = %queue))]
pub async fn hold_queue(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path(queue): extract::Path<String>,
    extract::Json(body): extract::Json<ReasonReq>,
) -> ApiResult<JsonBody<QueueDto>> {
    let reason = body.reason.unwrap_or_default();
    Ok(Json(engine.queues.hold(&ctx, &queue, reason).await?.into()))
}

#[tracing::instrument(skip_all, fields(queue.id = %queue))]
pub async fn release_queue(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path(queue): extract::Path<String>,
    extract::Json(body): extract::Json<ReasonReq>,
) -> ApiResult<JsonBody<QueueDto>> {
    let reason = body.reason.unwrap_or_default();
    Ok(Json(
        engine.queues.release(&ctx, &queue, reason).await?.into(),
    ))
}
