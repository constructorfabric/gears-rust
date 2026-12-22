//! REST projections of [`ResourceGroupApi`] and [`PlatformResourceGroupReadApi`].
//!
//! Carry the HTTP method/path annotations consumed by
//! `#[toolkit::rest_contract]`. With the `rest-client` feature the macro emits
//! `ResourceGroupApiRestClient` / `PlatformResourceGroupReadApiRestClient` and
//! their directory-resolving wrappers, which implement the base contracts over
//! HTTP; with `rest-server` it emits the route registration for the methods not
//! marked `#[server_manual]`.
//!
//! # Tenant plane: `/resource-group/v1`
//!
//! [`ResourceGroupApiRest`] binds the contract onto the gear's public REST
//! API. Those routes already exist as hand-written `OperationBuilder` routes
//! (typed `OData` extraction, `201 Created`, the `force` flag), so their
//! methods are `#[server_manual]` and the gear keeps serving them; the
//! projection makes the generated client speak exactly that wire. The two
//! operations the public API had no route for get one each:
//! `DELETE /groups/{group_id}/cascade` (generated) and
//! `DELETE /memberships/{group_id}/type-family/{type_family}/{resource_id}`
//! (hand-written, its path segments are borrowed strings). Every route is
//! authenticated with the caller's bearer token, which the generated client
//! forwards from the `SecurityContext`; RG authorizes the original caller.
//!
//! # Platform plane: `/resource-group/v1/platform`
//!
//! [`PlatformResourceGroupReadApiRest`] serves the unscoped reads of
//! [`PlatformResourceGroupReadApi`]. The routes are authenticated on the
//! platform plane: the generated client attaches the process's internal
//! credential (`X-ToolKit-Internal-Token`), the server validates it into a
//! `PlatformSecurityContext`, and a tenant bearer is refused. They are
//! internal (not exposed at the edge). All of them take an `OData` query and
//! are hand-written in the gear for the same reason as the tenant lists.
//!
//! # Queries
//!
//! A list method takes `&ODataQuery`. The generated client serializes it with
//! its `Serialize` impl from `toolkit-odata` (`$filter`, `$orderby`, `$select`,
//! `limit`, `cursor`), and the server's `OData` extractor parses it back, so an
//! AST built in code reaches the server unchanged; a filter with no `$filter`
//! spelling fails the call before it is sent.

use toolkit_canonical_errors::CanonicalError;
use toolkit_odata::{ODataQuery, Page};
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use uuid::Uuid;

use crate::api::{PlatformResourceGroupReadApi, ResourceGroupApi};
use crate::models::{
    CreateGroupRequest, ResourceGroup, ResourceGroupMembership, ResourceGroupWithDepth,
    UpdateGroupRequest,
};

/// HTTP projection of [`ResourceGroupApi`] (tenant plane).
#[toolkit::rest_contract(base_path = "/resource-group/v1", require_full_coverage)]
pub trait ResourceGroupApiRest: ResourceGroupApi {
    /// `POST /resource-group/v1/groups`.
    #[post("/groups")]
    #[server_manual]
    async fn create_group(
        &self,
        ctx: &SecurityContext,
        request: CreateGroupRequest,
    ) -> Result<ResourceGroup, CanonicalError>;

    /// `GET /resource-group/v1/groups/{group_id}`.
    #[get("/groups/{group_id}")]
    #[retryable]
    #[server_manual]
    async fn get_group(
        &self,
        ctx: &SecurityContext,
        group_id: Uuid,
    ) -> Result<ResourceGroup, CanonicalError>;

