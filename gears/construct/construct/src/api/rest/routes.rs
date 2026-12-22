use crate::api::rest::types::{
    ConcreteAdminFacts, ConcreteErasure, ConcreteIntake, ConcreteProfile, ConcreteRecordForget,
    ConcreteReviewQueue, ConcreteSchema, ConcreteSettings, ConcreteSubjectControl,
};
use crate::api::rest::{dto, handlers};
use crate::domain::planner::manage::ManageFacts;
use axum::http::{StatusCode, header};
use axum::{Extension, Router};
use std::sync::Arc;
use toolkit::api::operation_builder::{
    CORE_GLOBAL_BASE_LICENSE_FEATURE, LicenseFeature, OperationBuilderODataExt as _,
};
use toolkit::api::{OpenApiRegistry, OperationBuilder};

const SUBJECT_SETTINGS_PATH: &str = "/construct/v1/subjects/{subject_id}/settings";
const SUBJECT_SETTINGS_TAG: &str = "Subject settings";
const SUBJECT_SCHEMA_PATH: &str = "/construct/v1/subjects/{subject_id}/schema";
const SUBJECT_SCHEMA_TAG: &str = "Profile schema";
const MANAGE_FACTS_PATH: &str = "/construct/v1/subjects/{subject_id}/facts/manage";
const SUBJECT_FACTS_TAG: &str = "Subject facts";
const PROFILE_PATH: &str = "/construct/v1/subjects/{subject_id}/profile";
const PROFILE_NODE_PATH: &str = "/construct/v1/subjects/{subject_id}/profile/nodes/{fact_id}";
const SUBJECT_FACTS_PATH: &str = "/construct/v1/subjects/{subject_id}/facts";
const SUBJECT_FACT_PATH: &str = "/construct/v1/subjects/{subject_id}/facts/{fact_id}";
const SUBJECT_EXPORT_PATH: &str = "/construct/v1/subjects/{subject_id}/export";
const ERASURE_PATH: &str = "/construct/v1/subjects/{subject_id}/erasure";
const ERASURE_TAG: &str = "Subject erasure";
const SUBJECT_REVIEWS_PATH: &str = "/construct/v1/subjects/{subject_id}/review-requests";
const OPEN_REVIEWS_PATH: &str = "/construct/v1/admin/review-requests";
const RESOLUTION_PATH: &str = "/construct/v1/admin/review-requests/{request_id}/resolution";
const REVIEW_TAG: &str = "Review requests";
const ADMIN_FACTS_PATH: &str = "/construct/v1/admin/subjects/{subject_id}/facts";
const ADMIN_FACT_PATH: &str = "/construct/v1/admin/subjects/{subject_id}/facts/{fact_id}";
const ADMIN_FACTS_TAG: &str = "Administrator facts";
const RECORD_FORGET_PATH: &str = "/construct/v1/records/forget";

struct License;

impl AsRef<str> for License {
    fn as_ref(&self) -> &'static str {
        CORE_GLOBAL_BASE_LICENSE_FEATURE
    }
}

impl LicenseFeature for License {}

