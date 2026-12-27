//! `OperationBuilder` route registration for the members of user groups:
//! `/account-management/v1/tenants/{tenant_id}/user-groups/{group_id}/members*`
//! and `/account-management/v1/tenants/{tenant_id}/user-group-memberships`.

use std::time::Duration;

use axum::Router;
use toolkit::api::OpenApiRegistry;
use toolkit::api::operation_builder::OperationBuilder;

use super::user_groups::{
    API_TAG, CHANGE_UNAVAILABLE, GROUP_PARAM, TENANT_PARAM, UNAVAILABLE, idempotency_key,
    idempotency_replayed,
};
use crate::api::rest::{dto, handlers};
use crate::domain::user_group::membership::model::ADMISSION_LIFETIME;
use crate::domain::user_group::membership::query::MembershipField;

const MEMBERS_PATH: &str =
    "/account-management/v1/tenants/{tenant_id}/user-groups/{group_id}/members";
const MEMBER_PATH: &str =
    "/account-management/v1/tenants/{tenant_id}/user-groups/{group_id}/members/{user_id}";
const MEMBERSHIPS_PATH: &str = "/account-management/v1/tenants/{tenant_id}/user-group-memberships";

const USER_PARAM: &str = "User UUID, as the identity provider issued it";
const LIMIT_PARAM: &str = "Number of rows per page, 1 to 100. Default 50.";

/// The time limit of an addition in the gateway, whose default for a request is
/// 30 seconds. The checks may take [`ADMISSION_LIFETIME`]. The rest is for what
/// comes before the snapshot and for the commit. With a shorter limit a client
/// would get no answer to an addition that is committed a moment later.
pub(super) const ADDITION_TIMEOUT: Duration = ADMISSION_LIFETIME
    .unsigned_abs()
    .saturating_add(Duration::from_secs(10));

