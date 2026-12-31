//! What API consumers do with tasks.

use axum::Extension;
use axum::http::{HeaderMap, Uri};
use uuid::Uuid;

use super::{
    ApiResult, Caller, Engine, IntoResponse, Json, JsonBody, StatusCode, created_json, extract,
};
use toolkit::api::response::JsonPage;

use crate::api::rest::dto::{
    CancelReq, CreateTaskReq, EntryDto, EventDto, LookupDto, LookupParams, NotesDto, NotesReq,
    PageParams, ReasonReq, RenameReq, SearchRequest, TaskCountDto, TaskDto, WaitConditionDto,
    page_of,
};
use crate::domain::error::DomainError;

/// The header that carries the idempotency key of a create.
pub const IDEMPOTENCY_KEY: &str = "idempotency-key";

pub(super) fn idempotency_key(headers: &HeaderMap) -> ApiResult<Option<String>> {
    let Some(value) = headers.get(IDEMPOTENCY_KEY) else {
        return Ok(None);
    };
    match value.to_str() {
        Ok(key) => Ok(Some(key.to_owned())),
        Err(_) => Err(DomainError::invalid("idempotency_key", "must be visible ASCII").into()),
    }
}

#[tracing::instrument(skip_all, fields(subject.id = %ctx.subject_id()))]
pub async fn create_task(
    uri: Uri,
    headers: HeaderMap,
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Json(body): extract::Json<CreateTaskReq>,
) -> ApiResult<impl IntoResponse> {
    let task = body.into_new_task(idempotency_key(&headers)?)?;
    let outcome = engine.tasks.create(&ctx, task).await?;
    // A replay of the same request answers with the task it made the
    // first time.
    if outcome.is_replay() {
        return Ok((StatusCode::OK, Json(TaskDto::from(outcome.into_task()))).into_response());
    }
    let task = outcome.into_task();
    let id = task.id.to_string();
    Ok(created_json(TaskDto::from(task), &uri, &id).into_response())
}

#[tracing::instrument(skip_all, fields(task.id = %task_id))]
pub async fn get_task(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path(task_id): extract::Path<Uuid>,
) -> ApiResult<JsonBody<TaskDto>> {
    Ok(Json(engine.tasks.get(&ctx, task_id).await?.into()))
}

#[tracing::instrument(skip_all)]
pub async fn search_tasks(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    search: SearchRequest,
) -> ApiResult<JsonPage<TaskDto>> {
    let query = search.params.into_query(&search.odata)?;
    let page = engine.tasks.search(&ctx, query).await?;
    Ok(Json(page_of(page)))
}

#[tracing::instrument(skip_all)]
pub async fn count_tasks(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    search: SearchRequest,
) -> ApiResult<JsonBody<TaskCountDto>> {
    let query = search.params.into_count()?;
    let count = engine.tasks.count(&ctx, query).await?;
    Ok(Json(count.into()))
}

#[tracing::instrument(skip_all, fields(task.id = %task_id))]
pub async fn lookup_task(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path(task_id): extract::Path<Uuid>,
    extract::Query(params): extract::Query<LookupParams>,
) -> ApiResult<JsonBody<LookupDto>> {
    let request = task_engine_sdk::LookupRequest {
        task_id,
        lease_epoch: params.lease_epoch,
        worker_subject: params.worker_subject,
    };
    Ok(Json(engine.tasks.lookup(&ctx, request).await?.into()))
}

#[tracing::instrument(skip_all, fields(task.id = %task_id))]
pub async fn cancel_task(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path(task_id): extract::Path<Uuid>,
    extract::Json(body): extract::Json<CancelReq>,
) -> ApiResult<JsonBody<TaskDto>> {
    let task = engine
        .tasks
        .cancel(&ctx, task_id, body.into_model()?)
        .await?;
    Ok(Json(task.into()))
}

#[tracing::instrument(skip_all, fields(task.id = %task_id))]
pub async fn pause_task(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path(task_id): extract::Path<Uuid>,
    extract::Json(body): extract::Json<ReasonReq>,
) -> ApiResult<JsonBody<TaskDto>> {
    let reason = body.reason.unwrap_or_default();
    Ok(Json(
        engine.tasks.pause(&ctx, task_id, reason).await?.into(),
    ))
}

