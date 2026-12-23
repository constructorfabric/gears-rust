//! Reads real gear declarations from this checkout's source without compiling
//! the gears (ADR toolkit/0006, Confirmation). Runs only inside the
//! gears-rust workspace; the file is excluded from the published package.
//!
//! `gears/system/event-broker/event-broker/tests/macro_model_parity.rs` checks
//! the Event Broker result below against the registrations of a test build.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;

use quote::ToTokens;
use toolkit_macro_model::contract::consumes::Transport as ClientTransport;
use toolkit_macro_model::contract::provides::Transport;
use toolkit_macro_model::gear::{Capability, DurationUnit, HumanDuration, StopTimeout};
use toolkit_macro_model::source::{StructDecls, read_struct};

fn workspace_file(relative: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(relative)
}

/// The declarations of struct `name` in `relative`, parsed with `syn` only.
fn read(relative: &str, name: &str) -> StructDecls {
    let path = workspace_file(relative);
    let source = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
    let file = syn::parse_file(&source).unwrap_or_else(|e| panic!("parsing {relative}: {e}"));
    let item = file
        .items
        .iter()
        .find_map(|item| match item {
            syn::Item::Struct(s) if s.ident == name => Some(s),
            _ => None,
        })
        .unwrap_or_else(|| panic!("struct {name} in {relative}"));
    read_struct(item).unwrap_or_else(|e| panic!("reading {name}: {e}"))
}

fn path_str(path: &syn::Path) -> String {
    path.to_token_stream().to_string().replace(' ', "")
}

/// Event Broker's `#[toolkit::consumes]` list gives two REST clients owned by
/// `event-broker`, and its `gts_publication(...)` block parses.
#[test]
fn event_broker_declares_two_rest_clients() {
    let decls = read(
        "gears/system/event-broker/event-broker/src/module.rs",
        "EventBrokerModule",
    );

    let consumers: Vec<(&str, &str, String, ClientTransport)> = decls
        .consumers
        .iter()
        .map(|c| {
            (
                c.owner_gear.as_str(),
                c.contract.from.as_str(),
                path_str(&c.contract.contract),
                c.contract.transport,
            )
        })
        .collect();
    assert_eq!(
        consumers,
        [
            (
                "event-broker",
                "authz-resolver",
                "authz_resolver_sdk::AuthZResolverApi".to_owned(),
                ClientTransport::Rest
            ),
            (
                "event-broker",
                "types-registry",
                "types_registry_sdk::PlatformTypesRegistryApi".to_owned(),
                ClientTransport::Rest
            ),
        ]
    );
    assert_eq!(
        path_str(&decls.consumers[0].contract.resolving_client_path().unwrap()),
        "authz_resolver_sdk::AuthZResolverApiRestResolvingClient"
    );

    let gear = decls.gear.expect("event-broker is a gear");
    assert_eq!(gear.name, "event-broker");
    assert!(gear.deps.is_empty());
    assert_eq!(
        gear.capabilities,
        [Capability::Db, Capability::Rest, Capability::Stateful]
    );
    let lifecycle = gear.lifecycle.expect("lifecycle(...)");
    assert_eq!(lifecycle.entry, "serve");
    assert_eq!(
        lifecycle.stop_timeout,
        StopTimeout::Fixed(HumanDuration {
            value: 30,
            unit: DurationUnit::Secs
        })
    );
    let publication = gear.gts_publication.expect("gts_publication(...)");
    let crates: Vec<String> = publication.crates.iter().map(path_str).collect();
    assert_eq!(crates, ["event_broker_sdk"]);
    assert!(!publication.publisher_explicit);
    assert!(decls.providers.is_empty());
}

/// Cluster provides four contracts over gRPC only: none has a local transport.
#[test]
fn cluster_is_a_grpc_only_provider() {
    let decls = read("gears/system/cluster/cluster/src/gear.rs", "ClusterGear");
    let names: Vec<String> = decls
        .providers
        .iter()
        .map(|p| p.contract_ident().unwrap().to_string())
        .collect();
    assert_eq!(
        names,
        [
            "ClusterCacheApi",
            "DistributedLockApi",
            "LeaderElectionApi",
            "ClusterProfileApi"
        ]
    );
    for provider in &decls.providers {
        assert_eq!(provider.transports, [Transport::Grpc]);
        assert!(!provider.offers(Transport::Local));
        assert!(provider.local.is_none());
    }
    assert_eq!(decls.gear.expect("cluster is a gear").name, "cluster");
}

/// `one_per_installation` survives parsing for composition tooling.
#[test]
fn service_discovery_is_one_per_installation() {
    let decls = read(
        "gears/system/service-discovery/src/gear.rs",
        "ServiceDiscoveryGear",
    );
    let gear = decls.gear.expect("service-discovery is a gear");
    assert_eq!(gear.name, "service-discovery");
    assert!(gear.one_per_installation);
    assert!(gear.has_capability(Capability::System));
    assert_eq!(
        path_str(gear.client.as_ref().expect("client = ...")),
        "cf_system_sdks::directory::DirectoryClient"
    );
}
