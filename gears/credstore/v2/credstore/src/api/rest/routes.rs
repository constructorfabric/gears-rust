// Updated: 2026-10-06 by Constructor Tech
//! REST route registration for the credstore module (ADR-0004: the
//! credential surface).

use std::sync::Arc;

use axum::Router;
use axum::http::StatusCode;
use toolkit::api::operation_builder::{
    OperationBuilderODataExt, ResponseHeaderSpec, ResponseHeaderType,
};
use toolkit::api::{OpenApiRegistry, OperationBuilder, ParamSpec};

use super::dto::{CredentialDto, CredentialPatchDto, PutCredentialRequestDto};
use super::handlers::{self, ConcreteService};
use crate::domain::secret::list_filter::{CredentialFilterField, CredentialOrderField};

const TAG: &str = "Credential Store";

/// Mandatory/optional `If-Match` precondition header for writes/deletes
/// (RFC 7232 §3.1). `*` requires the credential to exist (an explicit
/// last-writer-wins overwrite); a quoted `"<id>.<version>"` `ETag` requires
/// the current version to match, otherwise the operation fails with
/// `409 OPTIMISTIC_LOCK_FAILURE`. A missing header when `required` is a
/// `400 IF_MATCH_REQUIRED`.
fn if_match_param(required: bool, description: &str) -> ParamSpec {
    ParamSpec::header("If-Match")
        .required(required)
        .description(description)
}

/// Optional `If-None-Match` precondition header, used for create-only
/// semantics (`If-None-Match: *`).
fn if_none_match_param(description: &str) -> ParamSpec {
    ParamSpec::header("If-None-Match")
        .required(false)
        .description(description)
}

/// The `ETag` of a credential: strong `"<id>.<version>"` when the caller has
/// an own row, weak otherwise (point read only).
fn etag_header(description: &str) -> ResponseHeaderSpec {
    ResponseHeaderSpec::new("ETag", description, ResponseHeaderType::String)
}

/// `Cache-Control: no-store`, set by both read handlers on their `200`.
fn no_store_header() -> ResponseHeaderSpec {
    ResponseHeaderSpec::new(
        "Cache-Control",
        "Always `no-store`",
        ResponseHeaderType::String,
    )
}

/// Register all REST routes for the credstore module.
pub fn register_routes(
    router: Router,
    openapi: &dyn OpenApiRegistry,
    svc: Arc<ConcreteService>,
) -> Router {
    let router = register_list(router, openapi);
    let router = register_get(router, openapi);
    let router = register_put(router, openapi);
    let router = register_patch(router, openapi);
    let router = register_delete(router, openapi);
    router.layer(axum::Extension(svc))
}

/// `GET /credstore/v1/credentials`: the collection read.
fn register_list(router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    OperationBuilder::get("/credstore/v1/credentials")
        .operation_id("credstore.list_credentials")
        .summary("List credentials")
        .description(
            "Upward-rooted collection read (ADR-0005): one reduced item per reference, from \
         the caller's tenant and its ancestor chain only. `$filter` accepts `reference`/ \
         `type` (SQL-clamped, eq/in) and `sharing`/`fallback` (eq only) and `expires_at` \
         (applied after reduction); `$orderby` accepts only `reference`. Naming `secret` in \
         `$select` requires `read_secret` and adds each item's secret to the same paginated \
         read (ADR-0004); on the collection `secret` may be combined only with `reference`, \
         `type`, `expires_at` (otherwise 400 `SECRET_SELECT_FIELDS`), and `$filter` is then \
         limited to `reference`, `type`, `expires_at` (a predicate on `sharing` or \
         `fallback` is 400 `INVALID_FILTER`); an expired item is returned without its \
         secret; an item whose stored version the backend cannot \
         return fails the whole request.",
        )
        .tag(TAG)
        .authenticated()
        .no_license_required()
        .query_param_typed("limit", false, "Page size", "integer")
        .query_param(
            "cursor",
            false,
            "Opaque continuation token from a previous page",
        )
        .with_odata_filter::<CredentialFilterField>()
        .with_odata_orderby::<CredentialOrderField>()
        .with_odata_select()
        .handler(handlers::list_credentials)
        .json_response_with_schema::<toolkit_odata::Page<CredentialDto>>(
            openapi,
            StatusCode::OK,
            "A page of reduced credential items (items additionally carry `secret` when selected)",
        )
        .response_header(no_store_header())
        .standard_errors(openapi)
        .error_503(openapi)
        .register(router, openapi)
}

/// `GET /credstore/v1/credentials/{ref}`: the point read.
fn register_get(router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    OperationBuilder::get("/credstore/v1/credentials/{ref}")
        .operation_id("credstore.get_credential")
        .summary("Get a credential by reference")
        .description(
            "Retrieve the credential for the authenticated tenant, with walk-up resolution: \
         the same item shape the collection returns. Without `$select`, the record fields \
         only (never `secret`); selecting `secret` includes it, for a caller the projection's \
         action(s) admit -- `read` when `$select` is absent or names any of `sharing`/ \
         `status`/`fallback`/`inheritance`/`version`/`updated_at`/`owner_id`, `read_secret` \
         when `secret` is named, both when both. Supersedes the withdrawn \
         `GET .../secret`: `GET .../{ref}?$select=reference,type,expires_at,secret` is its \
         equivalent, and a secret-only projection resolving to a value-less winner is the \
         same canonical 404 that address gave. Selecting `secret` of a record whose expiry \
         has passed fails 409 `SECRET_EXPIRED` (only for a caller who may read the secret); \
         without `secret` the record is returned with `status` `expired`.",
        )
        .tag(TAG)
        .authenticated()
        .no_license_required()
        .path_param(
            "ref",
            "Credential reference (`[a-zA-Z0-9_-]+`, maximum length 255 characters)",
        )
        .with_odata_select()
        .handler(handlers::get_credential)
        .json_response_with_schema::<CredentialDto>(
            openapi,
            StatusCode::OK,
            "The resolved credential, carrying `secret` only when `$select` names it",
        )
        .response_header(etag_header(
            "Strong `\"<id>.<version>\"` validator of the caller's own row; weak when the \
         caller has no row of its own",
        ))
        .response_header(no_store_header())
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_409(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi)
}

