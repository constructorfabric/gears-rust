use uuid::Uuid;

use super::*;
use crate::models::{TenantInfo, TenantStatus};
use crate::testing::{MockTenantResolver, Operation};

fn ctx() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

#[tokio::test]
async fn without_a_resolver_every_call_is_service_unavailable() {
    let resolver = HubTenantResolver::new(&Arc::new(ClientHub::new()));
    let err = resolver
        .get_root_tenant(ctx(), GetRootTenantOptions::new())
        .await
        .unwrap_err();
    assert!(
        matches!(err, CanonicalError::ServiceUnavailable { .. }),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_resolver_registered_later_is_used() {
    let hub = Arc::new(ClientHub::new());
    let resolver = HubTenantResolver::new(&hub);
    assert!(resolver.resolver().is_err());

    let root = TenantId(Uuid::from_u128(1));
    let mock = Arc::new(MockTenantResolver::with_tenants([TenantInfo::new(
        root,
        "root",
        TenantStatus::Active,
    )]));
    hub.register::<dyn TenantResolverApi>(mock.clone());
    let got = resolver
        .get_root_tenant(ctx(), GetRootTenantOptions::new())
        .await
        .unwrap();
    assert_eq!(got.tenant.id, root);
    assert_eq!(mock.calls(Operation::GetRootTenant), 1);
}

#[tokio::test]
async fn the_gear_view_outlives_the_context_that_lent_it() {
    let hub = Arc::new(ClientHub::new());
    let view = hub.for_gear("consumer");
    let resolver = HubTenantResolver::new(&view);
    drop(view); // the runtime drops the gear context after init

    let root = TenantId(Uuid::from_u128(1));
    hub.register::<dyn TenantResolverApi>(Arc::new(MockTenantResolver::with_tenants([
        TenantInfo::new(root, "root", TenantStatus::Active),
    ])));
    let got = resolver
        .get_tenant(ctx(), root, GetTenantOptions::new())
        .await
        .unwrap();
    assert_eq!(got.tenant.id, root);
}

/// A resolver that answers every lookup with tenant `B`, whatever was asked.
struct AnswersForB(crate::testing::TenantTree);

const A: TenantId = TenantId(Uuid::from_u128(0xa));
const B: TenantId = TenantId(Uuid::from_u128(0xb));

#[async_trait]
impl TenantResolverApi for AnswersForB {
    async fn get_tenant(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        _: GetTenantOptions,
    ) -> Result<GetTenantResponse, CanonicalError> {
        self.0.get_tenant(B)
    }
    async fn get_root_tenant(
        &self,
        _: PlatformSecurityContext,
        _: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError> {
        self.0.get_root_tenant()
    }
    async fn get_tenants(
        &self,
        _: PlatformSecurityContext,
        _: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError> {
        self.0.get_tenants(&GetTenantsRequest::new(vec![B]))
    }
    async fn get_ancestors(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        options: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        self.0.get_ancestors(B, &options)
    }
    async fn get_descendants(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        self.0.get_descendants(B, &options)
    }
    async fn is_ancestor(
        &self,
        _: PlatformSecurityContext,
        a: TenantId,
        d: TenantId,
        options: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError> {
        self.0.is_ancestor(a, d, &options)
    }
}

#[tokio::test]
async fn an_answer_about_another_tenant_is_internal() {
    let hub = Arc::new(ClientHub::new());
    hub.register::<dyn TenantResolverApi>(Arc::new(AnswersForB(crate::testing::TenantTree::new(
        [
            TenantInfo::new(A, "a", TenantStatus::Active),
            TenantInfo::new(B, "b", TenantStatus::Active).with_parent_id(A),
        ],
    ))));
    let resolver = HubTenantResolver::new(&hub);
    let internal = |err: CanonicalError| matches!(err, CanonicalError::Internal { .. });

    assert!(internal(
        resolver
            .get_tenant(ctx(), A, GetTenantOptions::new())
            .await
            .unwrap_err()
    ));
    assert!(internal(
        resolver
            .get_tenants(ctx(), GetTenantsRequest::new(vec![A]))
            .await
            .unwrap_err()
    ));
    assert!(internal(
        resolver
            .get_ancestors(ctx(), A, GetAncestorsOptions::new())
            .await
            .unwrap_err()
    ));
    assert!(internal(
        resolver
            .get_descendants(ctx(), A, GetDescendantsOptions::new())
            .await
            .unwrap_err()
    ));
    // Asked for B, answered for B: accepted.
    resolver
        .get_ancestors(ctx(), B, GetAncestorsOptions::new())
        .await
        .unwrap();
}
