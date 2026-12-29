//! REST projection of [`PlatformTenantResolverApi`] (tenant-resolver DESIGN §3.3).
//!
//! `rest-server` exposes route registration to the resolver. `rest-client`
//! backs the sanitized clients of [`crate::rest_client`]; the generated clients
//! stay private to this module, so no consumer can reach a client whose errors
//! carry the peer's text.
//!
//! Every route is internal and platform-authenticated: the caller presents its
//! workload token (`X-ToolKit-Internal-Token`) and nothing else. Options travel
//! in the query string; `get_tenants` is a `POST` because up to 1000 ids do not
//! fit a URL. Every operation is a read and is marked `#[retryable]`.
//!
//! Errors are `application/problem+json`; the full table is in the
//! tenant-resolver DESIGN §3.3. Among them: a missing tenant is `404` with the
//! tenant resource type; a bad `limit`, cursor or id list is `400`; no usable
//! plugin is `503`; an unexpected failure is `500` with a neutral text. A body
//! above the resolver's `rest.max_body_bytes` is `413`, malformed JSON `400`,
//! well-formed JSON of the wrong shape `422`, a body without a JSON content
//! type `415`. A missing or rejected workload token is `401` from the host's
//! middleware, and `403` is reserved for a plugin that refuses a caller.

use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

use crate::contract::PlatformTenantResolverApi;
use crate::models::{
    GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions, GetDescendantsPage,
    GetRootTenantOptions, GetRootTenantResponse, GetTenantOptions, GetTenantResponse,
    GetTenantsRequest, GetTenantsResponse, IsAncestorOptions, IsAncestorResponse, TenantId,
};

/// HTTP projection of [`PlatformTenantResolverApi`].
#[toolkit::rest_contract(base_path = "/tenant-resolver/v1/platform")]
pub trait PlatformTenantResolverApiRest: PlatformTenantResolverApi {
    /// `GET /tenant-resolver/v1/platform/tenants/{id}`: one tenant; `404` when it does
    /// not exist.
    #[get("/tenants/{id}")]
    #[retryable]
    async fn get_tenant(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetTenantOptions,
    ) -> Result<GetTenantResponse, CanonicalError>;

    /// `GET /tenant-resolver/v1/platform/root-tenant`: the root of the hierarchy.
    #[get("/root-tenant")]
    #[retryable]
    async fn get_root_tenant(
        &self,
        ctx: PlatformSecurityContext,
        options: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError>;

    /// `POST /tenant-resolver/v1/platform/tenants/lookup`: the tenants of up to 1000
    /// ids that exist, missing ones omitted; more ids or a repeated status is
    /// `400`.
    #[post("/tenants/lookup")]
    #[retryable]
    async fn get_tenants(
        &self,
        ctx: PlatformSecurityContext,
        req: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError>;

    /// `GET /tenant-resolver/v1/platform/tenants/{id}/ancestors`: the ancestor chain,
    /// direct parent first; `404` when the tenant does not exist.
    #[get("/tenants/{id}/ancestors")]
    #[retryable]
    async fn get_ancestors(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError>;

    /// `GET /tenant-resolver/v1/platform/tenants/{id}/descendants`: one page of the
    /// subtree in pre-order; `404` when the tenant does not exist, `400` for a
    /// bad `limit` or cursor.
    #[get("/tenants/{id}/descendants")]
    #[retryable]
    async fn get_descendants(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError>;

    /// `GET /tenant-resolver/v1/platform/tenants/{ancestor_id}/descendants/{descendant_id}`:
    /// whether `descendant_id` is a strict descendant of `ancestor_id`; `404`
    /// when either does not exist.
    #[get("/tenants/{ancestor_id}/descendants/{descendant_id}")]
    #[retryable]
    async fn is_ancestor(
        &self,
        ctx: PlatformSecurityContext,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        options: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError>;
}
