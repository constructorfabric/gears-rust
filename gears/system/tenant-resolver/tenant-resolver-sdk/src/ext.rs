//! Helpers over [`PlatformTenantResolverApi`].

use async_trait::async_trait;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

use crate::contract::PlatformTenantResolverApi;
use crate::error::{deadline_exceeded, max_descendants_exceeded};
use crate::models::{BarrierMode, GetDescendantsOptions, TenantId, TenantRef, TenantStatus};
use crate::paging::{MAX_DESCENDANTS_LIMIT, WalkProgress};

/// Options for [`PlatformTenantResolverApiExt::get_all_descendants`]. Choose
/// [`bounded`](Self::bounded) or [`unbounded`](Self::unbounded). Both default to all
/// statuses, respected barriers, unlimited depth and no deadline.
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
    /// Count matching descendants, including duplicates and excluding the starting
    /// tenant. Zero requires an empty result. Exceeding `max_descendants` returns
    /// `FailedPrecondition`
    /// ([`MAX_DESCENDANTS_EXCEEDED`](crate::error::MAX_DESCENDANTS_EXCEEDED)).
    #[must_use]
    pub fn bounded(max_descendants: usize) -> Self {
        Self::with_max_descendants(Some(max_descendants))
    }

    /// Collect any number of descendants in memory. Each page may reload the subtree and
    /// still requires a representable cursor
    /// ([`MAX_CURSOR_DEPTH`](crate::paging::MAX_CURSOR_DEPTH)) if more results follow.
    /// Use [`with_deadline`](Self::with_deadline) to limit read time.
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
        // With a zero bound, request one item to detect a non-empty result.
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

/// The blanket impl covers every [`PlatformTenantResolverApi`], so new helpers
/// require no changes to implementors. Keep them callable on `dyn PlatformTenantResolverApi`.
#[async_trait]
pub trait PlatformTenantResolverApiExt: PlatformTenantResolverApi {
    /// Collect all pages or fail without returning partial results. Request up to
    /// [`MAX_DESCENDANTS_LIMIT`] items per page, or fewer as the bound approaches.
    /// Each page may reload the subtree. The resolver and its REST clients verify
    /// the starting tenant.
    ///
    /// # Errors
    ///
    /// - Propagates page errors.
    /// - `Internal` for oversized pages, empty pages with a cursor, or cursors that
    ///   change the query, miss the last item or fail to advance.
    /// - `FailedPrecondition`
    ///   ([`MAX_DESCENDANTS_EXCEEDED`](crate::error::MAX_DESCENDANTS_EXCEEDED)) as soon
    ///   as the [`bound`](GetAllDescendantsOptions::bounded) is known to be exceeded.
    /// - `DeadlineExceeded` takes precedence over late pages and late errors.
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
            // `timeout_at` polls the drain first. Check inside it too, since a ready page
            // can arrive late.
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

        // Validate the page before inferring subtree size from it.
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