/// @cpt-dod:cpt-cf-construct-dod-record-intake-route:p1
pub fn register_routes(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    intake: Arc<ConcreteIntake>,
    settings: Arc<ConcreteSettings>,
    profile: Arc<ConcreteProfile>,
) -> Router {
    // @cpt-begin:cpt-cf-construct-flow-record-intake-submit:p1:inst-submit-send
    let records = OperationBuilder::post("/construct/v1/records")
        .operation_id("construct.submit_record")
        .summary("Send one connector record")
        .description(
            "Take one connector record for the tenant named in `tenant`. The platform must \
             authorize the calling connector for that tenant. Answers 202 when the record is \
             received, 200 when it is a repeat, and 422 when it is refused; a refusal names the \
             record's type, the place in the record and the broken rule.",
        )
        .tag("Records")
        .authenticated()
        .require_license_features::<License>([])
        .query_param_typed("tenant", true, "Tenant the record is for", "string")
        .json_request::<dto::RecordRequest>(openapi, "One connector record")
        .handler(handlers::submit_record)
        .json_response_with_schema::<dto::RecordOutcomeDto>(
            openapi,
            StatusCode::ACCEPTED,
            "Record received",
        )
        .json_response_with_schema::<dto::RecordOutcomeDto>(
            openapi,
            StatusCode::OK,
            "Record is a repeat; nothing changes",
        )
        .standard_errors(openapi)
        .error_422(openapi)
        .error_503(openapi)
        .register(Router::new(), openapi);
    // @cpt-end:cpt-cf-construct-flow-record-intake-submit:p1:inst-submit-send

    // Every route about one subject answers with `no-store` and the
    // security headers, as the record route does.
    let mut subject = Router::new();

    // @cpt-begin:cpt-cf-construct-flow-subject-settings-view:p1:inst-view-send
    subject = OperationBuilder::get(SUBJECT_SETTINGS_PATH)
        .operation_id("construct.get_subject_settings")
        .summary("Read the subject's settings")
        .description(
            "Read the caller's own settings: whether personalization is on, and whether an \
             erasure is under way. A subject without stored settings has the tenant's default. \
             Another subject's settings are refused with 403.",
        )
        .tag(SUBJECT_SETTINGS_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("subject_id", "The subject: the caller's own subject id")
        .handler(handlers::get_subject_settings)
        .json_response_with_schema::<dto::SubjectSettingsDto>(
            openapi,
            StatusCode::OK,
            "The subject's settings",
        )
        .standard_errors(openapi)
        .register(subject, openapi);
    // @cpt-end:cpt-cf-construct-flow-subject-settings-view:p1:inst-view-send

    // @cpt-begin:cpt-cf-construct-flow-subject-settings-change:p1:inst-change-send
    subject = OperationBuilder::put(SUBJECT_SETTINGS_PATH)
        .operation_id("construct.put_subject_settings")
        .summary("Change the subject's settings")
        .description(
            "Turn personalization on or off for the caller. Applies from the next request. \
             An erasure under way is not ended by turning personalization on. Another \
             subject's settings are refused with 403.",
        )
        .tag(SUBJECT_SETTINGS_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("subject_id", "The subject: the caller's own subject id")
        .json_request::<dto::PutSubjectSettingsRequest>(openapi, "The new setting")
        .handler(handlers::put_subject_settings)
        .json_response_with_schema::<dto::SubjectSettingsDto>(
            openapi,
            StatusCode::OK,
            "The settings as stored",
        )
        .standard_errors(openapi)
        .error_422(openapi)
        .register(subject, openapi);
    // @cpt-end:cpt-cf-construct-flow-subject-settings-change:p1:inst-change-send

    // @cpt-begin:cpt-cf-construct-flow-profile-reader-read:p1:inst-profile-send
    subject = OperationBuilder::get(PROFILE_PATH)
        .operation_id("construct.get_profile")
        .summary("Read a subject's profile")
        .description(
            "Read the facts of a subject by category, for a caller the platform lets act for \
             the subject: the subject itself, or an application or agent acting for it. The \
             tenant is the caller's own, or the one named in `tenant`. A category the caller \
             may not read is not listed, like one without facts; nothing is listed while \
             personalization is off or an erasure is under way. A subject the caller may not \
             act for is answered with 404, like one that does not exist.",
        )
        .tag("Profiles")
        .authenticated()
        .require_license_features::<License>([])
        .path_param("subject_id", "The subject whose profile is read")
        .query_param_typed(
            "tenant",
            false,
            "Tenant of the subject, when not the caller's own",
            "string",
        )
        .handler(handlers::get_profile)
        .json_response_with_schema::<dto::ProfileDto>(
            openapi,
            StatusCode::OK,
            "The subject's profile by category",
        )
        .standard_errors(openapi)
        .error_503(openapi)
        .problem_response(
            openapi,
            StatusCode::NOT_IMPLEMENTED,
            "The deployment does not provide the profile read",
        )
        .register(subject, openapi);
    // @cpt-end:cpt-cf-construct-flow-profile-reader-read:p1:inst-profile-send

    subject = OperationBuilder::get(PROFILE_NODE_PATH)
        .operation_id("construct.get_profile_node")
        .summary("Read one node of a subject's profile")
        .description(
            "Read one node of the profile, for a caller the platform lets act for the subject: \
             the node, the nodes it owns, the nodes one link away grouped by link kind with the \
             fields of each link, and where it was learned from: the tools, with a count each. \
             Every node in the answer is of a kind the caller may read: a reader without the \
             permission for a kind sees no node of it, also not as a neighbour. A node the \
             caller may not read, or the subject does not have, is answered with 404.",
        )
        .tag("Profiles")
        .authenticated()
        .require_license_features::<License>([])
        .path_param("subject_id", "The subject whose profile is read")
        .path_param("fact_id", "The node's id, as the profile read gives it")
        .query_param_typed(
            "tenant",
            false,
            "Tenant of the subject, when not the caller's own",
            "string",
        )
        .handler(handlers::get_profile_node)
        .json_response_with_schema::<dto::ProfileNodeDto>(
            openapi,
            StatusCode::OK,
            "The node with what it owns, what it links to and where it was learned",
        )
        .standard_errors(openapi)
        .error_503(openapi)
        .problem_response(
            openapi,
            StatusCode::NOT_IMPLEMENTED,
            "The deployment does not provide the profile read",
        )
        .register(subject, openapi);

    router
        .merge(not_stored(records))
        .merge(not_stored(subject))
        .layer(Extension(intake))
        .layer(Extension(settings))
        .layer(Extension(profile))
}

/// Subject Control's routes: the subject's own facts, one fact, its delete,
/// and the export. Every answer is marked `no-store`.
///
/// @cpt-dod:cpt-cf-construct-dod-subject-control-view:p1
pub fn register_subject_control_routes(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    svc: Arc<ConcreteSubjectControl>,
) -> Router {
    // @cpt-begin:cpt-cf-construct-flow-subject-control-view:p1:inst-view-send
    let mut subject = OperationBuilder::get(SUBJECT_FACTS_PATH)
        .operation_id("construct.list_subject_facts")
        .summary("The subject's own facts")
        .description(
            "Every live fact of the caller, in every category, with who it came from. \
             Owner only: another subject answers 404. Personalization off and an erasure \
             under way do not hide anything here. Paged: `limit` (default 50, at most 200; \
             a larger value is cut to 200) and an opaque `cursor`. `$filter` and \
             `$orderby` over `fact_id`, `entity_kind`, `origin` and `stored_at`; the \
             default order is `stored_at desc`, and `fact_id` breaks ties. `version` is \
             the profile's version, to poll for changes.",
        )
        .tag(SUBJECT_FACTS_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("subject_id", "The caller's own subject id")
        .query_param_typed("limit", false, "Page size, at most 200", "integer")
        .query_param("cursor", false, "Cursor of the next page")
        .with_odata_filter::<crate::domain::subject_control::SubjectFactField>()
        .with_odata_orderby::<crate::domain::subject_control::SubjectFactField>()
        .handler(handlers::list_subject_facts)
        .json_response_with_schema::<dto::SubjectFactsPageDto>(
            openapi,
            StatusCode::OK,
            "A page of the subject's facts",
        )
        .standard_errors(openapi)
        .error_503(openapi)
        .problem_response(
            openapi,
            StatusCode::NOT_IMPLEMENTED,
            "The deployment does not provide subject control",
        )
        .register(Router::new(), openapi);
    // @cpt-end:cpt-cf-construct-flow-subject-control-view:p1:inst-view-send

    // @cpt-begin:cpt-cf-construct-flow-subject-control-fact:p1:inst-fact-send
    subject = OperationBuilder::get(SUBJECT_FACT_PATH)
        .operation_id("construct.get_subject_fact")
        .summary("One of the subject's own facts")
        .description(
            "One live fact of the caller, by its id. Owner only. Another subject, or a \
             fact the subject does not have, answers 404.",
        )
        .tag(SUBJECT_FACTS_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("subject_id", "The caller's own subject id")
        .path_param("fact_id", "The fact's id, as the facts list gives it")
        .handler(handlers::get_subject_fact)
        .json_response_with_schema::<dto::SubjectFactDto>(openapi, StatusCode::OK, "The fact")
        .standard_errors(openapi)
        .error_503(openapi)
        .problem_response(
            openapi,
            StatusCode::NOT_IMPLEMENTED,
            "The deployment does not provide subject control",
        )
        .register(subject, openapi);
    // @cpt-end:cpt-cf-construct-flow-subject-control-fact:p1:inst-fact-send

    // @cpt-begin:cpt-cf-construct-flow-subject-control-delete:p1:inst-delete-send
    subject = OperationBuilder::delete(SUBJECT_FACT_PATH)
        .operation_id("construct.delete_subject_fact")
        .summary("Delete one of the subject's own facts")
        .description(
            "Soft-deletes one live fact of the caller; it is not served from the next read. \
             The nodes the fact owns go with it, and the open review requests of the fact and \
             of those nodes close as deleted. Owner only. Another subject, or a fact the \
             subject does not have, answers 404, unless the delete closes a review request \
             an earlier delete left open: then it answers 204, whichever fact it names. 503 \
             when the profile kept changing while the delete was written, or when a review \
             request could not be closed; sending the delete again then closes it and \
             answers 204.",
        )
        .tag(SUBJECT_FACTS_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("subject_id", "The caller's own subject id")
        .path_param("fact_id", "The fact's id, as the facts list gives it")
        .handler(handlers::delete_subject_fact)
        .no_content_response(StatusCode::NO_CONTENT, "The fact is deleted")
        .standard_errors(openapi)
        .error_503(openapi)
        .problem_response(
            openapi,
            StatusCode::NOT_IMPLEMENTED,
            "The deployment does not provide subject control",
        )
        .register(subject, openapi);
    // @cpt-end:cpt-cf-construct-flow-subject-control-delete:p1:inst-delete-send

    // @cpt-begin:cpt-cf-construct-flow-subject-control-export:p1:inst-export-send
    subject = OperationBuilder::get(SUBJECT_EXPORT_PATH)
        .operation_id("construct.export_subject")
        .summary("Export a subject's data")
        .description(
            "All of a subject's data in the caller's tenant, as a JSON file: the settings, \
             every live fact with its origin, and every review request, open and closed. The links between facts are not part of it yet. For the data protection officer, under \
             the permission to export a subject's data; without it, 403. A subject \
             without data in the tenant exports empty, like one with no profile.",
        )
        .tag(SUBJECT_FACTS_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("subject_id", "The subject whose data is exported")
        .handler(handlers::export_subject)
        .json_response_with_schema::<dto::SubjectExportDto>(
            openapi,
            StatusCode::OK,
            "The subject's data, as an attachment",
        )
        .standard_errors(openapi)
        .error_503(openapi)
        .problem_response(
            openapi,
            StatusCode::NOT_IMPLEMENTED,
            "The deployment does not provide subject control",
        )
        .register(subject, openapi);
    // @cpt-end:cpt-cf-construct-flow-subject-control-export:p1:inst-export-send

    router.merge(not_stored(subject)).layer(Extension(svc))
}

/// The routes of a person's profile schema: read it and change it while the gear runs. Owner only; every answer is
/// marked `no-store`.
pub fn register_schema_routes(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    svc: Arc<ConcreteSchema>,
) -> Router {
    let mut schema = OperationBuilder::get(SUBJECT_SCHEMA_PATH)
        .operation_id("construct.get_subject_schema")
        .summary("Read a person's profile schema")
        .description(
            "The node kinds and link kinds the person's profile holds. A person whose host \
             changed nothing has the default schema (`version` 0); `version` counts the \
             changes made. Owner only: another \
             person's schema is refused with 403.",
        )
        .tag(SUBJECT_SCHEMA_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("subject_id", "The person: the caller's own subject id")
        .handler(handlers::get_subject_schema)
        .json_response_with_schema::<dto::SubjectSchemaDto>(
            openapi,
            StatusCode::OK,
            "The person's schema",
        )
        .standard_errors(openapi)
        .register(Router::new(), openapi);

    schema = OperationBuilder::patch(SUBJECT_SCHEMA_PATH)
        .operation_id("construct.patch_subject_schema")
        .summary("Change a person's profile schema")
        .description(
            "Add or remove node kinds, link kinds and their properties while the gear runs, at most 1 024 changes a request. \
             The changes are applied in order to a copy and checked as a whole: one that \
             breaks a rule (an invalid JSON schema, or one with a `$ref` that starts with `#`, a name already in use, a link to a kind \
             that does not exist, a kind graph storage refuses) refuses the request with 422 \
             and the schema does not change (any failure after the names it brought in were \
             charged, such as a refusal by graph storage or a lost race, leaves them charged to \
             the person). A change applies from the next message; a message being \
             planned finishes its plan with the schema it started with, and its write reads \
             the schema again. The types of an added kind are registered in graph storage in \
             this call. Removing a node kind forgets all its nodes, and closes the open review requests on them, after the new schema is \
             stored; they are hidden from every read from then on. When that removal fails \
             the answer is 503 and the schema is already changed: send an empty change \
             (`{\"changes\": []}`) or any other change that does not add the removed kind \
             back to finish it; sending the same removal again is refused, as the kind is gone. Owner only: another person's \
             schema is refused with 403.",
        )
        .tag(SUBJECT_SCHEMA_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("subject_id", "The person: the caller's own subject id")
        .json_request::<dto::PatchSubjectSchemaRequest>(openapi, "The changes")
        .handler(handlers::patch_subject_schema)
        .json_response_with_schema::<dto::SubjectSchemaDto>(
            openapi,
            StatusCode::OK,
            "The schema as stored",
        )
        .standard_errors(openapi)
        .error_422(openapi)
        .error_503(openapi)
        .register(schema, openapi);

    router.merge(not_stored(schema)).layer(Extension(svc))
}

/// The erasure route: the subject erases everything Construct holds about
/// it.
pub fn register_erasure_routes(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    svc: Arc<ConcreteErasure>,
) -> Router {
    // @cpt-begin:cpt-cf-construct-flow-erasure-request:p1:inst-request-send
    let erasure = OperationBuilder::post(ERASURE_PATH)
        .operation_id("construct.request_erasure")
        .summary("Erase everything about the subject")
        .description(
            "Erases everything Construct holds about the caller: its facts, its review \
             requests and the identities of its records. Personalization is turned off and \
             stays off, and from this answer on the profile read serves nothing about the \
             subject and no record or agent stores anything for it. The subject's own list \
             and export, and an administrator's read, still show its facts until the erasure \
             removes them. The erasure runs in the background; the \
             answer, 202, gives the settings with `erasure_in_progress`, and `GET .../settings` \
             shows it false once every step is done. A request while one is under way changes \
             nothing. Owner only: another subject answers 404. Audit events are not erased; \
             the Audit gear's retention period removes them.",
        )
        .tag(ERASURE_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("subject_id", "The caller's own subject id")
        .handler(handlers::request_erasure)
        .json_response_with_schema::<dto::SubjectSettingsDto>(
            openapi,
            StatusCode::ACCEPTED,
            "The erasure is under way",
        )
        .standard_errors(openapi)
        .error_503(openapi)
        .register(Router::new(), openapi);
    // @cpt-end:cpt-cf-construct-flow-erasure-request:p1:inst-request-send

    router.merge(not_stored(erasure)).layer(Extension(svc))
}

/// The route a connector forgets the records it sent by.
pub fn register_record_forget_route(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    svc: Arc<ConcreteRecordForget>,
) -> Router {
    // @cpt-begin:cpt-cf-construct-flow-record-intake-forget:p1:inst-forget-send
    let forget = OperationBuilder::post(RECORD_FORGET_PATH)
        .operation_id("construct.forget_records")
        .summary("Forget records the connector sent")
        .description(
            "Forgets 1 to 100 records the calling connector sent for the tenant named in `tenant`, each named by \
             the subject it was about and its provenance and version. The platform must authorize the connector \
             for that tenant. A fact whose value one of the forgotten records wrote leaves the profile, and so \
             does a fact that came only from them and that no person wrote, with the facts it owns when all of \
             them go too. Any other fact that names them, and every fact under review, stays and no longer lists \
             them. A record bears a fact out only when the planner names the fact again, which is best effort. \
             The links the records made go, and so do the records' identities, so the same record sent again is \
             processed again. Safe to repeat. A fact remembers the last 50 writes that touched it and keeps a \
             person's write before them, so a record older than those does not keep it. A link another record \
             states again after the first goes with the first. A record still waiting to be processed when the \
             call answers can store its facts afterwards. Answers 200 with how many facts were removed, how many \
             stay without the records, and how many stay under review; 503 when a write fails or may have landed, \
             a link that should go included, and then the identities of that subject and of the later ones stay, so a \
             repeat finishes the work.",
        )
        .tag("Records")
        .authenticated()
        .require_license_features::<License>([])
        .query_param_typed("tenant", true, "Tenant the records were sent for", "string")
        .json_request::<dto::ForgetRecordsRequest>(openapi, "The records to forget")
        .handler(handlers::forget_records)
        .json_response_with_schema::<dto::ForgottenDto>(
            openapi,
            StatusCode::OK,
            "The records are forgotten",
        )
        .standard_errors(openapi)
        .error_422(openapi)
        .error_503(openapi)
        .register(Router::new(), openapi);
    // @cpt-end:cpt-cf-construct-flow-record-intake-forget:p1:inst-forget-send

    router.merge(not_stored(forget)).layer(Extension(svc))
}

/// The Review Queue's routes: the subject's flag and list, and the
/// reviewers' list and resolution.
///
/// @cpt-dod:cpt-cf-construct-dod-review-queue-subject:p1
/// @cpt-dod:cpt-cf-construct-dod-review-queue-reviewer:p1
pub fn register_review_queue_routes(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    svc: Arc<ConcreteReviewQueue>,
) -> Router {
    // @cpt-begin:cpt-cf-construct-flow-review-queue-flag:p1:inst-flag-send
    let mut ops = OperationBuilder::post(SUBJECT_REVIEWS_PATH)
        .operation_id("construct.flag_subject_fact")
        .summary("Flag one of the subject's own facts as incorrect")
        .description(
            "Opens a review request on one live fact of the caller, with an optional comment \
             of at most 1000 characters. While it is open the fact is not served to \
             applications and agents, and no record or agent changes it; the subject still \
             sees it. Owner only: another subject, or a fact the subject does not have, \
             answers 404. A fact with an open request answers 409.",
        )
        .tag(REVIEW_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("subject_id", "The caller's own subject id")
        .json_request::<dto::FlagFactRequest>(openapi, "The fact and the comment")
        .handler(handlers::flag_fact)
        .json_response_with_schema::<dto::ReviewRequestDto>(
            openapi,
            StatusCode::CREATED,
            "The open review request",
        )
        .standard_errors(openapi)
        .error_503(openapi)
        .problem_response(
            openapi,
            StatusCode::NOT_IMPLEMENTED,
            "The deployment does not provide subject control",
        )
        .register(Router::new(), openapi);
    // @cpt-end:cpt-cf-construct-flow-review-queue-flag:p1:inst-flag-send

    ops = OperationBuilder::get(SUBJECT_REVIEWS_PATH)
        .operation_id("construct.list_subject_review_requests")
        .summary("The subject's own review requests")
        .description(
            "Every review request of the caller, open and closed, with its state and \
             outcome. Owner only: another subject answers 404. Paged: `limit` (default 50, \
             at most 200) and an opaque `cursor`. `$filter` and `$orderby` over `id`, \
             `fact_id`, `state`, `outcome` and `created_at`; the default order is \
             `created_at desc`, and `id` breaks ties.",
        )
        .tag(REVIEW_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("subject_id", "The caller's own subject id")
        .query_param_typed("limit", false, "Page size, at most 200", "integer")
        .query_param("cursor", false, "Cursor of the next page")
        .with_odata_filter::<crate::domain::review_queue::SubjectReviewField>()
        .with_odata_orderby::<crate::domain::review_queue::SubjectReviewField>()
        .handler(handlers::list_own_review_requests)
        .json_response_with_schema::<dto::ReviewRequestsPageDto>(
            openapi,
            StatusCode::OK,
            "A page of the subject's review requests",
        )
        .standard_errors(openapi)
        .error_503(openapi)
        .register(ops, openapi);

    ops = OperationBuilder::get(OPEN_REVIEWS_PATH)
        .operation_id("construct.list_open_review_requests")
        .summary("The tenant's open review requests")
        .description(
            "The open review requests of the caller's tenant, each with the flagged value, \
             for a caller with the permission to resolve review requests; without it, 403. \
             Paged: `limit` (default 50, at most 200) and an opaque `cursor`. `$filter` and \
             `$orderby` over `id`, `subject_id`, `fact_id`, `entity_kind` and `created_at`; \
             the default order is `created_at asc`, oldest first, and `id` breaks ties.",
        )
        .tag(REVIEW_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .query_param_typed("limit", false, "Page size, at most 200", "integer")
        .query_param("cursor", false, "Cursor of the next page")
        .with_odata_filter::<crate::domain::review_queue::OpenReviewField>()
        .with_odata_orderby::<crate::domain::review_queue::OpenReviewField>()
        .handler(handlers::list_open_review_requests)
        .json_response_with_schema::<dto::ReviewRequestsPageDto>(
            openapi,
            StatusCode::OK,
            "A page of the tenant's open review requests",
        )
        .standard_errors(openapi)
        .error_503(openapi)
        .register(ops, openapi);

    // @cpt-begin:cpt-cf-construct-flow-review-queue-resolve:p1:inst-resolve-send
    ops = OperationBuilder::post(RESOLUTION_PATH)
        .operation_id("construct.resolve_review_request")
        .summary("Resolve an open review request")
        .description(
            "Close an open review request of the caller's tenant as `rejected` (with a \
             `reason`), `deleted`, or `corrected` (with `property`, the fact's own property, \
             and its new `value`). A correction passes the sensitive-data checks and Admission \
             and replaces the fact in place; when they refuse it, 422 and the request stays \
             open. A correction of a fact that is gone closes the request as deleted. Needs \
             the permission to resolve review requests; without it, 403. An unknown \
             request answers 404, a closed one 409.",
        )
        .tag(REVIEW_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("request_id", "The review request")
        .json_request::<dto::ResolutionRequest>(openapi, "The outcome")
        .handler(handlers::resolve_review_request)
        .json_response_with_schema::<dto::ReviewRequestDto>(
            openapi,
            StatusCode::OK,
            "The closed review request",
        )
        .standard_errors(openapi)
        .error_422(openapi)
        .error_503(openapi)
        .problem_response(
            openapi,
            StatusCode::NOT_IMPLEMENTED,
            "The deployment does not provide corrections",
        )
        .register(ops, openapi);
    // @cpt-end:cpt-cf-construct-flow-review-queue-resolve:p1:inst-resolve-send

    router.merge(not_stored(ops)).layer(Extension(svc))
}

/// The administrator's routes on a subject's facts: read, add, edit and
/// delete, each under the permission to administer a subject's facts in the
/// caller's tenant.
///
/// @cpt-dod:cpt-cf-construct-dod-admin-facts-read:p2
/// @cpt-dod:cpt-cf-construct-dod-admin-facts-change:p2
/// @cpt-dod:cpt-cf-construct-dod-admin-facts-delete:p2
pub fn register_admin_facts_routes(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    svc: Arc<ConcreteAdminFacts>,
) -> Router {
    // @cpt-begin:cpt-cf-construct-flow-admin-facts-read:p2:inst-read-send
    let mut ops = OperationBuilder::get(ADMIN_FACTS_PATH)
        .operation_id("construct.admin_list_subject_facts")
        .summary("A subject's facts, for a tenant administrator")
        .description(
            "Every live fact of a subject in the caller's tenant, in every category, with \
             who it came from and its latest review request. Needs the permission to \
             administer a subject's facts; without it, 403. A subject of another tenant, or \
             without a profile, has no facts. Paged and filtered as the subject's own facts \
             list: `limit` (default 50, at most 200), `cursor`, and `$filter` and `$orderby` \
             over `fact_id`, `entity_kind`, `origin` and `stored_at`.",
        )
        .tag(ADMIN_FACTS_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("subject_id", "The subject")
        .query_param_typed("limit", false, "Page size, at most 200", "integer")
        .query_param("cursor", false, "Cursor of the next page")
        .with_odata_filter::<crate::domain::subject_control::SubjectFactField>()
        .with_odata_orderby::<crate::domain::subject_control::SubjectFactField>()
        .handler(handlers::admin_list_facts)
        .json_response_with_schema::<dto::SubjectFactsPageDto>(
            openapi,
            StatusCode::OK,
            "A page of the subject's facts",
        )
        .standard_errors(openapi)
        .error_503(openapi)
        .problem_response(
            openapi,
            StatusCode::NOT_IMPLEMENTED,
            "The deployment does not provide subject control",
        )
        .register(Router::new(), openapi);
    // @cpt-end:cpt-cf-construct-flow-admin-facts-read:p2:inst-read-send

    // @cpt-begin:cpt-cf-construct-flow-admin-facts-add:p2:inst-add-send
    ops = OperationBuilder::post(ADMIN_FACTS_PATH)
        .operation_id("construct.admin_add_subject_fact")
        .summary("Add a fact to a subject's profile")
        .description(
            "Adds one fact, a `property` of the person types and its `value`, with the \
             administrator as origin; a subject without a profile gets \
             one. The value passes the sensitive-data checks and Admission; when they refuse \
             it, or personalization is off for the subject, 422 names the reason and nothing \
             is stored. A value the subject holds already, or a second value of a one-valued \
             property, is 409 naming the fact that holds it. Needs the permission to \
             administer a subject's facts; without it, 403.",
        )
        .tag(ADMIN_FACTS_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("subject_id", "The subject")
        .json_request::<dto::AdminAddFactRequest>(
            openapi,
            "The property, its value and links to facts held already",
        )
        .handler(handlers::admin_add_fact)
        .json_response_with_schema::<dto::StoredFactDto>(
            openapi,
            StatusCode::CREATED,
            "The fact as stored",
        )
        .standard_errors(openapi)
        .error_422(openapi)
        .error_503(openapi)
        .problem_response(
            openapi,
            StatusCode::NOT_IMPLEMENTED,
            "The deployment does not store values set by hand",
        )
        .register(ops, openapi);
    // @cpt-end:cpt-cf-construct-flow-admin-facts-add:p2:inst-add-send

    // @cpt-begin:cpt-cf-construct-flow-admin-facts-edit:p2:inst-edit-send
    ops = OperationBuilder::put(ADMIN_FACT_PATH)
        .operation_id("construct.admin_edit_subject_fact")
        .summary("Edit a subject's fact")
        .description(
            "Stores a new value for the fact's own property in place of the fact, with the \
             administrator as origin; the fact keeps its id. An open review request on the \
             fact closes as corrected; while a reviewer resolves it, 409. When the edit was \
             stored but the request did not close, 409 with reason `WRITTEN_NOT_CLOSED`: the \
             fact has its new value already, so the edit is not sent again. The value passes \
             the sensitive-data checks and Admission; when they refuse it, 422 names the \
             reason, nothing is stored and a review request stays open. A fact the subject \
             does not have answers 404. Needs the permission to administer a subject's \
             facts; without it, 403.",
        )
        .tag(ADMIN_FACTS_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("subject_id", "The subject")
        .path_param("fact_id", "The fact's id, as the facts list gives it")
        .json_request::<dto::AdminFactRequest>(openapi, "The fact's property and its new value")
        .handler(handlers::admin_edit_fact)
        .json_response_with_schema::<dto::StoredFactDto>(
            openapi,
            StatusCode::OK,
            "The fact as stored, under its own id",
        )
        .standard_errors(openapi)
        .error_422(openapi)
        .error_503(openapi)
        .problem_response(
            openapi,
            StatusCode::NOT_IMPLEMENTED,
            "The deployment does not store values set by hand",
        )
        .register(ops, openapi);
    // @cpt-end:cpt-cf-construct-flow-admin-facts-edit:p2:inst-edit-send

    // @cpt-begin:cpt-cf-construct-flow-admin-facts-delete:p2:inst-delete-send
    ops = OperationBuilder::delete(ADMIN_FACT_PATH)
        .operation_id("construct.admin_delete_subject_fact")
        .summary("Delete a subject's fact")
        .description(
            "Soft-deletes one live fact as the subject's delete does, with the administrator \
             as origin; the nodes the fact owns go with it, and the open review requests of \
             the fact and of those nodes close as deleted, and while a reviewer resolves the \
             fact's request, 409. A fact the subject does not have answers 404, unless the \
             delete closes a review request an earlier delete left open: then it answers \
             204, whichever fact it names. 503 when the profile kept changing, or when a \
             review request could not be closed; sending the delete again then closes it. \
             Works while personalization is off. Needs the permission to administer a subject's facts; \
             without it, 403.",
        )
        .tag(ADMIN_FACTS_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("subject_id", "The subject")
        .path_param("fact_id", "The fact's id, as the facts list gives it")
        .handler(handlers::admin_delete_fact)
        .no_content_response(StatusCode::NO_CONTENT, "The fact is deleted")
        .standard_errors(openapi)
        .error_503(openapi)
        .problem_response(
            openapi,
            StatusCode::NOT_IMPLEMENTED,
            "The deployment does not provide subject control",
        )
        .register(ops, openapi);
    // @cpt-end:cpt-cf-construct-flow-admin-facts-delete:p2:inst-delete-send

    router.merge(not_stored(ops)).layer(Extension(svc))
}

/// The synchronous manage-facts route. The gear always registers it; without record processing it answers 501.
///
/// @cpt-dod:cpt-cf-construct-dod-planner-manage-route:p1
pub fn register_manage_route(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    manage: Arc<ManageFacts>,
) -> Router {
    let facts = OperationBuilder::post(MANAGE_FACTS_PATH)
        .operation_id("construct.manage_facts")
        .summary("Store what the subject told an agent")
        .description(
            "Decide how what the subject told an agent changes the subject's profile, store it, and answer what \
             changed, or why nothing was stored. The recent conversation only shows what the message refers to. \
             The caller is the subject itself, or an application or agent the platform lets manage the subject's \
             facts. The tenant is the caller's own, or the one named in `tenant`. A subject the caller may not act \
             for answers 404, like one that does not exist.",
        )
        .tag(SUBJECT_FACTS_TAG)
        .authenticated()
        .require_license_features::<License>([])
        .path_param("subject_id", "The subject whose facts change")
        .query_param_typed(
            "tenant",
            false,
            "Tenant of the subject, when not the caller's own",
            "string",
        )
        .json_request::<dto::ManageFactsRequest>(openapi, "What the subject said")
        .handler(handlers::manage_facts)
        .json_response_with_schema::<dto::ManageFactsResponse>(
            openapi,
            StatusCode::OK,
            "What was stored, or why nothing was",
        )
        .standard_errors(openapi)
        .error_503(openapi)
        .problem_response(
            openapi,
            StatusCode::NOT_IMPLEMENTED,
            "The deployment does not provide manage-facts",
        )
        .register(Router::new(), openapi);
    router.merge(not_stored(facts)).layer(Extension(manage))
}

/// `routes` with every answer, errors included, marked
/// `Cache-Control: no-store`, so no proxy or browser cache keeps one
/// subject's data, and with the response headers OWASP names for a JSON API:
/// no content sniffing, no framing, no content to run, no referrer, no
/// browser features, no cross-origin embedding, no cross-domain policy files
/// and no DNS prefetch. HSTS belongs to the TLS ingress. Every route
/// Construct registers gets the layer, and only they do: the router they are
/// merged into holds other gears' routes too.
fn not_stored(routes: Router) -> Router {
    routes.layer(axum::middleware::map_response(
        |mut response: axum::response::Response| async move {
            let headers = response.headers_mut();
            for (name, value) in [
                (header::CACHE_CONTROL, "no-store"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                (header::X_FRAME_OPTIONS, "DENY"),
                (
                    header::CONTENT_SECURITY_POLICY,
                    "default-src 'none'; frame-ancestors 'none'",
                ),
                (header::REFERRER_POLICY, "no-referrer"),
                (
                    header::HeaderName::from_static("permissions-policy"),
                    "camera=(), microphone=(), geolocation=(), interest-cohort=()",
                ),
                (
                    header::HeaderName::from_static("cross-origin-resource-policy"),
                    "same-origin",
                ),
                (
                    header::HeaderName::from_static("x-permitted-cross-domain-policies"),
                    "none",
                ),
                (header::X_DNS_PREFETCH_CONTROL, "off"),
            ] {
                headers.insert(name, header::HeaderValue::from_static(value));
            }
            response
        },
    ))
}
