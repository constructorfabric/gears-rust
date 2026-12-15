use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use uuid::Uuid;

use super::*;
use crate::models::{
    GetAncestorsOptions, GetAncestorsResponse, GetDescendantsPage, GetRootTenantOptions,
    GetRootTenantResponse, GetTenantOptions, GetTenantResponse, GetTenantsRequest,
    GetTenantsResponse, IsAncestorOptions, IsAncestorResponse, TenantInfo,
};
use crate::paging::DescendantsCursor;
use crate::testing::TenantTree;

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

enum Step {
    Page(Result<GetDescendantsPage, CanonicalError>),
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

fn page(tenant: TenantRef, ids: &[u128], cursor: Option<&str>) -> Step {
    Step::Page(Ok(GetDescendantsPage::new(
        tenant,
        ids.iter().map(|n| tref(*n)).collect(),
        cursor.map(DescendantsCursor::from_token),
    )))
}

fn unused<T>() -> Result<T, CanonicalError> {
    Err(CanonicalError::internal("not scripted").create())
}

#[async_trait]
impl TenantResolverApi for Scripted {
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
impl TenantResolverApi for Counting {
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
        page(root(), &[2, 3], Some("c1")),
        page(root(), &[4], Some("c2")),
        page(root(), &[5], None),
    ]);
    let all = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::new())
        .await
        .unwrap();
    assert_eq!(all.tenant, root());
    let got: Vec<u128> = all.descendants.iter().map(|t| t.id.0.as_u128()).collect();
    assert_eq!(got, [2, 3, 4, 5]);
    let seen = api.seen.lock().unwrap();
    assert_eq!(seen[0].cursor(), None);
    assert_eq!(seen[1].cursor().map(DescendantsCursor::as_str), Some("c1"));
    assert_eq!(seen[2].cursor().map(DescendantsCursor::as_str), Some("c2"));
}

#[tokio::test]
async fn the_query_is_passed_on_every_page() {
    let api = Scripted::new([page(root(), &[2], Some("c1")), page(root(), &[3], None)]);
    api.get_all_descendants(
        ctx(),
        tid(1),
        GetAllDescendantsOptions::new()
            .with_status([TenantStatus::Suspended])
            .with_barrier_mode(BarrierMode::Ignore)
            .with_max_depth(4),
    )
    .await
    .unwrap();
    for options in api.seen.lock().unwrap().iter() {
        assert_eq!(options.status(), [TenantStatus::Suspended]);
        assert_eq!(options.barrier_mode(), BarrierMode::Ignore);
        assert_eq!(options.max_depth(), Some(4));
        assert_eq!(options.limit(), MAX_DESCENDANTS_LIMIT);
    }
}

#[tokio::test]
async fn an_error_on_page_two_fails_the_drain() {
    let api = Scripted::new([
        page(root(), &[2], Some("c1")),
        Step::Page(Err(CanonicalError::service_unavailable().create())),
    ]);
    let err = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::new())
        .await
        .unwrap_err();
    assert!(
        matches!(err, CanonicalError::ServiceUnavailable { .. }),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_repeated_cursor_fails_the_drain() {
    let api = Scripted::new([
        page(root(), &[2], Some("c1")),
        page(root(), &[3], Some("c1")),
        page(root(), &[4], None),
    ]);
    let err = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::new())
        .await
        .unwrap_err();
    assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
}

#[tokio::test]
async fn a_changed_tenant_fails_the_drain() {
    let suspended_root = TenantRef::new(tid(1), TenantStatus::Suspended);
    let api = Scripted::new([
        page(root(), &[2], Some("c1")),
        page(suspended_root, &[3], None),
    ]);
    let err = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::new())
        .await
        .unwrap_err();
    assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
}

#[tokio::test]
async fn a_page_of_another_tenant_fails_the_drain() {
    let other = TenantRef::new(tid(2), TenantStatus::Active);
    let api = Scripted::new([page(other, &[3], None)]);
    let err = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::new())
        .await
        .unwrap_err();
    assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
}

#[tokio::test]
async fn an_empty_page_with_a_cursor_fails_the_drain() {
    let api = Scripted::new([
        page(root(), &[], Some("c1")),
        page(root(), &[], Some("c2")),
        page(root(), &[2], None),
    ]);
    let err = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::new())
        .await
        .unwrap_err();
    assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
    assert_eq!(api.seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn more_than_max_drain_tenants_fails_the_drain() {
    let ids: Vec<u128> = (0..MAX_DRAIN_TENANTS as u128).collect();
    let api = Scripted::new([page(root(), &ids, Some("c1")), page(root(), &[7], None)]);
    let err = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::new())
        .await
        .unwrap_err();
    assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");

    let api = Scripted::new([page(root(), &ids, None)]);
    let all = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::new())
        .await
        .unwrap();
    assert_eq!(all.descendants.len(), MAX_DRAIN_TENANTS);
}

#[tokio::test(start_paused = true)]
async fn the_deadline_fails_the_drain() {
    let api = Scripted::new([page(root(), &[2], Some("c1")), Step::Hang]);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    let err = api
        .get_all_descendants(
            ctx(),
            tid(1),
            GetAllDescendantsOptions::new().with_deadline(deadline),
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
            GetAllDescendantsOptions::new().with_deadline(deadline),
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

#[tokio::test]
async fn drain_cost_is_one_call_per_page_of_the_maximum_size() {
    let api = flat_tree(u128::from(MAX_DESCENDANTS_LIMIT));
    let all = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::new())
        .await
        .unwrap();
    assert_eq!(all.descendants.len(), MAX_DESCENDANTS_LIMIT as usize);
    assert_eq!(api.seen.lock().unwrap().len(), 1);

    let api = flat_tree(u128::from(MAX_DESCENDANTS_LIMIT) + 1);
    let all = api
        .get_all_descendants(ctx(), tid(1), GetAllDescendantsOptions::new())
        .await
        .unwrap();
    assert_eq!(all.descendants.len(), MAX_DESCENDANTS_LIMIT as usize + 1);
    let seen = api.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(seen.iter().all(|o| o.limit() == MAX_DESCENDANTS_LIMIT));
}
