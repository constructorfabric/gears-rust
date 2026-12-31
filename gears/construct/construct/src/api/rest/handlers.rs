use std::sync::Arc;

use axum::extract::Extension;
use toolkit::api::canonical_prelude::*;
use toolkit::api::odata::OData;
use toolkit::api::rest::extract::{Json, Path, Query};
use toolkit_security::SecurityContext;
use tracing::Instrument as _;
use uuid::Uuid;

use crate::api::rest::error::{
    bad_fact_body, bad_resolution, bad_text, for_admin_facts, for_export, for_facts,
    for_record_forget, for_rest, for_reviews, for_schema, for_settings, no_such_fact, too_long,
};
use crate::api::rest::types::{
    ConcreteAdminFacts, ConcreteErasure, ConcreteIntake, ConcreteProfile, ConcreteRecordForget,
    ConcreteReviewQueue, ConcreteSchema, ConcreteSettings, ConcreteSubjectControl,
};
use crate::domain::plan::NodeKey;
use crate::domain::planner::manage::ManageFacts;
use crate::domain::record_intake::IntakeOutcome;
use crate::domain::review_queue::{Resolution, ReviewText};

use super::dto::{
    AdminAddFactRequest, AdminFactRequest, FlagFactRequest, ForgetRecordsRequest, ForgottenDto,
    ManageFactsRequest, ManageFactsResponse, PatchSubjectSchemaRequest, ProfileDto, ProfileNodeDto,
    PutSubjectSettingsRequest, RecordOutcomeDto, RecordQuery, RecordRequest, ResolutionRequest,
    ReviewRequestDto, ReviewRequestsPageDto, StoredFactDto, SubjectExportDto, SubjectFactDto,
    SubjectFactsPageDto, SubjectSchemaDto, SubjectSettingsDto, TenantQuery,
};

/// The answer's status: 202 for a received record, which is processed later,
/// and 200 for a repeat, which changes nothing.
fn status_of(outcome: IntakeOutcome) -> StatusCode {
    match outcome {
        IntakeOutcome::Received => StatusCode::ACCEPTED,
        IntakeOutcome::Repeat => StatusCode::OK,
    }
}

/// @cpt-dod:cpt-cf-construct-dod-record-intake-route:p1
pub async fn submit_record(
    // @cpt-begin:cpt-cf-construct-flow-record-intake-submit:p1:inst-submit-parse
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteIntake>>,
    Query(query): Query<RecordQuery>,
    Json(RecordRequest(record)): Json<RecordRequest>,
    // @cpt-end:cpt-cf-construct-flow-record-intake-submit:p1:inst-submit-parse
) -> ApiResult<impl IntoResponse> {
    // The error is mapped, and so logged, inside this span, so the log names
    // the connector and the tenant it sent the record for.
    let span = tracing::info_span!(
        "record_intake",
        tenant_id = %query.tenant,
        connector = %ctx.subject_id()
    );
    let outcome = async {
        svc.submit(&ctx, query.tenant, record)
            .await
            .map_err(for_rest)
    }
    .instrument(span)
    .await?;
    // @cpt-begin:cpt-cf-construct-flow-record-intake-submit:p1:inst-submit-answer
    Ok((status_of(outcome), Json(RecordOutcomeDto::from(outcome))))
    // @cpt-end:cpt-cf-construct-flow-record-intake-submit:p1:inst-submit-answer
}

/// Forgets records the calling connector sent for the named tenant, and answers how many facts were removed, how
/// many stay without the records, and how many stay under review.
///
/// @cpt-dod:cpt-cf-construct-dod-record-intake-forget:p1
pub async fn forget_records(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteRecordForget>>,
    Query(query): Query<RecordQuery>,
    Json(request): Json<ForgetRecordsRequest>,
) -> ApiResult<impl IntoResponse> {
    let records: Vec<_> = request.records.into_iter().map(Into::into).collect();
    let span = tracing::info_span!(
        "record_forget",
        tenant_id = %query.tenant,
        connector = %ctx.subject_id(),
        records = records.len()
    );
    let forgotten = async {
        svc.forget(&ctx, query.tenant, &records)
            .await
            .map_err(for_record_forget)
    }
    .instrument(span.clone())
    .await?;
    span.in_scope(|| {
        tracing::info!(
            removed = forgotten.removed,
            kept = forgotten.kept,
            under_review = forgotten.under_review,
            "construct records forgotten"
        );
    });
    Ok(Json(ForgottenDto::from(forgotten)))
}

