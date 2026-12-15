//! Start-up order from what is linked: `#[toolkit::gear(after = [...])]`, the
//! legacy `deps = [...]`, and `ConsumerRegistration`s collected by `inventory`,
//! all through `GearRegistry::discover_and_build` (contract-binding ADR-0004,
//! amendment of 2026-12-13). Its own test binary, so the linked set is only
//! the gears below.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use toolkit::client_hub::ClientHub;
use toolkit::discovery::{ConsumerRegistration, EndpointResolver, WireOutcome};
use toolkit::registry::GearEntry;
use toolkit::{Gear, GearRegistry, gear};

macro_rules! plain_gear {
    ($ty:ident) => {
        #[async_trait]
        impl Gear for $ty {
            async fn init(&self, _ctx: &toolkit::context::GearCtx) -> Result<()> {
                Ok(())
            }
        }
    };
}

// Each dependent gear's name sorts before what it must start after, so only
// an ordering edge can put it later.

#[derive(Default)]
#[gear(name = "a-consumer")]
struct Consumer;
plain_gear!(Consumer);

#[derive(Default)]
#[gear(name = "z-provider")]
struct Provider;
plain_gear!(Provider);

#[derive(Default)]
#[gear(name = "b-late", after = ["y-early", "not-linked"])]
struct Late;
plain_gear!(Late);

#[derive(Default)]
#[gear(name = "y-early")]
struct Early;
plain_gear!(Early);

#[derive(Default)]
#[gear(name = "c-legacy", deps = [x_old, absent_gear])]
struct Legacy;
plain_gear!(Legacy);

#[derive(Default)]
#[gear(name = "x-old")]
struct Old;
plain_gear!(Old);

fn never_wired(
    _hub: &ClientHub,
    _resolver: Arc<dyn EndpointResolver>,
    _tuning: toolkit_contract::wiring::ClientTuning,
) -> Result<WireOutcome> {
    unreachable!("the registry only reads the gear names")
}

toolkit::inventory::submit! {
    ConsumerRegistration { owner_gear: "a-consumer", dep_gear: "z-provider", wire: never_wired }
}

// A provider in another process, and an owner that is not a gear: no edge.
toolkit::inventory::submit! {
    ConsumerRegistration { owner_gear: "a-consumer", dep_gear: "remote-provider", wire: never_wired }
}
toolkit::inventory::submit! {
    ConsumerRegistration { owner_gear: "some-sdk", dep_gear: "x-old", wire: never_wired }
}

#[test]
fn linked_consumes_after_and_deps_order_start_up() {
    let registry = GearRegistry::discover_and_build().unwrap();
    let order: Vec<&str> = registry.gears().iter().map(GearEntry::name).collect();
    let at = |name: &str| order.iter().position(|n| *n == name).unwrap();

    assert!(at("z-provider") < at("a-consumer"), "{order:?}");
    assert!(at("y-early") < at("b-late"), "{order:?}");
    assert!(at("x-old") < at("c-legacy"), "{order:?}");

    let deps = |name: &str| {
        registry
            .gears()
            .iter()
            .find(|e| e.name() == name)
            .unwrap()
            .deps()
            .to_vec()
    };
    assert_eq!(deps("a-consumer"), ["z-provider"]);
    assert_eq!(deps("b-late"), ["y-early"]);
    assert_eq!(deps("c-legacy"), ["x-old"]);
    assert!(deps("x-old").is_empty());
}

#[test]
fn the_linked_order_is_the_same_on_every_build() {
    let names = || -> Vec<&'static str> {
        GearRegistry::discover_and_build()
            .unwrap()
            .gears()
            .iter()
            .map(GearEntry::name)
            .collect()
    };
    let first = names();
    for _ in 0..10 {
        assert_eq!(names(), first);
    }
}
