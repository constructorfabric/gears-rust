//! What workers do: claim tasks and report on the ones they hold.

use axum::Extension;
use uuid::Uuid;

use super::{ApiResult, Caller, Engine, IntoResponse, Json, JsonBody, StatusCode, extract};
use crate::api::rest::dto::{
    ClaimReq, ClaimedDto, CompleteReq, EntryDto, EntryReq, FailReq, HeartbeatDto, HeartbeatReq,
    LeaseReq, ProgressReq, RegisterTaskReq, RegisteredDto, ReleaseReq, SetWaitReq, TaskDto,
};

#[tracing::instrument(skip_all, fields(subject.id = %ctx.subject_id()))]
pub async fn register_task(
    headers: axum::http::HeaderMap,
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Json(body): extract::Json<RegisterTaskReq>,
) -> ApiResult<axum::response::Response> {
    let request = body.into_request(super::tasks::idempotency_key(&headers)?)?;
    let registered = engine.tasks.register(&ctx, request).await?;
    // A replay of the same request answers with the task it made the
    // first time.
    let status = if registered.replayed {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((status, Json(RegisteredDto::from(registered))).into_response())
}

#[tracing::instrument(skip_all, fields(subject.id = %ctx.subject_id()))]
pub async fn claim_tasks(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Json(body): extract::Json<ClaimReq>,
) -> ApiResult<axum::response::Response> {
    let claimed: ClaimedDto = engine.claims.claim(&ctx, body.into()).await?.into();
    let wait_ms = claimed.retry_after_ms;
    let mut response = Json(claimed).into_response();
    if let Some(wait_ms) = wait_ms {
        // Whole seconds, rounded up: a client that only reads the header
        // never comes back too early.
        let secs = wait_ms.div_ceil(1_000).max(1);
        response.headers_mut().insert(
            axum::http::header::RETRY_AFTER,
            axum::http::HeaderValue::from(secs),
        );
    }
    Ok(response)
}

#[tracing::instrument(skip_all, fields(session.id = %body.session_id))]
pub async fn heartbeat(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Json(body): extract::Json<HeartbeatReq>,
) -> ApiResult<JsonBody<HeartbeatDto>> {
    let (domain, session_id, leases) = body.into_parts();
    let held: Vec<_> = leases.iter().collect();
    let outcome = engine
        .work
        .heartbeat(&ctx, &domain, session_id, &held)
        .await?;
    Ok(Json(outcome.into()))
}

#[tracing::instrument(skip_all, fields(task.id = %task_id))]
pub async fn start_task(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path(task_id): extract::Path<Uuid>,
    extract::Json(body): extract::Json<LeaseReq>,
) -> ApiResult<JsonBody<TaskDto>> {
    let lease = body.lease(task_id);
    Ok(Json(engine.work.start(&ctx, &lease).await?.into()))
}

#[tracing::instrument(skip_all, fields(task.id = %task_id))]
pub async fn report_progress(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path(task_id): extract::Path<Uuid>,
    extract::Json(body): extract::Json<ProgressReq>,
) -> ApiResult<impl IntoResponse> {
    let (lease, progress) = body.into_parts(task_id);
    engine.work.progress(&ctx, &lease, progress).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[tracing::instrument(skip_all, fields(task.id = %task_id))]
pub async fn create_entry(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path(task_id): extract::Path<Uuid>,
    extract::Json(body): extract::Json<EntryReq>,
) -> ApiResult<impl IntoResponse> {
    let (lease, entry) = body.into_parts(task_id);
    let entry = engine.work.add_entry(&ctx, &lease, entry).await?;
    Ok((StatusCode::CREATED, Json(EntryDto::from(entry))))
}

#[tracing::instrument(skip_all, fields(task.id = %task_id))]
pub async fn complete_task(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path(task_id): extract::Path<Uuid>,
    extract::Json(body): extract::Json<CompleteReq>,
) -> ApiResult<JsonBody<TaskDto>> {
    let (lease, result) = body.into_parts(task_id)?;
    Ok(Json(
        engine.work.complete(&ctx, &lease, result).await?.into(),
    ))
}

#[tracing::instrument(skip_all, fields(task.id = %task_id))]
pub async fn fail_task(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path(task_id): extract::Path<Uuid>,
    extract::Json(body): extract::Json<FailReq>,
) -> ApiResult<JsonBody<TaskDto>> {
    let (lease, error) = body.into_parts(task_id)?;
    Ok(Json(engine.work.fail(&ctx, &lease, error).await?.into()))
}

#[tracing::instrument(skip_all, fields(task.id = %task_id))]
pub async fn release_task(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path(task_id): extract::Path<Uuid>,
    extract::Json(body): extract::Json<ReleaseReq>,
) -> ApiResult<JsonBody<TaskDto>> {
    let (lease, request) = body.into_parts(task_id);
    Ok(Json(
        engine.work.release(&ctx, &lease, request).await?.into(),
    ))
}

#[tracing::instrument(skip_all, fields(task.id = %task_id))]
pub async fn set_wait(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path(task_id): extract::Path<Uuid>,
    extract::Json(body): extract::Json<SetWaitReq>,
) -> ApiResult<JsonBody<TaskDto>> {
    let lease = LeaseReq {
        lease_token: body.lease_token,
        domain: body.domain.clone(),
    }
    .lease(task_id);
    let group = body.into_group()?;
    Ok(Json(engine.work.park(&ctx, &lease, &group).await?.into()))
}
