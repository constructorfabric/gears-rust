//! `#[toolkit::consumes(transports = [rest, grpc])]` against the real
//! `PaymentApi` SDK, which has a REST and a gRPC projection: the consumer's
//! `clients.consumes.<dep>.transport` picks the resolving client at boot, a
//! co-located provider still wins, and a provider's
//! `clients.provides.<contract>.transport` gives every consumer its one
//! process-wide client (contract-binding ADR-0004, "Client entries").
//!
//! Drives the generated wire fn directly, against views of one `ClientHub`.

#![cfg(feature = "grpc-client")]
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use api_contracts_sdk::PaymentApiGrpcResolvingClient;
use api_contracts_sdk::contract::PaymentApi;
use cf_api_contracts::ApiContracts;
use cf_api_contracts::domain::local_client::PaymentLocalClient;
use cf_api_contracts::domain::service::PaymentDomainService;
use tokio_util::sync::CancellationToken;
use toolkit::config::ConfigProvider;
use toolkit::contract_support::wiring::ClientTuning;
use toolkit::discovery::{NullEndpointResolver, RemoteTransport, WireInput, WireOutcome};
use toolkit::{ClientHub, GearCtx};
use toolkit_contract::policy::PolicyStack;
use uuid::Uuid;

#[toolkit::consumes(
    contract = api_contracts_sdk::PaymentApi,
    from = "payment-provider",
    transports = [rest, grpc],
)]
#[expect(dead_code, reason = "only the generated wire fn is used")]
struct PaymentConsumer;

/// Wire the consumer into `hub` with the entry's `transport`; also returns
/// whether the wire fn reported that transport compiled in.
fn wire(hub: &ClientHub, transport: Option<RemoteTransport>) -> (WireOutcome, bool) {
    let mut input = WireInput::new(Arc::new(NullEndpointResolver), ClientTuning::default());
    if let Some(transport) = transport {
        input = input.with_transport(transport);
    }
    let compiled = Arc::clone(&input.transport_compiled);
    let outcome = __toolkit_wire_payment_api_from_payment_provider(hub, input).unwrap();
    (outcome, compiled.load(Ordering::Relaxed))
}

const GRPC: WireOutcome = WireOutcome::RemoteGrpc {
    service: PaymentApiGrpcResolvingClient::GRPC_SERVICE,
};

#[test]
fn rest_is_the_default_and_the_entry_picks_either_transport() {
    let hub = ClientHub::new();
    assert_eq!(wire(&hub.for_gear("a"), None), (WireOutcome::Remote, false));
    assert_eq!(
        wire(&hub.for_gear("b"), Some(RemoteTransport::Rest)),
        (WireOutcome::Remote, true)
    );
    assert_eq!(
        wire(&hub.for_gear("c"), Some(RemoteTransport::Grpc)),
        (GRPC, true)
    );
}

/// Two consumers of one provider over different transports get two
/// different clients, whichever wires first.
#[test]
fn two_consumers_get_clients_over_their_own_transports() {
    let hub = ClientHub::new();
    let (a, b) = (hub.for_gear("a"), hub.for_gear("b"));
    assert_eq!(wire(&b, Some(RemoteTransport::Rest)).0, WireOutcome::Remote);
    assert_eq!(wire(&a, Some(RemoteTransport::Grpc)).0, GRPC);

    let (a, b) = (
        a.get::<dyn PaymentApi>().unwrap(),
        b.get::<dyn PaymentApi>().unwrap(),
    );
    assert!(!Arc::ptr_eq(&a, &b));
    assert!(hub.try_get::<dyn PaymentApi>().is_none());
}

/// An explicit `grpc` does not beat a co-located provider, and is still
/// reported compiled in, so a monolith checks the entry as a split
/// deployment would.
#[test]
fn a_local_provider_wins_over_an_explicit_transport() {
    let hub = ClientHub::new();
    hub.register::<dyn PaymentApi>(Arc::new(PaymentLocalClient::new(
        Arc::new(PaymentDomainService::new()),
        Arc::new(PolicyStack::new()),
    )));

    assert_eq!(
        wire(&hub.for_gear("a"), Some(RemoteTransport::Grpc)),
        (WireOutcome::Local, true)
    );
    assert!(!hub.for_gear("a").has_remote_proxy::<dyn PaymentApi>());
}

struct Config(HashMap<String, serde_json::Value>);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear_name: &str) -> Option<&serde_json::Value> {
        self.0.get(gear_name)
    }
}

/// The provider gear sets `clients.provides.payment_api.transport: rest`: its
/// wire method registers the REST client as the contract's process-wide
/// proxy, not as a local client, and each consumer uses it (`Provided`)
/// instead of building its own, whatever transport its entry picks.
#[tokio::test]
async fn consumers_use_the_client_of_the_providers_provides_entry() {
    let hub = Arc::new(ClientHub::new());
    let cfg = Config(HashMap::from([(
        "api-contracts".to_owned(),
        serde_json::json!({ "clients": { "provides": { "payment_api": {
            "transport": "rest",
            "endpoint": "http://127.0.0.1:1",
            "require_tls": false
        } } } }),
    )]));
    let ctx = GearCtx::new(
        "api-contracts",
        Uuid::nil(),
        Arc::new(cfg),
        hub.for_gear("api-contracts"),
        CancellationToken::new(),
    );
    ApiContracts.wire_payment_api(&ctx).await.unwrap();

    assert!(hub.try_get_local::<dyn PaymentApi>().is_none(), "not local");
    assert!(hub.has_provided_proxy::<dyn PaymentApi>());
    let provided = hub.get::<dyn PaymentApi>().unwrap();

    for (gear, transport) in [("a", None), ("b", Some(RemoteTransport::Grpc))] {
        let view = hub.for_gear(gear);
        assert_eq!(wire(&view, transport).0, WireOutcome::Provided, "{gear}");
        assert!(!view.has_remote_proxy::<dyn PaymentApi>(), "{gear}");
        assert!(
            Arc::ptr_eq(&view.get::<dyn PaymentApi>().unwrap(), &provided),
            "{gear}"
        );
    }
}
