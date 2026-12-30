//! Test doubles of the tenant resolver (feature `test-util`).
//!
//! - [`TenantTree`]: an in-memory tenant source with the semantics of the
//!   contract (barriers, statuses, pre-order with siblings by id, paging). It
//!   implements [`TenantResolverPluginBackend`] and passes [`conformance`].
//! - [`MockTenantResolver`]: a [`PlatformTenantResolverApi`] over a [`TenantTree`], with
//!   per-operation timing, error injection and call counters, for consumers' tests.
//!
//! ```ignore
//! use std::sync::Arc;
//! use tenant_resolver_sdk::testing::{MockTenantResolver, Operation};
//! use tenant_resolver_sdk::{TenantInfo, PlatformTenantResolverApi, TenantStatus};
//!
//! let mock = Arc::new(MockTenantResolver::with_tenants(vec![
//!     TenantInfo::new(root, "root", TenantStatus::Active),
//!     TenantInfo::new(child, "child", TenantStatus::Active).with_parent_id(root),
//! ]));
//! hub.for_gear("consumer").install_binding::<dyn PlatformTenantResolverApi>("tenant-resolver")?;
//! hub.for_gear("tenant-resolver").register::<dyn PlatformTenantResolverApi>(mock.clone());
//! // … exercise the consumer …
//! assert_eq!(mock.calls(Operation::GetAncestors), 1);
//! mock.assert_not_called(Operation::GetDescendants);
//! ```

pub mod conformance;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

use crate::contract::{PlatformTenantResolverApi, TenantResolverPluginBackend};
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

/// An operation of [`PlatformTenantResolverApi`], for error injection and call counts.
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

#[derive(Clone, Default)]
enum Source {
    #[default]
    Unconfigured,
    Backend(Arc<dyn TenantResolverPluginBackend>),
    Isolated(fn(TenantId) -> TenantInfo),
}

impl Source {
    fn backend(
        self,
        op: Operation,
        ids: impl IntoIterator<Item = TenantId>,
    ) -> Result<Arc<dyn TenantResolverPluginBackend>, CanonicalError> {
        match self {
            Self::Backend(backend) => Ok(backend),
            Self::Isolated(make) => Ok(Arc::new(TenantTree::new(ids.into_iter().map(make)))),
            Self::Unconfigured => Err(CanonicalError::internal(format!(
                "MockTenantResolver: {} called without tenants configured",
                op.name()
            ))
            .create()),
        }
    }
}

#[derive(Clone, Default)]
enum Timing {
    #[default]
    Immediate,
    Delay(Duration),
    Hang,
}

#[derive(Clone, Default)]
struct Behavior {
    timing: Timing,
    hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

#[derive(Default)]
struct State {
    source: Source,
    behavior: HashMap<Operation, Behavior>,
    last_ancestors: Option<GetAncestorsOptions>,
    last_descendants: Option<GetDescendantsOptions>,
    tenants_response: Option<GetTenantsResponse>,
    descendants_response: Option<GetDescendantsPage>,
    page_size: Option<u32>,
    calls: HashMap<Operation, usize>,
    failures: HashMap<Operation, Vec<Failure>>,
}

/// A [`PlatformTenantResolverApi`] over a [`TenantTree`], for consumers' tests.
///
/// Calls are counted when they start, including failures and cancelled calls.
/// Each call snapshots its configuration (including the backend) at entry.
/// The hook runs before the configured delay or hang. Injected failures take
/// precedence over fixed responses, which take precedence over the backend.
#[derive(Default)]
pub struct MockTenantResolver {
    state: Mutex<State>,
}

impl fmt::Debug for MockTenantResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        f.debug_struct("MockTenantResolver")
            .field("configured", &!matches!(state.source, Source::Unconfigured))
            .field("calls", &state.calls)
            .finish_non_exhaustive()
    }
}

impl MockTenantResolver {
    /// An unconfigured mock returns `Internal` unless an answer is injected.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Stand in for a resolver that is unavailable on every operation.
    #[must_use]
    pub fn unavailable() -> Self {
        let mock = Self::new();
        for operation in Operation::ALL {
            mock.fail(operation, CanonicalError::service_unavailable().create());
        }
        mock
    }

    /// A mock over a tree of `tenants`.
    #[must_use]
    pub fn with_tenants(tenants: impl IntoIterator<Item = TenantInfo>) -> Self {
        let mock = Self::new();
        mock.set_tenants(tenants);
        mock
    }

    /// Forward reads to a plugin without resolver selection. The mock still checks
    /// descendant options and applies its page size cap.
    #[must_use]
    pub fn with_backend(backend: Arc<dyn TenantResolverPluginBackend>) -> Self {
        let mock = Self::new();
        mock.lock().source = Source::Backend(backend);
        mock
    }

    /// For tests with arbitrary ids, make each requested tenant an independent
    /// root. There is no global root. The factory must preserve the given id.
    #[must_use]
    pub fn with_isolated_tenants(make: fn(TenantId) -> TenantInfo) -> Self {
        let mock = Self::new();
        mock.lock().source = Source::Isolated(make);
        mock
    }

    /// Replace the source for future calls, keeping counters and overrides.
    pub fn set_tenants(&self, tenants: impl IntoIterator<Item = TenantInfo>) {
        let tree = TenantTree::new(tenants);
        self.lock().source = Source::Backend(Arc::new(tree));
    }

