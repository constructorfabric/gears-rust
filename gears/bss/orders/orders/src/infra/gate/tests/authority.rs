//! The D-194 commercial authority over the `AuthN` client-credentials exchange.
//! In-crate: runs in the `orders-pg` CI lane with `gate-dev-stubs`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code: a failed setup or fixture must stop the test at once"
)]
use super::doubles::{StalledAuthority, fake_resolver, fake_resolver_typed, resolver_answering};
use crate::config::{CommercialIdentityConfig, GateConfig};
use crate::infra::gate::CatalogBinding;
use crate::infra::gate::authority::{
    AUTHORITY_EXCHANGE_DEADLINE, AuthnAuthority, AuthorityError, CommercialAuthority,
    DeadlineAuthority, NotProvisioned, commercial_authority,
};
use crate::infra::gate::budget::Budget;
use crate::infra::gate::readiness::AuthorityState;
use crate::infra::gate::signals::NoGateSignals;
use authn_resolver_sdk::RejectionReason;
use authn_resolver_sdk::testing::MockAuthNResolver;
use std::sync::Arc;
use toolkit_canonical_errors::CanonicalError;
use uuid::Uuid;

const SELLER: Uuid = Uuid::from_u128(0x5e11);
const SERVICE: Uuid = Uuid::from_u128(0x0bd5);

fn identity(seller: Uuid) -> CommercialIdentityConfig {
    CommercialIdentityConfig {
        seller_tenant_id: seller,
        client_id: "orders-gate".to_owned(),
        client_secret: secrecy::SecretString::from("x"),
        scopes: vec!["pricing.read".to_owned()],
    }
}

#[tokio::test]
async fn service_context_is_the_exchanged_principal_of_the_configured_seller() {
    let resolver = fake_resolver(SERVICE, SELLER);
    let authority = AuthnAuthority::new(resolver.clone(), &[identity(SELLER)]);
    let ctx = authority.service_context(SELLER).await.unwrap();
    assert_eq!(ctx.subject_id(), SERVICE);
    assert_eq!(ctx.subject_tenant_id(), SELLER);
    assert_eq!(
        ctx.subject_type(),
        Some(crate::infra::gate::authority::SERVICE_SUBJECT_TYPE)
    );
    let calls = resolver.exchange_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].client_id, "orders-gate");
    assert_eq!(
        calls[0].scopes.as_ref().map(|s| s.as_slice().to_vec()),
        Some(vec!["pricing.read".to_owned()])
    );
    assert!(
        ctx.bearer_token().map(secrecy::ExposeSecret::expose_secret) == Some("service-token"),
        "the issued token is the context's bearer"
    );
}

#[tokio::test]
async fn an_unconfigured_seller_is_not_provisioned_and_never_exchanges() {
    let resolver = fake_resolver(SERVICE, SELLER);
    let authority = AuthnAuthority::new(resolver.clone(), &[identity(SELLER)]);
    let other = Uuid::from_u128(0x0e);
    assert!(matches!(
        authority.service_context(other).await,
        Err(AuthorityError::NotProvisioned)
    ));
    assert_eq!(resolver.exchange_call_count(), 0);
    assert!(matches!(
        NotProvisioned.service_context(SELLER).await,
        Err(AuthorityError::NotProvisioned)
    ));
}

#[tokio::test]
async fn empty_identities_bind_the_not_provisioned_adapter() {
    let resolver = fake_resolver(SERVICE, SELLER);
    let authority = commercial_authority(Some(resolver.clone()), &[]).unwrap();
    assert!(matches!(
        authority.service_context(SELLER).await,
        Err(AuthorityError::NotProvisioned)
    ));
    assert_eq!(resolver.exchange_call_count(), 0);
}

#[test]
fn configured_identities_without_a_resolver_refuse_startup() {
    let error = commercial_authority(None, &[identity(SELLER)])
        .err()
        .expect("a configured seller without a resolver refuses startup")
        .to_string();
    assert!(error.contains("gate.commercial_identities"), "{error}");
    assert!(error.contains("AuthNResolverApi"), "{error}");
    assert!(commercial_authority(None, &[]).is_ok());
}

/// The `AuthN` resolver as a resource, so its builder yields the platform's errors.
#[toolkit_canonical_errors::resource_error(toolkit_gts::gts_id!("cf.test.orders.authn_resolver.v1~"))]
struct ResolverResource;

