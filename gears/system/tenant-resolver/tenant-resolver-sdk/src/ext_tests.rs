use std::collections::VecDeque;
use std::pin::pin;
use std::sync::Mutex;
use std::task::{Context, Waker};
use std::time::Duration;

use futures_util::TryStreamExt;
use uuid::Uuid;

use super::*;
use crate::error::MAX_DESCENDANTS_EXCEEDED;
use crate::models::{
    GetAncestorsOptions, GetAncestorsResponse, GetDescendantsPage, GetRootTenantOptions,
    GetRootTenantResponse, GetTenantOptions, GetTenantResponse, GetTenantsRequest,
    GetTenantsResponse, IsAncestorOptions, IsAncestorResponse, TenantInfo,
};
use crate::paging::{DescendantsCursor, paginate};
use crate::testing::{MockTenantResolver, Operation, TenantTree};

fn tid(n: u128) -> TenantId {
    TenantId(Uuid::from_u128(n))
}

fn tref(n: u128) -> TenantRef {
    TenantRef::new(tid(n), TenantStatus::Active).with_parent_id(tid(1))
}

fn root() -> TenantRef {
    TenantRef::new(tid(1), TenantStatus::Active)
}

fn ctx() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

#[tokio::test]
async fn many_tenants_validates_even_an_empty_lookup_without_calling_the_resolver() {
    let api = MockTenantResolver::new();
    let empty = GetTenantsRequest::default();
    assert!(
        api.get_many_tenants(ctx(), empty.clone())
            .next()
            .await
            .is_none()
    );
    let invalid = empty.with_status([TenantStatus::Active; 2]);
    let err = api
        .get_many_tenants(ctx(), invalid)
        .try_concat()
        .await
        .unwrap_err();
    assert!(matches!(err, CanonicalError::InvalidArgument { .. }));
    api.assert_not_called(Operation::GetTenants);
}

#[tokio::test]
async fn many_tenants_reads_on_demand_and_stops_at_the_first_failure() {
    let api = MockTenantResolver::with_tenants([]);
    api.fail_call(
        Operation::GetTenants,
        2,
        CanonicalError::service_unavailable().create(),
    );
    let ids = (0..=2 * MAX_GET_TENANTS_IDS)
        .map(|i| tid(i as u128))
        .collect::<Vec<_>>();
    let mut batches = api.get_many_tenants(ctx(), GetTenantsRequest::new(ids));
    api.assert_not_called(Operation::GetTenants);
    assert_eq!(batches.try_next().await.unwrap(), Some(Vec::new()));
    assert_eq!(api.calls(Operation::GetTenants), 1);
    assert!(matches!(
        batches.try_next().await,
        Err(CanonicalError::ServiceUnavailable { .. })
    ));
    assert!(batches.next().await.is_none());
    assert_eq!(api.calls(Operation::GetTenants), 2);
}

#[tokio::test]
async fn many_tenants_rejects_repeated_answers_and_ids_from_another_batch() {
    let api = MockTenantResolver::new();
    let first = TenantInfo::new(tid(1), "first", TenantStatus::Active);
    let last = TenantInfo::new(
        tid(MAX_GET_TENANTS_IDS as u128 + 1),
        "last",
        TenantStatus::Active,
    );
    let ids = (1..=MAX_GET_TENANTS_IDS + 1)
        .map(|i| tid(i as u128))
        .collect::<Vec<_>>();
    for reply in [vec![first.clone(), first], vec![last]] {
        api.set_tenants_response(GetTenantsResponse::new(reply));
        let req = GetTenantsRequest::new(ids.clone());
        assert_internal(
            &api.get_many_tenants(ctx(), req)
                .try_concat()
                .await
                .unwrap_err(),
        );
    }
    assert_eq!(api.calls(Operation::GetTenants), 2);
}

enum Step {
    Page(Result<GetDescendantsPage, CanonicalError>),
    /// Moves the paused clock and answers on the same poll, so the timer around
    /// the drain does not get to run first.
    Late(Duration, Result<GetDescendantsPage, CanonicalError>),
    Hang,
}

