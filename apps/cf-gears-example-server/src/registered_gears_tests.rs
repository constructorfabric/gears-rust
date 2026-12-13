//! Snapshot of the gears this binary registers, for any feature set.
//!
//! A gear is in the process only when the binary links it (`registered_gears.rs`).
//! `deps`, `after` and `#[toolkit::consumes]` link nothing, and a gear left out is
//! not an error at start-up, so this test is what notices a gear that went missing
//! (contract-binding ADR-0004, "No forced linking").
//!
//! Each row lists every gear its feature brings, including the gears that feature
//! needs from another feature; edit the table together with `registered_gears.rs`
//! and the `[features]` table.

use toolkit::registry::{GearEntry, GearRegistry};

/// Gears linked in every build.
const ALWAYS: &[&str] = &[
    "api-gateway",
    "authn-resolver",
    "authz-resolver",
    "grpc-hub",
    "license-resolver",
    "service-discovery",
    "tenant-resolver",
    "types-registry",
];

/// `(feature enabled, gears it brings)`.
const BY_FEATURE: &[(bool, &[&str])] = &[
    (cfg!(feature = "oagw"), &["oagw", "credstore"]),
    (cfg!(feature = "construct"), &["construct", "graph-storage"]),
    (cfg!(feature = "credstore"), &["credstore"]),
    (
        cfg!(all(feature = "file-parser", not(feature = "oop-example"))),
        &["file-parser"],
    ),
    (cfg!(feature = "file-storage"), &["file-storage"]),
    (
        cfg!(feature = "github-mirror"),
        &["github-mirror", "credstore"],
    ),
    (cfg!(feature = "graph-storage"), &["graph-storage"]),
    (cfg!(feature = "nodes-registry"), &["nodes-registry"]),
    (cfg!(feature = "resource-group"), &["resource-group"]),
    (
        cfg!(feature = "settings-service"),
        &["settings-service", "credstore"],
    ),
    (
        cfg!(all(
            feature = "simple-user-settings",
            not(feature = "oop-example")
        )),
        &["simple-user-settings"],
    ),
    (
        cfg!(feature = "single-tenant"),
        &["single-tenant-tr-plugin"],
    ),
    (cfg!(feature = "static-tenants"), &["static-tr-plugin"]),
    (
        cfg!(feature = "tenant-resolver-rg"),
        &["rg-tr-plugin", "resource-group"],
    ),
    (cfg!(feature = "static-authn"), &["static-authn-plugin"]),
    (cfg!(feature = "static-authz"), &["static-authz-plugin"]),
    (cfg!(feature = "tr-authz"), &["tr-authz-plugin"]),
    (cfg!(feature = "static-license"), &["static-license-plugin"]),
    (
        cfg!(feature = "static-credstore"),
        &["static-credstore-plugin", "credstore"],
    ),
    (
        cfg!(feature = "mini-chat"),
        &[
            "mini-chat",
            "static-mini-chat-audit-plugin",
            "static-mini-chat-model-policy-plugin",
            "oagw",
            "credstore",
        ],
    ),
    (cfg!(feature = "chat-engine"), &["chat-engine"]),
    (cfg!(feature = "users-info-example"), &["users-info"]),
    (
        cfg!(feature = "oop-example"),
        &["calculator-gateway", "calculator"],
    ),
    (cfg!(feature = "static-idp"), &["static-idp-plugin"]),
    (
        cfg!(feature = "account-management"),
        &["account-management", "resource-group"],
    ),
    (
        cfg!(feature = "bss-rate-provider"),
        &[
            "bss-rate-provider",
            "bss-rate-provider-ecb-plugin",
            "bss-rate-provider-http-json-plugin",
        ],
    ),
    (
        cfg!(feature = "bss-ledger"),
        &["bss-ledger", "account-management", "resource-group"],
    ),
    (cfg!(feature = "model-registry"), &["model-registry"]),
    (cfg!(feature = "usage-collector"), &["usage-collector"]),
    (
        cfg!(feature = "timescaledb-usage-collector"),
        &["timescaledb-usage-collector-plugin", "usage-collector"],
    ),
    (
        cfg!(feature = "clickhouse-usage-collector"),
        &["clickhouse-usage-collector-plugin", "usage-collector"],
    ),
    (cfg!(feature = "oagw-embedded"), &["cluster"]),
    (
        cfg!(feature = "quota-enforcement"),
        &[
            "quota-enforcement",
            "quota-enforcement-storage-plugin",
            "quota-resolver",
            "cluster",
        ],
    ),
    (cfg!(feature = "quota-resolver"), &["quota-resolver"]),
    (
        cfg!(feature = "bss-products"),
        &["bss-products", "usage-collector"],
    ),
    (
        cfg!(feature = "bss-pricing"),
        &["bss-pricing", "bss-products", "usage-collector"],
    ),
    (
        cfg!(feature = "admission-control"),
        &["admission-control", "policy-engine"],
    ),
    (cfg!(feature = "policy-engine"), &["policy-engine"]),
    (cfg!(feature = "bss-approvals"), &["bss-approvals"]),
    (
        cfg!(feature = "bss-orders"),
        &["bss-orders", "event-broker", "cluster"],
    ),
    (
        cfg!(feature = "bss-orders-test-authz"),
        &["bss-orders-test-authz-plugin"],
    ),
];

#[test]
fn the_binary_registers_exactly_the_gears_of_its_features() {
    let registry = GearRegistry::discover_and_build().expect("the linked gears build a registry");
    let mut registered: Vec<&str> = registry.gears().iter().map(GearEntry::name).collect();
    registered.sort_unstable();

    let mut expected: Vec<&str> = ALWAYS
        .iter()
        .chain(
            BY_FEATURE
                .iter()
                .filter(|(enabled, _)| *enabled)
                .flat_map(|(_, gears)| gears.iter()),
        )
        .copied()
        .collect();
    expected.sort_unstable();
    expected.dedup();

    assert_eq!(registered, expected);
}
