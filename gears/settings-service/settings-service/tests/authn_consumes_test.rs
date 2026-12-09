#![allow(
    clippy::expect_used,
    reason = "a failed expectation in the helpers is the test failing"
)]
//! The settings-service `#[toolkit::consumes]` declaration for the `AuthN`
//! resolver (SPEC §6.2, todo Task 3 step 8).
//!
//! The runtime replays each linked `ConsumerRegistration` after `init`: a
//! `Local` outcome is marked readiness-resolved, a `Remote` one gates
//! `/readyz` until the directory resolves an `authn-resolver` endpoint. This
//! test replays the gear's own registration the same way, against a hub with
//! and without a co-located resolver.

use std::sync::Arc;

use authn_resolver_sdk::testing::MockAuthNResolver;
use authn_resolver_sdk::{AuthNResolverApi, AuthenticationRequest};
use toolkit::client_hub::ClientHub;
use toolkit::contract_support::wiring::ClientTuning;
use toolkit::discovery::{ConsumerRegistration, NullEndpointResolver, WireOutcome};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

// Link the gear so its registrations are in the inventory.
use cf_gears_settings_service as _;

/// The settings-service registration for `authn-resolver`.
fn registration() -> &'static ConsumerRegistration {
    let found: Vec<_> = toolkit::inventory::iter::<ConsumerRegistration>
        .into_iter()
        .filter(|reg| reg.owner_gear == "settings-service" && reg.dep_gear == "authn-resolver")
        .collect();
    assert_eq!(found.len(), 1, "exactly one AuthN consumes declaration");
    found[0]
}

fn wire(hub: &ClientHub) -> WireOutcome {
    (registration().wire)(hub, Arc::new(NullEndpointResolver), ClientTuning::default())
        .expect("wiring")
}

/// A co-located resolver satisfies the dependency locally, whatever its
/// `rest.enabled`: the in-process client is in the hub either way.
#[test]
fn a_local_resolver_satisfies_readiness() {
    let hub = ClientHub::default();
    let local: Arc<dyn AuthNResolverApi> = Arc::new(MockAuthNResolver::new());
    hub.register::<dyn AuthNResolverApi>(local);

    assert!(matches!(wire(&hub), WireOutcome::Local));
}

/// Without a co-located resolver the dependency is remote: it gates readiness
/// until the directory names an endpoint, and until then every call fails as
/// unavailable without reaching anything.
#[tokio::test]
async fn without_a_local_resolver_readiness_waits_for_the_directory() {
    let hub = ClientHub::default();

    assert!(matches!(wire(&hub), WireOutcome::Remote));
    let client = hub
        .get::<dyn AuthNResolverApi>()
        .expect("the resolving client is registered");
    let outcome = client
        .authenticate(
            PlatformSecurityContext::outbound_marker(),
            AuthenticationRequest::new("presented"),
        )
        .await;
    assert!(
        matches!(outcome, Err(CanonicalError::ServiceUnavailable { .. })),
        "an unresolved dependency is unavailable"
    );
}