/// Answers `get_descendants` from a script and records the options it got.
#[derive(Default)]
struct Scripted {
    steps: Mutex<VecDeque<Step>>,
    seen: Mutex<Vec<GetDescendantsOptions>>,
}

impl Scripted {
    fn new(steps: impl IntoIterator<Item = Step>) -> Self {
        Self {
            steps: Mutex::new(steps.into_iter().collect()),
            seen: Mutex::default(),
        }
    }
}

fn answer(
    tenant: TenantRef,
    ids: &[u128],
    cursor: Option<DescendantsCursor>,
) -> GetDescendantsPage {
    GetDescendantsPage::new(
        tenant,
        ids.iter().map(|n| tref(*n)).collect(),
        cursor,
        MAX_DESCENDANTS_LIMIT,
    )
}

fn page(tenant: TenantRef, ids: &[u128], cursor: Option<DescendantsCursor>) -> Step {
    Step::Page(Ok(answer(tenant, ids, cursor)))
}

/// A page of tenant 1 with the tenants at the ends of `paths`, each a path of
/// ids below tenant 1.
fn page_at(paths: &[&[u128]], cursor: Option<DescendantsCursor>) -> Step {
    let node = |path: &&[u128]| match path {
        [.., parent, id] => tref(*id).with_parent_id(tid(*parent)),
        [id] => tref(*id),
        [] => root(),
    };
    Step::Page(Ok(GetDescendantsPage::new(
        root(),
        paths.iter().map(node).collect(),
        cursor,
        MAX_DESCENDANTS_LIMIT,
    )))
}

/// The cursor `paginate` issues after `path` (ids below `start`) for the query
/// of `options`: the path is a chain, and one more tenant follows it.
fn cursor_of(start: u128, options: &GetDescendantsOptions, path: &[u128]) -> DescendantsCursor {
    let status = options
        .status()
        .first()
        .copied()
        .unwrap_or(TenantStatus::Active);
    let node = |id: u128, parent: u128| TenantRef::new(tid(id), status).with_parent_id(tid(parent));
    let mut parent = start;
    let mut tenants = Vec::new();
    for id in path {
        tenants.push(node(*id, parent));
        parent = *id;
    }
    tenants.push(node(u128::MAX, start));
    let limit = u32::try_from(path.len()).unwrap();
    paginate(
        TenantRef::new(tid(start), TenantStatus::Active),
        tenants,
        &options.clone().with_limit(limit),
    )
    .unwrap()
    .page_info
    .next_cursor
    .unwrap()
}

/// [`cursor_of`] the default query below tenant 1.
fn cursor(path: &[u128]) -> DescendantsCursor {
    cursor_of(1, &GetDescendantsOptions::new(), path)
}

fn ids(all: &AllDescendants) -> Vec<u128> {
    all.descendants.iter().map(|t| t.id.0.as_u128()).collect()
}

fn limits(seen: &Mutex<Vec<GetDescendantsOptions>>) -> Vec<u32> {
    seen.lock()
        .unwrap()
        .iter()
        .map(GetDescendantsOptions::limit)
        .collect()
}

fn assert_internal(err: &CanonicalError) {
    assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
}

fn assert_above_bound(err: &CanonicalError) {
    let CanonicalError::FailedPrecondition { ctx, .. } = err else {
        panic!("expected FailedPrecondition, got {err:?}");
    };
    assert_eq!(ctx.violations.len(), 1);
    assert_eq!(ctx.violations[0].type_, MAX_DESCENDANTS_EXCEEDED);
}

fn unused<T>() -> Result<T, CanonicalError> {
    Err(CanonicalError::internal("not scripted").create())
}

