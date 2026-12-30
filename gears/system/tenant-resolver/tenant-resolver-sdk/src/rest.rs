//! REST projection of [`PlatformTenantResolverApi`] (DESIGN §3.3). `crate::rest_server`
//! exposes route registration. `crate::rest_client` exposes only sanitized clients so
//! peer diagnostics stay private.
//!
//! All routes are retryable reads authenticated solely by `X-ToolKit-Internal-Token`.
//! GET options use query parameters. The two POST operations accept JSON bodies.
//! A batch of 1,000 ids can exceed URL limits.
//!
//! Errors use `application/problem+json` (DESIGN §3.3).
//!
//! - `400` for malformed JSON or invalid parameters, `413` above `rest.max_body_bytes`,
//!   `415` for missing JSON content type, `422` for the wrong JSON shape
//!   (including missing or malformed ancestry ids and unknown barrier modes in the body).
//! - `401` for missing or rejected workload tokens, `403` for plugin refusal.
//! - `404` with the tenant resource type for missing tenants.
//! - `503` without a usable plugin, `500` with neutral text for unexpected failures.

use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

use crate::contract::PlatformTenantResolverApi;
use crate::models::{
    GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions, GetDescendantsPage,
    GetRootTenantOptions, GetRootTenantResponse, GetTenantOptions, GetTenantResponse,
    GetTenantsRequest, GetTenantsResponse, IsAncestorRequest, IsAncestorResponse, TenantId,
};

/// HTTP projection of [`PlatformTenantResolverApi`].
#[toolkit::rest_contract(base_path = "/tenant-resolver/v1/platform", unconditional)]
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

    /// `POST /tenant-resolver/v1/platform/tenants:batchGet`: the tenants of up to 1000
    /// ids that exist, missing ones omitted; more ids or a repeated status is
    /// `400`.
    #[post("/tenants:batchGet")]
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

    /// `POST /tenant-resolver/v1/platform/tenants:checkAncestry`:
    /// whether `descendant_id` is a strict descendant of `ancestor_id`; `404`
    /// when either does not exist.
    #[post("/tenants:checkAncestry")]
    #[retryable]
    async fn is_ancestor(
        &self,
        ctx: PlatformSecurityContext,
        req: IsAncestorRequest,
    ) -> Result<IsAncestorResponse, CanonicalError>;
}