pub(super) fn register_user_group_members_routes(
    mut router: Router,
    openapi: &dyn OpenApiRegistry,
) -> Router {
    router = OperationBuilder::put(MEMBER_PATH)
        .operation_id("account_management.add_user_group_member")
        .summary("Add a user to a user group")
        .description(
            "Make the user a member of the group. The answer is the same for a user who is a \
             member already. AM first confirms with the identity provider that the tenant has \
             this user, and asks the grant authority whether the caller may assign the roles of \
             the group. A user that does not exist, a user of another tenant and a service \
             account give the same 404. `Idempotency-Key` is required: without it a client that \
             repeats a request after a lost answer would undo a removal in between. Do not \
             repeat a request after 24 hours, but read the members and send a new key. 403 has \
             `context.reason = CROSS_TENANT_DENIED` when the caller may not add members, and \
             the reason of the grant authority when the caller may not assign a role of the \
             group, or `REFUSED_BY_GRANT_AUTHORITY` if it gave none that can be passed on. 409 \
             has `GROUP_DELETING` or `USER_DELETION_PENDING` for a group or a user that is \
             being deleted. It has `GROUP_CHANGED` when, while the user was checked, the same \
             user was removed from the group or a deletion of the group began and was blocked, \
             or the checks took longer than 60 seconds. Removals of other users do not lead to \
             it. AM does not start again by itself, because a removal that was confirmed must \
             stay. After `GROUP_CHANGED` and `SERIALIZATION_CONFLICT` nothing was changed, and \
             the same request can be sent again with the same key. 429 has a violation with the \
             subject `user_group_memberships` for a user who is in as many groups as the \
             deployment allows. A deployment that does not use the user groups of AM answers 400 \
             with a violation of type `USER_GROUPS_DISABLED`.",
        )
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .path_param("tenant_id", TENANT_PARAM)
        .path_param("group_id", GROUP_PARAM)
        .path_param("user_id", USER_PARAM)
        .param(idempotency_key().required(true))
        .request_timeout(ADDITION_TIMEOUT)
        .handler(handlers::add_user_group_member)
        .no_content_response(http::StatusCode::NO_CONTENT, "The user is a member")
        .response_header(idempotency_replayed())
        .standard_errors(openapi)
        .problem_response(
            openapi,
            http::StatusCode::FORBIDDEN,
            "The caller may not add members, or may not assign a role of the group",
        )
        .problem_response(
            openapi,
            http::StatusCode::NOT_FOUND,
            "No such tenant, group or user for this caller",
        )
        .problem_response(
            openapi,
            http::StatusCode::CONFLICT,
            "The group or the user is being deleted, or the checks were out of date. In the \
             second case the same request can be sent again with the same key",
        )
        .problem_response(
            openapi,
            http::StatusCode::TOO_MANY_REQUESTS,
            "The user is in as many groups as the deployment allows",
        )
        .problem_response(
            openapi,
            http::StatusCode::NOT_IMPLEMENTED,
            "The identity provider cannot read a single user",
        )
        .problem_response(
            openapi,
            http::StatusCode::SERVICE_UNAVAILABLE,
            "The identity provider, the grant authority, the policy service or the database \
             gives no answer, too many changes are waiting, or the grant mode is being changed. If \
             the detail says that the change may have been made, send the request again with the \
             same Idempotency-Key",
        )
        .register(router, openapi);

    router = OperationBuilder::delete(MEMBER_PATH)
        .operation_id("account_management.remove_user_group_member")
        .summary("Remove a user from a user group")
        .description(
            "Make sure that the user is not a member of the group. The answer is the same for a \
             user who is not a member or does not exist. An addition of the same user to this \
             group that AM is checking at the moment ends with `GROUP_CHANGED`, and additions of \
             other users go on. Neither the identity provider nor the grant authority is asked. \
             It works while the group is being deleted, and in a deployment that does not use the \
             user groups of AM any more. An `Idempotency-Key` is optional.",
        )
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .path_param("tenant_id", TENANT_PARAM)
        .path_param("group_id", GROUP_PARAM)
        .path_param("user_id", USER_PARAM)
        .param(idempotency_key())
        .handler(handlers::remove_user_group_member)
        .no_content_response(http::StatusCode::NO_CONTENT, "The user is not a member")
        .response_header(idempotency_replayed())
        .standard_errors(openapi)
        .problem_response(
            openapi,
            http::StatusCode::SERVICE_UNAVAILABLE,
            CHANGE_UNAVAILABLE,
        )
        .register(router, openapi);

    router = OperationBuilder::get(MEMBERS_PATH)
        .operation_id("account_management.list_user_group_members")
        .summary("List the members of a user group")
        .description(
            "List the users of the group, ordered by `user_id`. The group may be in any state. \
             A group that does not exist and a group that the caller may not see give the same \
             404. `display_name` and `username` need the permission to list users. Without it, \
             or when the identity provider does not give them, they are absent and the member \
             is there all the same. `limit` is 1 to 100, anything else is 400. `$filter`, \
             `$orderby` and `$select` are 400. A cursor continues only the list it was issued \
             for: with another group, tenant, caller or visibility of the caller it is 400 \
             `FILTER_MISMATCH`.",
        )
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .path_param("tenant_id", TENANT_PARAM)
        .path_param("group_id", GROUP_PARAM)
        .query_param_typed("limit", false, LIMIT_PARAM, "integer")
        .query_param("cursor", false, "Cursor for pagination")
        .handler(handlers::list_user_group_members)
        .json_response_with_schema::<toolkit_odata::Page<dto::UserGroupMemberDto>>(
            openapi,
            http::StatusCode::OK,
            "Page of members",
        )
        .standard_errors(openapi)
        .problem_response(openapi, http::StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE)
        .register(router, openapi);

    router = OperationBuilder::get(MEMBERSHIPS_PATH)
        .operation_id("account_management.list_user_group_memberships")
        .summary("List the links between users and user groups")
        .description(
            "List the groups of 1 to 100 users, or the members of one group, as pairs of ids \
             ordered by `user_id` and then by `group_id`. `$filter` is required and is exactly \
             one of `user_id in (...)` and `group_id eq ...`. Anything else is 400, and there \
             is no way to ask for all links of the tenant. A link to a group that the caller \
             may not see is left out. A user without a visible link gives no row, whether or \
             not the user exists. A group in `$filter` that the caller may not see is the same \
             404 as one that does not exist. `group_name` needs the permission to read the \
             group, and `user_display_name` the permission to list users. A name that is not \
             permitted or cannot be read in time is absent, and the link is there all the same. \
             `limit` \
             is 1 to 100, anything else is 400. `$orderby` and `$select` are 400. A cursor \
             continues only the list it was issued for: with another `$filter`, tenant, caller \
             or visibility of the caller it is 400 `FILTER_MISMATCH`.",
        )
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .path_param("tenant_id", TENANT_PARAM)
        .query_param_typed("limit", false, LIMIT_PARAM, "integer")
        .query_param("cursor", false, "Cursor for pagination")
        .handler(handlers::list_user_group_memberships)
        .json_response_with_schema::<toolkit_odata::Page<dto::UserGroupMembershipDto>>(
            openapi,
            http::StatusCode::OK,
            "Page of links",
        )
        .with_required_odata_filter::<MembershipField>()
        .standard_errors(openapi)
        .problem_response(openapi, http::StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE)
        .register(router, openapi);

    router
}