    /// Delay future calls using Tokio time. Zero restores immediate answers.
    pub fn set_delay(&self, operation: Operation, delay: Duration) {
        self.lock().behavior.entry(operation).or_default().timing = if delay.is_zero() {
            Timing::Immediate
        } else {
            Timing::Delay(delay)
        };
    }

    /// Keep future calls pending until cancelled. Replaces any delay.
    pub fn hang(&self, operation: Operation) {
        self.lock().behavior.entry(operation).or_default().timing = Timing::Hang;
    }

    /// Run a synchronous hook outside the lock after counting each call.
    /// Changes made by the hook apply to subsequent calls.
    pub fn on_call(&self, operation: Operation, hook: impl Fn() + Send + Sync + 'static) {
        self.lock().behavior.entry(operation).or_default().hook = Some(Arc::new(hook));
    }

    /// Options as received, even when the call failed or was cancelled.
    #[must_use]
    pub fn last_ancestors_options(&self) -> Option<GetAncestorsOptions> {
        self.lock().last_ancestors.clone()
    }

    /// Options as received, before applying the page size cap.
    #[must_use]
    pub fn last_descendants_options(&self) -> Option<GetDescendantsOptions> {
        self.lock().last_descendants.clone()
    }

    /// Answer `get_tenants` verbatim, e.g. with an unrequested tenant.
    pub fn set_tenants_response(&self, response: GetTenantsResponse) {
        self.lock().tenants_response = Some(response);
    }

    /// Answer every `get_descendants` verbatim, bypassing validation and paging.
    pub fn set_descendants_response(&self, page: GetDescendantsPage) {
        self.lock().descendants_response = Some(page);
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

    /// Stop injecting failures for future calls of this operation.
    pub fn clear_failures(&self, operation: Operation) {
        self.lock().failures.remove(&operation);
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

    // Snapshot the answer and record options atomically with the call number.
    // Neither user code nor async work runs under the mutex.
    async fn begin<T>(
        &self,
        operation: Operation,
        capture: impl FnOnce(&mut State) -> T,
    ) -> Result<(Source, T), CanonicalError> {
        let (behavior, failure, source, data) = {
            let mut state = self.lock();
            let calls = state.calls.entry(operation).or_default();
            *calls += 1;
            let number = *calls;
            let failure = state
                .failures
                .get(&operation)
                .and_then(|failures| failures.iter().find(|f| f.call.is_none_or(|n| n == number)))
                .map(|f| f.error.clone());
            let behavior = state.behavior.get(&operation).cloned().unwrap_or_default();
            (behavior, failure, state.source.clone(), capture(&mut state))
        };
        if let Some(hook) = behavior.hook {
            hook();
        }
        match behavior.timing {
            Timing::Immediate => {}
            Timing::Delay(delay) => tokio::time::sleep(delay).await,
            Timing::Hang => std::future::pending().await,
        }
        if let Some(error) = failure {
            return Err(error);
        }
        Ok((source, data))
    }
}

#[async_trait]
impl PlatformTenantResolverApi for MockTenantResolver {
    async fn get_tenant(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetTenantOptions,
    ) -> Result<GetTenantResponse, CanonicalError> {
        let op = Operation::GetTenant;
        let (source, ()) = self.begin(op, |_| ()).await?;
        source.backend(op, [id])?.get_tenant(ctx, id, options).await
    }

    async fn get_root_tenant(
        &self,
        ctx: PlatformSecurityContext,
        options: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError> {
        let op = Operation::GetRootTenant;
        let (source, ()) = self.begin(op, |_| ()).await?;
        source.backend(op, [])?.get_root_tenant(ctx, options).await
    }

    async fn get_tenants(
        &self,
        ctx: PlatformSecurityContext,
        req: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError> {
        let op = Operation::GetTenants;
        let (source, response) = self.begin(op, |s| s.tenants_response.clone()).await?;
        if let Some(response) = response {
            return Ok(response);
        }
        source
            .backend(op, req.ids.iter().copied())?
            .get_tenants(ctx, req)
            .await
    }

    async fn get_ancestors(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        let op = Operation::GetAncestors;
        let (source, ()) = self
            .begin(op, |s| s.last_ancestors = Some(options.clone()))
            .await?;
        source
            .backend(op, [id])?
            .get_ancestors(ctx, id, options)
            .await
    }

    async fn get_descendants(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        let op = Operation::GetDescendants;
        let (source, (response, page_size)) = self
            .begin(op, |s| {
                s.last_descendants = Some(options.clone());
                (s.descendants_response.clone(), s.page_size)
            })
            .await?;
        if let Some(response) = response {
            return Ok(response);
        }
        let backend = source.backend(op, [id])?;
        // The caller's limit is checked before the cap shrinks it.
        crate::paging::validate_descendants_options(id, &options)?;
        let options = match page_size {
            Some(cap) if options.limit() > cap => options.with_limit(cap),
            _ => options,
        };
        backend.get_descendants(ctx, id, options).await
    }

    async fn is_ancestor(
        &self,
        ctx: PlatformSecurityContext,
        ancestor_id: TenantId,
        descendant_id: TenantId,
        options: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError> {
        let op = Operation::IsAncestor;
        let (source, ()) = self.begin(op, |_| ()).await?;
        source
            .backend(op, [ancestor_id, descendant_id])?
            .is_ancestor(ctx, ancestor_id, descendant_id, options)
            .await
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "testing_tests.rs"]
mod testing_tests;
