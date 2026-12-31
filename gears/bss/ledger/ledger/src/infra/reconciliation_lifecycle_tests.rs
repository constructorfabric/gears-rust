//! Reconciliation plans for missing, unreachable and responding registries.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use tenant_resolver_sdk::testing::{MockTenantResolver, Operation};
use tenant_resolver_sdk::{PlatformTenantResolverApi, TenantId, TenantInfo, TenantStatus};
use toolkit_db::{ConnectOpts, connect_db};

use super::*;
use crate::domain::ports::metrics::NoopLedgerMetrics;
use crate::infra::control_feed::InProcessControlFeeds;
use crate::infra::tenant_lifecycle::ResolverTenantLifecycleReader;

/// A framework whose registry is whatever `hub` holds at each tick. The
/// planning step reads no table, so the database is left empty.
async fn framework(hub: &Arc<toolkit::ClientHub>) -> ReconciliationFramework {
    let db = connect_db("sqlite::memory:", ConnectOpts::default())
        .await
        .unwrap();
    let provider = DBProvider::<DbError>::new(db);
    let feeds = Arc::new(InProcessControlFeeds::new());
    ReconciliationFramework::new(
        provider.clone(),
        Arc::new(LedgerEventPublisher::noop()),
        Arc::new(NoopLedgerMetrics),
        ExceptionRouter::shared(provider),
        Arc::clone(&feeds) as Arc<dyn bss_ledger_sdk::IssuedInvoiceManifestV1>,
        feeds as Arc<dyn bss_ledger_sdk::PspSettlementFeedV1>,
        Arc::new(ResolverTenantLifecycleReader::new(hub)),
        ReconConfig::default(),
    )
}

fn candidates() -> Vec<Uuid> {
    (1..=3).map(Uuid::from_u128).collect()
}

fn live(ids: &[Uuid]) -> Arc<MockTenantResolver> {
    Arc::new(MockTenantResolver::with_tenants(ids.iter().map(|id| {
        TenantInfo::new(TenantId(*id), id.to_string(), TenantStatus::Active)
    })))
}

/// The close gate counts on every tick, so one without a registry reconciles
/// every candidate. A registry that appears later is used at once.
#[tokio::test]
async fn without_a_registry_every_candidate_is_reconciled_until_one_is_registered() {
    let hub = Arc::new(toolkit::ClientHub::new());
    let fw = framework(&hub).await;
    let candidates = candidates();

    for _ in 0..3 {
        let (plan, trusted) = fw.plan_tick(&candidates).await;
        assert_eq!(plan, LifecyclePlan::reconcile_all(&candidates));
        assert!(!trusted, "and no purge");
    }

    let registry = live(&candidates[..1]);
    hub.register::<dyn PlatformTenantResolverApi>(
        Arc::clone(&registry) as Arc<dyn PlatformTenantResolverApi>
    );
    let (plan, trusted) = fw.plan_tick(&candidates).await;
    assert_eq!(plan.reconcile, candidates[..1]);
    assert!(trusted);
    assert_eq!(registry.calls(Operation::GetTenants), 1);
}

/// A remote resolver's client is there before the resolver answers. An outage
/// from the first tick on is an outage like a later one: every candidate is
/// reconciled, nothing is purged, and the first answer ends it.
#[tokio::test]
async fn a_registry_that_has_not_answered_yet_reconciles_every_candidate() {
    for outage in [
        toolkit_canonical_errors::CanonicalError::service_unavailable().create(),
        tenant_resolver_sdk::error::deadline_exceeded("slow"),
    ] {
        let hub = Arc::new(toolkit::ClientHub::new());
        let candidates = candidates();
        let registry = live(&candidates[..1]);
        for call in 1..=2 {
            registry.fail_call(Operation::GetTenants, call, outage.clone());
        }
        hub.register::<dyn PlatformTenantResolverApi>(
            registry as Arc<dyn PlatformTenantResolverApi>,
        );
        let fw = framework(&hub).await;

        for _ in 0..2 {
            let (plan, trusted) = fw.plan_tick(&candidates).await;
            assert_eq!(plan, LifecyclePlan::reconcile_all(&candidates));
            assert!(!trusted, "and no purge");
        }
        let (plan, trusted) = fw.plan_tick(&candidates).await;
        assert_eq!(plan.reconcile, candidates[..1]);
        assert!(trusted);
    }
}

/// Other read failures trigger reconciliation of every candidate without purging.
#[tokio::test]
async fn a_registered_registry_that_fails_reconciles_every_candidate() {
    let hub = Arc::new(toolkit::ClientHub::new());
    let registry = live(&[]);
    registry.fail(
        Operation::GetTenants,
        toolkit_canonical_errors::CanonicalError::internal("boom").create(),
    );
    hub.register::<dyn PlatformTenantResolverApi>(registry as Arc<dyn PlatformTenantResolverApi>);
    let fw = framework(&hub).await;
    let candidates = candidates();

    let (plan, trusted) = fw.plan_tick(&candidates).await;

    assert_eq!(plan, LifecyclePlan::reconcile_all(&candidates));
    assert!(!trusted);
}

/// After the first success, reconcile all candidates during outages and purge nothing.
#[tokio::test]
async fn a_registry_unavailable_after_answering_reconciles_every_candidate() {
    let hub = Arc::new(toolkit::ClientHub::new());
    let candidates = candidates();
    let registry = live(&candidates);
    registry.fail_call(
        Operation::GetTenants,
        2,
        toolkit_canonical_errors::CanonicalError::service_unavailable().create(),
    );
    hub.register::<dyn PlatformTenantResolverApi>(registry as Arc<dyn PlatformTenantResolverApi>);
    let fw = framework(&hub).await;

    let (_, trusted) = fw.plan_tick(&candidates).await;
    assert!(trusted, "the first tick is answered");
    let (plan, trusted) = fw.plan_tick(&candidates).await;

    assert_eq!(plan, LifecyclePlan::reconcile_all(&candidates));
    assert!(!trusted, "and no purge");
}
