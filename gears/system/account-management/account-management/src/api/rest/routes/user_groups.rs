//! `OperationBuilder` route registration for the
//! `/account-management/v1/tenants/{tenant_id}/user-groups*` and
//! `/account-management/v1/tenants/{tenant_id}/user-group-deletions*` endpoints.

use std::time::Duration;

use account_management_sdk::UserGroupFilterField;
use axum::Router;
use toolkit::api::OpenApiRegistry;
use toolkit::api::operation_builder::{
    OperationBuilder, OperationBuilderODataExt, ParamSpec, ResponseHeaderSpec, ResponseHeaderType,
};

use super::user_group_members::ADDITION_TIMEOUT;
use crate::api::rest::handlers::user_groups::{DELETION_PATH, ENTRY_PATH};
use crate::api::rest::{dto, handlers};
use crate::domain::user_group::deletion::model::REQUEST_LIMIT;

pub(super) const API_TAG: &str = "User Groups";

const COLLECTION_PATH: &str = "/account-management/v1/tenants/{tenant_id}/user-groups";

/// The time limit of a deletion in the gateway. AM asks the grant authority as
/// for an addition, and the answer may take as long. AM itself stops a little
/// earlier, so that the client gets the address of the deletion.
///
/// A lower `defaults.max_request_timeout` of the gateway would win over it. The
/// design says so to operators, in "Operating User Groups".
const DELETION_TIMEOUT: Duration = ADDITION_TIMEOUT;

const _: () = assert!(REQUEST_LIMIT.as_secs() < DELETION_TIMEOUT.as_secs());

/// The largest body of a creation or a change. It has a name of at most 255
/// characters.
const BODY_LIMIT: usize = 8 * 1024;

pub(super) const TENANT_PARAM: &str = "UUID of the tenant that owns the user groups";
pub(super) const GROUP_PARAM: &str = "User group UUID";
pub(super) const UNAVAILABLE: &str = "Policy service or database unavailable";
/// For a request that changes something.
pub(super) const CHANGE_UNAVAILABLE: &str = "Policy service or database unavailable, or too many \
     changes are waiting. If the detail says that the change may have been made, send the request \
     again with the same Idempotency-Key, or read what is stored now";
const TOO_LARGE: &str = "The request body is larger than 8 KiB";
const NOT_JSON: &str = "The `Content-Type` of the request is not `application/json`";

