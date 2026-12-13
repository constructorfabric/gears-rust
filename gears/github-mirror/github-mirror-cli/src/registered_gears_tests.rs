//! Snapshot of the gears this binary registers. A gear is in the process only
//! when `registered_gears.rs` links it, and a gear left out is not a start-up
//! error, so this test notices one that went missing (contract-binding ADR-0004,
//! "No forced linking").

use toolkit::registry::{GearEntry, GearRegistry};

#[test]
fn the_binary_registers_exactly_the_github_mirror_gears() {
    let registry = GearRegistry::discover_and_build().expect("the linked gears build a registry");
    let mut registered: Vec<&str> = registry.gears().iter().map(GearEntry::name).collect();
    registered.sort_unstable();

    let mut expected = vec![
        "api-gateway",
        "authn-resolver",
        "authz-resolver",
        "credstore",
        "github-mirror",
        "grpc-hub",
        "single-tenant-tr-plugin",
        "static-authz-plugin",
        "static-credstore-plugin",
        "tenant-resolver",
        "types-registry",
    ];
    if cfg!(feature = "static-authn") {
        expected.push("static-authn-plugin");
    }
    if cfg!(feature = "oidc-authn") {
        expected.push("oidc-authn-plugin");
    }
    expected.sort_unstable();

    assert_eq!(registered, expected);
}
