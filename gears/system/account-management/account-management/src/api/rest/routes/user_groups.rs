//! `OperationBuilder` route registration for the
//! `/account-management/v1/tenants/{tenant_id}/user-groups*` endpoints.

use account_management_sdk::UserGroupFilterField;
use axum::Router;
use toolkit::api::OpenApiRegistry;
use toolkit::api::operation_builder::{
    OperationBuilder, OperationBuilderODataExt, ParamSpec, ResponseHeaderSpec, ResponseHeaderType,
};

use crate::api::rest::{dto, handlers};

pub(super) const API_TAG: &str = "User Groups";

const COLLECTION_PATH: &str = "/account-management/v1/tenants/{tenant_id}/user-groups";
const ENTRY_PATH: &str = "/account-management/v1/tenants/{tenant_id}/user-groups/{group_id}";

pub(super) const TENANT_PARAM: &str = "UUID of the tenant that owns the user groups";
pub(super) const GROUP_PARAM: &str = "User group UUID";
pub(super) const UNAVAILABLE: &str = "Policy service or database unavailable";
const TOO_LARGE: &str = "The request body is over the size limit";
const NOT_JSON: &str = "The `Content-Type` of the request is not `application/json`";

fn etag() -> ResponseHeaderSpec {
    ResponseHeaderSpec::new(
        "ETag",
        "Strong tag of the version of the user group, for example \"3\". Send it back as \
         If-Match to change the group.",
        ResponseHeaderType::String,
    )
}

fn location() -> ResponseHeaderSpec {
    ResponseHeaderSpec::new(
        "Location",
        "Address of the new user group",
        ResponseHeaderType::String,
    )
}

fn if_match() -> ParamSpec {
    ParamSpec::header("If-Match").required(true).description(
        "The ETag of the user group as exactly one strong tag. A missing header, `*`, a weak \
         tag, a list and a malformed value are answered with 428, a stale tag with 412.",
    )
}

pub(super) fn idempotency_key() -> ParamSpec {
    ParamSpec::header("Idempotency-Key").description(
        "Makes the request safe to repeat: 1 to 255 visible ASCII characters, anything else is \
         400. For 24 hours a repeated request with the same key gets the first successful answer \
         again and changes nothing. The key belongs to the caller, the method and the path.",
    )
}

pub(super) fn idempotency_replayed() -> ResponseHeaderSpec {
    ResponseHeaderSpec::new(
        "Idempotency-Replayed",
        "`true` when this is the stored answer to a repeated request. Absent otherwise.",
        ResponseHeaderType::String,
    )
}

