//! The tenant resolver contracts.
//!
//! [`PlatformTenantResolverApi`] is what consumers call, through `ClientHub` in process
//! or a directory-resolved client out of process. The resolver serves it by
//! delegating to the [`TenantResolverPluginBackend`] it selects by vendor; plugins
//! run in the resolver's process.
//!
//! Both contracts are on the platform plane: callers pass
//! [`PlatformSecurityContext::outbound_marker`], and the answer never depends on
//! the caller. Remote calls carry the caller's workload identity, which the
//! resolver uses for request diagnostics. Any authenticated
//! platform workload may read any tenant (a known limitation of V1).
//!
//! Adding a method breaks all implementations because `#[toolkit::contract]`
//! generates no default bodies; options and responses are structs so that
//! fields can be added instead.

use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

use crate::models::{
    GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions, GetDescendantsPage,
    GetRootTenantOptions, GetRootTenantResponse, GetTenantOptions, GetTenantResponse,
    GetTenantsRequest, GetTenantsResponse, IsAncestorOptions, IsAncestorResponse, TenantId,
};

/// Consumer API of the tenant resolver: reads of the tenant hierarchy.
///
/// Errors are canonical (see [`crate::error`]): a missing tenant is a tenant
/// `NotFound` ([`crate::error::is_tenant_not_found`]).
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
    /// are skipped, each tenant appears once, order is not guaranteed.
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

    /// One page of the descendants of `id`, in pre-order with siblings ordered
    /// by id. For a stable tree, concatenating the pages yields the same
    /// pre-order as a single traversal. Without a status filter, each parent is
    /// the starting tenant or comes before its children, possibly on an earlier
    /// page (see [`crate::paging`]).
    ///
    /// Under `BarrierMode::Respect` a self-managed descendant and its subtree
    /// are left out. The status filter selects what is emitted, not what is
    /// walked: the children of a tenant it leaves out keep its id in `parent_id`.
    ///
    /// Use [`PlatformTenantResolverApiExt::get_all_descendants`](crate::PlatformTenantResolverApiExt::get_all_descendants)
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

/// The plugin contract: a tenant source behind the resolver.
///
/// The same operations and semantics as [`PlatformTenantResolverApi`]. A plugin takes
/// nothing from `ctx`, pages descendants with [`paginate`](crate::paginate),
/// which keeps the order of the contract across pages, returns canonical errors,
/// and passes the conformance suite of `testing::conformance` (feature
/// `test-util`). The resolver turns any error category outside the documented ones into
/// `Internal` and never forwards a plugin's text. Register the implementation
/// in `ClientHub` under the plugin's GTS instance scope.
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