#[async_trait]
impl PlatformTenantResolverApi for Scripted {
    async fn get_tenant(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        _: GetTenantOptions,
    ) -> Result<GetTenantResponse, CanonicalError> {
        unused()
    }
    async fn get_root_tenant(
        &self,
        _: PlatformSecurityContext,
        _: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError> {
        unused()
    }
    async fn get_tenants(
        &self,
        _: PlatformSecurityContext,
        _: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError> {
        unused()
    }
    async fn get_ancestors(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        _: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        unused()
    }
    async fn get_descendants(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        self.seen.lock().unwrap().push(options);
        let step = self.steps.lock().unwrap().pop_front();
        match step {
            Some(Step::Page(page)) => page,
            Some(Step::Late(by, page)) => {
                // The first poll of `advance` moves the clock and yields.
                let mut cx = Context::from_waker(Waker::noop());
                assert!(pin!(tokio::time::advance(by)).poll(&mut cx).is_pending());
                page
            }
            Some(Step::Hang) => std::future::pending().await,
            None => unused(),
        }
    }
    async fn is_ancestor(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        _: TenantId,
        _: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError> {
        unused()
    }
}

/// A real tree behind the API, counting `get_descendants` calls and their options.
struct Counting {
    tree: TenantTree,
    seen: Mutex<Vec<GetDescendantsOptions>>,
}

#[async_trait]
impl PlatformTenantResolverApi for Counting {
    async fn get_tenant(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        _: GetTenantOptions,
    ) -> Result<GetTenantResponse, CanonicalError> {
        unused()
    }
    async fn get_root_tenant(
        &self,
        _: PlatformSecurityContext,
        _: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError> {
        unused()
    }
    async fn get_tenants(
        &self,
        _: PlatformSecurityContext,
        _: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError> {
        unused()
    }
    async fn get_ancestors(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        _: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        unused()
    }
    async fn get_descendants(
        &self,
        _: PlatformSecurityContext,
        id: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        self.seen.lock().unwrap().push(options.clone());
        self.tree.get_descendants(id, &options)
    }
    async fn is_ancestor(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        _: TenantId,
        _: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError> {
        unused()
    }
}

fn flat_tree(children: u128) -> Counting {
    let mut tenants = vec![TenantInfo::new(tid(1), "root", TenantStatus::Active)];
    tenants.extend(
        (0..children).map(|n| {
            TenantInfo::new(tid(100 + n), "c", TenantStatus::Active).with_parent_id(tid(1))
        }),
    );
    Counting {
        tree: TenantTree::new(tenants),
        seen: Mutex::default(),
    }
}

#[tokio::test]
async fn pages_are_joined_in_order() {
    let api = Scripted::new([
        page(root(), &[2, 3], Some(cursor(&[3]))),
        page(root(), &[4], Some(cursor(&[4]))),
        page(root(), &[5], None),
    ]);
    let all = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::unbounded())
        .await
        .unwrap();
    assert_eq!(all.tenant, root());
    assert_eq!(ids(&all), [2, 3, 4, 5]);
    let seen = api.seen.lock().unwrap();
    assert_eq!(seen[0].cursor(), None);
    assert_eq!(seen[1].cursor(), Some(&cursor(&[3])));
    assert_eq!(seen[2].cursor(), Some(&cursor(&[4])));
}

#[tokio::test]
async fn the_query_is_passed_on_every_page() {
    let query = GetDescendantsOptions::new()
        .with_status([TenantStatus::Suspended])
        .with_barrier_mode(BarrierMode::Ignore)
        .with_max_depth(4);
    let suspended = |id: u128, cursor| {
        let tenant = TenantRef::new(tid(id), TenantStatus::Suspended).with_parent_id(tid(1));
        Step::Page(Ok(GetDescendantsPage::new(
            root(),
            vec![tenant],
            cursor,
            MAX_DESCENDANTS_LIMIT,
        )))
    };
    let api = Scripted::new([
        suspended(2, Some(cursor_of(1, &query, &[2]))),
        suspended(3, None),
    ]);
    api.get_all_descendants(
        ctx(),
        tid(1),
        GetAllDescendantsOptions::unbounded()
            .with_status([TenantStatus::Suspended])
            .with_barrier_mode(BarrierMode::Ignore)
            .with_max_depth(4),
    )
    .await
    .unwrap();
    let seen = api.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    for options in seen.iter() {
        assert_eq!(options.status(), [TenantStatus::Suspended]);
        assert_eq!(options.barrier_mode(), BarrierMode::Ignore);
        assert_eq!(options.max_depth(), Some(4));
        assert_eq!(options.limit(), MAX_DESCENDANTS_LIMIT);
    }
}

#[tokio::test]
async fn an_error_on_page_two_fails_the_drain() {
    let api = Scripted::new([
        page(root(), &[2], Some(cursor(&[2]))),
        Step::Page(Err(CanonicalError::service_unavailable().create())),
    ]);
    let err = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::unbounded())
        .await
        .unwrap_err();
    assert!(
        matches!(err, CanonicalError::ServiceUnavailable { .. }),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_cursor_that_does_not_move_forward_fails_the_drain() {
    // The same path, an earlier sibling, and the parent of the last one.
    for (first, second) in [
        (&[2][..], &[2][..]),
        (&[3][..], &[2][..]),
        (&[50, 10][..], &[50][..]),
    ] {
        let api = Scripted::new([
            page_at(&[first], Some(cursor(first))),
            page_at(&[second], Some(cursor(second))),
            page(root(), &[4], None),
        ]);
        let err = api
            .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::unbounded())
            .await
            .unwrap_err();
        assert_internal(&err);
        assert_eq!(api.seen.lock().unwrap().len(), 2, "{first:?} -> {second:?}");
    }
}

#[tokio::test]
async fn a_walk_into_a_child_with_a_smaller_id_moves_forward() {
    let api = Scripted::new([
        page(root(), &[50], Some(cursor(&[50]))),
        page_at(&[&[50, 10]], Some(cursor(&[50, 10]))),
        page(root(), &[60], None),
    ]);
    let all = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::unbounded())
        .await
        .unwrap();
    assert_eq!(ids(&all), [50, 10, 60]);
}

#[tokio::test]
async fn a_cursor_of_another_query_or_position_is_internal() {
    let query = GetDescendantsOptions::new();
    let cursors = [
        ("another starting tenant", cursor_of(7, &query, &[2])),
        (
            "another barrier mode",
            cursor_of(
                1,
                &query.clone().with_barrier_mode(BarrierMode::Ignore),
                &[2],
            ),
        ),
        (
            "another status filter",
            cursor_of(1, &query.clone().with_status([TenantStatus::Active]), &[2]),
        ),
        (
            "another depth",
            cursor_of(1, &query.with_max_depth(9), &[2]),
        ),
        ("not a cursor", DescendantsCursor::from_token("garbage")),
        ("not the last descendant of the page", cursor(&[3])),
    ];
    for (case, cursor) in cursors {
        let api = Scripted::new([page(root(), &[2], Some(cursor)), page(root(), &[4], None)]);
        let err = api
            .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::unbounded())
            .await
            .unwrap_err();
        assert!(
            matches!(err, CanonicalError::Internal { .. }),
            "{case}: {err:?}"
        );
        assert_eq!(api.seen.lock().unwrap().len(), 1, "{case}");
    }
}

/// Pages are not a snapshot: the starting tenant may change between them. The
/// drain goes on and answers with the tenant of the first page.
#[tokio::test]
async fn a_starting_tenant_that_changes_between_pages_does_not_fail_the_drain() {
    let suspended_root = TenantRef::new(tid(1), TenantStatus::Suspended);
    let api = Scripted::new([
        page(root(), &[2], Some(cursor(&[2]))),
        page(suspended_root, &[3], None),
    ]);
    let all = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::unbounded())
        .await
        .unwrap();
    assert_eq!(all.tenant, root());
    assert_eq!(all.descendants.len(), 2);
}

#[tokio::test]
async fn an_empty_page_with_a_cursor_fails_the_drain() {
    let api = Scripted::new([
        page(root(), &[], Some(cursor(&[2]))),
        page(root(), &[2], None),
    ]);
    let err = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::unbounded())
        .await
        .unwrap_err();
    assert_internal(&err);
    assert_eq!(api.seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_page_above_the_requested_limit_fails_the_drain() {
    let above: Vec<u128> = (2..=u128::from(MAX_DESCENDANTS_LIMIT) + 2).collect();
    for (ids, options) in [
        (&above[..], GetAllDescendantsOptions::unbounded()),
        // Also above the bound: the broken page is reported, not the size.
        (&[2, 3, 4][..], GetAllDescendantsOptions::bounded(2)),
        (&[2, 3][..], GetAllDescendantsOptions::bounded(0)),
    ] {
        let api = Scripted::new([page(root(), ids, None)]);
        let err = api
            .get_all_descendants(ctx(), tid(1), options)
            .await
            .unwrap_err();
        assert_internal(&err);
    }
}

#[tokio::test]
async fn a_broken_cursor_at_the_bound_is_internal() {
    for max in [0, 1] {
        let api = Scripted::new([page(root(), &[2], Some(cursor(&[3])))]);
        let err = api
            .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::bounded(max))
            .await
            .unwrap_err();
        assert_internal(&err);
    }
}

#[tokio::test]
async fn an_unbounded_drain_reads_more_than_100_000_descendants() {
    const TENANTS: usize = 100_001;
    let all_ids: Vec<u128> = (2..).take(TENANTS).collect();
    let pages: Vec<&[u128]> = all_ids.chunks(MAX_DESCENDANTS_LIMIT as usize).collect();
    let api = Scripted::new(pages.iter().enumerate().map(|(n, ids)| {
        let more = n + 1 < pages.len();
        page(root(), ids, more.then(|| cursor(&[*ids.last().unwrap()])))
    }));
    let all = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::unbounded())
        .await
        .unwrap();
    assert_eq!(ids(&all), all_ids);
    assert_eq!(api.seen.lock().unwrap().len(), pages.len());
}

#[tokio::test]
async fn a_bound_equal_to_the_subtree_accepts_it() {
    let api = flat_tree(3);
    let all = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::bounded(3))
        .await
        .unwrap();
    // The starting tenant is not counted.
    assert_eq!(all.descendants.len(), 3);
    assert_eq!(limits(&api.seen), [3]);
}

