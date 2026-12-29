//! Control-plane route registration via `OperationBuilder`. JSON-only: file bytes
//! move over signed URLs against the sidecar.

use std::sync::Arc;

use axum::Router;
use http::StatusCode;
use toolkit::api::OpenApiRegistry;
use toolkit::api::operation_builder::{
    AuthState, HandlerSlot, LicenseFeature, LicenseState, OperationBuilder,
};
use toolkit_gts::gts_id;

use super::dto;
use super::handlers;
use crate::domain::multipart_service::MultipartService;
use crate::domain::policy_service::PolicyService;
use crate::domain::service::FileService;
use crate::infra::signed_url::Verifier;

const API_TAG: &str = "File Storage";
const BASE: &str = "/api/file-storage/v1";

pub(crate) struct License;

impl AsRef<str> for License {
    fn as_ref(&self) -> &'static str {
        gts_id!("cf.core.lic.feat.v1~cf.core.global.base.v1")
    }
}

impl LicenseFeature for License {}

/// Description of a cursor-paginated listing; `order` is its canonical order.
fn listing_description(order: &str) -> String {
    format!(
        "Keyset pagination in either direction: `limit` and the \
         opaque `cursor` from the previous page's `page_info.next_cursor` or \
         `page_info.prev_cursor`. The response carries `next_cursor` and `prev_cursor`. Canonical order is \
         `{order}` -- see docs/api.md. `$top` and `$skiptoken` are synonyms of \
         `limit` and `cursor`; `$filter`, `$orderby`, `$select` and every other `$` parameter are \
         rejected with 400."
    )
}

/// The page parameters every listing declares; the `OData` extractor also binds their
/// `$top`/`$skiptoken` spellings.
trait PageParams {
    fn page_params(self) -> Self;
}

impl<H, R, S, A, L> PageParams for OperationBuilder<H, R, S, A, L>
where
    H: HandlerSlot<S>,
    A: AuthState,
    L: LicenseState,
{
    fn page_params(self) -> Self {
        self.query_param_typed(
            "limit",
            false,
            "Page size, capped at the configured maximum; alias `$top`",
            "integer",
        )
        .query_param(
            "cursor",
            false,
            "Opaque continuation token from the previous page; alias `$skiptoken`",
        )
    }
}

