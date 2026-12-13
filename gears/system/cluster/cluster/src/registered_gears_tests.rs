//! Snapshot of the gears `cluster-oop` registers: exactly what
//! `registered_gears.rs` links. A gear left out is not a start-up error, so this
//! test notices one that went missing (contract-binding ADR-0004, "No forced
//! linking").

use toolkit::registry::{GearEntry, GearRegistry};

#[test]
fn the_binary_registers_exactly_cluster_and_grpc_hub() {
    let registry = GearRegistry::discover_and_build().expect("the linked gears build a registry");
    let mut registered: Vec<&str> = registry.gears().iter().map(GearEntry::name).collect();
    registered.sort_unstable();

    assert_eq!(registered, ["cluster", "grpc-hub"]);
}