#[tokio::test]
async fn a_next_cursor_at_the_bound_fails_without_another_page() {
    let api = flat_tree(4);
    let err = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::bounded(3))
        .await
        .unwrap_err();
    assert_above_bound(&err);
    assert_eq!(limits(&api.seen), [3]);
}

#[tokio::test]
async fn a_bound_of_zero_accepts_only_a_subtree_without_descendants() {
    let api = flat_tree(0);
    let all = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::bounded(0))
        .await
        .unwrap();
    assert!(all.descendants.is_empty());
    assert_eq!(limits(&api.seen), [1]);

    // With and without a next cursor.
    for children in [1, 2] {
        let api = flat_tree(children);
        let err = api
            .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::bounded(0))
            .await
            .unwrap_err();
        assert_above_bound(&err);
        assert_eq!(limits(&api.seen), [1]);
    }
}

#[tokio::test]
async fn a_bounded_drain_requests_what_is_left_of_the_bound() {
    let max = MAX_DESCENDANTS_LIMIT as usize + 2;
    let api = flat_tree(max as u128);
    let all = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::bounded(max))
        .await
        .unwrap();
    assert_eq!(all.descendants.len(), max);
    assert_eq!(limits(&api.seen), [MAX_DESCENDANTS_LIMIT, 2]);

    let api = flat_tree(max as u128 + 1);
    let err = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::bounded(max))
        .await
        .unwrap_err();
    assert_above_bound(&err);
    assert_eq!(limits(&api.seen), [MAX_DESCENDANTS_LIMIT, 2]);

    // The largest bound does not overflow the page limit.
    let api = flat_tree(1);
    api.get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::bounded(usize::MAX))
        .await
        .unwrap();
    assert_eq!(limits(&api.seen), [MAX_DESCENDANTS_LIMIT]);
}

