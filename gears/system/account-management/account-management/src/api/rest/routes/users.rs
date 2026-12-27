//! `OperationBuilder` route registration for the
//! `/account-management/v1/tenants/{tenant_id}/users*` endpoints.

use std::time::Duration;

use axum::Router;
use toolkit::api::OpenApiRegistry;
use toolkit::api::operation_builder::{OperationBuilder, OperationBuilderODataExt};

use crate::api::rest::{dto, handlers};
use crate::domain::user::service::DELETION_LIMIT;

const API_TAG: &str = "Tenant Users";

/// Collection path: `GET / POST /tenants/{tenant_id}/users`.
const COLLECTION_PATH: &str = "/account-management/v1/tenants/{tenant_id}/users";
/// Single-user path: `DELETE /tenants/{tenant_id}/users/{user_id}`.
const ENTRY_PATH: &str = "/account-management/v1/tenants/{tenant_id}/users/{user_id}";

/// The time limit of a deletion in the gateway, whose default for a request is 30
/// seconds. AM itself stops a little earlier, so that the client always hears whether the
/// user is deleted.
///
/// A lower `defaults.max_request_timeout` of the gateway would win over it. The design
/// says so to operators, in "Operating User Groups".
const DELETION_TIMEOUT: Duration = DELETION_LIMIT.saturating_add(Duration::from_secs(5));

/// What a client has to know about the deletion of a user.
const DELETION: &str = "Deprovision a user from the tenant via the configured IdP plugin. Idempotent: \
     returns 204 No Content whether the IdP removed the row or reported the user as \
     already absent; a subsequent retry of the same DELETE also returns 204. \
     Provider implementations MUST NOT silently no-op on a genuinely supported \
     mutating operation -- unsupported deprovision surfaces as \
     `code=idp_unsupported_operation`. 400 (`code=validation`) has two causes. The tenant \
     is not active: this says nothing about the user, whom an earlier request can have \
     deleted. Or the provider holds the user but does not manage it, for example the \
     platform administrator bound at bootstrap: then the user still exists and nothing \
     was changed; delete such a user in the IdP. 500 (`code=internal`) comes from before \
     this request asked the IdP to delete the user. As a rule the provider found a record \
     with this id but could not verify its tenant or type. Then the user still exists, \
     and a retry does not help until the record is repaired in the IdP. An internal \
     failure of AM has the same code and says nothing about the user. When the IdP has \
     deleted the user, AM removes it from the user groups of the tenant, and then other \
     parts of the platform clean up. Whatever fails or takes too long after the \
     deletion, the answer is 503 with `context.reason = USER_DELETED_CLEANUP_PENDING`: \
     the user is deleted, and AM goes on with the cleanup by itself. If the deletion at \
     the IdP fails in any other way than a clear refusal, or does not end in time, the \
     user may be gone or not, and the answer is 503 with a detail that says so. Until \
     this is settled the user stays in its groups and cannot be added to another one. \
     Repeat the request to finish the deletion. If nobody does, AM asks the IdP after \
     about five minutes whether the user still exists; it never deletes a user on its \
     own. A 503 that says neither of the two comes from before this request asked the \
     IdP to delete the user. It says nothing about the user, whom an earlier request can \
     have deleted. AM records each step of a deletion, and takes turns for that with the \
     changes of user groups in the tenant. If they keep the database busy, the answer is \
     409 (`context.reason = SERIALIZATION_CONFLICT`), and if too many of them wait, in \
     the tenant or in all tenants together, it is 503 with `Retry-After` and a detail \
     that says so. Nothing was deleted in these two cases, and the request can be \
     repeated. Both can happen also in a deployment that does not use user groups, when \
     many users are deleted at once.";

