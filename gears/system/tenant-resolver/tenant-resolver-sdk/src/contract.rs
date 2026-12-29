//! Tenant resolver contracts.
//!
//! Consumers call [`PlatformTenantResolverApi`] locally through `ClientHub` or remotely
//! via directory discovery. The resolver delegates to a vendor-selected
//! [`TenantResolverPluginBackend`] in its own process.
//!
//! Both contracts use [`PlatformSecurityContext::outbound_marker`]. V1 lets any
//! authenticated platform workload read any tenant. Remote workload identity is used only
//! for diagnostics.
//!
//! `#[toolkit::contract]` generates no default methods. Extend option and response
//! structs where possible, since new methods break all implementations.

use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

use crate::models::{
    GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions, GetDescendantsPage,
    GetRootTenantOptions, GetRootTenantResponse, GetTenantOptions, GetTenantResponse,
    GetTenantsRequest, GetTenantsResponse, IsAncestorOptions, IsAncestorResponse, TenantId,
};

/// Read the tenant hierarchy. See [`crate::error`] for canonical errors and
/// [`crate::error::is_tenant_not_found`] for missing tenants.
#[toolkit::contract(gear = "tenant-resolver", version = "v1")]
pub trait PlatformTenantResolverApi: Send + Sync {
    /// The tenant `id`, whatever its status.
    ///
    /// # Errors
    ///
    /// A tenant `NotFound` when `id` does not exist.
    #[idempotency(SafeRead)]
    async fn get_tenant(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetTenantOptions,
    ) -> Result<GetTenantResponse, CanonicalError>;

    /// The root tenant: the only tenant without a parent.
    ///
    /// # Errors
    ///
    /// `Internal` when the tenant source does not hold exactly one root.
    #[idempotency(SafeRead)]
    async fn get_root_tenant(
        &self,
        ctx: PlatformSecurityContext,
        options: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError>;

    /// The tenants of `req.ids` that exist and match `req.status`. Missing ids
    /// are skipped, each tenant appears once, order is not guaranteed. For larger
    /// lookups use [`get_many_tenants`](crate::PlatformTenantResolverApiExt::get_many_tenants).
    ///
    /// # Errors
    ///
    /// `InvalidArgument` above [`MAX_GET_TENANTS_IDS`](crate::MAX_GET_TENANTS_IDS)
    /// ids or for a repeated status.
    #[idempotency(SafeRead)]
    async fn get_tenants(
        &self,
        ctx: PlatformSecurityContext,
        req: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError>;

    /// The tenant `id` and its ancestors, from the direct parent to the root.
    ///
    /// Under `BarrierMode::Respect` the chain is empty when `id` is
    /// self-managed, and ends at the first self-managed ancestor otherwise.
    ///
    /// # Errors
    ///
    /// A tenant `NotFound` when `id` does not exist.
    #[idempotency(SafeRead)]
    async fn get_ancestors(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError>;

    /// Page descendants in pre-order, sorting siblings by id. On a stable tree, pages
    /// form one traversal and parents precede children across page boundaries (see
    /// [`crate::paging`]).
    ///
    /// `BarrierMode::Respect` skips self-managed descendants and their subtrees. Status
    /// filters can omit parents, but children retain their original `parent_id`.
    ///
    /// Use [`get_all_descendants`](crate::PlatformTenantResolverApiExt::get_all_descendants)
    /// for the whole subtree.
    ///
    /// # Errors
    ///
    /// A tenant `NotFound` when `id` does not exist; `InvalidArgument` for a
    /// bad `limit` or cursor.
    #[idempotency(SafeRead)]
    async fn get_descendants(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError>;

    /// Whether `ancestor_id` is in the parent chain of `descendant_id`. A
    /// tenant is not its own ancestor. Under `BarrierMode::Respect` a
    /// self-managed `descendant_id`, or a self-managed tenant between the two,
    /// makes the answer `false`.
    ///
    /// # Errors
    ///
    /// A tenant `NotFound` when either tenant does not exist; the ancestor is
    /// reported when both are missing.
    #[idempotency(SafeRead)]
    async fn is_ancestor(
        &self,
        ctx: PlatformSecurityContext,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        options: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError>;
}

/// Implement [`PlatformTenantResolverApi`] semantics independently of `ctx`. Register the
/// backend in `ClientHub` under its GTS instance scope and run `testing::conformance`
/// (feature `test-util`). Use [`paginate`](crate::paginate) for contract ordering across
/// pages.
///
/// Return canonical errors. The resolver strips plugin text and maps undocumented
/// categories to `Internal`.
#[toolkit::contract(gear = "tenant-resolver", version = "v1")]
pub trait TenantResolverPluginBackend: Send + Sync {
    /// See [`PlatformTenantResolverApi::get_tenant`].
    ///
    /// # Errors
    ///
    /// A tenant `NotFound` when `id` does not exist.
    #[idempotency(SafeRead)]
    async fn get_tenant(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetTenantOptions,
    ) -> Result<GetTenantResponse, CanonicalError>;

    /// See [`PlatformTenantResolverApi::get_root_tenant`].
    ///
    /// # Errors
    ///
    /// `Internal` when the source does not hold exactly one root.
    #[idempotency(SafeRead)]
    async fn get_root_tenant(
        &self,
        ctx: PlatformSecurityContext,
        options: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError>;

    /// See [`PlatformTenantResolverApi::get_tenants`].
    ///
    /// # Errors
    ///
    /// When the source cannot be read.
    #[idempotency(SafeRead)]
    async fn get_tenants(
        &self,
        ctx: PlatformSecurityContext,
        req: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError>;

    /// See [`PlatformTenantResolverApi::get_ancestors`].
    ///
    /// # Errors
    ///
    /// A tenant `NotFound` when `id` does not exist.
    #[idempotency(SafeRead)]
    async fn get_ancestors(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError>;

    /// See [`PlatformTenantResolverApi::get_descendants`].
    ///
    /// # Errors
    ///
    /// A tenant `NotFound` when `id` does not exist; `InvalidArgument` for a
    /// bad `limit` or cursor.
    #[idempotency(SafeRead)]
    async fn get_descendants(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError>;

    /// See [`PlatformTenantResolverApi::is_ancestor`].
    ///
    /// # Errors
    ///
    /// A tenant `NotFound` when either tenant does not exist, the ancestor
    /// first.
    #[idempotency(SafeRead)]
    async fn is_ancestor(
        &self,
        ctx: PlatformSecurityContext,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        options: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError>;
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "contract_tests.rs"]
mod contract_tests;
