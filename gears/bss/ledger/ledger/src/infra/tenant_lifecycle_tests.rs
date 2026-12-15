//! Unit tests for [`ResolverTenantLifecycleReader`] and [`plan_lifecycle`] —
//! the registry anchor that decides which ledger-derived tenants a background
//! sweep may still touch, and which may have their runs reclaimed. A wrong
//! answer here is expensive in both directions: too generous and the sweep
//! keeps writing rows for tenants that no longer exist (the 29 GB
//! `ledger_reconciliation_run` defect); too strict and a live tenant silently
//! stops being reconciled — or has its runs purged.
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test assertions unwrap"
)]

use tenant_resolver_sdk::testing::{MockTenantResolver, Operation};
use tenant_resolver_sdk::{HubTenantResolver, MAX_GET_TENANTS_IDS, TenantInfo};

use super::*;

/// The registry: the SDK's in-memory resolver, knowing `known` (flat, every
/// tenant a root of its own: `get_tenants` reads no hierarchy).
fn registry(known: Vec<(Uuid, TenantStatus)>) -> Arc<MockTenantResolver> {
    Arc::new(MockTenantResolver::with_tenants(known.into_iter().map(
        |(id, status)| TenantInfo::new(TenantId(id), format!("tenant-{id}"), status),
    )))
}

