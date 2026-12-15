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

/// Replay the registration emitted by the Orders gear over its own hub view.
#[tokio::test]
async fn commercial_authority_binds_both_authn_clients_after_wiring() {
    use crate::infra::gate::GatePorts;
    use authn_resolver_sdk::AuthNResolverApi;
    use toolkit::contract_support::wiring::ClientTuning;
    use toolkit::discovery::{ConsumerRegistration, NullEndpointResolver, WireOutcome};

    let registration = toolkit::inventory::iter::<ConsumerRegistration>
        .into_iter()
        .find(|r| r.owner_gear == "bss-orders" && r.dep_gear == "authn-resolver")
        .expect("Orders consumes AuthN");
    let config = GateConfig {
        commercial_identities: vec![identity(SELLER)],
        ..GateConfig::default()
    };
    let bind = |hub: &toolkit::ClientHub| {
        let budget = Arc::new(Budget::from_config(&config, Arc::new(NoGateSignals)));
        GatePorts::from_hub(hub, &config, budget)
            .unwrap()
            .catalog
            .authority()
    };
    let wire = |hub: &toolkit::ClientHub| {
        (registration.wire)(hub, Arc::new(NullEndpointResolver), ClientTuning::default()).unwrap()
    };

    let hub = toolkit::ClientHub::new().for_gear("bss-orders");
    assert!(matches!(wire(&hub), WireOutcome::Remote));
    let remote = bind(&hub);
    assert!(matches!(
        remote.service_context(SELLER).await,
        Err(AuthorityError::Unavailable)
    ));

    let hub = toolkit::ClientHub::new().for_gear("bss-orders");
    let local = fake_resolver(SERVICE, SELLER);
    hub.register::<dyn AuthNResolverApi>(local.clone());
    assert!(matches!(wire(&hub), WireOutcome::Local));
    let authority = bind(&hub);
    assert_eq!(local.exchange_call_count(), 0);
    assert_eq!(
        authority
            .service_context(SELLER)
            .await
            .unwrap()
            .subject_id(),
        SERVICE
    );
}

#[tokio::test]
async fn service_context_is_the_exchanged_principal_of_the_configured_seller() {
    let resolver = fake_resolver(SERVICE, SELLER);
    let authority = commercial_authority(Some(resolver.clone()), &[identity(SELLER)]).unwrap();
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
    let authority = commercial_authority(Some(resolver.clone()), &[identity(SELLER)]).unwrap();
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
    let authority = commercial_authority(Some(rejected), &[identity(SELLER)]).unwrap();
    assert!(matches!(
        authority.service_context(SELLER).await,
        Err(AuthorityError::Rejected(RejectionReason::InvalidClient))
    ));
    let internal = resolver_answering(Err(CanonicalError::internal("bad").create()));
    let authority = commercial_authority(Some(internal), &[identity(SELLER)]).unwrap();
    assert!(matches!(
        authority.service_context(SELLER).await,
        Err(AuthorityError::Exchange(CanonicalError::Internal { .. }))
    ));
    let down = resolver_answering(Err(CanonicalError::service_unavailable().create()));
    let authority = commercial_authority(Some(down), &[identity(SELLER)]).unwrap();
    assert!(matches!(
        authority.service_context(SELLER).await,
        Err(AuthorityError::Unavailable)
    ));
    // The resolver's own deadline (not the gate's) is an outage too.
    let late = resolver_answering(Err(ResolverResource::deadline_exceeded(
        "the resolver gave up",
    )
    .create()));
    let authority = commercial_authority(Some(late), &[identity(SELLER)]).unwrap();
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
    let mut id = identity(SELLER);
    id.scopes = vec![
        "products.read".into(),
        "pricing.read".into(),
        "products.read".into(),
    ];
    let authority = commercial_authority(Some(resolver.clone()), &[id]).unwrap();
    authority.service_context(SELLER).await.unwrap();
    authority.service_context(SELLER).await.unwrap();
    let calls = resolver.exchange_calls();
    assert_eq!(calls.len(), 2);
    let first = calls[0].scopes.as_ref().unwrap().as_slice();
    let second = calls[1].scopes.as_ref().unwrap().as_slice();
    assert_eq!(first, ["pricing.read", "products.read"]);
    assert!(
        std::ptr::eq(first, second),
        "exchanges share the parsed scopes"
    );
}

