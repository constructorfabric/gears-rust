//! What the tests that run real policy share: the example tenant tree, the
//! SDK's `MockTenantResolver` over it for tr-authz, the real tr-authz and
//! static-authz services wrapped as `AuthZResolverApi`, and the callers.
//!
//! The tree is the issue's example: root `0x123` -> `0x234` -> {`0xC`,
//! self-managed `0xB` -> `0xB1`}, and `0x999`, a second child of `0x123`.
//! `P` (subject `0x456`) is the platform publisher in `0x123`; `U` (subject
//! `0x890`) sits in `0x234`.

use async_trait::async_trait;
use authz_resolver_sdk::{AuthZResolverApi, EvaluationRequest, EvaluationResponse};
use std::sync::Arc;

use tenant_resolver_sdk::testing::MockTenantResolver;
use tenant_resolver_sdk::{
    BarrierMode, GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions,
    IsAncestorOptions, PlatformTenantResolverApi, PlatformTenantResolverApiExt, TenantId,
    TenantInfo, TenantRef, TenantStatus,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use uuid::Uuid;

pub(super) const P: Uuid = Uuid::from_u128(0x456);
pub(super) const U: Uuid = Uuid::from_u128(0x890);

pub(super) const ROOT: Uuid = Uuid::from_u128(0x123);
pub(super) const T234: Uuid = Uuid::from_u128(0x234);
pub(super) const C: Uuid = Uuid::from_u128(0xC);
pub(super) const B: Uuid = Uuid::from_u128(0xB);
pub(super) const B1: Uuid = Uuid::from_u128(0xB1);
pub(super) const T999: Uuid = Uuid::from_u128(0x999);

/// The example tree: each tenant, its parent (none for the root) and whether
/// it is self-managed. `PolicyAuthZ` and [`tenant_tree`] are both built
/// from it, so the two PDPs walk the same tree.
pub(super) const TREE: [(Uuid, Option<Uuid>, bool); 6] = [
    (ROOT, None, false),
    (T234, Some(ROOT), false),
    (C, Some(T234), false),
    (B, Some(T234), true),
    (B1, Some(B), false),
    (T999, Some(ROOT), false),
];

/// The SDK's in-memory resolver over [`TREE`], with the contract's barrier
/// semantics for all six methods.
///
/// tr-authz reaches `is_ancestor` through its `is_in_subtree` and
/// `get_descendants` through its `resolve_subtree`; it never calls
/// `get_ancestors`. `the_tree_double_follows_the_resolver_barrier_rules`
/// pins all three over this tree.
pub(super) fn tenant_tree() -> Arc<MockTenantResolver> {
    Arc::new(MockTenantResolver::with_tenants(TREE.iter().map(
        |&(tenant, parent, self_managed)| {
            let info = TenantInfo::new(
                TenantId(tenant),
                format!("T-{tenant}"),
                TenantStatus::Active,
            )
            .with_self_managed(self_managed);
            match parent {
                Some(parent) => info.with_parent_id(TenantId(parent)),
                None => info,
            }
        },
    )))
}

/// The real tr-authz service over the example tree.
pub(super) struct TrAuthz(pub(super) tr_authz_plugin::domain::Service);

#[async_trait]
impl AuthZResolverApi for TrAuthz {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        self.0
            .evaluate(&request)
            .await
            .map_err(|e| CanonicalError::internal(e.to_string()).create())
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

/// The real static-authz service.
pub(super) struct StaticAuthz(pub(super) static_authz_plugin::domain::Service);

#[async_trait]
impl AuthZResolverApi for StaticAuthz {
    async fn evaluate(
        &self,
        _ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        Ok(self.0.evaluate(&request))
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

pub(super) fn caller(subject: Uuid, tenant: Uuid) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(subject)
        .subject_tenant_id(tenant)
        .build()
        .expect("valid security context")
}

/// The contract's barrier rules (`is_ancestor`, `get_descendants`,
/// `get_ancestors`) over the example tree, for both barrier modes.
/// Descendants are compared sorted by id, as the test is about the set.
#[tokio::test]
async fn the_tree_double_follows_the_resolver_barrier_rules() {
    let ctx = PlatformSecurityContext::outbound_marker;
    let tree = tenant_tree();
    // The expected references, written from `TREE`: every tenant is active
    // and untyped.
    let reference = |id: Uuid, parent: Option<Uuid>, self_managed: bool| {
        let tenant =
            TenantRef::new(TenantId(id), TenantStatus::Active).with_self_managed(self_managed);
        match parent {
            Some(parent) => tenant.with_parent_id(TenantId(parent)),
            None => tenant,
        }
    };

    let mut ancestry = Vec::new();
    for (ancestor, descendant, barrier_mode) in [
        (T234, C, BarrierMode::Respect),
        (T234, B, BarrierMode::Respect),
        (T234, B1, BarrierMode::Respect),
        (T234, B1, BarrierMode::Ignore),
        (T234, T234, BarrierMode::Respect),
        (T234, T234, BarrierMode::Ignore),
        (T234, T999, BarrierMode::Ignore),
        (ROOT, C, BarrierMode::Respect),
    ] {
        let answer = tree
            .is_ancestor(
                ctx(),
                TenantId(ancestor),
                TenantId(descendant),
                IsAncestorOptions::new().with_barrier_mode(barrier_mode),
            )
            .await
            .expect("both tenants are in the tree");
        ancestry.push((ancestor, descendant, barrier_mode, answer.is_ancestor));
    }
    assert_eq!(
        ancestry,
        vec![
            (T234, C, BarrierMode::Respect, true),
            (T234, B, BarrierMode::Respect, false),
            (T234, B1, BarrierMode::Respect, false),
            (T234, B1, BarrierMode::Ignore, true),
            (T234, T234, BarrierMode::Respect, false),
            (T234, T234, BarrierMode::Ignore, false),
            (T234, T999, BarrierMode::Ignore, false),
            (ROOT, C, BarrierMode::Respect, true),
        ],
        "is_ancestor"
    );

    let mut descendants = Vec::new();
    for barrier_mode in [BarrierMode::Respect, BarrierMode::Ignore] {
        let page = tree
            .get_descendants(
                ctx(),
                TenantId(T234),
                GetDescendantsOptions::new().with_barrier_mode(barrier_mode),
            )
            .await
            .expect("0x234 is in the tree");
        assert_eq!(page.page_info.next_cursor, None, "one page");
        let mut all = tree
            .get_all_descendants(
                ctx(),
                TenantId(T234),
                tenant_resolver_sdk::GetAllDescendantsOptions::unbounded()
                    .with_barrier_mode(barrier_mode),
            )
            .await
            .expect("0x234 is in the tree");
        assert_eq!(all.descendants, page.items, "the drain is the page");
        all.descendants.sort_by_key(|tenant| tenant.id.0);
        descendants.push((barrier_mode, (all.tenant, all.descendants)));
    }
    assert_eq!(
        descendants,
        vec![
            (
                BarrierMode::Respect,
                (
                    reference(T234, Some(ROOT), false),
                    vec![reference(C, Some(T234), false)],
                ),
            ),
            (
                BarrierMode::Ignore,
                (
                    reference(T234, Some(ROOT), false),
                    vec![
                        reference(B, Some(T234), true),
                        reference(C, Some(T234), false),
                        reference(B1, Some(B), false)
                    ],
                ),
            ),
        ],
        "get_descendants of 0x234"
    );

    let mut ancestors = Vec::new();
    for (tenant, barrier_mode) in [
        (B1, BarrierMode::Respect),
        (B, BarrierMode::Respect),
        (B1, BarrierMode::Ignore),
    ] {
        let response = tree
            .get_ancestors(
                ctx(),
                TenantId(tenant),
                GetAncestorsOptions::new().with_barrier_mode(barrier_mode),
            )
            .await
            .expect("the tenant is in the tree");
        ancestors.push((barrier_mode, response));
    }
    assert_eq!(
        ancestors,
        vec![
            (
                BarrierMode::Respect,
                GetAncestorsResponse::new(
                    reference(B1, Some(B), false),
                    vec![reference(B, Some(T234), true)],
                ),
            ),
            (
                BarrierMode::Respect,
                GetAncestorsResponse::new(reference(B, Some(T234), true), vec![]),
            ),
            (
                BarrierMode::Ignore,
                GetAncestorsResponse::new(
                    reference(B1, Some(B), false),
                    vec![
                        reference(B, Some(T234), true),
                        reference(T234, Some(ROOT), false),
                        reference(ROOT, None, false)
                    ],
                ),
            ),
        ],
        "get_ancestors"
    );
}
