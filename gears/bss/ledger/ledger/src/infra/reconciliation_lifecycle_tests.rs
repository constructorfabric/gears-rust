//! The reconciliation tick's plan when the platform tenant registry is not
//! registered at all, versus one that is registered (and answers or fails).
#![allow(clippy::expect_used, clippy::unwrap_used)]

use tenant_resolver_sdk::testing::{MockTenantResolver, Operation};
use tenant_resolver_sdk::{
    HubTenantResolver, TenantId, TenantInfo, TenantResolverApi, TenantStatus,
};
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
        Arc::new(ResolverTenantLifecycleReader::over_hub(
            HubTenantResolver::new(hub),
        )),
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

/// No registry registered: every tick reconciles and purges nothing (not the
/// whole candidate history) and says so once; a registry registered later is
/// used by the next tick.
#[tokio::test]
async fn without_a_registry_the_tick_reconciles_nothing_until_one_is_registered() {
    let hub = Arc::new(toolkit::ClientHub::new());
    let fw = framework(&hub).await;
    let candidates = candidates();

    for _ in 0..3 {
        let (plan, trusted) = fw.plan_tick(&candidates).await;
        assert_eq!(plan, LifecyclePlan::default(), "no reconcile_all");
        assert!(!trusted, "and no purge");
    }
    assert!(
        fw.registry_missing_said.load(Ordering::Relaxed),
        "said once"
    );

    let registry = live(&candidates);
    hub.register::<dyn TenantResolverApi>(Arc::clone(&registry) as Arc<dyn TenantResolverApi>);
    let (plan, trusted) = fw.plan_tick(&candidates).await;
    assert_eq!(plan.reconcile, candidates);
    assert!(trusted);
    assert_eq!(registry.calls(Operation::GetTenants), 1);
    assert!(
        !fw.registry_missing_said.load(Ordering::Relaxed),
        "a later absence is said again"
    );
}

/// A registry that has never answered and cannot (what a directory client
/// returns while no resolver is reachable) is skipped like a missing one: no
/// reconcile_all.
#[tokio::test]
async fn a_registry_that_never_answered_reconciles_nothing() {
    let hub = Arc::new(toolkit::ClientHub::new());
    let registry = live(&[]);
    registry.fail(
        Operation::GetTenants,
        toolkit_canonical_errors::CanonicalError::service_unavailable().create(),
    );
    hub.register::<dyn TenantResolverApi>(registry as Arc<dyn TenantResolverApi>);
    let fw = framework(&hub).await;
    let candidates = candidates();

    for _ in 0..3 {
        let (plan, trusted) = fw.plan_tick(&candidates).await;
        assert_eq!(plan, LifecyclePlan::default(), "no reconcile_all");
        assert!(!trusted, "and no purge");
    }
}

/// A registered registry whose read fails otherwise keeps the fail-safe:
/// reconcile every candidate, purge nothing.
#[tokio::test]
async fn a_registered_registry_that_fails_reconciles_every_candidate() {
    let hub = Arc::new(toolkit::ClientHub::new());
    let registry = live(&[]);
    registry.fail(
        Operation::GetTenants,
        toolkit_canonical_errors::CanonicalError::internal("boom").create(),
    );
    hub.register::<dyn TenantResolverApi>(registry as Arc<dyn TenantResolverApi>);
    let fw = framework(&hub).await;
    let candidates = candidates();

    let (plan, trusted) = fw.plan_tick(&candidates).await;

    assert_eq!(plan, LifecyclePlan::reconcile_all(&candidates));
    assert!(!trusted);
}

/// A registry that answered and then becomes unavailable is a transient
/// failure: the fail-safe reconciles every candidate and purges nothing.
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
    hub.register::<dyn TenantResolverApi>(registry as Arc<dyn TenantResolverApi>);
    let fw = framework(&hub).await;

    let (_, trusted) = fw.plan_tick(&candidates).await;
    assert!(trusted, "the first tick is answered");
    let (plan, trusted) = fw.plan_tick(&candidates).await;

    assert_eq!(plan, LifecyclePlan::reconcile_all(&candidates));
    assert!(!trusted, "and no purge");
}
