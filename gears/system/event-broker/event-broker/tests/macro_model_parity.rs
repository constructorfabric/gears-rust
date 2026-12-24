//! The shared attribute model and the compiled macro agree on Event Broker's
//! consumers (ADR `docs/adrs/toolkit/0006-toolkit-shared-macro-model.md`,
//! Confirmation).
//!
//! A source tool reads `src/module.rs` with `toolkit-macro-model` alone. This
//! test build links the gear, so its `#[toolkit::consumes]` registrations are
//! in `inventory`. The provider names must be the same, and wiring each
//! registration into an empty client hub must bind a REST client.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeSet;
use std::sync::Arc;

use toolkit::ClientHub;
use toolkit::contract_support::wiring::ClientTuning;
use toolkit::discovery::{ConsumerRegistration, NullEndpointResolver, WireOutcome};
use toolkit_macro_model::contract::consumes::Transport;
use toolkit_macro_model::source::{Consumer, read_struct};

// Force-link the gear so its registrations are present (see
// `library_links_no_gear.rs`).
use event_broker as _;

const OWNER: &str = "event-broker";

/// Event Broker's consumers as a source tool reads them, without the compiler.
fn consumers_from_source() -> Vec<Consumer> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/src/module.rs");
    let source = std::fs::read_to_string(path).expect("module.rs");
    let file = syn::parse_file(&source).expect("module.rs parses");
    let item = file
        .items
        .iter()
        .find_map(|item| match item {
            syn::Item::Struct(s) if s.ident == "EventBrokerModule" => Some(s),
            _ => None,
        })
        .expect("EventBrokerModule");
    read_struct(item).expect("declarations").consumers
}

fn registrations() -> Vec<&'static ConsumerRegistration> {
    toolkit::inventory::iter::<ConsumerRegistration>
        .into_iter()
        .filter(|r| r.owner_gear == OWNER)
        .collect()
}

#[test]
fn source_and_build_name_the_same_providers() {
    let from_source: BTreeSet<(String, String)> = consumers_from_source()
        .into_iter()
        .map(|c| (c.owner_gear, c.contract.from))
        .collect();
    let from_build: BTreeSet<(String, String)> = registrations()
        .iter()
        .map(|r| (r.owner_gear.to_owned(), r.dep_gear.to_owned()))
        .collect();

    assert_eq!(
        from_source,
        BTreeSet::from([
            (OWNER.to_owned(), "authz-resolver".to_owned()),
            (OWNER.to_owned(), "types-registry".to_owned()),
        ]),
        "the model's reading of module.rs"
    );
    assert_eq!(from_source, from_build, "model and test build disagree");
}

#[test]
fn every_consumer_wires_a_rest_client_into_an_empty_hub() {
    let consumers = consumers_from_source();
    assert!(
        consumers
            .iter()
            .all(|c| c.contract.transport == Transport::Rest),
        "the model reads REST for every Event Broker client"
    );

    let registrations = registrations();
    assert_eq!(registrations.len(), consumers.len());
    for registration in registrations {
        // A fresh hub per registration: no local provider, no earlier proxy.
        let hub = ClientHub::new();
        let outcome = (registration.wire)(
            &hub,
            Arc::new(NullEndpointResolver),
            ClientTuning::default(),
        )
        .unwrap_or_else(|e| panic!("wiring {}: {e:#}", registration.dep_gear));
        assert_eq!(
            outcome,
            WireOutcome::Remote,
            "{} must bind a REST resolving client",
            registration.dep_gear
        );
    }
}
