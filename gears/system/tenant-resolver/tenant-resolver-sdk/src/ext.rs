//! Helpers over [`PlatformTenantResolverApi`].

use async_trait::async_trait;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

use crate::contract::PlatformTenantResolverApi;
use crate::error::{deadline_exceeded, max_descendants_exceeded};
use crate::models::{BarrierMode, GetDescendantsOptions, TenantId, TenantRef, TenantStatus};
use crate::paging::{MAX_DESCENDANTS_LIMIT, WalkProgress};

/// Options of [`PlatformTenantResolverApiExt::get_all_descendants`]: the query of
/// `get_descendants` without paging, how many descendants the caller accepts,
/// and an optional deadline.
///
/// There is no default size: a caller chooses [`bounded`](Self::bounded) or
/// [`unbounded`](Self::unbounded). Both start with every status, barriers
/// respected, unlimited depth and no deadline.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct GetAllDescendantsOptions {
    max_descendants: Option<usize>,
    status: Vec<TenantStatus>,
    barrier_mode: BarrierMode,
    max_depth: Option<u32>,
    deadline: Option<tokio::time::Instant>,
}

impl GetAllDescendantsOptions {
    /// Accepts at most `max_descendants` descendants; a larger subtree fails
    /// with `FailedPrecondition`
    /// ([`MAX_DESCENDANTS_EXCEEDED`](crate::error::MAX_DESCENDANTS_EXCEEDED)).
    ///
    /// Counts the descendants the resolver returns after the status filter: the
    /// starting tenant is not counted, a tenant returned twice is counted twice.
    /// `0` accepts only a subtree without descendants.
    #[must_use]
    pub fn bounded(max_descendants: usize) -> Self {
        Self::with_max_descendants(Some(max_descendants))
    }

    /// Accepts any number of descendants.
    ///
    /// Only the count is unlimited. The whole result is held in memory, each
    /// page can cost the tenant source one load of the subtree, and a page that
    /// needs a cursor below [`MAX_CURSOR_DEPTH`](crate::paging::MAX_CURSOR_DEPTH)
    /// still fails. Set [`with_deadline`](Self::with_deadline) when the time of
    /// the read matters.
    #[must_use]
    pub fn unbounded() -> Self {
        Self::with_max_descendants(None)
    }

    fn with_max_descendants(max_descendants: Option<usize>) -> Self {
        Self {
            max_descendants,
            status: Vec::new(),
            barrier_mode: BarrierMode::default(),
            max_depth: None,
            deadline: None,
        }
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

    /// The query of every page; the drain sets the page size and the cursor.
    fn query(&self) -> GetDescendantsOptions {
        let options = GetDescendantsOptions::new()
            .with_status(self.status.clone())
            .with_barrier_mode(self.barrier_mode);
        match self.max_depth {
            Some(depth) => options.with_max_depth(depth),
            None => options,
        }
    }

    /// The size of the next page after `collected` descendants: the largest one,
    /// or what is left of the bound.
    fn page_limit(&self, collected: usize) -> u32 {
        let Some(max) = self.max_descendants else {
            return MAX_DESCENDANTS_LIMIT;
        };
        // The smallest limit a request can carry is 1. Under a bound of 0 the
        // answer tells a subtree with descendants from an empty one.
        let left = max.saturating_sub(collected).max(1);
        u32::try_from(left).map_or(MAX_DESCENDANTS_LIMIT, |left| {
            left.min(MAX_DESCENDANTS_LIMIT)
        })
    }

    /// The bound, when `collected` descendants are above it or `more` follow at it.
    fn exceeded_bound(&self, collected: usize, more: bool) -> Option<usize> {
        self.max_descendants
            .filter(|max| collected > *max || (collected == *max && more))
    }
}

/// The whole subtree answered by [`PlatformTenantResolverApiExt::get_all_descendants`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AllDescendants {
    /// The starting tenant.
    pub tenant: TenantRef,
    /// Every descendant in page order. A tenant that moves past the cursor
    /// during the read can appear more than once.
    pub descendants: Vec<TenantRef>,
}