pub(super) fn register_users_routes(mut router: Router, openapi: &dyn OpenApiRegistry) -> Router {
    // GET /account-management/v1/tenants/{tenant_id}/users
    router = OperationBuilder::get(COLLECTION_PATH)
        .operation_id("account_management.list_tenant_users")
        .summary("List users provisioned in a tenant")
        .description(
            "List users provisioned in the tenant via the configured IdP plugin. \
             Filter via OData `$filter` over `id` (Uuid), `username`, `email`, \
             `display_name`, `first_name`, `last_name` (String) with operators \
             `eq`, `ne`, `in`, and `contains` / `startswith` / `endswith` on \
             String fields (case-insensitive); combine via `and` / `or` / `not`. \
             Sort via `$orderby` over the same fields (default: `username ASC, id ASC` \
             with `id ASC` tiebreaker appended even when the caller supplies their own \
             order). `$filter=id eq <uuid>` with `limit=1` (the toolkit-style \
             page-size param; `$top` is not honoured) narrows the listing to one \
             user; an empty page is a success, not a 404. The listing shows the \
             users the provider keeps as members of the tenant, so an empty page is \
             not proof that the user is absent: a user can be bound to the tenant \
             without being such a member, for example the platform administrator \
             bound at bootstrap. Cursor pagination is opaque; caller MUST NOT change `$filter` or `$orderby` between \
             continuation requests with the same cursor. AM persists no local user \
             state; every read is a pass-through to the IdP.",
        )
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .path_param("tenant_id", "Tenant UUID")
        .query_param_typed(
            "limit",
            false,
            "Maximum number of users to return. Optional in general -- \
             omitting it falls back to a server-chosen page size. \
             Conditionally required: when combined with \
             `$filter=id eq <uuid>` it MUST be exactly 1, or the request \
             is rejected with 400 -- `$top` is not honoured as a \
             substitute.",
            "integer",
        )
        .query_param("cursor", false, "Cursor for pagination")
        .with_odata_filter::<account_management_sdk::IdpUserFilterField>()
        .with_odata_orderby::<account_management_sdk::IdpUserFilterField>()
        .handler(handlers::list_users)
        .json_response_with_schema::<toolkit_odata::Page<dto::UserDto>>(
            openapi,
            http::StatusCode::OK,
            "Paginated list of tenant users",
        )
        .standard_errors(openapi)
        // 501 / 503 are outside the standard set: `idp_unsupported_operation`
        // and `idp_unavailable` surface from `IdpPluginClient`.
        .problem_response(
            openapi,
            http::StatusCode::NOT_IMPLEMENTED,
            "IdP plugin does not support the requested operation",
        )
        .problem_response(
            openapi,
            http::StatusCode::SERVICE_UNAVAILABLE,
            "IdP unavailable (transport failure or timeout)",
        )
        .register(router, openapi);

    // POST /account-management/v1/tenants/{tenant_id}/users
    router = OperationBuilder::post(COLLECTION_PATH)
        .operation_id("account_management.create_tenant_user")
        .summary("Provision a user in a tenant")
        .description(
            "Provision a user in the tenant via the configured IdP plugin. AM persists no \
             local user state -- the IdP becomes the source of truth on success. Returns \
             HTTP 201 Created with the projected user body. AM does NOT expose a per-user \
             GET; clients that need to re-read the user use the filtered listing \
             `GET /tenants/{tenant_id}/users?$filter=id eq <uuid>&limit=1`.",
        )
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .path_param("tenant_id", "Tenant UUID")
        .json_request::<dto::UserCreateRequestDto>(openapi, "User provisioning payload")
        .handler(handlers::create_user)
        .json_response_with_schema::<dto::UserDto>(
            openapi,
            http::StatusCode::CREATED,
            "Tenant user provisioned",
        )
        .standard_errors(openapi)
        .problem_response(
            openapi,
            http::StatusCode::NOT_IMPLEMENTED,
            "IdP plugin does not support user provisioning",
        )
        .problem_response(
            openapi,
            http::StatusCode::SERVICE_UNAVAILABLE,
            "IdP unavailable (transport failure or timeout)",
        )
        .register(router, openapi);

    // DELETE /account-management/v1/tenants/{tenant_id}/users/{user_id}
    router = OperationBuilder::delete(ENTRY_PATH)
        .operation_id("account_management.delete_tenant_user")
        .summary("Deprovision a user from a tenant")
        .description(DELETION)
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .path_param("tenant_id", "Tenant UUID")
        .path_param("user_id", "IdP-issued UUID user identifier")
        .request_timeout(DELETION_TIMEOUT)
        .handler(handlers::delete_user)
        .no_content_response(http::StatusCode::NO_CONTENT, "User deprovisioned")
        .standard_errors(openapi)
        .problem_response(
            openapi,
            http::StatusCode::NOT_IMPLEMENTED,
            "IdP plugin does not support user deprovisioning",
        )
        .problem_response(
            openapi,
            http::StatusCode::CONFLICT,
            "Other changes in the tenant kept the database busy; nothing was deleted, and the \
             request can be repeated",
        )
        .problem_response(
            openapi,
            http::StatusCode::SERVICE_UNAVAILABLE,
            "IdP unavailable (transport failure or timeout), too many changes are waiting, or \
             the user is deleted and the cleanup is not finished \
             (`USER_DELETED_CLEANUP_PENDING`); the request can be repeated",
        )
        .register(router, openapi);

    // PATCH /account-management/v1/tenants/{tenant_id}/users/{user_id}
    router = OperationBuilder::patch(ENTRY_PATH)
        .operation_id("account_management.update_tenant_user")
        .summary("Update mutable attributes of a tenant user")
        .description(
            "Apply a JSON Merge Patch (RFC 7396) to a user's mutable attributes via the \
             configured IdP plugin. AM persists no local user state; the update is a \
             pass-through and the IdP remains the source of truth. Omitted fields are left \
             unchanged; an explicit `null` clears a nullable profile field (`email`, \
             `display_name`, `first_name`, `last_name`); `username` may be renamed (send a \
             value) but NOT cleared (an explicit `null` is rejected); `password` sets a new \
             credential and is never echoed back. Returns 200 OK with the post-update user \
             body projected through `gts.cf.core.am.user.v1~`. An empty patch is rejected \
             with `code=validation`. Unlike DELETE, a patch against a user the IdP reports \
             absent returns 404 -- it is NOT folded into success. A username rename that \
             collides with an existing login returns 409. Attributes the provider manages \
             and does not allow AM to override (e.g. federated from a read-only mapper) \
             return 400 with one `context.field_violations[]` entry per refused property, \
             each naming the refused request property in `.field` with \
             `.reason=IDP_MANAGED_FIELD`, so a client can disable those inputs in one pass; \
             this is deliberately NOT a 403, since writability is a property of the \
             provider's schema rather than of the caller's grants.",
        )
        .tag(API_TAG)
        .authenticated()
        .no_license_required()
        .path_param("tenant_id", "Tenant UUID")
        .path_param("user_id", "IdP-issued UUID user identifier")
        .json_request::<dto::UserUpdateRequestDto>(openapi, "User attributes merge patch")
        .handler(handlers::update_user)
        .json_response_with_schema::<dto::UserDto>(
            openapi,
            http::StatusCode::OK,
            "Updated tenant user",
        )
        .standard_errors(openapi)
        // 501 / 503 are outside the standard set: `idp_unsupported_operation`
        // and `idp_unavailable` surface from `IdpPluginClient`.
        .problem_response(
            openapi,
            http::StatusCode::NOT_IMPLEMENTED,
            "IdP plugin does not support user updates",
        )
        .problem_response(
            openapi,
            http::StatusCode::SERVICE_UNAVAILABLE,
            "IdP unavailable (transport failure or timeout)",
        )
        .register(router, openapi);

    router
}