/// Register all file-storage control-plane routes and attach the services.
#[allow(clippy::needless_pass_by_value, clippy::too_many_lines)]
pub(crate) fn register_routes(
    mut router: Router,
    openapi: &dyn OpenApiRegistry,
    service: Arc<FileService>,
    multipart_service: Arc<MultipartService>,
    policy_service: Arc<PolicyService>,
    finalize_auth: Arc<handlers::FinalizeAuth>,
) -> Router {
    // s2s finalize/report-part: `.anonymous()` so the gateway does not require a user
    // JWT; the signed fs-token plus the internal credential (`handlers::FinalizeAuth`)
    // are the authorization.
    let verifier: Arc<Verifier> = Arc::new(service.verifier());
    router = OperationBuilder::post(format!(
        "{BASE}/files/{{file_id}}/versions/{{version_id}}/finalize"
    ))
    .operation_id("file_storage.finalize_version")
    .anonymous()
    .summary("Finalize a pending version (token-authenticated, sidecar s2s callback)")
    .description(
        "Called by the sidecar after a successful PUT to mark the version `available`. \
         Authorized by the signed upload token (fs-token) \u{2014} no user JWT required. \
         Requires the internal credential (x-fs-internal-token).",
    )
    .tag(API_TAG)
    .path_param("file_id", "File UUID")
    .path_param("version_id", "Version UUID")
    .handler(handlers::finalize_version)
    .json_response(StatusCode::NO_CONTENT, "Version finalized")
    .error_403(openapi)
    .error_404(openapi)
    .error_500(openapi)
    // 503 + `Retry-After`: transient backend fault while checking the stored object.
    .error_503(openapi)
    .register(router, openapi);

    router = OperationBuilder::post(format!(
        "{BASE}/files/{{file_id}}/versions/{{version_id}}/multipart/{{upload_id}}/parts/{{part_number}}/report"
    ))
    .operation_id("file_storage.report_multipart_part")
    .anonymous()
    .summary("Report a successfully-written multipart part (token-authenticated, sidecar s2s callback)")
    .description(
        "Called by the sidecar after a successful part write to record the part's backend \
         ETag, hash, and size so `complete` can assemble from real reported parts. \
         Authorized by the signed upload token (fs-token) \u{2014} no user JWT required. \
         Requires the internal credential (x-fs-internal-token).",
    )
    .tag(API_TAG)
    .path_param("file_id", "File UUID")
    .path_param("version_id", "Version UUID")
    .path_param("upload_id", "Upload session UUID")
    .path_param("part_number", "1-based part number")
    .handler(handlers::report_multipart_part)
    .json_response(StatusCode::NO_CONTENT, "Part reported")
    .error_403(openapi)
    .error_404(openapi)
    .error_500(openapi)
    .register(router, openapi);

    router = OperationBuilder::post(format!("{BASE}/files"))
        .operation_id("file_storage.create_file")
        .authenticated()
        .require_license_features::<License>([])
        .summary(
            "Create a file and presign its first content upload \
             (single-part URL, or the multipart parts plan with the `multipart` block)",
        )
        .tag(API_TAG)
        .json_request::<dto::CreateFileReq>(openapi, "File metadata")
        .handler(handlers::create_file)
        .json_response_with_schema::<dto::UploadTicketDto>(openapi, StatusCode::CREATED, "Created")
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        // 409: an idempotency key was reused with a different request body.
        .error_409(openapi)
        .error_500(openapi)
        // 503 + `Retry-After`: transient backend fault in `initiate_multipart` (plans with
        // >=2 parts only; the single-part path never touches the backend).
        .error_503(openapi)
        .register(router, openapi);

    router = OperationBuilder::post(format!("{BASE}/files/{{id}}/versions"))
        .operation_id("file_storage.presign_version")
        .authenticated()
        .require_license_features::<License>([])
        .summary("Presign a new content version upload")
        .description(
            "The body is optional. `mime_type` declares the type of the new content; without it \
             the file's current type is declared.",
        )
        .tag(API_TAG)
        .path_param("id", "File UUID")
        .json_request::<dto::PresignVersionReq>(openapi, "Declared type of the new content")
        .request_optional()
        .handler(handlers::presign_version)
        .json_response_with_schema::<dto::UploadTicketDto>(openapi, StatusCode::OK, "Presigned")
        // 400: malformed body or `mime_type`, or a type the effective policy forbids.
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        // 415 / 422: a non-empty body that is not declared as JSON / does not fit the schema.
        .error_415(openapi)
        .error_422(openapi)
        .error_500(openapi)
        .register(router, openapi);

    router = OperationBuilder::post(format!("{BASE}/files/{{id}}/bind"))
        .operation_id("file_storage.bind")
        .authenticated()
        .require_license_features::<License>([])
        .summary("Bind/rebind the content pointer under optimistic CAS")
        .description("If-Match carries the current content ETag; 400 on conflict.")
        .tag(API_TAG)
        .path_param("id", "File UUID")
        .json_request::<dto::BindReq>(openapi, "Version to bind")
        .handler(handlers::bind)
        .json_response_with_schema::<dto::FileDto>(openapi, StatusCode::OK, "Bound")
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        // 409: the target version's upload is not finalized yet.
        .error_409(openapi)
        // 400: If-Match / CAS precondition failed or is absent (`FailedPrecondition`
        // maps to 400; there is no 412 canonical variant).
        .error_400(openapi)
        .error_500(openapi)
        .register(router, openapi);

    router = OperationBuilder::get(format!("{BASE}/files/{{id}}/download-url"))
        .operation_id("file_storage.download_url")
        .authenticated()
        .require_license_features::<License>([])
        .summary("Issue a signed download URL (pins current content or ?version_id)")
        .tag(API_TAG)
        .path_param("id", "File UUID")
        .query_param("version_id", false, "Pin a specific version")
        .handler(handlers::download_url)
        .json_response_with_schema::<dto::DownloadTicketDto>(openapi, StatusCode::OK, "Signed URL")
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_500(openapi)
        .register(router, openapi);

    router = OperationBuilder::get(format!("{BASE}/files/{{id}}/versions"))
        .operation_id("file_storage.list_versions")
        .authenticated()
        .require_license_features::<License>([])
        .summary("List a file's versions, newest first (cursor pagination)")
        .description(format!(
            "{} Each `multipart-composite-sha256` version carries its `manifest`; a page may \
             return fewer than `limit` items (with the cursor in the paging direction still \
             set) when the ADR-0006 manifest-byte budget truncates it -- see docs/api.md.",
            listing_description("created_at desc, version_id desc")
        ))
        .tag(API_TAG)
        .path_param("id", "File UUID")
        .page_params()
        .handler(handlers::list_versions)
        .json_response_with_schema::<toolkit_odata::Page<dto::VersionDto>>(
            openapi,
            StatusCode::OK,
            "Versions",
        )
        // 400: bad cursor, unsupported query parameter or option, or `limit=0`.
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_500(openapi)
        .register(router, openapi);

    router = OperationBuilder::delete(format!("{BASE}/files/{{id}}/versions/{{version_id}}"))
        .operation_id("file_storage.delete_version")
        .authenticated()
        .require_license_features::<License>([])
        .summary("Delete a single version")
        .tag(API_TAG)
        .path_param("id", "File UUID")
        .path_param("version_id", "Version UUID")
        .handler(handlers::delete_version)
        .json_response(StatusCode::NO_CONTENT, "Deleted")
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_409(openapi)
        .error_500(openapi)
        .register(router, openapi);

    // GET /files/{id} — metadata (conditional)
    router = OperationBuilder::get(format!("{BASE}/files/{{id}}"))
        .operation_id("file_storage.get_file")
        .authenticated()
        .require_license_features::<License>([])
        .summary("Get file metadata (supports If-None-Match -> 304)")
        .tag(API_TAG)
        .path_param("id", "File UUID")
        .handler(handlers::get_file)
        .json_response_with_schema::<dto::FileDto>(openapi, StatusCode::OK, "File metadata")
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_500(openapi)
        .register(router, openapi);

    // PATCH /files/{id} — update custom metadata (If-Match-Metadata)
    router = OperationBuilder::patch(format!("{BASE}/files/{{id}}"))
        .operation_id("file_storage.update_metadata")
        .authenticated()
        .require_license_features::<License>([])
        .summary("Update custom metadata (JSON merge patch)")
        .tag(API_TAG)
        .path_param("id", "File UUID")
        .json_request::<dto::UpdateMetadataReq>(openapi, "Metadata merge patch")
        .handler(handlers::update_metadata)
        .json_response_with_schema::<dto::FileDto>(openapi, StatusCode::OK, "Updated")
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_409(openapi)
        .error_500(openapi)
        .register(router, openapi);

    // DELETE /files/{id} — delete file + all versions (If-Match required)
    router = OperationBuilder::delete(format!("{BASE}/files/{{id}}"))
        .operation_id("file_storage.delete_file")
        .authenticated()
        .require_license_features::<License>([])
        .summary("Delete a file and all its versions")
        .description(
            "If-Match (content ETag or \"*\") is required; 400 on mismatch, when absent, or when \
             other content is bound while the request runs (nothing is deleted then).",
        )
        .tag(API_TAG)
        .path_param("id", "File UUID")
        .handler(handlers::delete_file)
        .json_response(StatusCode::NO_CONTENT, "Deleted")
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        // 400: If-Match absent or mismatched (see `bind`).
        .error_400(openapi)
        .error_500(openapi)
        .register(router, openapi);

    // GET /files — list (mandatory owner filter, cursor pagination)
    router = OperationBuilder::get(format!("{BASE}/files"))
        .operation_id("file_storage.list_files")
        .authenticated()
        .require_license_features::<License>([])
        .summary("List files for an owner (owner_kind + owner_id required, cursor pagination)")
        .description(listing_description("created_at desc, file_id desc"))
        .tag(API_TAG)
        .query_param("owner_kind", true, "'user' or 'app'")
        .query_param("owner_id", true, "Owner UUID")
        .page_params()
        .handler(handlers::list_files)
        .json_response_with_schema::<toolkit_odata::Page<dto::FileDto>>(
            openapi,
            StatusCode::OK,
            "Files",
        )
        // 400: bad cursor, unsupported query parameter or option, `limit=0`, or invalid `owner_kind`.
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_500(openapi)
        .register(router, openapi);

    router = OperationBuilder::get(format!("{BASE}/storages"))
        .operation_id("file_storage.list_storages")
        .authenticated()
        .require_license_features::<License>([])
        .summary("List configured storage backends and capabilities (cursor pagination)")
        .description(listing_description("id asc"))
        .tag(API_TAG)
        .page_params()
        .handler(handlers::list_storages)
        .json_response_with_schema::<toolkit_odata::Page<dto::StorageDto>>(
            openapi,
            StatusCode::OK,
            "Backends",
        )
        // 400: bad cursor, unsupported query parameter or option, or `limit=0`.
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_500(openapi)
        .register(router, openapi);

    router = OperationBuilder::get(format!("{BASE}/storages/{{id}}"))
        .operation_id("file_storage.get_storage")
        .authenticated()
        .require_license_features::<License>([])
        .summary("Get one storage backend")
        .tag(API_TAG)
        .path_param("id", "Backend id")
        .handler(handlers::get_storage)
        .json_response_with_schema::<dto::StorageDto>(openapi, StatusCode::OK, "Backend")
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_500(openapi)
        .register(router, openapi);

    router = OperationBuilder::get(format!("{BASE}/policy"))
        .operation_id("file_storage.get_policy")
        .authenticated()
        .require_license_features::<License>([])
        .summary("Get the stored policy for a scope (tenant or user)")
        .tag(API_TAG)
        .query_param("scope", true, "'tenant' or 'user'")
        .query_param(
            "scope_owner_id",
            false,
            "User UUID (required for user scope)",
        )
        .handler(handlers::get_policy)
        .json_response_with_schema::<dto::PolicyDto>(openapi, StatusCode::OK, "Policy")
        .json_response(
            StatusCode::NO_CONTENT,
            "No policy configured for this scope",
        )
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_500(openapi)
        .register(router, openapi);

    router = OperationBuilder::put(format!("{BASE}/policy"))
        .operation_id("file_storage.set_policy")
        .authenticated()
        .require_license_features::<License>([])
        .summary("Set (upsert) the policy for a scope")
        .tag(API_TAG)
        .json_request::<dto::SetPolicyReq>(openapi, "Policy configuration")
        .handler(handlers::set_policy)
        .json_response_with_schema::<dto::PolicyDto>(openapi, StatusCode::OK, "Stored policy")
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_500(openapi)
        .register(router, openapi);

    router = OperationBuilder::get(format!("{BASE}/policy/effective"))
        .operation_id("file_storage.get_effective_policy")
        .authenticated()
        .require_license_features::<License>([])
        .summary("Get effective policy (most-restrictive across tenant + user levels)")
        .tag(API_TAG)
        .query_param(
            "user_owner_id",
            false,
            "User UUID to include in effective resolution",
        )
        .handler(handlers::get_effective_policy)
        .json_response_with_schema::<dto::EffectivePolicyDto>(
            openapi,
            StatusCode::OK,
            "Effective policy",
        )
        .error_401(openapi)
        .error_403(openapi)
        .error_500(openapi)
        .register(router, openapi);

    router = OperationBuilder::get(format!("{BASE}/retention-rules"))
        .operation_id("file_storage.list_retention_rules")
        .authenticated()
        .require_license_features::<License>([])
        .summary("List retention rules for the caller's tenant")
        .description(listing_description("created_at desc, rule_id desc"))
        .tag(API_TAG)
        .page_params()
        .handler(handlers::list_retention_rules)
        .json_response_with_schema::<toolkit_odata::Page<dto::RetentionRuleDto>>(
            openapi,
            StatusCode::OK,
            "Retention rules",
        )
        // 400: bad cursor, unsupported query parameter or option, or `limit=0`.
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_500(openapi)
        .register(router, openapi);

    router = OperationBuilder::post(format!("{BASE}/retention-rules"))
        .operation_id("file_storage.create_retention_rule")
        .authenticated()
        .require_license_features::<License>([])
        .summary("Create a retention rule")
        .tag(API_TAG)
        .json_request::<dto::CreateRetentionRuleReq>(openapi, "Retention rule")
        .handler(handlers::create_retention_rule)
        .json_response_with_schema::<dto::RetentionRuleDto>(
            openapi,
            StatusCode::CREATED,
            "Created retention rule",
        )
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_500(openapi)
        .register(router, openapi);

    router = OperationBuilder::delete(format!("{BASE}/retention-rules/{{rule_id}}"))
        .operation_id("file_storage.delete_retention_rule")
        .authenticated()
        .require_license_features::<License>([])
        .summary("Delete a retention rule")
        .tag(API_TAG)
        .path_param("rule_id", "Retention rule UUID")
        .handler(handlers::delete_retention_rule)
        .json_response(StatusCode::NO_CONTENT, "Deleted")
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_500(openapi)
        .register(router, openapi);

    router = OperationBuilder::post(format!("{BASE}/files/{{id}}/multipart"))
        .operation_id("file_storage.initiate_multipart")
        .authenticated()
        .require_license_features::<License>([])
        .summary("Initiate a server-authoritative multipart upload and get the parts plan")
        .description(
            "Returns the exact parts plan (sizes, offsets) plus one signed sidecar URL per \
             part. The client PUTs bytes directly to the sidecar; the control plane never \
             carries content bytes (ADR-0003, DESIGN \u{a7}4.6).",
        )
        .tag(API_TAG)
        .path_param("id", "File UUID")
        .json_request::<dto::InitiateMultipartReq>(openapi, "Multipart initiation")
        .handler(handlers::initiate_multipart)
        .json_response_with_schema::<dto::MultipartPlanDto>(
            openapi,
            StatusCode::OK,
            "Server-authoritative parts plan",
        )
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_500(openapi)
        // 503 + `Retry-After`: transient backend fault in `initiate_multipart`.
        .error_503(openapi)
        .register(router, openapi);

    // No control-plane part-byte route by design: bytes go to the sidecar via the
    // per-part signed URLs (ADR-0003).

    router = OperationBuilder::post(format!(
        "{BASE}/files/{{id}}/multipart/{{upload_id}}/complete"
    ))
    .operation_id("file_storage.complete_multipart")
    .authenticated()
    .require_license_features::<License>([])
    .summary("Finalize a multipart upload (assemble all parts; idempotent)")
    .description(
        "Returns the version id, size, ADR-0006 hash (composite root + manifest for plans \
         of two or more parts; plain whole-sha256 with no manifest for a one-part plan), \
         and the bind outcome (`bind_state`: bound/conflict/manual \u{2014} auto-bind sessions \
         bind here, in the same transaction as the finalize). Optional If-Match carries \
         the current content ETag; `*`/absent is unconditional, a mismatch is a 400. \
         Idempotent: a retry of an already-completed session replays the stored result; \
         while another caller holds the completion lease the response is `202 completing` \
         (poll by re-issuing the same call).",
    )
    .tag(API_TAG)
    .path_param("id", "File UUID")
    .path_param("upload_id", "Upload session UUID")
    .handler(handlers::complete_multipart)
    .json_response_with_schema::<dto::MultipartCompleteDto>(
        openapi,
        StatusCode::OK,
        "Completed \u{2014} version id, size, composite hash, manifest, bind outcome",
    )
    .json_response_with_schema::<dto::MultipartCompletingDto>(
        openapi,
        StatusCode::ACCEPTED,
        "Another caller is completing \u{2014} poll by re-issuing the same complete",
    )
    .error_401(openapi)
    .error_403(openapi)
    .error_404(openapi)
    // 409 also covers `MultipartPartsMissing` and the assembled-size mismatch guard.
    .error_409(openapi)
    // 400: If-Match precondition failed (see `bind`).
    .error_400(openapi)
    .error_500(openapi)
    // 503 + `Retry-After`: transient backend fault while assembling the object.
    .error_503(openapi)
    .register(router, openapi);

    router = OperationBuilder::get(format!("{BASE}/files/{{id}}/multipart/{{upload_id}}"))
        .operation_id("file_storage.introspect_multipart")
        .authenticated()
        .require_license_features::<License>([])
        .summary("Introspect a multipart upload session (status + resume URLs)")
        .description(
            "Returns the session state, the parts already reported, and the parts still \
             missing. While the session is in_progress and unexpired, each missing part also \
             gets a freshly-minted resume upload_url (capped at the session's own expires_at, \
             not a fresh TTL); a terminal or expired session reports state/accounting only.",
        )
        .tag(API_TAG)
        .path_param("id", "File UUID")
        .path_param("upload_id", "Upload session UUID")
        .handler(handlers::introspect_multipart)
        .json_response_with_schema::<dto::MultipartStatusDto>(
            openapi,
            StatusCode::OK,
            "Multipart upload status",
        )
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_500(openapi)
        .register(router, openapi);

    router = OperationBuilder::delete(format!("{BASE}/files/{{id}}/multipart/{{upload_id}}"))
        .operation_id("file_storage.abort_multipart")
        .authenticated()
        .require_license_features::<License>([])
        .summary("Abort a multipart upload and discard all parts")
        .tag(API_TAG)
        .path_param("id", "File UUID")
        .path_param("upload_id", "Upload session UUID")
        .handler(handlers::abort_multipart)
        .json_response(StatusCode::NO_CONTENT, "Aborted")
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_409(openapi)
        .error_500(openapi)
        // 503 + `Retry-After`: transient backend fault while aborting the backend upload.
        .error_503(openapi)
        .register(router, openapi);

    router = OperationBuilder::post(format!("{BASE}/files/{{id}}/migrate"))
        .operation_id("file_storage.migrate_backend")
        .authenticated()
        .require_license_features::<License>([])
        .summary("Migrate file content to a different storage backend")
        .description(
            "Non-versioned files only. Preserves identity and verifies content hash before \
             committing the new backend binding.",
        )
        .tag(API_TAG)
        .path_param("id", "File UUID")
        .json_request::<dto::MigrateBackendReq>(openapi, "Migration request")
        .handler(handlers::migrate_backend)
        .json_response(StatusCode::NO_CONTENT, "Migrated")
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_409(openapi)
        .error_500(openapi)
        // 503 + `Retry-After`: transient backend fault while copying the content.
        .error_503(openapi)
        .register(router, openapi);

    router = OperationBuilder::post(format!("{BASE}/files/{{id}}/transfer"))
        .operation_id("file_storage.transfer_ownership")
        .authenticated()
        .require_license_features::<License>([])
        .summary("Transfer ownership of a file to a new owner")
        .description(
            "Atomically replaces owner_kind + owner_id and records an audit row. \
             A file.owner_transferred event is enqueued in the same transaction.",
        )
        .tag(API_TAG)
        .path_param("id", "File UUID")
        .json_request::<dto::TransferOwnershipReq>(openapi, "Transfer ownership request")
        .handler(handlers::transfer_ownership)
        .json_response_with_schema::<dto::FileDto>(openapi, StatusCode::OK, "Updated file")
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_500(openapi)
        .register(router, openapi);

    router
        .layer(axum::Extension(verifier))
        .layer(axum::Extension(finalize_auth))
        .layer(axum::Extension(policy_service))
        .layer(axum::Extension(multipart_service))
        .layer(axum::Extension(service))
}

#[cfg(test)]
#[path = "routes_tests.rs"]
mod routes_tests;
