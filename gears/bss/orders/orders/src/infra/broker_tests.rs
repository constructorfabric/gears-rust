#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code: a failed setup must stop the test at once"
)]

use tenant_resolver_sdk::testing::{MockTenantResolver, Operation};
use tenant_resolver_sdk::{PlatformTenantResolverApi, TenantId};

use super::*;

fn settings() -> ProducerSettings {
    ProducerSettings {
        subject_id: Uuid::from_u128(7),
        tenant_id: Uuid::from_u128(1_000),
    }
}

fn tenant(id: u128, status: TenantStatus) -> TenantInfo {
    TenantInfo::new(TenantId(Uuid::from_u128(id)), "root", status)
}

/// A bind with a broker and the gear's hub resolver over `hub`; the database is never reached,
/// as the resolver is a prerequisite of everything that touches it.
async fn bind_over(hub: &Arc<toolkit::ClientHub>) -> BindFailure {
    let broker = event_broker::test_support::EventBrokerHarness::builder()
        .build()
        .await
        .broker();
    let db = toolkit_db::connect_db("sqlite::memory:", toolkit_db::ConnectOpts::default())
        .await
        .unwrap();
    Box::pin(bind(
        Some(broker),
        hub.try_get::<dyn PlatformTenantResolverApi>(),
        db,
        &settings(),
        Duration::from_secs(5),
        None,
    ))
    .await
    .err()
    .expect("the binding fails")
    .failure
}

/// The gear looks the resolver up in its hub when it binds: none registered is
/// `tenant-resolver-unavailable`, and one registered but down is a failed root lookup.
#[tokio::test]
async fn without_a_tenant_resolver_the_producer_is_not_bound() {
    let hub = Arc::new(toolkit::ClientHub::new());
    let failure = bind_over(&hub).await;
    assert_eq!(failure, BindFailure::TenantResolverUnavailable);
    assert_eq!(failure.code(), "tenant-resolver-unavailable");

    let resolver = Arc::new(MockTenantResolver::with_tenants([]));
    resolver.fail(
        Operation::GetRootTenant,
        toolkit_canonical_errors::CanonicalError::service_unavailable().create(),
    );
    hub.register::<dyn PlatformTenantResolverApi>(
        Arc::clone(&resolver) as Arc<dyn PlatformTenantResolverApi>
    );
    assert_eq!(bind_over(&hub).await, BindFailure::RootTenantUnavailable);
    assert_eq!(resolver.calls(Operation::GetRootTenant), 1);
}

/// The root is asked on the platform plane and checked: only an active, parentless, non-nil
/// tenant is the canonical root.
#[tokio::test]
async fn the_root_tenant_must_be_active_parentless_and_not_nil() {
    let resolver = MockTenantResolver::with_tenants([tenant(1_000, TenantStatus::Active)]);
    let root = root_tenant(&resolver, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(root.id(), Uuid::from_u128(1_000));

    let invalid = [
        tenant(1_000, TenantStatus::Suspended),
        tenant(1_000, TenantStatus::Deleted),
        tenant(1_000, TenantStatus::Active).with_parent_id(TenantId(Uuid::from_u128(1))),
        tenant(0, TenantStatus::Active),
    ];
    for root in invalid {
        let error = valid_root(&root).expect_err("not a valid root");
        assert_eq!(error.failure, BindFailure::RootTenantInvalid, "{root:?}");
    }
}