/// @cpt-dod:cpt-cf-construct-dod-subject-settings-routes:p1
pub async fn get_subject_settings(
    // @cpt-begin:cpt-cf-construct-flow-subject-settings-view:p1:inst-view-parse
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteSettings>>,
    Path(subject_id): Path<Uuid>,
    // @cpt-end:cpt-cf-construct-flow-subject-settings-view:p1:inst-view-parse
) -> ApiResult<impl IntoResponse> {
    let settings = svc
        .owner_settings(&ctx, subject_id)
        .await
        .map_err(for_settings)?;
    // @cpt-begin:cpt-cf-construct-flow-subject-settings-view:p1:inst-view-return
    Ok(Json(SubjectSettingsDto::new(subject_id, settings)))
    // @cpt-end:cpt-cf-construct-flow-subject-settings-view:p1:inst-view-return
}

/// Reads a person's profile schema. Owner only.
pub async fn get_subject_schema(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteSchema>>,
    Path(subject_id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let view = svc.schema(&ctx, subject_id).await.map_err(for_schema)?;
    Ok(Json(SubjectSchemaDto::new(subject_id, view)))
}

pub async fn patch_subject_schema(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteSchema>>,
    Path(subject_id): Path<Uuid>,
    Json(req): Json<PatchSubjectSchemaRequest>,
) -> ApiResult<impl IntoResponse> {
    let view = svc
        .change(&ctx, subject_id, &req.changes)
        .await
        .map_err(for_schema)?;
    Ok(Json(SubjectSchemaDto::new(subject_id, view)))
}

pub async fn put_subject_settings(
    // @cpt-begin:cpt-cf-construct-flow-subject-settings-change:p1:inst-change-parse
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteSettings>>,
    Path(subject_id): Path<Uuid>,
    Json(req): Json<PutSubjectSettingsRequest>,
    // @cpt-end:cpt-cf-construct-flow-subject-settings-change:p1:inst-change-parse
) -> ApiResult<impl IntoResponse> {
    let settings = svc
        .set_personalization(&ctx, subject_id, req.personalization_enabled)
        .await
        .map_err(for_settings)?;
    // @cpt-begin:cpt-cf-construct-flow-subject-settings-change:p1:inst-change-return
    Ok(Json(SubjectSettingsDto::new(subject_id, settings)))
    // @cpt-end:cpt-cf-construct-flow-subject-settings-change:p1:inst-change-return
}

/// Plans what the subject told an agent, stores it and answers what changed.
/// A field past its limit answers 400 before any model call.
///
/// @cpt-dod:cpt-cf-construct-dod-planner-manage-route:p1
pub async fn manage_facts(
    Extension(ctx): Extension<SecurityContext>,
    Extension(manage): Extension<Arc<ManageFacts>>,
    Path(subject_id): Path<Uuid>,
    Query(query): Query<TenantQuery>,
    Json(req): Json<ManageFactsRequest>,
) -> ApiResult<impl IntoResponse> {
    if let Some((field, limit)) = req.field_past_its_limit() {
        return Err(too_long(field, limit));
    }
    // The error is mapped, and so logged, inside this span, so the log names
    // the caller, the subject and the tenant.
    let span = tracing::info_span!(
        "manage_facts",
        %subject_id,
        caller = %ctx.subject_id(),
        tenant_id = %ManageFacts::tenant_of(&ctx, query.tenant)
    );
    let managed = async {
        manage
            .manage(
                &ctx,
                query.tenant,
                subject_id,
                req.message,
                req.conversation,
            )
            .await
            .map_err(|error| for_facts(error, subject_id))
    }
    .instrument(span)
    .await?;
    Ok(Json(ManageFactsResponse::from(managed)))
}

/// @cpt-dod:cpt-cf-construct-dod-profile-reader-route:p1
pub async fn get_profile(
    // @cpt-begin:cpt-cf-construct-flow-profile-reader-read:p1:inst-profile-parse
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteProfile>>,
    Path(subject_id): Path<Uuid>,
    Query(query): Query<TenantQuery>,
    // @cpt-end:cpt-cf-construct-flow-profile-reader-read:p1:inst-profile-parse
) -> ApiResult<impl IntoResponse> {
    // @cpt-begin:cpt-cf-construct-flow-profile-reader-read:p1:inst-profile-serve
    // The error is mapped, and so logged, inside this span, so the log names
    // the caller, the subject and the tenant.
    let tenant = ConcreteProfile::tenant_of(&ctx, query.tenant);
    let span = tracing::info_span!(
        "profile_read",
        %subject_id,
        caller = %ctx.subject_id(),
        tenant_id = %tenant
    );
    let profile = async {
        svc.read(&ctx, query.tenant, subject_id)
            .await
            .map_err(CanonicalError::from)
    }
    .instrument(span)
    .await?;
    // @cpt-end:cpt-cf-construct-flow-profile-reader-read:p1:inst-profile-serve
    // @cpt-begin:cpt-cf-construct-flow-profile-reader-read:p1:inst-profile-return
    Ok(Json(ProfileDto::from(profile)))
    // @cpt-end:cpt-cf-construct-flow-profile-reader-read:p1:inst-profile-return
}

/// One node of the subject's profile, with what it owns, what it links to and where it was learned.
pub async fn get_profile_node(
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteProfile>>,
    Path((subject_id, fact_id)): Path<(Uuid, String)>,
    Query(query): Query<TenantQuery>,
) -> ApiResult<impl IntoResponse> {
    let node = fact_key(subject_id, fact_id)?;
    let tenant = ConcreteProfile::tenant_of(&ctx, query.tenant);
    let span = tracing::info_span!(
        "profile_node_read",
        %subject_id,
        caller = %ctx.subject_id(),
        tenant_id = %tenant
    );
    let details = async {
        svc.read_node(&ctx, query.tenant, subject_id, &node)
            .await
            .map_err(CanonicalError::from)
    }
    .instrument(span)
    .await?;
    Ok(Json(ProfileNodeDto::from(details)))
}

/// The longest fact id the routes take; a graph node key is far shorter.
const MAX_FACT_ID_CHARS: usize = 200;

/// The fact id in the path, when it has the shape of a graph node key:
/// letters, digits, `:`, `-`, `_` and `.`, at most [`MAX_FACT_ID_CHARS`].
/// Anything else is no fact of the subject's, and never reaches the log.
fn fact_key(subject_id: Uuid, raw: String) -> Result<NodeKey, CanonicalError> {
    let plausible = (1..=MAX_FACT_ID_CHARS).contains(&raw.len())
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-' | b'_' | b'.'));
    if plausible {
        Ok(NodeKey(raw))
    } else {
        tracing::warn!(len = raw.len(), "construct subject fact id malformed");
        Err(no_such_fact(subject_id))
    }
}

/// A span of `feature`'s `name` operation that names who asked for which
/// subject, for the error mapped and logged in it.
fn operation_span(
    feature: &'static str,
    name: &'static str,
    ctx: &SecurityContext,
    subject_id: Uuid,
) -> tracing::Span {
    tracing::info_span!(
        "subject_operation",
        feature,
        operation = name,
        %subject_id,
        caller = %ctx.subject_id(),
        tenant_id = %ctx.subject_tenant_id()
    )
}

/// @cpt-dod:cpt-cf-construct-dod-subject-control-view:p1
pub async fn list_subject_facts(
    // @cpt-begin:cpt-cf-construct-flow-subject-control-view:p1:inst-view-parse
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteSubjectControl>>,
    Path(subject_id): Path<Uuid>,
    OData(query): OData,
    // @cpt-end:cpt-cf-construct-flow-subject-control-view:p1:inst-view-parse
) -> ApiResult<Json<SubjectFactsPageDto>> {
    let page = async {
        svc.view(&ctx, subject_id, &query)
            .await
            .map_err(|e| for_facts(e, subject_id))
    }
    .instrument(operation_span("subject_control", "view", &ctx, subject_id))
    .await?;
    // @cpt-begin:cpt-cf-construct-flow-subject-control-view:p1:inst-view-return
    Ok(Json(SubjectFactsPageDto::from(page)))
    // @cpt-end:cpt-cf-construct-flow-subject-control-view:p1:inst-view-return
}

pub async fn get_subject_fact(
    // @cpt-begin:cpt-cf-construct-flow-subject-control-fact:p1:inst-fact-parse
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteSubjectControl>>,
    Path((subject_id, fact_id)): Path<(Uuid, String)>,
    // @cpt-end:cpt-cf-construct-flow-subject-control-fact:p1:inst-fact-parse
) -> ApiResult<Json<SubjectFactDto>> {
    let fact = async {
        let fact_id = fact_key(subject_id, fact_id)?;
        svc.fact(&ctx, subject_id, &fact_id)
            .await
            .map_err(|e| for_facts(e, subject_id))
    }
    .instrument(operation_span(
        "subject_control",
        "read_fact",
        &ctx,
        subject_id,
    ))
    .await?;
    // @cpt-begin:cpt-cf-construct-flow-subject-control-fact:p1:inst-fact-return
    Ok(Json(SubjectFactDto::from(fact)))
    // @cpt-end:cpt-cf-construct-flow-subject-control-fact:p1:inst-fact-return
}

/// @cpt-dod:cpt-cf-construct-dod-subject-control-delete:p1
pub async fn delete_subject_fact(
    // @cpt-begin:cpt-cf-construct-flow-subject-control-delete:p1:inst-delete-parse
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteSubjectControl>>,
    Path((subject_id, fact_id)): Path<(Uuid, String)>,
    // @cpt-end:cpt-cf-construct-flow-subject-control-delete:p1:inst-delete-parse
) -> ApiResult<StatusCode> {
    async {
        let fact_id = fact_key(subject_id, fact_id)?;
        svc.delete(&ctx, subject_id, &fact_id)
            .await
            .map_err(|e| for_facts(e, subject_id))
    }
    .instrument(operation_span(
        "subject_control",
        "delete_fact",
        &ctx,
        subject_id,
    ))
    .await?;
    // @cpt-begin:cpt-cf-construct-flow-subject-control-delete:p1:inst-delete-return
    Ok(StatusCode::NO_CONTENT)
    // @cpt-end:cpt-cf-construct-flow-subject-control-delete:p1:inst-delete-return
}

/// @cpt-dod:cpt-cf-construct-dod-subject-control-export:p1
pub async fn export_subject(
    // @cpt-begin:cpt-cf-construct-flow-subject-control-export:p1:inst-export-parse
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteSubjectControl>>,
    Path(subject_id): Path<Uuid>,
    // @cpt-end:cpt-cf-construct-flow-subject-control-export:p1:inst-export-parse
) -> ApiResult<impl IntoResponse> {
    let export = async { svc.export(&ctx, subject_id).await.map_err(for_export) }
        .instrument(operation_span(
            "subject_control",
            "export",
            &ctx,
            subject_id,
        ))
        .await?;
    // @cpt-begin:cpt-cf-construct-flow-subject-control-export:p1:inst-export-return
    let disposition = format!("attachment; filename=\"subject-{subject_id}.json\"");
    Ok((
        [(axum::http::header::CONTENT_DISPOSITION, disposition)],
        Json(SubjectExportDto::new(
            export,
            time::OffsetDateTime::now_utc(),
        )),
    ))
    // @cpt-end:cpt-cf-construct-flow-subject-control-export:p1:inst-export-return
}

/// @cpt-dod:cpt-cf-construct-dod-review-queue-subject:p1
pub async fn flag_fact(
    // @cpt-begin:cpt-cf-construct-flow-review-queue-flag:p1:inst-flag-parse
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteReviewQueue>>,
    Path(subject_id): Path<Uuid>,
    Json(body): Json<FlagFactRequest>,
    // @cpt-end:cpt-cf-construct-flow-review-queue-flag:p1:inst-flag-parse
) -> ApiResult<impl IntoResponse> {
    let request = async {
        let fact_id = fact_key(subject_id, body.fact_id)?;
        let comment =
            ReviewText::optional(body.comment).map_err(|rule| bad_text("comment", rule))?;
        svc.flag(&ctx, subject_id, &fact_id, comment)
            .await
            .map_err(|e| for_facts(e, subject_id))
    }
    .instrument(operation_span(
        "subject_control",
        "flag_fact",
        &ctx,
        subject_id,
    ))
    .await?;
    Ok((StatusCode::CREATED, Json(ReviewRequestDto::from(request))))
}

pub async fn list_own_review_requests(
    // @cpt-begin:cpt-cf-construct-flow-review-queue-list-own:p1:inst-own-send
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteReviewQueue>>,
    Path(subject_id): Path<Uuid>,
    OData(query): OData,
    // @cpt-end:cpt-cf-construct-flow-review-queue-list-own:p1:inst-own-send
) -> ApiResult<Json<ReviewRequestsPageDto>> {
    let page = async {
        svc.own_requests(&ctx, subject_id, &query)
            .await
            .map_err(|e| for_facts(e, subject_id))
    }
    .instrument(operation_span(
        "subject_control",
        "list_review_requests",
        &ctx,
        subject_id,
    ))
    .await?;
    // @cpt-begin:cpt-cf-construct-flow-review-queue-list-own:p1:inst-own-return
    Ok(Json(ReviewRequestsPageDto::from(page)))
    // @cpt-end:cpt-cf-construct-flow-review-queue-list-own:p1:inst-own-return
}

/// A span that names the reviewer, and the request it resolves, for the
/// error mapped and logged in it.
fn review_span(
    name: &'static str,
    ctx: &SecurityContext,
    request_id: Option<Uuid>,
) -> tracing::Span {
    tracing::info_span!(
        "review_queue",
        operation = name,
        caller = %ctx.subject_id(),
        tenant_id = %ctx.subject_tenant_id(),
        request_id = request_id.map(tracing::field::display)
    )
}

/// @cpt-dod:cpt-cf-construct-dod-review-queue-reviewer:p1
pub async fn list_open_review_requests(
    // @cpt-begin:cpt-cf-construct-flow-review-queue-list-open:p1:inst-open-send
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteReviewQueue>>,
    OData(query): OData,
    // @cpt-end:cpt-cf-construct-flow-review-queue-list-open:p1:inst-open-send
) -> ApiResult<Json<ReviewRequestsPageDto>> {
    let page = async { svc.open_requests(&ctx, &query).await.map_err(for_reviews) }
        .instrument(review_span("list_open", &ctx, None))
        .await?;
    // @cpt-begin:cpt-cf-construct-flow-review-queue-list-open:p1:inst-open-return
    Ok(Json(ReviewRequestsPageDto::from(page)))
    // @cpt-end:cpt-cf-construct-flow-review-queue-list-open:p1:inst-open-return
}

pub async fn resolve_review_request(
    // @cpt-begin:cpt-cf-construct-flow-review-queue-resolve:p1:inst-resolve-parse
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteReviewQueue>>,
    Path(request_id): Path<Uuid>,
    Json(body): Json<ResolutionRequest>,
    // @cpt-end:cpt-cf-construct-flow-review-queue-resolve:p1:inst-resolve-parse
) -> ApiResult<Json<ReviewRequestDto>> {
    let request = async {
        let resolution = Resolution::try_from(body).map_err(|mistake| bad_resolution(&mistake))?;
        svc.resolve(&ctx, request_id, resolution)
            .await
            .map_err(for_reviews)
    }
    .instrument(review_span("resolve", &ctx, Some(request_id)))
    .await?;
    Ok(Json(ReviewRequestDto::from(request)))
}

/// @cpt-dod:cpt-cf-construct-dod-admin-facts-read:p2
pub async fn admin_list_facts(
    // @cpt-begin:cpt-cf-construct-flow-admin-facts-read:p2:inst-read-parse
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteAdminFacts>>,
    Path(subject_id): Path<Uuid>,
    OData(query): OData,
    // @cpt-end:cpt-cf-construct-flow-admin-facts-read:p2:inst-read-parse
) -> ApiResult<Json<SubjectFactsPageDto>> {
    let page = async {
        svc.read(&ctx, subject_id, &query)
            .await
            .map_err(|e| for_admin_facts(e, subject_id))
    }
    .instrument(operation_span("admin_facts", "read", &ctx, subject_id))
    .await?;
    // @cpt-begin:cpt-cf-construct-flow-admin-facts-read:p2:inst-read-return
    Ok(Json(SubjectFactsPageDto::from(page)))
    // @cpt-end:cpt-cf-construct-flow-admin-facts-read:p2:inst-read-return
}

/// @cpt-dod:cpt-cf-construct-dod-admin-facts-change:p2
pub async fn admin_add_fact(
    // @cpt-begin:cpt-cf-construct-flow-admin-facts-add:p2:inst-add-parse
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteAdminFacts>>,
    Path(subject_id): Path<Uuid>,
    Json(body): Json<AdminAddFactRequest>,
    // @cpt-end:cpt-cf-construct-flow-admin-facts-add:p2:inst-add-parse
) -> ApiResult<impl IntoResponse> {
    let fact = async {
        let (property, value, owner, links) = body
            .into_parts()
            .map_err(|mistake| bad_fact_body(&mistake))?;
        let owner = owner.map(|raw| fact_key(subject_id, raw)).transpose()?;
        let links = links
            .into_iter()
            .map(|link| Ok((link.kind, fact_key(subject_id, link.to)?)))
            .collect::<Result<Vec<_>, CanonicalError>>()?;
        svc.add(&ctx, subject_id, &property, &value, owner.as_ref(), &links)
            .await
            .map_err(|e| for_admin_facts(e, subject_id))
    }
    .instrument(operation_span("admin_facts", "add", &ctx, subject_id))
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(StoredFactDto::administrator(fact)),
    ))
}