fn tenant(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

fn reader(resolver: &Arc<MockTenantResolver>) -> ResolverTenantLifecycleReader {
    ResolverTenantLifecycleReader::new(Arc::clone(resolver) as Arc<dyn TenantResolverApi>)
}

#[tokio::test]
async fn classifies_live_and_deleted_and_omits_unknown() {
    let active = tenant(1);
    let suspended = tenant(2);
    let deleted = tenant(3);
    // Never registered — the hard-deleted / never-existed case (28% of the
    // stage1 rows), which the registry answers by simply omitting the id.
    let absent = tenant(4);

    let fake = registry(vec![
        (active, TenantStatus::Active),
        (suspended, TenantStatus::Suspended),
        (deleted, TenantStatus::Deleted),
    ]);

    let known = reader(&fake)
        .lifecycles(&[active, suspended, deleted, absent])
        .await
        .expect("registry read");

    assert_eq!(
        known,
        HashMap::from([
            (active, RegistryLifecycle::Live),
            (suspended, RegistryLifecycle::Live),
            (deleted, RegistryLifecycle::Deleted),
        ]),
        "a suspended tenant still owns live money; a deleted one is reported as such; \
         an unknown one is simply absent"
    );
}

#[tokio::test]
async fn queries_every_status_so_deletion_is_positive_evidence() {
    // Filtering on Active/Suspended would make a Deleted tenant
    // indistinguishable from one the plugin just does not know — and the
    // purge must only ever act on the former. The registry applies the
    // status filter it is given, so a Deleted answer proves none was given.
    let fake = registry(vec![(tenant(1), TenantStatus::Deleted)]);

    let known = reader(&fake)
        .lifecycles(&[tenant(1)])
        .await
        .expect("registry read");

    assert_eq!(
        known,
        HashMap::from([(tenant(1), RegistryLifecycle::Deleted)]),
        "the registry is asked for every status"
    );
}

#[tokio::test]
async fn splits_large_candidate_sets_into_bounded_batches() {
    // More candidates than the registry takes in one request: it must be
    // asked in chunks, and the union of the answers returned. Unchunked, the
    // request is refused (`InvalidArgument`), and against the AM-backed plugin
    // the id list would grow one bind parameter per tenant.
    let candidates: Vec<Uuid> = (0..=MAX_GET_TENANTS_IDS)
        .map(|n| tenant(n as u128 + 1))
        .collect();
    let known = candidates
        .iter()
        .map(|id| (*id, TenantStatus::Active))
        .collect();

    let fake = registry(known);

    let live = reader(&fake)
        .lifecycles(&candidates)
        .await
        .expect("registry read");

    assert_eq!(live.len(), candidates.len());
    assert_eq!(
        fake.calls(Operation::GetTenants),
        candidates.len().div_ceil(LOOKUP_CHUNK)
    );
}

#[tokio::test]
async fn empty_candidate_set_never_touches_the_registry() {
    let fake = registry(Vec::new());

    assert!(
        reader(&fake)
            .lifecycles(&[])
            .await
            .expect("no-op")
            .is_empty()
    );
    fake.assert_not_called(Operation::GetTenants);
}

#[tokio::test]
async fn registry_failure_surfaces_as_an_error_not_an_empty_set() {
    // Critical: an empty `Ok` map means "the registry knows none of them". A
    // transient registry fault must NOT be able to mint that answer.
    let fake = registry(Vec::new());
    fake.fail(
        Operation::GetTenants,
        toolkit_canonical_errors::CanonicalError::service_unavailable().create(),
    );

    assert!(reader(&fake).lifecycles(&[tenant(1)]).await.is_err());
}

#[tokio::test]
async fn no_registry_in_the_hub_is_not_registered_and_a_later_one_is_found() {
    // The gear looks the resolver up in its hub on each read. None registered
    // is its own answer — not a failed read, which the tick would cover by
    // reconciling everything.
    let hub = Arc::new(toolkit::ClientHub::new());
    let reader = ResolverTenantLifecycleReader::over_hub(HubTenantResolver::new(&hub));

    let answer = reader.lifecycles(&[tenant(1)]).await;

    assert!(
        answer.as_ref().is_err_and(anyhow::Error::is::<NoRegistry>),
        "{answer:?}"
    );
    assert!(matches!(
        plan_lifecycle(&[tenant(1)], answer, UnregisteredTenants::Skip),
        Err(LifecycleUnavailable::NotRegistered)
    ));

    hub.register::<dyn TenantResolverApi>(
        registry(vec![(tenant(1), TenantStatus::Active)]) as Arc<dyn TenantResolverApi>
    );
    assert_eq!(
        reader
            .lifecycles(&[tenant(1)])
            .await
            .expect("registry read"),
        HashMap::from([(tenant(1), RegistryLifecycle::Live)])
    );
}

fn unavailable() -> toolkit_canonical_errors::CanonicalError {
    toolkit_canonical_errors::CanonicalError::service_unavailable().create()
}

fn planned(
    candidates: &[Uuid],
    answer: anyhow::Result<HashMap<Uuid, RegistryLifecycle>>,
) -> Result<LifecyclePlan, LifecycleUnavailable> {
    plan_lifecycle(candidates, answer, UnregisteredTenants::Skip)
}

/// A registry that has never answered and cannot (what a consumer's directory
/// client returns while no resolver is reachable) is skipped, like a missing one.
#[tokio::test]
async fn a_registry_that_never_answered_is_unreachable() {
    let hub = Arc::new(toolkit::ClientHub::new());
    let fake = registry(Vec::new());
    fake.fail(Operation::GetTenants, unavailable());
    hub.register::<dyn TenantResolverApi>(fake as Arc<dyn TenantResolverApi>);
    let reader = ResolverTenantLifecycleReader::over_hub(HubTenantResolver::new(&hub));

    for _ in 0..2 {
        let answer = reader.lifecycles(&[tenant(1)]).await;
        assert!(matches!(
            planned(&[tenant(1)], answer),
            Err(LifecycleUnavailable::Unreachable)
        ));
    }
}

/// Once the registry has answered, its unavailability is a transient failed
/// read: the fail-safe (reconcile all, purge nothing), not a skipped tick.
#[tokio::test]
async fn an_answering_registry_that_becomes_unavailable_is_a_failed_read() {
    let fake = registry(vec![(tenant(1), TenantStatus::Active)]);
    fake.fail_call(Operation::GetTenants, 2, unavailable());
    let reader = reader(&fake);

    reader.lifecycles(&[tenant(1)]).await.expect("first read");
    let answer = reader.lifecycles(&[tenant(1)]).await;

    assert!(matches!(
        planned(&[tenant(1)], answer),
        Err(LifecycleUnavailable::ReadFailed(_))
    ));
}

/// A later chunk failing after an earlier one answered in the same read is a
/// failed read too: the registry is there.
#[tokio::test]
async fn a_later_chunk_unavailable_is_a_failed_read() {
    let fake = registry(Vec::new());
    fake.fail_call(Operation::GetTenants, 2, unavailable());
    let candidates: Vec<Uuid> = (1..=(LOOKUP_CHUNK as u128 + 1))
        .map(Uuid::from_u128)
        .collect();

    let answer = reader(&fake).lifecycles(&candidates).await;

    assert!(matches!(
        planned(&candidates, answer),
        Err(LifecycleUnavailable::ReadFailed(_))
    ));
}

#[tokio::test]
async fn a_registered_registry_that_fails_is_a_failed_read() {
    let hub = Arc::new(toolkit::ClientHub::new());
    let fake = registry(Vec::new());
    fake.fail(
        Operation::GetTenants,
        toolkit_canonical_errors::CanonicalError::internal("boom").create(),
    );
    hub.register::<dyn TenantResolverApi>(fake as Arc<dyn TenantResolverApi>);
    let reader = ResolverTenantLifecycleReader::over_hub(HubTenantResolver::new(&hub));

    let answer = reader.lifecycles(&[tenant(1)]).await;

    assert!(matches!(
        plan_lifecycle(&[tenant(1)], answer, UnregisteredTenants::Skip),
        Err(LifecycleUnavailable::ReadFailed(_))
    ));
}

#[test]
fn suspended_is_live_deleted_is_deleted() {
    assert_eq!(
        RegistryLifecycle::from(TenantStatus::Active),
        RegistryLifecycle::Live
    );
    assert_eq!(
        RegistryLifecycle::from(TenantStatus::Suspended),
        RegistryLifecycle::Live
    );
    assert_eq!(
        RegistryLifecycle::from(TenantStatus::Deleted),
        RegistryLifecycle::Deleted
    );
}

// --- plan_lifecycle -------------------------------------------------------

#[test]
fn plan_reconciles_live_and_separates_deleted_from_unregistered() {
    let (live, deleted, absent) = (tenant(1), tenant(2), tenant(3));
    let answer = Ok(HashMap::from([
        (live, RegistryLifecycle::Live),
        (deleted, RegistryLifecycle::Deleted),
    ]));

    let plan = plan_lifecycle(&[live, deleted, absent], answer, UnregisteredTenants::Skip)
        .expect("trusted answer");

    assert_eq!(
        plan,
        LifecyclePlan {
            reconcile: vec![live],
            deleted: vec![deleted],
            unregistered: vec![absent],
        }
    );
}

#[test]
fn plan_reconciles_unregistered_when_skipping_is_off() {
    // A non-authoritative plugin (static-tr-plugin) omits every runtime-created
    // tenant; with the knob off those keep being reconciled. Deleted ones are
    // still skipped — that answer is positive.
    let (live, deleted, absent) = (tenant(1), tenant(2), tenant(3));
    let answer = Ok(HashMap::from([
        (live, RegistryLifecycle::Live),
        (deleted, RegistryLifecycle::Deleted),
    ]));

    let plan = plan_lifecycle(
        &[live, deleted, absent],
        answer,
        UnregisteredTenants::Reconcile,
    )
    .expect("trusted answer");

    assert_eq!(plan.reconcile, vec![live, absent]);
    assert_eq!(plan.deleted, vec![deleted]);
    assert!(plan.unregistered.is_empty());
}

#[test]
fn plan_treats_a_read_failure_as_unavailable() {
    let err = plan_lifecycle(
        &[tenant(1)],
        Err::<HashMap<Uuid, RegistryLifecycle>, _>(anyhow::anyhow!("no plugin")),
        UnregisteredTenants::Skip,
    )
    .expect_err("a failed read is never a plan");

    assert_eq!(err.reason(), "read_failed");
    assert!(err.to_string().contains("no plugin"));
}

#[test]
fn plan_treats_recognising_nobody_as_unavailable() {
    // What single-tenant-tr-plugin answers for an anonymous context, and what
    // a misbound plugin answers generally. Read literally it would skip the
    // whole fleet.
    let err = plan_lifecycle(
        &[tenant(1), tenant(2)],
        Ok(HashMap::<Uuid, RegistryLifecycle>::new()),
        UnregisteredTenants::Skip,
    )
    .expect_err("recognising nobody is not a plausible fleet");

    assert_eq!(err.reason(), "none_recognised");
    assert!(err.to_string().contains("none of 2 candidates"));
}

#[test]
fn plan_over_no_candidates_is_empty_not_unavailable() {
    let plan = plan_lifecycle(
        &[],
        Ok(HashMap::<Uuid, RegistryLifecycle>::new()),
        UnregisteredTenants::Skip,
    )
    .expect("nothing to classify");

    assert_eq!(plan, LifecyclePlan::default());
}

#[test]
fn reconcile_all_is_the_fail_safe_plan() {
    let candidates = [tenant(1), tenant(2)];

    let plan = LifecyclePlan::reconcile_all(&candidates);

    assert_eq!(plan.reconcile, candidates.to_vec());
    assert!(plan.deleted.is_empty(), "the fail-safe plan purges nothing");
    assert!(plan.unregistered.is_empty());
}

/// A registry that answers every `get_tenants` with one tenant nobody asked about.
struct AnswersForeign(Uuid);

#[async_trait]
impl TenantResolverApi for AnswersForeign {
    async fn get_tenant(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        _: tenant_resolver_sdk::GetTenantOptions,
    ) -> Result<tenant_resolver_sdk::GetTenantResponse, toolkit_canonical_errors::CanonicalError>
    {
        unreachable!("the reader asks get_tenants only")
    }
    async fn get_root_tenant(
        &self,
        _: PlatformSecurityContext,
        _: tenant_resolver_sdk::GetRootTenantOptions,
    ) -> Result<tenant_resolver_sdk::GetRootTenantResponse, toolkit_canonical_errors::CanonicalError>
    {
        unreachable!("the reader asks get_tenants only")
    }
    async fn get_tenants(
        &self,
        _: PlatformSecurityContext,
        _: GetTenantsRequest,
    ) -> Result<tenant_resolver_sdk::GetTenantsResponse, toolkit_canonical_errors::CanonicalError>
    {
        Ok(tenant_resolver_sdk::GetTenantsResponse::new(vec![
            TenantInfo::new(TenantId(self.0), "foreign", TenantStatus::Active),
        ]))
    }
    async fn get_ancestors(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        _: tenant_resolver_sdk::GetAncestorsOptions,
    ) -> Result<tenant_resolver_sdk::GetAncestorsResponse, toolkit_canonical_errors::CanonicalError>
    {
        unreachable!("the reader asks get_tenants only")
    }
    async fn get_descendants(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        _: tenant_resolver_sdk::GetDescendantsOptions,
    ) -> Result<tenant_resolver_sdk::GetDescendantsPage, toolkit_canonical_errors::CanonicalError>
    {
        unreachable!("the reader asks get_tenants only")
    }
    async fn is_ancestor(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        _: TenantId,
        _: tenant_resolver_sdk::IsAncestorOptions,
    ) -> Result<tenant_resolver_sdk::IsAncestorResponse, toolkit_canonical_errors::CanonicalError>
    {
        unreachable!("the reader asks get_tenants only")
    }
}

/// An answer about a tenant not asked for fails the read, directly and
/// through the hub: it never makes `known` non-empty.
#[tokio::test]
async fn an_answer_about_a_tenant_not_asked_for_is_a_failed_read() {
    let foreign = tenant(99);
    let direct = ResolverTenantLifecycleReader::new(Arc::new(AnswersForeign(foreign)));
    assert!(direct.lifecycles(&[tenant(1)]).await.is_err());

    let hub = Arc::new(toolkit::client_hub::ClientHub::new());
    hub.register::<dyn TenantResolverApi>(Arc::new(AnswersForeign(foreign)));
    let over_hub = ResolverTenantLifecycleReader::over_hub(HubTenantResolver::new(&hub));
    assert!(over_hub.lifecycles(&[tenant(1)]).await.is_err());
}
