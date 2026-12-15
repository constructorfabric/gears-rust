//! Test doubles of the tenant resolver (feature `test-util`).
//!
//! - [`TenantTree`]: an in-memory tenant source with the semantics of the
//!   contract (barriers, statuses, pre-order with siblings by id, paging). It
//!   implements [`TenantResolverPluginBackend`] and passes [`conformance`].
//! - [`MockTenantResolver`]: a [`TenantResolverApi`] over a [`TenantTree`], with
//!   per-operation error injection and call counters, for consumers' tests.
//!
//! ```ignore
//! use std::sync::Arc;
//! use tenant_resolver_sdk::testing::{MockTenantResolver, Operation};
//! use tenant_resolver_sdk::{TenantInfo, TenantResolverApi, TenantStatus};
//!
//! let mock = Arc::new(MockTenantResolver::with_tenants(vec![
//!     TenantInfo::new(root, "root", TenantStatus::Active),
//!     TenantInfo::new(child, "child", TenantStatus::Active).with_parent_id(root),
//! ]));
//! hub.register::<dyn TenantResolverApi>(mock.clone());
//! // … exercise the consumer …
//! assert_eq!(mock.calls(Operation::GetAncestors), 1);
//! mock.assert_not_called(Operation::GetDescendants);
//! ```

pub mod conformance;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

use crate::contract::{TenantResolverApi, TenantResolverPluginBackend};
use crate::error::tenant_not_found;
use crate::models::{
    BarrierMode, GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions,
    GetDescendantsPage, GetRootTenantOptions, GetRootTenantResponse, GetTenantOptions,
    GetTenantResponse, GetTenantsRequest, GetTenantsResponse, IsAncestorOptions,
    IsAncestorResponse, TenantId, TenantInfo, TenantRef, matches_status,
};
use crate::paging::paginate;

/// An in-memory tenant source with the semantics of the contract.
///
/// Holds whatever tenants it is given; `get_root_tenant` fails with `Internal`
/// unless exactly one of them has no parent.
#[derive(Debug, Clone, Default)]
pub struct TenantTree {
    tenants: HashMap<TenantId, TenantInfo>,
}

impl TenantTree {
    /// A tree of `tenants`, linked by `parent_id`. A repeated id keeps the last.
    #[must_use]
    pub fn new(tenants: impl IntoIterator<Item = TenantInfo>) -> Self {
        Self {
            tenants: tenants.into_iter().map(|t| (t.id, t)).collect(),
        }
    }

    fn tenant(&self, id: TenantId) -> Result<&TenantInfo, CanonicalError> {
        self.tenants.get(&id).ok_or_else(|| tenant_not_found(id))
    }

    /// The tenant `id`.
    ///
    /// # Errors
    ///
    /// A tenant `NotFound` when `id` does not exist.
    pub fn get_tenant(&self, id: TenantId) -> Result<GetTenantResponse, CanonicalError> {
        self.tenant(id).cloned().map(GetTenantResponse::new)
    }

    /// The only tenant without a parent.
    ///
    /// # Errors
    ///
    /// `Internal` unless exactly one tenant has no parent.
    pub fn get_root_tenant(&self) -> Result<GetRootTenantResponse, CanonicalError> {
        let mut roots = self.tenants.values().filter(|t| t.parent_id.is_none());
        match (roots.next(), roots.next()) {
            (Some(root), None) => Ok(GetRootTenantResponse::new(root.clone())),
            _ => Err(
                CanonicalError::internal("the tenant tree does not have exactly one root").create(),
            ),
        }
    }