#[test]
fn debug_never_prints_the_secret() {
    let resolver: Arc<dyn authn_resolver_sdk::AuthNResolverApi> = fake_resolver(SERVICE, SELLER);
    let mut id = identity(SELLER);
    id.client_secret = secrecy::SecretString::from("hunter2");
    let text = format!("{:?}", AuthnAuthority::new(&resolver, &[id]).unwrap());
    assert!(!text.contains("hunter2"), "{text}");
}

/// Q-D1 (D-194 R08): the exchanged principal must be a service subject homed in the seller
/// tenant. A misprovisioned identity (another tenant, or no service type) is refused before
/// any read or attempt, never presented to a provider.
#[tokio::test]
async fn an_exchanged_principal_outside_the_seller_or_not_a_service_is_misprovisioned() {
    let elsewhere = fake_resolver(SERVICE, Uuid::from_u128(0x40e));
    let authority = commercial_authority(Some(elsewhere), &[identity(SELLER)]).unwrap();
    assert!(matches!(
        authority.service_context(SELLER).await,
        Err(AuthorityError::Misprovisioned)
    ));
    let untyped = fake_resolver_typed(SERVICE, SELLER, None);
    let authority = commercial_authority(Some(untyped), &[identity(SELLER)]).unwrap();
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
    let resolver = fake_resolver(SERVICE, SELLER);
    let error = commercial_authority(Some(resolver.clone()), &config.commercial_identities)
        .err()
        .expect("bad scope must fail startup")
        .to_string();
    assert!(error.contains("index 0"), "{error}");
    assert!(!error.contains("has space"));
    assert_eq!(resolver.exchange_call_count(), 0);
}

#[test]
fn invalid_sdk_credentials_name_only_the_seller_and_rule_at_startup() {
    let resolver = fake_resolver(SERVICE, SELLER);
    let mut bad = identity(SELLER);
    bad.client_id = "bad\nclient".into();
    bad.client_secret = secrecy::SecretString::from("secret-sentinel");
    let error = commercial_authority(Some(resolver.clone()), &[bad])
        .err()
        .expect("invalid client id must fail startup")
        .to_string();
    assert!(error.contains(&format!("gate.commercial_identities[{SELLER}]")));
    assert!(error.contains("client_id"));
    assert!(!error.contains("bad") && !error.contains("secret-sentinel"));
    assert_eq!(resolver.exchange_call_count(), 0);
}

#[tokio::test]
async fn each_seller_uses_its_own_service_credentials() {
    let other = Uuid::from_u128(0x0e);
    let mut second = identity(other);
    second.client_id = "another-client".into();
    second.scopes.clear();
    let resolver = Arc::new(MockAuthNResolver::new());
    resolver.on_exchange(move |req| {
        let seller = match req.client_id.as_str() {
            "orders-gate" => SELLER,
            "another-client" => other,
            _ => panic!("unexpected seller credentials"),
        };
        let principal = authn_resolver_sdk::WireSecurityContext::new(SERVICE, seller, Vec::new())
            .with_subject_type(crate::infra::gate::authority::SERVICE_SUBJECT_TYPE);
        Ok(MockAuthNResolver::issued(principal, "service-token"))
    });
    let authority =
        commercial_authority(Some(resolver.clone()), &[identity(SELLER), second]).unwrap();
    for seller in [other, SELLER] {
        let ctx = authority.service_context(seller).await.unwrap();
        assert_eq!(ctx.subject_tenant_id(), seller);
    }
    let calls = resolver.exchange_calls();
    assert!(calls[0].scopes.is_none());
    assert_eq!(
        calls[1].scopes.as_ref().unwrap().as_slice(),
        ["pricing.read"]
    );
}
