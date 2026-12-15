use tenant_resolver_sdk::testing::{MockTenantResolver, Operation};
use tenant_resolver_sdk::{
    GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions, GetDescendantsPage,
    GetRootTenantOptions, GetRootTenantResponse, GetTenantsRequest, GetTenantsResponse,
    IsAncestorOptions, IsAncestorResponse, TenantInfo, TenantResolverApi, tenant_not_found,
};
use toolkit_canonical_errors::resource_error;

use super::*;

/// A resolver whose `get_tenant` answers only after `takes`.
///
/// Kept as a double of its own rather than `MockTenantResolver`: the timeout
/// test needs a resolver that does not answer in time, which the mock (it
/// answers at once) cannot express.
struct Slow {
    takes: Duration,
    tenant: TenantInfo,
}

#[async_trait]
impl TenantResolverApi for Slow {
    async fn get_tenant(
        &self,
        _ctx: PlatformSecurityContext,
        _id: TenantId,
        _options: GetTenantOptions,
    ) -> Result<GetTenantResponse, CanonicalError> {
        tokio::time::sleep(self.takes).await;
        Ok(GetTenantResponse::new(self.tenant.clone()))
    }

    async fn get_root_tenant(
        &self,
        _ctx: PlatformSecurityContext,
        _options: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError> {
        unreachable!("tenant exit asks for one tenant")
    }

    async fn get_tenants(
        &self,
        _ctx: PlatformSecurityContext,
        _req: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError> {
        unreachable!("tenant exit asks for one tenant")
    }

    async fn get_ancestors(
        &self,
        _ctx: PlatformSecurityContext,
        _id: TenantId,
        _options: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        unreachable!("tenant exit asks for one tenant")
    }

    async fn get_descendants(
        &self,
        _ctx: PlatformSecurityContext,
        _id: TenantId,
        _options: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        unreachable!("tenant exit asks for one tenant")
    }

    async fn is_ancestor(
        &self,
        _ctx: PlatformSecurityContext,
        _ancestor_id: TenantId,
        _descendant_id: TenantId,
        _options: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError> {
        unreachable!("tenant exit asks for one tenant")
    }
}

fn info(tenant_id: Uuid, status: tenant_resolver_sdk::TenantStatus) -> TenantInfo {
    TenantInfo::new(TenantId(tenant_id), "a tenant", status)
}

fn construct_in(tenant_id: Uuid) -> SecurityContext {
    crate::infra::processing_contexts::ServiceIdentity::new(Uuid::new_v4())
        .context(tenant_id)
        .unwrap()
}

/// A hub with `resolver` registered, and the statuses over it.
fn statuses_over(resolver: Arc<dyn TenantResolverApi>) -> (Arc<ClientHub>, HubTenantStatuses) {
    let hub = Arc::new(ClientHub::new());
    hub.register::<dyn TenantResolverApi>(resolver);
    let statuses = HubTenantStatuses::new(&hub);
    (hub, statuses)
}

/// A resource other than a tenant: its `NotFound` is not the tenant's absence.
#[resource_error(gts_id!("cf.core.test.other.v1~"))]
struct Other;

#[tokio::test]
async fn each_status_of_the_tenant_is_a_status_of_construct() {
    use tenant_resolver_sdk::TenantStatus as Platform;
    let tenant = Uuid::new_v4();
    let cases = [
        (Platform::Deleted, TenantStatus::Deleted),
        (Platform::Active, TenantStatus::Present),
        (Platform::Suspended, TenantStatus::Present),
    ];
    for (platform, expected) in cases {
        let resolver = Arc::new(MockTenantResolver::with_tenants([info(tenant, platform)]));
        let (_hub, statuses) = statuses_over(Arc::clone(&resolver) as _);

        let status = statuses.status(&construct_in(tenant), tenant).await;

        assert_eq!(status.unwrap(), expected, "{platform:?}");
        assert_eq!(resolver.calls(Operation::GetTenant), 1);
    }
}

#[tokio::test]
async fn a_tenant_the_resolver_does_not_know_is_unknown() {
    let tenant = Uuid::new_v4();
    let resolver = Arc::new(MockTenantResolver::with_tenants([info(
        Uuid::new_v4(),
        tenant_resolver_sdk::TenantStatus::Active,
    )]));
    let (_hub, statuses) = statuses_over(Arc::clone(&resolver) as _);

    assert_eq!(
        statuses
            .status(&construct_in(tenant), tenant)
            .await
            .unwrap(),
        TenantStatus::Unknown
    );
}

#[tokio::test]
async fn each_error_of_the_resolver_is_a_status_or_an_error() {
    let tenant = Uuid::new_v4();
    let cases: Vec<(CanonicalError, Result<TenantStatus, &str>)> = vec![
        (
            tenant_not_found(TenantId(tenant)),
            Ok(TenantStatus::Unknown),
        ),
        (
            CanonicalError::service_unavailable().create(),
            Err("unavailable"),
        ),
        (
            tenant_resolver_sdk::error::deadline_exceeded("slow"),
            Err("unavailable"),
        ),
        // A `NotFound` of anything but the tenant is no answer about it.
        (
            Other::not_found("no route")
                .with_resource(tenant.to_string())
                .create(),
            Err("internal"),
        ),
        (
            Other::permission_denied().with_reason("DENIED").create(),
            Err("internal"),
        ),
        (CanonicalError::internal("broken").create(), Err("internal")),
    ];
    for (error, expected) in cases {
        let shown = format!("{error:?}");
        let resolver = Arc::new(MockTenantResolver::with_tenants([info(
            tenant,
            tenant_resolver_sdk::TenantStatus::Deleted,
        )]));
        resolver.fail(Operation::GetTenant, error);
        let (_hub, statuses) = statuses_over(Arc::clone(&resolver) as _);

        let status = statuses.status(&construct_in(tenant), tenant).await;

        match (status, expected) {
            (Ok(status), Ok(expected)) => assert_eq!(status, expected, "{shown}"),
            (Err(DomainError::Unavailable(_)), Err("unavailable"))
            | (Err(DomainError::Internal(_)), Err("internal")) => {}
            (status, expected) => panic!("{shown}: got {status:?}, expected {expected:?}"),
        }
        assert_eq!(resolver.calls(Operation::GetTenant), 1, "{shown}");
    }
}

#[tracing_test::traced_test]
#[tokio::test]
async fn without_a_resolver_in_the_hub_no_tenant_is_checked_and_that_is_said_once() {
    let hub = Arc::new(ClientHub::new());
    let statuses = HubTenantStatuses::new(&hub);

    for _ in 0..3 {
        let tenant = Uuid::new_v4();
        assert!(matches!(
            statuses.status(&construct_in(tenant), tenant).await,
            Err(DomainError::NotConfigured(_))
        ));
    }

    logs_assert(|lines: &[&str]| {
        match lines
            .iter()
            .filter(|line| line.contains("no tenant resolver is registered"))
            .count()
        {
            1 => Ok(()),
            n => Err(format!("said {n} times")),
        }
    });
}

#[tokio::test]
async fn a_resolver_that_is_registered_but_unavailable_is_not_a_missing_one() {
    let tenant = Uuid::new_v4();
    let resolver = Arc::new(MockTenantResolver::with_tenants([]));
    resolver.fail(
        Operation::GetTenant,
        CanonicalError::service_unavailable().create(),
    );
    let (_hub, statuses) = statuses_over(resolver as _);

    assert!(matches!(
        statuses.status(&construct_in(tenant), tenant).await,
        Err(DomainError::Unavailable(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn a_resolver_that_does_not_answer_in_time_is_unavailable() {
    let tenant = Uuid::new_v4();
    let resolver = Arc::new(Slow {
        takes: Duration::from_secs(60),
        tenant: info(tenant, tenant_resolver_sdk::TenantStatus::Deleted),
    });
    let (_hub, statuses) = statuses_over(resolver as _);
    let statuses = statuses.with_timeout(Duration::from_secs(1));

    assert!(matches!(
        statuses.status(&construct_in(tenant), tenant).await,
        Err(DomainError::Unavailable(_))
    ));
}

#[tokio::test]
async fn a_resolver_registered_after_the_first_question_is_found() {
    let hub = Arc::new(ClientHub::new());
    let statuses = HubTenantStatuses::new(&hub);
    let tenant = Uuid::new_v4();
    assert!(matches!(
        statuses.status(&construct_in(tenant), tenant).await,
        Err(DomainError::NotConfigured(_))
    ));

    hub.register::<dyn TenantResolverApi>(Arc::new(MockTenantResolver::with_tenants([info(
        tenant,
        tenant_resolver_sdk::TenantStatus::Deleted,
    )])));

    assert_eq!(
        statuses
            .status(&construct_in(tenant), tenant)
            .await
            .unwrap(),
        TenantStatus::Deleted
    );
}

/// A resolver that answers `Deleted` for B when asked about A: B's exit is
/// never A's.
#[tokio::test]
async fn an_answer_about_another_tenant_never_starts_an_exit() {
    let a = Uuid::from_u128(0xa);
    let b = Uuid::from_u128(0xb);
    let (_hub, statuses) = statuses_over(Arc::new(Slow {
        takes: Duration::ZERO,
        tenant: info(b, tenant_resolver_sdk::TenantStatus::Deleted),
    }));

    let status = statuses.status(&construct_in(a), a).await;

    assert!(
        matches!(status, Err(DomainError::Internal(_))),
        "{status:?}"
    );
}