    /// The tenants of `req` that exist and match its status filter.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` when `req` is out of bounds.
    pub fn get_tenants(
        &self,
        req: &GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError> {
        req.validate()?;
        let mut seen = HashSet::new();
        let tenants = req
            .ids
            .iter()
            .filter(|id| seen.insert(**id))
            .filter_map(|id| self.tenants.get(id))
            .filter(|t| matches_status(*t, &req.status))
            .cloned()
            .collect();
        Ok(GetTenantsResponse::new(tenants))
    }

    /// The tenant `id` and its ancestors.
    ///
    /// # Errors
    ///
    /// A tenant `NotFound` when `id` does not exist.
    pub fn get_ancestors(
        &self,
        id: TenantId,
        options: &GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        let tenant = self.tenant(id)?;
        let respect = options.barrier_mode() == BarrierMode::Respect;
        let mut ancestors = Vec::new();
        if !(respect && tenant.self_managed) {
            let mut visited = HashSet::from([id]);
            let mut next = tenant.parent_id;
            while let Some(parent_id) = next {
                let Some(parent) = self.tenants.get(&parent_id) else {
                    break;
                };
                if !visited.insert(parent_id) {
                    break;
                }
                ancestors.push(TenantRef::from(parent));
                if respect && parent.self_managed {
                    break;
                }
                next = parent.parent_id;
            }
        }
        Ok(GetAncestorsResponse::new(tenant.into(), ancestors))
    }

    /// One page of the descendants of `id`.
    ///
    /// # Errors
    ///
    /// A tenant `NotFound` when `id` does not exist; `InvalidArgument` for a bad
    /// `limit` or cursor.
    pub fn get_descendants(
        &self,
        id: TenantId,
        options: &GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        let tenant = self.tenant(id)?;
        paginate(
            tenant.into(),
            self.tenants.values().map(TenantRef::from),
            options,
        )
    }

    /// Whether `ancestor_id` is an ancestor of `descendant_id`.
    ///
    /// # Errors
    ///
    /// A tenant `NotFound` when either does not exist, the ancestor first.
    pub fn is_ancestor(
        &self,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        options: &IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError> {
        self.tenant(ancestor_id)?;
        let descendant = self.tenant(descendant_id)?;
        if ancestor_id == descendant_id {
            return Ok(IsAncestorResponse::new(false));
        }
        let respect = options.barrier_mode() == BarrierMode::Respect;
        if respect && descendant.self_managed {
            return Ok(IsAncestorResponse::new(false));
        }
        let mut visited = HashSet::from([descendant_id]);
        let mut next = descendant.parent_id;
        while let Some(parent_id) = next {
            if parent_id == ancestor_id {
                return Ok(IsAncestorResponse::new(true));
            }
            let Some(parent) = self.tenants.get(&parent_id) else {
                break;
            };
            if !visited.insert(parent_id) || (respect && parent.self_managed) {
                break;
            }
            next = parent.parent_id;
        }
        Ok(IsAncestorResponse::new(false))
    }
}

#[async_trait]
impl TenantResolverPluginBackend for TenantTree {
    async fn get_tenant(
        &self,
        _ctx: PlatformSecurityContext,
        id: TenantId,
        _options: GetTenantOptions,
    ) -> Result<GetTenantResponse, CanonicalError> {
        TenantTree::get_tenant(self, id)
    }

    async fn get_root_tenant(
        &self,
        _ctx: PlatformSecurityContext,
        _options: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError> {
        TenantTree::get_root_tenant(self)
    }

    async fn get_tenants(
        &self,
        _ctx: PlatformSecurityContext,
        req: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError> {
        TenantTree::get_tenants(self, &req)
    }

    async fn get_ancestors(
        &self,
        _ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        TenantTree::get_ancestors(self, id, &options)
    }

    async fn get_descendants(
        &self,
        _ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        TenantTree::get_descendants(self, id, &options)
    }

    async fn is_ancestor(
        &self,
        _ctx: PlatformSecurityContext,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        options: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError> {
        TenantTree::is_ancestor(self, ancestor_id, descendant_id, &options)
    }
}

/// An operation of [`TenantResolverApi`], for error injection and call counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Operation {
    /// `get_tenant`
    GetTenant,
    /// `get_root_tenant`
    GetRootTenant,
    /// `get_tenants`
    GetTenants,
    /// `get_ancestors`
    GetAncestors,
    /// `get_descendants`
    GetDescendants,
    /// `is_ancestor`
    IsAncestor,
}

impl Operation {
    const ALL: [Self; 6] = [
        Self::GetTenant,
        Self::GetRootTenant,
        Self::GetTenants,
        Self::GetAncestors,
        Self::GetDescendants,
        Self::IsAncestor,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::GetTenant => "get_tenant",
            Self::GetRootTenant => "get_root_tenant",
            Self::GetTenants => "get_tenants",
            Self::GetAncestors => "get_ancestors",
            Self::GetDescendants => "get_descendants",
            Self::IsAncestor => "is_ancestor",
        }
    }
}

/// An injected failure: on every call, or on one call (1-based).
struct Failure {
    call: Option<usize>,
    error: CanonicalError,
}

#[derive(Default)]
struct State {
    tree: Option<TenantTree>,
    page_size: Option<u32>,
    calls: HashMap<Operation, usize>,
    failures: HashMap<Operation, Vec<Failure>>,
}

/// A [`TenantResolverApi`] over a [`TenantTree`], for consumers' tests.
///
/// Without tenants ([`MockTenantResolver::new`]) every call fails with
/// `Internal`, so a test that forgot to configure the mock does not pass by
/// accident. Calls are counted per operation, injected failures included.
#[derive(Default)]
pub struct MockTenantResolver {
    state: Mutex<State>,
}

impl fmt::Debug for MockTenantResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        f.debug_struct("MockTenantResolver")
            .field("configured", &state.tree.is_some())
            .field("calls", &state.calls)
            .finish_non_exhaustive()
    }
}

impl MockTenantResolver {
    /// A mock without tenants: every call fails until [`Self::set_tenants`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A mock over a tree of `tenants`.
    #[must_use]
    pub fn with_tenants(tenants: impl IntoIterator<Item = TenantInfo>) -> Self {
        let mock = Self::new();
        mock.set_tenants(tenants);
        mock
    }