#[tokio::test]
async fn a_tenant_returned_twice_counts_twice_against_the_bound() {
    // Tenant 2 moves under 4 after the first page returned it.
    let script = || {
        Scripted::new([
            page_at(&[&[2], &[3]], Some(cursor(&[3]))),
            page_at(&[&[4], &[4, 2]], Some(cursor(&[4, 2]))),
            page_at(&[&[5]], None),
        ])
    };
    let api = script();
    let all = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::bounded(5))
        .await
        .unwrap();
    assert_eq!(ids(&all), [2, 3, 4, 2, 5]);
    assert_eq!(limits(&api.seen), [5, 3, 1]);

    // Four tenants fill the bound on page two, although only three are distinct.
    let api = script();
    let err = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::bounded(4))
        .await
        .unwrap_err();
    assert_above_bound(&err);
    assert_eq!(limits(&api.seen), [4, 2]);
}

#[tokio::test(start_paused = true)]
async fn the_deadline_fails_the_drain() {
    let api = Scripted::new([page(root(), &[2], Some(cursor(&[2]))), Step::Hang]);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    let err = api
        .get_all_descendants(
            ctx(),
            tid(1),
            GetAllDescendantsOptions::unbounded().with_deadline(deadline),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, CanonicalError::DeadlineExceeded { .. }),
        "{err:?}"
    );
    assert_eq!(tokio::time::Instant::now(), deadline);
}