#[tracing::instrument(skip_all, fields(task.id = %task_id))]
pub async fn resume_task(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path(task_id): extract::Path<Uuid>,
    extract::Json(body): extract::Json<ReasonReq>,
) -> ApiResult<JsonBody<TaskDto>> {
    let reason = body.reason.unwrap_or_default();
    Ok(Json(
        engine.tasks.resume(&ctx, task_id, reason).await?.into(),
    ))
}

#[tracing::instrument(skip_all, fields(task.id = %task_id))]
pub async fn retry_task(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path(task_id): extract::Path<Uuid>,
) -> ApiResult<JsonBody<TaskDto>> {
    Ok(Json(engine.tasks.retry(&ctx, task_id).await?.into()))
}

#[tracing::instrument(skip_all, fields(task.id = %task_id))]
pub async fn rename_task(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path(task_id): extract::Path<Uuid>,
    extract::Json(body): extract::Json<RenameReq>,
) -> ApiResult<JsonBody<TaskDto>> {
    let name = body.name.filter(|name| !name.is_empty());
    Ok(Json(engine.tasks.rename(&ctx, task_id, name).await?.into()))
}

#[tracing::instrument(skip_all, fields(task.id = %task_id))]
pub async fn get_notes(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path(task_id): extract::Path<Uuid>,
) -> ApiResult<JsonBody<NotesDto>> {
    let notes = engine.tasks.notes(&ctx, task_id).await?;
    Ok(Json(notes.map_or_else(NotesDto::empty, NotesDto::from)))
}

#[tracing::instrument(skip_all, fields(task.id = %task_id))]
pub async fn update_notes(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path(task_id): extract::Path<Uuid>,
    extract::Json(body): extract::Json<NotesReq>,
) -> ApiResult<JsonBody<NotesDto>> {
    let notes = engine.tasks.set_notes(&ctx, task_id, body.into()).await?;
    Ok(Json(notes.into()))
}

#[tracing::instrument(skip_all, fields(task.id = %task_id))]
pub async fn list_events(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path(task_id): extract::Path<Uuid>,
    extract::Query(page): extract::Query<PageParams>,
) -> ApiResult<JsonPage<EventDto>> {
    let events = engine.tasks.events(&ctx, task_id, page.into()).await?;
    Ok(Json(page_of(events)))
}

#[tracing::instrument(skip_all, fields(task.id = %task_id))]
pub async fn list_entries(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path(task_id): extract::Path<Uuid>,
    extract::Query(page): extract::Query<PageParams>,
) -> ApiResult<JsonPage<EntryDto>> {
    let entries = engine.tasks.entries(&ctx, task_id, page.into()).await?;
    Ok(Json(page_of(entries)))
}

#[tracing::instrument(skip_all, fields(task.id = %task_id, entry.id = %entry_id))]
pub async fn get_entry(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path((task_id, entry_id)): extract::Path<(Uuid, Uuid)>,
) -> ApiResult<JsonBody<EntryDto>> {
    Ok(Json(
        engine.tasks.entry(&ctx, task_id, entry_id).await?.into(),
    ))
}

#[tracing::instrument(skip_all, fields(task.id = %task_id))]
pub async fn list_wait_conditions(
    Extension(ctx): Caller,
    Extension(engine): Engine,
    extract::Path(task_id): extract::Path<Uuid>,
) -> ApiResult<JsonBody<Vec<WaitConditionDto>>> {
    let conditions = engine.tasks.wait_conditions(&ctx, task_id).await?;
    Ok(Json(
        conditions.into_iter().map(WaitConditionDto::from).collect(),
    ))
}

/// A route of a later phase. It is in the contract so that a client gets
/// a clear answer instead of `404`.
#[tracing::instrument(skip_all, fields(task.id = %task_id))]
pub async fn later_phase(
    extract::Path(task_id): extract::Path<Uuid>,
) -> ApiResult<JsonBody<TaskDto>> {
    Err(DomainError::not_available("route", "this operation").into())
}