    /// `GET /resource-group/v1/groups`.
    #[get("/groups")]
    #[retryable]
    #[server_manual]
    async fn list_groups(
        &self,
        ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<ResourceGroup>, CanonicalError>;

    /// `PUT /resource-group/v1/groups/{group_id}`.
    #[put("/groups/{group_id}")]
    #[server_manual]
    async fn update_group(
        &self,
        ctx: &SecurityContext,
        group_id: Uuid,
        request: UpdateGroupRequest,
    ) -> Result<ResourceGroup, CanonicalError>;

    /// `DELETE /resource-group/v1/groups/{group_id}`.
    #[delete("/groups/{group_id}")]
    #[server_manual]
    async fn delete_group(
        &self,
        ctx: &SecurityContext,
        group_id: Uuid,
    ) -> Result<(), CanonicalError>;

    /// `DELETE /resource-group/v1/groups/{group_id}/cascade` — the same
    /// operation as `DELETE /groups/{group_id}?force=true`.
    #[delete("/groups/{group_id}/cascade")]
    async fn delete_group_cascade(
        &self,
        ctx: &SecurityContext,
        group_id: Uuid,
    ) -> Result<(), CanonicalError>;

    /// `GET /resource-group/v1/groups/{group_id}/descendants`.
    #[get("/groups/{group_id}/descendants")]
    #[retryable]
    #[server_manual]
    async fn get_group_descendants(
        &self,
        ctx: &SecurityContext,
        group_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Page<ResourceGroupWithDepth>, CanonicalError>;

    /// `GET /resource-group/v1/groups/{group_id}/ancestors`.
    #[get("/groups/{group_id}/ancestors")]
    #[retryable]
    #[server_manual]
    async fn get_group_ancestors(
        &self,
        ctx: &SecurityContext,
        group_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Page<ResourceGroupWithDepth>, CanonicalError>;

    /// `POST /resource-group/v1/memberships/{group_id}/{resource_type}/{resource_id}`.
    #[post("/memberships/{group_id}/{resource_type}/{resource_id}")]
    #[server_manual]
    async fn add_membership(
        &self,
        ctx: &SecurityContext,
        group_id: Uuid,
        resource_type: &str,
        resource_id: &str,
    ) -> Result<ResourceGroupMembership, CanonicalError>;

    /// `DELETE /resource-group/v1/memberships/{group_id}/{resource_type}/{resource_id}`.
    #[delete("/memberships/{group_id}/{resource_type}/{resource_id}")]
    #[server_manual]
    async fn remove_membership(
        &self,
        ctx: &SecurityContext,
        group_id: Uuid,
        resource_type: &str,
        resource_id: &str,
    ) -> Result<(), CanonicalError>;

    /// `DELETE /resource-group/v1/memberships/{group_id}/type-family/{type_family}/{resource_id}`.
    #[delete("/memberships/{group_id}/type-family/{type_family}/{resource_id}")]
    #[server_manual]
    async fn remove_resource_memberships(
        &self,
        ctx: &SecurityContext,
        group_id: Uuid,
        type_family: &str,
        resource_id: &str,
    ) -> Result<(), CanonicalError>;

    /// `GET /resource-group/v1/memberships`.
    #[get("/memberships")]
    #[retryable]
    #[server_manual]
    async fn list_memberships(
        &self,
        ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<ResourceGroupMembership>, CanonicalError>;
}

// @cpt-begin:cpt-cf-resource-group-flow-integration-auth-platform-request:p2:inst-platform-1
/// HTTP projection of [`PlatformResourceGroupReadApi`] (platform plane).
#[toolkit::rest_contract(base_path = "/resource-group/v1/platform", require_full_coverage)]
pub trait PlatformResourceGroupReadApiRest: PlatformResourceGroupReadApi {
    /// `GET /resource-group/v1/platform/groups/{group_id}/descendants`.
    #[get("/groups/{group_id}/descendants")]
    #[retryable]
    #[server_manual]
    async fn get_group_descendants(
        &self,
        ctx: &PlatformSecurityContext,
        group_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Page<ResourceGroupWithDepth>, CanonicalError>;

    /// `GET /resource-group/v1/platform/groups/{group_id}/ancestors`.
    #[get("/groups/{group_id}/ancestors")]
    #[retryable]
    #[server_manual]
    async fn get_group_ancestors(
        &self,
        ctx: &PlatformSecurityContext,
        group_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Page<ResourceGroupWithDepth>, CanonicalError>;

    /// `GET /resource-group/v1/platform/groups`.
    #[get("/groups")]
    #[retryable]
    #[server_manual]
    async fn list_groups(
        &self,
        ctx: &PlatformSecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<ResourceGroup>, CanonicalError>;

    /// `GET /resource-group/v1/platform/groups/{group_id}`.
    #[get("/groups/{group_id}")]
    #[retryable]
    #[server_manual]
    async fn get_group(
        &self,
        ctx: &PlatformSecurityContext,
        group_id: Uuid,
    ) -> Result<ResourceGroup, CanonicalError>;

    /// `GET /resource-group/v1/platform/memberships`.
    #[get("/memberships")]
    #[retryable]
    #[server_manual]
    async fn list_memberships(
        &self,
        ctx: &PlatformSecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<ResourceGroupMembership>, CanonicalError>;
}
// @cpt-end:cpt-cf-resource-group-flow-integration-auth-platform-request:p2:inst-platform-1
