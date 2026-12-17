//! The tenant-resolver adapter's bounds, error mapping and answer checks: the
//! decision path's fail-closed behaviour depends on each.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tenant_resolver_sdk::testing::{MockTenantResolver, Operation};
use tenant_resolver_sdk::{
    BarrierMode, GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions,
    GetDescendantsPage, GetRootTenantOptions, GetRootTenantResponse, GetTenantOptions,
    GetTenantResponse, GetTenantsRequest, GetTenantsResponse, IsAncestorOptions,
    IsAncestorResponse, TenantId, TenantInfo, TenantRef, TenantResolverApi, TenantStatus,
    tenant_not_found,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

use super::TenantResolverHierarchy;
use crate::domain::ports::{HierarchyPort, PortError, Subtree};

/// A resource other than a tenant, for a `NotFound` that is not absence.
#[toolkit_canonical_errors::resource_error(toolkit_gts::gts_id!("cf.core.test.route.v1~"))]
struct RouteResource;

const ROOT: Uuid = Uuid::from_u128(1);
const PARENT: Uuid = Uuid::from_u128(2);
const CHILD: Uuid = Uuid::from_u128(3);

fn tenant(id: Uuid, parent: Option<Uuid>) -> TenantInfo {
    let info = TenantInfo::new(TenantId(id), "t", TenantStatus::Active);
    match parent {
        Some(parent) => info.with_parent_id(TenantId(parent)),
        None => info,
    }
}

/// `ROOT → PARENT → CHILD`, `PARENT` self-managed when `barrier`.
fn tree(barrier: bool) -> Arc<MockTenantResolver> {
    Arc::new(MockTenantResolver::with_tenants(vec![
        tenant(ROOT, None),
        tenant(PARENT, Some(ROOT)).with_self_managed(barrier),
        tenant(CHILD, Some(PARENT)),
    ]))
}

fn adapter(resolver: Arc<dyn TenantResolverApi>) -> TenantResolverHierarchy {
    TenantResolverHierarchy::new(resolver, Duration::from_millis(20))
}

/// How [`Broken`] answers: what the mock cannot express (a resolver that
/// never answers, or one that breaks the contract).
enum Answer {
    /// Never answers.
    Hang,
    /// Answers `get_ancestors` for `tenant` instead of the requested one.
    AncestorsOf { tenant: Uuid },
    /// Answers one page of `get_descendants` for `tenant` with
    /// `(id, parent)` descendants.
    Descendants {
        tenant: Uuid,
        descendants: Vec<(Uuid, Option<Uuid>)>,
    },
}

/// A resolver with timing and contract violations `MockTenantResolver` cannot
/// produce (it always answers at once and keeps the contract), kept on the
/// new trait as a specialized double.
struct Broken(Answer);

#[async_trait]
impl TenantResolverApi for Broken {
    async fn get_tenant(
        &self,
        _ctx: PlatformSecurityContext,
        _id: TenantId,
        _options: GetTenantOptions,
    ) -> Result<GetTenantResponse, CanonicalError> {
        unreachable!("the adapter reads ancestry, reachability and subtrees only")
    }

    async fn get_root_tenant(
        &self,
        _ctx: PlatformSecurityContext,
        _options: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError> {
        unreachable!("the adapter reads ancestry, reachability and subtrees only")
    }

    async fn get_tenants(
        &self,
        _ctx: PlatformSecurityContext,
        _req: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError> {
        unreachable!("the adapter reads ancestry, reachability and subtrees only")
    }

    async fn get_ancestors(
        &self,
        _ctx: PlatformSecurityContext,
        _id: TenantId,
        options: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        assert_eq!(options.barrier_mode(), BarrierMode::Respect);
        match &self.0 {
            Answer::Hang => std::future::pending().await,
            Answer::AncestorsOf { tenant } => Ok(GetAncestorsResponse::new(
                TenantRef::new(TenantId(*tenant), TenantStatus::Active),
                vec![TenantRef::new(TenantId(ROOT), TenantStatus::Active)],
            )),
            Answer::Descendants { .. } => unreachable!("answers descendants only"),
        }
    }

    async fn get_descendants(
        &self,
        _ctx: PlatformSecurityContext,
        _id: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        assert_eq!(options.barrier_mode(), BarrierMode::Ignore);
        assert!(options.status().is_empty());
        assert_eq!(options.max_depth(), None);
        match &self.0 {
            Answer::Hang => std::future::pending().await,
            Answer::Descendants {
                tenant,
                descendants,
            } => Ok(GetDescendantsPage::new(
                TenantRef::new(TenantId(*tenant), TenantStatus::Active),
                descendants
                    .iter()
                    .map(|&(id, parent)| {
                        let descendant = TenantRef::new(TenantId(id), TenantStatus::Active);
                        match parent {
                            Some(parent) => descendant.with_parent_id(TenantId(parent)),
                            None => descendant,
                        }
                    })
                    .collect(),
                None,
            )),
            Answer::AncestorsOf { .. } => unreachable!("answers ancestry only"),
        }
    }

    async fn is_ancestor(
        &self,
        _ctx: PlatformSecurityContext,
        _ancestor_id: TenantId,
        _descendant_id: TenantId,
        _options: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError> {
        match &self.0 {
            Answer::Hang => std::future::pending().await,
            _ => unreachable!("answers ancestry or descendants only"),
        }
    }
}

fn broken(answer: Answer) -> TenantResolverHierarchy {
    adapter(Arc::new(Broken(answer)))
}

#[tokio::test]
async fn the_chain_is_the_tenant_then_its_ancestors_nearest_first() {
    let hierarchy = adapter(tree(false));
    assert_eq!(
        hierarchy.ancestors(TenantId(CHILD)).await,
        Ok(vec![CHILD, PARENT, ROOT])
    );
}

#[tokio::test]
async fn the_chain_stops_at_the_first_barrier() {
    let hierarchy = adapter(tree(true));
    assert_eq!(
        hierarchy.ancestors(TenantId(CHILD)).await,
        Ok(vec![CHILD, PARENT])
    );
}

#[tokio::test]
async fn an_answer_about_another_tenant_is_unavailable_not_trusted() {
    let hierarchy = broken(Answer::AncestorsOf { tenant: PARENT });
    assert!(matches!(
        hierarchy.ancestors(TenantId(CHILD)).await,
        Err(PortError::Unavailable(_))
    ));
}

#[tokio::test]
async fn a_slow_resolver_is_a_timeout() {
    let hierarchy = broken(Answer::Hang);
    assert_eq!(
        hierarchy.ancestors(TenantId(CHILD)).await,
        Err(PortError::Timeout)
    );
    assert_eq!(
        hierarchy
            .is_reachable(TenantId(PARENT), TenantId(CHILD), BarrierMode::Respect)
            .await,
        Err(PortError::Timeout)
    );
}

#[tokio::test]
async fn reachability_follows_the_barrier_mode() {
    let hierarchy = adapter(tree(true));
    assert_eq!(
        hierarchy
            .is_reachable(TenantId(ROOT), TenantId(CHILD), BarrierMode::Respect)
            .await,
        Ok(false)
    );
    assert_eq!(
        hierarchy
            .is_reachable(TenantId(ROOT), TenantId(CHILD), BarrierMode::Ignore)
            .await,
        Ok(true)
    );
}

#[tokio::test]
async fn an_unknown_tenant_is_not_found_and_any_other_error_unavailable() {
    let unknown = adapter(tree(false));
    assert_eq!(
        unknown.ancestors(TenantId(Uuid::from_u128(9))).await,
        Err(PortError::NotFound(Uuid::from_u128(9).to_string()))
    );
    assert!(matches!(
        unknown
            .is_reachable(
                TenantId(Uuid::from_u128(9)),
                TenantId(CHILD),
                BarrierMode::Respect
            )
            .await,
        Err(PortError::NotFound(_))
    ));

    let others: [fn() -> CanonicalError; 4] = [
        || CanonicalError::service_unavailable().create(),
        || CanonicalError::internal("bug").create(),
        // A `NotFound` of something else than a tenant (a missing route)
        // is not absence.
        || {
            RouteResource::not_found("no route")
                .with_resource(CHILD.to_string())
                .create()
        },
        // No resolver registered yet: `HubTenantResolver` answers so.
        || {
            CanonicalError::service_unavailable()
                .with_detail("the tenant resolver is not available")
                .create()
        },
    ];
    for err in others {
        let mock = tree(false);
        mock.fail(Operation::IsAncestor, err());
        assert!(matches!(
            adapter(mock)
                .is_reachable(TenantId(PARENT), TenantId(CHILD), BarrierMode::Respect)
                .await,
            Err(PortError::Unavailable(_))
        ));
    }
}

#[tokio::test]
async fn a_tenant_reaches_itself_without_asking() {
    let mock = tree(false);
    let hierarchy = adapter(mock.clone());
    assert_eq!(
        hierarchy
            .is_reachable(TenantId(CHILD), TenantId(CHILD), BarrierMode::Respect)
            .await,
        Ok(true)
    );
    mock.assert_not_called(Operation::IsAncestor);
}

#[tokio::test]
async fn the_subtree_carries_each_descendants_parent_and_barrier() {
    let hierarchy = adapter(tree(true));
    let subtree = hierarchy.subtree(TenantId(ROOT)).await.unwrap();
    assert_eq!(
        subtree,
        Subtree::new(ROOT, [(PARENT, ROOT, true), (CHILD, PARENT, false)])
    );
    // The barrier flag was mapped: the self-managed child cuts off its subtree.
    assert_eq!(subtree.reachable(), vec![ROOT]);
}

#[tokio::test]
async fn the_subtree_is_read_over_every_page() {
    let one_page = tree(true);
    let paged = tree(true);
    paged.set_page_size(1);

    let whole = adapter(one_page.clone())
        .subtree(TenantId(ROOT))
        .await
        .unwrap();
    let drained = adapter(paged.clone())
        .subtree(TenantId(ROOT))
        .await
        .unwrap();

    assert_eq!(drained, whole);
    assert_eq!(one_page.calls(Operation::GetDescendants), 1);
    assert_eq!(paged.calls(Operation::GetDescendants), 2);
}

#[tokio::test]
async fn a_failure_on_a_later_page_is_unavailable_not_a_smaller_subtree() {
    let mock = tree(true);
    mock.set_page_size(1);
    mock.fail_call(
        Operation::GetDescendants,
        2,
        CanonicalError::service_unavailable().create(),
    );
    assert!(matches!(
        adapter(mock).subtree(TenantId(ROOT)).await,
        Err(PortError::Unavailable(_))
    ));
}

#[tokio::test]
async fn a_subtree_answer_about_another_tenant_is_unavailable_not_trusted() {
    let hierarchy = broken(Answer::Descendants {
        tenant: PARENT,
        descendants: Vec::new(),
    });
    assert!(matches!(
        hierarchy.subtree(TenantId(ROOT)).await,
        Err(PortError::Unavailable(_))
    ));
}

#[tokio::test]
async fn a_descendant_without_a_parent_is_unavailable() {
    let hierarchy = broken(Answer::Descendants {
        tenant: ROOT,
        descendants: vec![(CHILD, None)],
    });
    assert!(matches!(
        hierarchy.subtree(TenantId(ROOT)).await,
        Err(PortError::Unavailable(_))
    ));
}

#[tokio::test]
async fn a_slow_resolver_times_out_the_subtree() {
    let hierarchy = broken(Answer::Hang);
    assert_eq!(
        hierarchy.subtree(TenantId(ROOT)).await,
        Err(PortError::Timeout)
    );
}

#[tokio::test]
async fn an_unknown_subtree_root_is_not_found() {
    let mock = tree(false);
    mock.fail(Operation::GetDescendants, tenant_not_found(TenantId(ROOT)));
    assert_eq!(
        adapter(mock).subtree(TenantId(ROOT)).await,
        Err(PortError::NotFound(ROOT.to_string()))
    );
}

#[tokio::test]
async fn the_drain_deadline_is_a_timeout() {
    let mock = tree(true);
    mock.fail(
        Operation::GetDescendants,
        tenant_resolver_sdk::error::deadline_exceeded("the drain ran past its deadline"),
    );
    assert_eq!(
        adapter(mock).subtree(TenantId(ROOT)).await,
        Err(PortError::Timeout)
    );
}