/// Helpers available on every [`PlatformTenantResolverApi`].
///
/// Implemented for every [`PlatformTenantResolverApi`], `dyn` included, and for nothing
/// else: the supertrait and the blanket impl leave no other implementation, so
/// a helper can be added without a breaking change. Keep helpers callable on
/// `dyn PlatformTenantResolverApi`.
#[async_trait]
pub trait PlatformTenantResolverApiExt: PlatformTenantResolverApi {
    /// Every page of `get_descendants` of `id`, joined.
    ///
    /// Requests pages of [`MAX_DESCENDANTS_LIMIT`] tenants, or fewer when less
    /// is left of the bound of `options`. Each page costs the resolver about one
    /// subtree load. A caller never sees a truncated subtree: the drain fails
    /// instead.
    ///
    /// # Errors
    ///
    /// - the error of any page;
    /// - `Internal` when the resolver breaks the paging protocol: more
    ///   descendants than requested, an empty page with a next cursor, or a next
    ///   cursor that belongs to another query, does not end at the last
    ///   descendant of its page or does not move the walk forward. That a page is
    ///   about `id` is checked by the resolver and its REST clients, not here;
    /// - `FailedPrecondition` with the violation type
    ///   [`MAX_DESCENDANTS_EXCEEDED`](crate::error::MAX_DESCENDANTS_EXCEEDED) when
    ///   the subtree is larger than a [`bounded`](GetAllDescendantsOptions::bounded)
    ///   read accepts. No page is requested once that is known;
    /// - `DeadlineExceeded` when the deadline of `options` passes, also for a page
    ///   or an error that arrives after it.
    async fn get_all_descendants(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetAllDescendantsOptions,
    ) -> Result<AllDescendants, CanonicalError>;
}

#[async_trait]
impl<T: PlatformTenantResolverApi + ?Sized> PlatformTenantResolverApiExt for T {
    async fn get_all_descendants(
        &self,
        ctx: PlatformSecurityContext,
        id: TenantId,
        options: GetAllDescendantsOptions,
    ) -> Result<AllDescendants, CanonicalError> {
        let drain = drain(self, ctx, id, &options);
        match options.deadline {
            // `timeout_at` polls the drain first, so an answer that is ready
            // would pass a deadline already gone; `drain` checks it too.
            Some(deadline) => tokio::time::timeout_at(deadline, drain)
                .await
                .unwrap_or_else(|_| Err(past_deadline())),
            None => drain.await,
        }
    }
}

async fn drain<T: PlatformTenantResolverApi + ?Sized>(
    api: &T,
    ctx: PlatformSecurityContext,
    id: TenantId,
    options: &GetAllDescendantsOptions,
) -> Result<AllDescendants, CanonicalError> {
    let mut query = options.query();
    let mut progress = WalkProgress::new(id, &query);
    let mut tenant: Option<TenantRef> = None;
    let mut descendants = Vec::new();

    loop {
        check_deadline(options.deadline)?;
        let limit = options.page_limit(descendants.len());
        query = query.with_limit(limit);
        let answer = api.get_descendants(ctx.clone(), id, query.clone()).await;
        // First the deadline: an answer that arrives after it is not used.
        check_deadline(options.deadline)?;
        let page = answer?;

        // Then the protocol, before the bound: a broken page says nothing about
        // the size of the subtree.
        if page.items.len() > limit as usize {
            return Err(drain_failed(
                "a descendants page is larger than the requested limit",
            ));
        }
        // The starting tenant as the first page has it: pages are not a
        // snapshot, and a later page may show it changed.
        if tenant.is_none() {
            tenant = Some(page.tenant);
        }
        if let Some(cursor) = &page.page_info.next_cursor {
            let Some(last) = page.items.last() else {
                return Err(drain_failed("an empty descendants page has a next cursor"));
            };
            progress.advance(cursor, last.id).map_err(drain_failed)?;
        }

        let collected = descendants.len() + page.items.len();
        if let Some(max) = options.exceeded_bound(collected, page.page_info.next_cursor.is_some()) {
            return Err(max_descendants_exceeded(id, max));
        }
        descendants.extend(page.items);
        match page.page_info.next_cursor {
            None => break,
            Some(cursor) => query = query.with_cursor(cursor),
        }
    }

    // Joining a large page takes time too.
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