pub async fn admin_edit_fact(
    // @cpt-begin:cpt-cf-construct-flow-admin-facts-edit:p2:inst-edit-parse
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteAdminFacts>>,
    Path((subject_id, fact_id)): Path<(Uuid, String)>,
    Json(body): Json<AdminFactRequest>,
    // @cpt-end:cpt-cf-construct-flow-admin-facts-edit:p2:inst-edit-parse
) -> ApiResult<Json<StoredFactDto>> {
    let fact = async {
        let fact_id = fact_key(subject_id, fact_id)?;
        let (property, value) = body
            .into_property()
            .map_err(|mistake| bad_fact_body(&mistake))?;
        svc.edit(&ctx, subject_id, &fact_id, &property, &value)
            .await
            .map_err(|e| for_admin_facts(e, subject_id))
    }
    .instrument(operation_span("admin_facts", "edit", &ctx, subject_id))
    .await?;
    Ok(Json(StoredFactDto::administrator(fact)))
}

/// @cpt-dod:cpt-cf-construct-dod-admin-facts-delete:p2
pub async fn admin_delete_fact(
    // @cpt-begin:cpt-cf-construct-flow-admin-facts-delete:p2:inst-delete-parse
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteAdminFacts>>,
    Path((subject_id, fact_id)): Path<(Uuid, String)>,
    // @cpt-end:cpt-cf-construct-flow-admin-facts-delete:p2:inst-delete-parse
) -> ApiResult<StatusCode> {
    async {
        let fact_id = fact_key(subject_id, fact_id)?;
        svc.delete(&ctx, subject_id, &fact_id)
            .await
            .map_err(|e| for_admin_facts(e, subject_id))
    }
    .instrument(operation_span("admin_facts", "delete", &ctx, subject_id))
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// @cpt-dod:cpt-cf-construct-dod-erasure-request:p1
pub async fn request_erasure(
    // @cpt-begin:cpt-cf-construct-flow-erasure-request:p1:inst-request-parse
    Extension(ctx): Extension<SecurityContext>,
    Extension(svc): Extension<Arc<ConcreteErasure>>,
    Path(subject_id): Path<Uuid>,
    // @cpt-end:cpt-cf-construct-flow-erasure-request:p1:inst-request-parse
) -> ApiResult<impl IntoResponse> {
    let settings = async {
        svc.request(&ctx, subject_id)
            .await
            .map_err(|e| for_facts(e, subject_id))
    }
    .instrument(operation_span(
        "erasure",
        "request_erasure",
        &ctx,
        subject_id,
    ))
    .await?;
    // @cpt-begin:cpt-cf-construct-flow-erasure-request:p1:inst-request-return
    Ok((
        StatusCode::ACCEPTED,
        Json(SubjectSettingsDto::new(subject_id, settings)),
    ))
    // @cpt-end:cpt-cf-construct-flow-erasure-request:p1:inst-request-return
}