fn etag() -> ResponseHeaderSpec {
    ResponseHeaderSpec::new(
        "ETag",
        "Strong tag of the version of the user group, for example \"3\". Send it back as \
         If-Match to change or to delete the group.",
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

fn retry_after() -> ResponseHeaderSpec {
    ResponseHeaderSpec::new(
        "Retry-After",
        "Seconds to wait before the outcome is read",
        ResponseHeaderType::Integer,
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
         again and changes nothing. The key belongs to the caller, the method and the path. A \
         repeated request is checked like a new one: 403 when the policy refuses the action, 400 \
         when the tenant is not active, 404 when the caller may not do this with the group any \
         more. A 503 that says so in `detail` and a 504 of the gateway leave open whether the \
         change was made: send the same request with the same key then.",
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
             characters. At least one of them must be visible, and none may be a control \
             character, a control of the text direction or one of the invisible characters \
             U+00AD, U+200B, U+2060 and U+FEFF. The name is unique in the tenant without regard \
             to letter case and to characters that leave nothing to see (what Unicode calls \
             `Default_Ignorable_Code_Point`, and U+2800): a taken name is 409 with \
             `context.reason = GROUP_NAME_TAKEN`, and the answer says nothing about the other \
             group. An `Idempotency-Key` that was used with another body is 409 with \
             `IDEMPOTENCY_KEY_REUSED`. The tenant must be active. A deployment that does not use \
             the user groups of AM answers 400 with a violation of type `USER_GROUPS_DISABLED`.",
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
        .body_limit(BODY_LIMIT, openapi)
        .problem_response(openapi, http::StatusCode::PAYLOAD_TOO_LARGE, TOO_LARGE)
        .problem_response(openapi, http::StatusCode::UNSUPPORTED_MEDIA_TYPE, NOT_JSON)
        .problem_response(
            openapi,
            http::StatusCode::SERVICE_UNAVAILABLE,
            CHANGE_UNAVAILABLE,
        )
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
        .body_limit(BODY_LIMIT, openapi)
        .problem_response(openapi, http::StatusCode::PAYLOAD_TOO_LARGE, TOO_LARGE)
        .problem_response(openapi, http::StatusCode::UNSUPPORTED_MEDIA_TYPE, NOT_JSON)
        .problem_response(
            openapi,
            http::StatusCode::PRECONDITION_REQUIRED,
            "If-Match is missing or is not one strong tag",
        )
        .problem_response(
            openapi,
            http::StatusCode::SERVICE_UNAVAILABLE,
            CHANGE_UNAVAILABLE,
        )
        .register(router, openapi);

    register_deletion_routes(router, openapi)
}

fn register_deletion_routes(mut router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    router = OperationBuilder::delete(ENTRY_PATH)
        .operation_id("account_management.delete_user_group")
        .summary("Delete a user group")
        .description(
            "Delete a user group with its memberships, if nothing depends on it. The users \
             remain. While a role is assigned to the group, or is about to be, the group is not \
             deleted: 409 with `context.reason = USER_GROUP_HAS_ASSIGNMENTS`. It is then active \
             again and has a new ETag. There is no way to force a deletion. \
             AM asks the grant authority. If it gives no answer in time, the answer is 202 with \
             the address of the deletion in `Location`. AM goes on by itself until it knows. \
             Until then the members keep their access, and the group accepts neither a change nor \
             a new member. Another request with the current ETag gets the same address. \
             409 has `IDEMPOTENCY_KEY_REUSED` for an `Idempotency-Key` that was used with another \
             `If-Match`. A repeated request with a key gets its first answer, also when the group \
             is gone. If that was 202, it stays 202: read the outcome at the address. Only when \
             the time of the first request was over while the deletion was just ending, the \
             repeated request gets 204 if the group is gone, and is a new request if it has \
             stayed. It works also in a deployment that does not use the user groups of AM any \
             more.",
        )
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .path_param("tenant_id", TENANT_PARAM)
        .path_param("group_id", GROUP_PARAM)
        .param(if_match())
        .param(idempotency_key())
        .request_timeout(DELETION_TIMEOUT)
        .handler(handlers::delete_user_group)
        .no_content_response(http::StatusCode::NO_CONTENT, "The user group is gone")
        .response_header(idempotency_replayed())
        .json_response_with_schema::<dto::UserGroupDeletionDto>(
            openapi,
            http::StatusCode::ACCEPTED,
            "It is not known yet whether the group can be deleted",
        )
        .response_header(ResponseHeaderSpec::new(
            "Location",
            "Address of the deletion, where its outcome can be read",
            ResponseHeaderType::String,
        ))
        .response_header(retry_after())
        .response_header(idempotency_replayed())
        .standard_errors(openapi)
        .problem_response(
            openapi,
            http::StatusCode::PRECONDITION_FAILED,
            "If-Match does not name the current version",
        )
        .problem_response(
            openapi,
            http::StatusCode::PRECONDITION_REQUIRED,
            "If-Match is missing or is not one strong tag",
        )
        .problem_response(
            openapi,
            http::StatusCode::SERVICE_UNAVAILABLE,
            CHANGE_UNAVAILABLE,
        )
        .register(router, openapi);

    router = OperationBuilder::get(DELETION_PATH)
        .operation_id("account_management.get_user_group_deletion")
        .summary("Read the outcome of the deletion of a user group")
        .description(
            "Read how the deletion of a user group stands, also after the group is gone. `outcome` \
             is `pending`, `blocked` or `deleted`. `blocked` has a `reason`, which names no role. \
             The outcome can be read for 24 hours after the end of the deletion. After that, and \
             for a deletion that does not exist or whose group the caller may not delete, the \
             answer is the same 404. It needs the permission to delete the group.",
        )
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .path_param("tenant_id", TENANT_PARAM)
        .path_param("operation_id", "UUID of the deletion, from `Location`")
        .handler(handlers::get_user_group_deletion)
        .json_response_with_schema::<dto::UserGroupDeletionDto>(
            openapi,
            http::StatusCode::OK,
            "The deletion",
        )
        .standard_errors(openapi)
        .problem_response(openapi, http::StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE)
        .register(router, openapi);

    router
}