/// `PUT /credstore/v1/credentials/{ref}`: create or replace.
fn register_put(router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    OperationBuilder::put("/credstore/v1/credentials/{ref}")
        .operation_id("credstore.put_credential")
        .summary("Create or replace a credential by reference")
        .description(
            "Whole-credential replace: record and, unless `secret` is an explicit `null`, its \
         value together, in one call. Exactly one of `If-None-Match: *` (create-only) or \
         `If-Match` (guarded/unconditional replace) is required. `secret` is required in the \
         body (its absence is 400 SECRET_REQUIRED) but is tri-state: a string writes a \
         value; an explicit `null` writes none -- on create the row is inserted `declared`; \
         on replace of an active row the value is removed in the same transaction \
         `PATCH {\"secret\": null}` uses; on replace of an already-declared row nothing about \
         the value changes.",
        )
        .tag(TAG)
        .authenticated()
        .no_license_required()
        .path_param(
            "ref",
            "Credential reference (`[a-zA-Z0-9_-]+`, maximum length 255 characters)",
        )
        .param(if_none_match_param(
            "`*` -- create-only: fails if the caller's own tenant already holds a record \
         under the reference. Mutually exclusive with `If-Match`.",
        ))
        .param(if_match_param(
            false,
            "`*` (replace, last-writer-wins) or a quoted `\"<id>.<version>\"` ETag (guarded \
         replace). Mutually exclusive with `If-None-Match`.",
        ))
        .json_request::<PutCredentialRequestDto>(
            openapi,
            "Credential type, sharing, fallback, expiry, and value",
        )
        .handler(handlers::put_credential)
        .no_content_response(
            StatusCode::CREATED,
            "Credential created (see Location/ETag headers)",
        )
        .response_header(ResponseHeaderSpec::new(
            "Location",
            "URL of the created credential",
            ResponseHeaderType::String,
        ))
        .response_header(etag_header(
            "Validator of the created credential; send it back as `If-Match`",
        ))
        .no_content_response(StatusCode::NO_CONTENT, "Credential replaced")
        .response_header(etag_header(
            "Validator of the replaced credential; send it back as `If-Match`",
        ))
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_409(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi)
}

/// `PATCH /credstore/v1/credentials/{ref}`: merge patch.
fn register_patch(router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    OperationBuilder::patch("/credstore/v1/credentials/{ref}")
        .operation_id("credstore.patch_credential")
        .summary("Partially update a credential by reference")
        .description(
            "RFC 7396 JSON Merge Patch over the record, the value, or both. Requires \
         `Content-Type: application/merge-patch+json` (415 otherwise) and a mandatory \
         `If-Match`. Never creates. A body carrying no `secret` key whose metadata already \
         matches the current record is a no-op (204, unchanged ETag).",
        )
        .tag(TAG)
        .authenticated()
        .no_license_required()
        .path_param(
            "ref",
            "Credential reference (`[a-zA-Z0-9_-]+`, maximum length 255 characters)",
        )
        .param(if_match_param(
            true,
            "Mandatory. `*` (unconditional) or a quoted `\"<id>.<version>\"` ETag (guarded).",
        ))
        // Registered for OpenAPI schema purposes only: the toolkit's
        // `OperationBuilder`/`Json<T>` extractor has no non-JSON
        // content-type registration, so this documents the body shape as
        // `application/json` (a stated deviation) while the handler takes
        // the raw body and enforces the real
        // `application/merge-patch+json` requirement itself — see
        // `handlers::patch_credential`'s doc comment.
        .json_request::<CredentialPatchDto>(
            openapi,
            "Merge-patch body (Content-Type: application/merge-patch+json)",
        )
        .handler(handlers::patch_credential)
        .no_content_response(StatusCode::NO_CONTENT, "Credential updated")
        .response_header(etag_header(
            "Validator of the updated credential; send it back as `If-Match`",
        ))
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_409(openapi)
        .error_415(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi)
}

/// `DELETE /credstore/v1/credentials/{ref}`.
fn register_delete(router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    OperationBuilder::delete("/credstore/v1/credentials/{ref}")
        .operation_id("credstore.delete_credential")
        .summary("Delete a credential by reference")
        .description("Delete the record and its value, releasing the reference at once.")
        .tag(TAG)
        .authenticated()
        .no_license_required()
        .path_param(
            "ref",
            "Credential reference (`[a-zA-Z0-9_-]+`, maximum length 255 characters)",
        )
        .param(if_match_param(
            true,
            "Mandatory. `*` or a quoted `\"<id>.<version>\"` ETag.",
        ))
        .handler(handlers::delete_credential)
        .no_content_response(StatusCode::NO_CONTENT, "Credential deleted")
        .error_400(openapi)
        .error_401(openapi)
        .error_403(openapi)
        .error_404(openapi)
        .error_409(openapi)
        .error_500(openapi)
        .error_503(openapi)
        .register(router, openapi)
}

#[cfg(test)]
#[path = "routes_tests.rs"]
mod tests;