#[tokio::test(start_paused = true)]
async fn a_deadline_already_past_fails_a_drain_that_would_answer_at_once() {
    let api = flat_tree(1);
    let deadline = tokio::time::Instant::now();
    tokio::time::advance(Duration::from_millis(1)).await;
    let err = api
        .get_all_descendants(
            ctx(),
            tid(1),
            GetAllDescendantsOptions::unbounded().with_deadline(deadline),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, CanonicalError::DeadlineExceeded { .. }),
        "{err:?}"
    );
    assert!(
        api.seen.lock().unwrap().is_empty(),
        "no page is requested after the deadline"
    );
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_arrives_after_the_deadline_is_not_used() {
    // Each is ready on the poll that finds the deadline gone. The deadline is
    // reported whatever the late answer was.
    let late_answers = [
        Ok(answer(root(), &[2], None)),
        Ok(answer(root(), &[2], Some(cursor(&[2])))),
        Ok(answer(root(), &[2, 3], None)),
        Err(CanonicalError::service_unavailable().create()),
    ];
    for late in late_answers {
        let case = format!("{late:?}");
        let api = Scripted::new([Step::Late(Duration::from_secs(2), late)]);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        let err = api
            .get_all_descendants(
                ctx(),
                tid(1),
                GetAllDescendantsOptions::bounded(1).with_deadline(deadline),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, CanonicalError::DeadlineExceeded { .. }),
            "{case}: {err:?}"
        );
        assert_eq!(api.seen.lock().unwrap().len(), 1, "{case}");
    }
}

#[tokio::test]
async fn drain_cost_is_one_call_per_page_of_the_maximum_size() {
    let api = flat_tree(u128::from(MAX_DESCENDANTS_LIMIT));
    let all = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::unbounded())
        .await
        .unwrap();
    assert_eq!(all.descendants.len(), MAX_DESCENDANTS_LIMIT as usize);
    assert_eq!(api.seen.lock().unwrap().len(), 1);

    let api = flat_tree(u128::from(MAX_DESCENDANTS_LIMIT) + 1);
    let all = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::unbounded())
        .await
        .unwrap();
    assert_eq!(all.descendants.len(), MAX_DESCENDANTS_LIMIT as usize + 1);
    let seen = api.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(seen.iter().all(|o| o.limit() == MAX_DESCENDANTS_LIMIT));
}