#[tokio::test]
async fn exchange_failures_are_typed() {
    let rejected = resolver_answering(Ok(MockAuthNResolver::credentials_rejected(
        RejectionReason::InvalidClient,
    )));
    let authority = AuthnAuthority::new(rejected, &[identity(SELLER)]);
    assert!(matches!(
        authority.service_context(SELLER).await,
        Err(AuthorityError::Rejected(RejectionReason::InvalidClient))
    ));
    let internal = resolver_answering(Err(CanonicalError::internal("bad").create()));
    let authority = AuthnAuthority::new(internal, &[identity(SELLER)]);
    assert!(matches!(
        authority.service_context(SELLER).await,
        Err(AuthorityError::Exchange(CanonicalError::Internal { .. }))
    ));
    let down = resolver_answering(Err(CanonicalError::service_unavailable().create()));
    let authority = AuthnAuthority::new(down, &[identity(SELLER)]);
    assert!(matches!(
        authority.service_context(SELLER).await,
        Err(AuthorityError::Unavailable)
    ));
    // The resolver's own deadline (not the gate's) is an outage too.
    let late = resolver_answering(Err(ResolverResource::deadline_exceeded(
        "the resolver gave up",
    )
    .create()));
    let authority = AuthnAuthority::new(late, &[identity(SELLER)]);
    assert!(matches!(
        authority.service_context(SELLER).await,
        Err(AuthorityError::Unavailable)
    ));
}

#[tokio::test(start_paused = true)]
async fn a_hung_exchange_times_out_at_the_configured_deadline() {
    let authority = DeadlineAuthority::new(Arc::new(StalledAuthority), AUTHORITY_EXCHANGE_DEADLINE);
    let started = tokio::time::Instant::now();
    assert!(matches!(
        authority.service_context(SELLER).await,
        Err(AuthorityError::Deadline)
    ));
    assert_eq!(started.elapsed(), AUTHORITY_EXCHANGE_DEADLINE);
}

/// The wiring: the binding the gear hands to `SubmitService` and the catalog reads is bounded by
/// the budget's deadline (`gate.authority_exchange_deadline_ms`), whatever authority it wraps.
#[tokio::test(start_paused = true)]
async fn the_catalog_binding_bounds_its_authority_at_the_budget_deadline() {
    let config = GateConfig {
        authority_exchange_deadline_ms: Some(75),
        ..GateConfig::default()
    };
    let budget = Arc::new(Budget::from_config(&config, Arc::new(NoGateSignals)));
    let binding = CatalogBinding::new(Arc::new(StalledAuthority), AuthorityState::Bound, budget);
    let started = tokio::time::Instant::now();
    assert!(matches!(
        binding.authority().service_context(SELLER).await,
        Err(AuthorityError::Deadline)
    ));
    assert_eq!(started.elapsed(), std::time::Duration::from_millis(75));
}

#[tokio::test]
async fn every_call_exchanges_and_no_context_is_cached() {
    let resolver = fake_resolver(SERVICE, SELLER);
    let authority = AuthnAuthority::new(resolver.clone(), &[identity(SELLER)]);
    authority.service_context(SELLER).await.unwrap();
    authority.service_context(SELLER).await.unwrap();
    assert_eq!(resolver.exchange_call_count(), 2);
}

#[test]
fn debug_never_prints_the_secret() {
    let resolver = fake_resolver(SERVICE, SELLER);
    let mut id = identity(SELLER);
    id.client_secret = secrecy::SecretString::from("hunter2");
    let text = format!("{:?}", AuthnAuthority::new(resolver, &[id]));
    assert!(!text.contains("hunter2"), "{text}");
}

/// Q-D1 (D-194 R08): the exchanged principal must be a service subject homed in the seller
/// tenant. A misprovisioned identity (another tenant, or no service type) is refused before
/// any read or attempt, never presented to a provider.
#[tokio::test]
async fn an_exchanged_principal_outside_the_seller_or_not_a_service_is_misprovisioned() {
    let elsewhere = fake_resolver(SERVICE, Uuid::from_u128(0x40e));
    let authority = AuthnAuthority::new(elsewhere, &[identity(SELLER)]);
    assert!(matches!(
        authority.service_context(SELLER).await,
        Err(AuthorityError::Misprovisioned)
    ));
    let untyped = fake_resolver_typed(SERVICE, SELLER, None);
    let authority = AuthnAuthority::new(untyped, &[identity(SELLER)]);
    assert!(matches!(
        authority.service_context(SELLER).await,
        Err(AuthorityError::Misprovisioned)
    ));
}

/// A configured scope list goes to the contract as one validated `ScopeSet`; an invalid one is
/// refused by `GateConfig::validate` before the gear starts.
#[test]
fn scopes_validate_through_the_scope_set() {
    let mut config = GateConfig::default();
    let mut bad = identity(SELLER);
    bad.scopes = vec!["has space".to_owned()];
    config.commercial_identities = vec![bad];
    let error = config.validate().unwrap_err().to_string();
    assert!(error.contains("scope"), "{error}");
    assert!(identity(SELLER).scope_set().unwrap().is_some());
}