    /// Replaces the tree; counters and injected failures stay.
    pub fn set_tenants(&self, tenants: impl IntoIterator<Item = TenantInfo>) {
        self.lock().tree = Some(TenantTree::new(tenants));
    }

    /// Caps the page size of `get_descendants`, so a test can produce several
    /// pages from a small tree.
    pub fn set_page_size(&self, page_size: u32) {
        self.lock().page_size = Some(page_size);
    }

    /// Fails every call of `operation` with `error`.
    pub fn fail(&self, operation: Operation, error: CanonicalError) {
        self.lock()
            .failures
            .entry(operation)
            .or_default()
            .push(Failure { call: None, error });
    }

    /// Fails the `call`-th call (1-based) of `operation` with `error`.
    pub fn fail_call(&self, operation: Operation, call: usize, error: CanonicalError) {
        self.lock()
            .failures
            .entry(operation)
            .or_default()
            .push(Failure {
                call: Some(call),
                error,
            });
    }

    /// The number of calls of `operation` so far.
    #[must_use]
    pub fn calls(&self, operation: Operation) -> usize {
        self.lock().calls.get(&operation).copied().unwrap_or(0)
    }

    /// The number of calls of every operation so far.
    #[must_use]
    pub fn total_calls(&self) -> usize {
        Operation::ALL.iter().map(|op| self.calls(*op)).sum()
    }

    /// Asserts that `operation` was never called.
    ///
    /// # Panics
    ///
    /// When `operation` was called.
    pub fn assert_not_called(&self, operation: Operation) {
        let calls = self.calls(operation);
        assert!(
            calls == 0,
            "MockTenantResolver: {} was called {calls} time(s)",
            operation.name()
        );
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts the call and answers it from the tree unless a failure is injected.
    fn call<T>(
        &self,
        operation: Operation,
        answer: impl FnOnce(&TenantTree, Option<u32>) -> Result<T, CanonicalError>,
    ) -> Result<T, CanonicalError> {
        let mut state = self.lock();
        let call = {
            let calls = state.calls.entry(operation).or_insert(0);
            *calls += 1;
            *calls
        };
        if let Some(failure) = state
            .failures
            .get(&operation)
            .and_then(|failures| failures.iter().find(|f| f.call.is_none_or(|n| n == call)))
        {
            return Err(failure.error.clone());
        }
        match &state.tree {
            Some(tree) => answer(tree, state.page_size),
            None => Err(CanonicalError::internal(format!(
                "MockTenantResolver: {} called without tenants configured",
                operation.name()
            ))
            .create()),
        }
    }
}

#[async_trait]
impl TenantResolverApi for MockTenantResolver {
    async fn get_tenant(
        &self,
        _ctx: PlatformSecurityContext,
        id: TenantId,
        _options: GetTenantOptions,
    ) -> Result<GetTenantResponse, CanonicalError> {
        self.call(Operation::GetTenant, |tree, _| tree.get_tenant(id))
    }

    async fn get_root_tenant(
        &self,
        _ctx: PlatformSecurityContext,
        _options: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError> {
        self.call(Operation::GetRootTenant, |tree, _| tree.get_root_tenant())
    }

    async fn get_tenants(
        &self,
        _ctx: PlatformSecurityContext,
        req: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError> {
        self.call(Operation::GetTenants, |tree, _| tree.get_tenants(&req))
    }

    async fn get_ancestors(
        &self,
        _ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        self.call(Operation::GetAncestors, |tree, _| {
            tree.get_ancestors(id, &options)
        })
    }

    async fn get_descendants(
        &self,
        _ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        self.call(Operation::GetDescendants, |tree, page_size| {
            // The caller's limit is checked before the cap shrinks it.
            crate::paging::validate_descendants_options(id, &options)?;
            let options = match page_size {
                Some(cap) if options.limit() > cap => options.with_limit(cap),
                _ => options,
            };
            tree.get_descendants(id, &options)
        })
    }

    async fn is_ancestor(
        &self,
        _ctx: PlatformSecurityContext,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        options: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError> {
        self.call(Operation::IsAncestor, |tree, _| {
            tree.is_ancestor(ancestor_id, descendant_id, &options)
        })
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "testing_tests.rs"]
mod testing_tests;