pub(super) fn register_user_groups_routes(
    mut router: Router,
    openapi: &dyn OpenApiRegistry,
) -> Router {
    router = OperationBuilder::post(COLLECTION_PATH)
        .operation_id("account_management.create_user_group")
        .summary("Create a user group in a tenant")
        .description(
            "Create a user group that the tenant owns. AM issues the id. The name is composed \
             (Unicode NFC) and trimmed, is stored in that form, and must then have 1 to 255 \
             characters and no control character. It is unique in the tenant without regard to \
             letter case: a taken name is 409 with `context.reason = GROUP_NAME_TAKEN`, and the \
             answer says nothing about the other group. An `Idempotency-Key` that was used with \
             another body is 409 with `IDEMPOTENCY_KEY_REUSED`. The tenant must be active. A \
             deployment that does not use the user groups of AM answers 400 with a violation of \
             type `USER_GROUPS_DISABLED`.",
        )
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .path_param("tenant_id", TENANT_PARAM)
        .param(idempotency_key())
        .json_request::<dto::UserGroupCreateRequestDto>(openapi, "Name of the user group")
        .handler(handlers::create_user_group)
        .json_response_with_schema::<dto::UserGroupDto>(
            openapi,
            http::StatusCode::CREATED,
            "User group created",
        )
        .response_header(location())
        .response_header(etag())
        .response_header(idempotency_replayed())
        .standard_errors(openapi)
        .problem_response(openapi, http::StatusCode::PAYLOAD_TOO_LARGE, TOO_LARGE)
        .problem_response(openapi, http::StatusCode::UNSUPPORTED_MEDIA_TYPE, NOT_JSON)
        .problem_response(openapi, http::StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE)
        .register(router, openapi);

    router = OperationBuilder::get(COLLECTION_PATH)
        .operation_id("account_management.list_user_groups")
        .summary("List the user groups of a tenant")
        .description(
            "List the user groups of the tenant that the caller may see, also the ones that are \
             being deleted. The default order is by `name` and then by `id`. `$filter` and \
             `$orderby` accept `id` and `name`. A text that is compared with `name` is composed \
             (Unicode NFC) like the stored names. `eq`, `ne` and `in` regard letter case. \
             `contains`, `startswith` and `endswith` regard it on PostgreSQL, and ignore it for \
             ASCII letters on SQLite. `$select` is 400. \
             `limit` is 1 to 100, anything else is 400. A cursor continues only the list it was \
             issued for: with another `$filter`, tenant, caller or visibility of the caller it \
             is 400 `FILTER_MISMATCH`.",
        )
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .path_param("tenant_id", TENANT_PARAM)
        .query_param_typed(
            "limit",
            false,
            "Number of user groups per page, 1 to 100. Default 50.",
            "integer",
        )
        .query_param("cursor", false, "Cursor for pagination")
        .handler(handlers::list_user_groups)
        .json_response_with_schema::<toolkit_odata::Page<dto::UserGroupDto>>(
            openapi,
            http::StatusCode::OK,
            "Page of user groups",
        )
        .with_odata_filter::<UserGroupFilterField>()
        .with_odata_orderby::<UserGroupFilterField>()
        .standard_errors(openapi)
        .problem_response(openapi, http::StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE)
        .register(router, openapi);

    router = OperationBuilder::get(ENTRY_PATH)
        .operation_id("account_management.get_user_group")
        .summary("Read a user group")
        .description(
            "Read one user group, also while it is being deleted. A group that does not exist \
             and a group that the caller may not see give the same 404.",
        )
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .path_param("tenant_id", TENANT_PARAM)
        .path_param("group_id", GROUP_PARAM)
        .handler(handlers::get_user_group)
        .json_response_with_schema::<dto::UserGroupDto>(openapi, http::StatusCode::OK, "User group")
        .response_header(etag())
        .standard_errors(openapi)
        .problem_response(openapi, http::StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE)
        .register(router, openapi);

    router = OperationBuilder::patch(ENTRY_PATH)
        .operation_id("account_management.update_user_group")
        .summary("Rename a user group")
        .description(
            "Rename a user group. The rules for the name are the same as on create. The body \
             must set `name`; `null`, an unknown field and an empty body are 400. A request \
             that changes nothing returns the group with the same ETag. 409 has \
             `context.reason = GROUP_NAME_TAKEN` for a taken name, `GROUP_DELETING` for a group \
             that is being deleted and `IDEMPOTENCY_KEY_REUSED` for an `Idempotency-Key` that \
             was used with another body or another `If-Match`. A repeated request with a key \
             gets its first answer although its `If-Match` is stale by then.",
        )
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .path_param("tenant_id", TENANT_PARAM)
        .path_param("group_id", GROUP_PARAM)
        .param(if_match())
        .param(idempotency_key())
        .json_request::<dto::UserGroupUpdateRequestDto>(openapi, "Fields to change")
        .handler(handlers::update_user_group)
        .json_response_with_schema::<dto::UserGroupDto>(
            openapi,
            http::StatusCode::OK,
            "User group after the change",
        )
        .response_header(etag())
        .response_header(idempotency_replayed())
        .standard_errors(openapi)
        .problem_response(
            openapi,
            http::StatusCode::PRECONDITION_FAILED,
            "If-Match does not name the current version",
        )
        .problem_response(openapi, http::StatusCode::PAYLOAD_TOO_LARGE, TOO_LARGE)
        .problem_response(openapi, http::StatusCode::UNSUPPORTED_MEDIA_TYPE, NOT_JSON)
        .problem_response(
            openapi,
            http::StatusCode::PRECONDITION_REQUIRED,
            "If-Match is missing or is not one strong tag",
        )
        .problem_response(openapi, http::StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE)
        .register(router, openapi);

    router
}
