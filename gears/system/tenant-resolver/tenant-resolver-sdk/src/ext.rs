//! Helpers over [`TenantResolverApi`].

use std::collections::HashSet;

use async_trait::async_trait;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

use crate::contract::TenantResolverApi;
use crate::error::deadline_exceeded;
use crate::models::{BarrierMode, GetDescendantsOptions, TenantId, TenantRef, TenantStatus};
use crate::paging::MAX_DESCENDANTS_LIMIT;

/// The most descendants [`TenantResolverApiExt::get_all_descendants`] collects
/// before it fails.
pub const MAX_DRAIN_TENANTS: usize = 100_000;

/// Options of [`TenantResolverApiExt::get_all_descendants`]: the query of
/// `get_descendants` without paging, and an optional deadline.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct GetAllDescendantsOptions {
    status: Vec<TenantStatus>,
    barrier_mode: BarrierMode,
    max_depth: Option<u32>,
    deadline: Option<tokio::time::Instant>,
}

impl GetAllDescendantsOptions {
    /// Every status, barriers respected, unlimited depth, no deadline.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Collects only tenants in one of `status` (the subtree is still walked).
    #[must_use]
    pub fn with_status(mut self, status: impl Into<Vec<TenantStatus>>) -> Self {
        self.status = status.into();
        self
    }

    /// Traverse through self-managed tenants or stop at them.
    #[must_use]
    pub fn with_barrier_mode(mut self, barrier_mode: BarrierMode) -> Self {
        self.barrier_mode = barrier_mode;
        self
    }

    /// Collects tenants down to `max_depth` levels below the starting tenant.
    #[must_use]
    pub fn with_max_depth(mut self, max_depth: u32) -> Self {
        self.max_depth = Some(max_depth);
        self
    }

    /// Fails with `DeadlineExceeded` when the drain has not finished by `deadline`.
    #[must_use]
    pub fn with_deadline(mut self, deadline: tokio::time::Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    fn first_page(&self) -> GetDescendantsOptions {
        let options = GetDescendantsOptions::new()
            .with_status(self.status.clone())
            .with_barrier_mode(self.barrier_mode)
            .with_limit(MAX_DESCENDANTS_LIMIT);
        match self.max_depth {
            Some(depth) => options.with_max_depth(depth),
            None => options,
        }
    }
}

/// The whole subtree answered by [`TenantResolverApiExt::get_all_descendants`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AllDescendants {
    /// The starting tenant.
    pub tenant: TenantRef,
    /// Every descendant, in the order of the pages (pre-order, siblings by id).
    pub descendants: Vec<TenantRef>,
}

/// Helpers available on every [`TenantResolverApi`].
///
/// Implemented for every [`TenantResolverApi`], `dyn` included, and for nothing
/// else: the supertrait and the blanket impl leave no other implementation, so
/// a helper can be added without a breaking change. Keep helpers callable on
/// `dyn TenantResolverApi`.
#[async_trait]
pub trait TenantResolverApiExt: TenantResolverApi {
    /// Every page of `get_descendants` of `id`, joined.
    ///
    /// Requests pages of the largest size, so a subtree of up to 5000 tenants
    /// costs one call. Each page costs the resolver about one subtree load. A
    /// caller never sees a truncated subtree: the drain fails instead.
    ///
    /// # Errors
    ///
    /// - the error of any page;
    /// - `Internal` when the resolver answers a page of another tenant than
    ///   `id`, a starting tenant that changed between pages, an empty page with
    ///   a cursor or a repeated cursor, or past [`MAX_DRAIN_TENANTS`]
    ///   descendants;
    /// - `DeadlineExceeded` when the deadline of `options` passes.
    async fn get_all_descendants(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetAllDescendantsOptions,
    ) -> Result<AllDescendants, CanonicalError>;
}

#[async_trait]
impl<T: TenantResolverApi + ?Sized> TenantResolverApiExt for T {
    async fn get_all_descendants(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetAllDescendantsOptions,
    ) -> Result<AllDescendants, CanonicalError> {
        let drain = drain(self, ctx, id, &options);
        match options.deadline {
            // `timeout_at` polls the drain first, so a backend that answers at
            // once would pass a deadline already gone; `drain` checks it too.
            Some(deadline) => tokio::time::timeout_at(deadline, drain)
                .await
                .unwrap_or_else(|_| Err(past_deadline())),
            None => drain.await,
        }
    }
}

async fn drain<T: TenantResolverApi + ?Sized>(
    api: &T,
    ctx: PlatformSecurityContext,
    id: TenantId,
    options: &GetAllDescendantsOptions,
) -> Result<AllDescendants, CanonicalError> {
    let mut page_options = options.first_page();
    let mut tenant: Option<TenantRef> = None;
    let mut descendants = Vec::new();
    let mut cursors = HashSet::new();

    loop {
        check_deadline(options.deadline)?;
        let page = api
            .get_descendants(ctx.clone(), id, page_options.clone())
            .await?;
        if page.tenant.id != id {
            return Err(drain_failed(
                "a descendants page names another starting tenant",
            ));
        }
        if page.next_cursor.is_some() && page.descendants.is_empty() {
            return Err(drain_failed("an empty descendants page has a next cursor"));
        }
        match &tenant {
            None => tenant = Some(page.tenant),
            Some(first) if *first == page.tenant => {}
            Some(_) => {
                return Err(drain_failed(
                    "the starting tenant changed between descendants pages",
                ));
            }
        }
        descendants.extend(page.descendants);
        if descendants.len() > MAX_DRAIN_TENANTS {
            return Err(drain_failed("the subtree exceeds MAX_DRAIN_TENANTS"));
        }
        match page.next_cursor {
            None => break,
            Some(cursor) if !cursors.insert(cursor.clone()) => {
                return Err(drain_failed("a descendants cursor repeated"));
            }
            Some(cursor) => page_options = page_options.with_cursor(cursor),
        }
    }

    check_deadline(options.deadline)?;
    let tenant = tenant.ok_or_else(|| drain_failed("no descendants page was read"))?;
    Ok(AllDescendants {
        tenant,
        descendants,
    })
}

fn check_deadline(deadline: Option<tokio::time::Instant>) -> Result<(), CanonicalError> {
    match deadline {
        Some(deadline) if tokio::time::Instant::now() >= deadline => Err(past_deadline()),
        _ => Ok(()),
    }
}

fn past_deadline() -> CanonicalError {
    deadline_exceeded("the descendants were not read before the deadline")
}

fn drain_failed(reason: &'static str) -> CanonicalError {
    tracing::warn!(reason, "get_all_descendants failed");
    CanonicalError::internal("the descendants could not be read in full").create()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "ext_tests.rs"]
mod ext_tests;
