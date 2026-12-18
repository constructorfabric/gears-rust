---
description: "Let ToolKit and Gearbox read gear and contract attributes with the same Rust library."
status: proposed
date: 2026-12-18
---

# Share the ToolKit attribute parser with Gearbox

**ID**: `cpt-toolkit-adr-shared-macro-model`

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

## Context and Problem Statement

[Event Broker](../../../gears/system/event-broker/event-broker/src/module.rs) declares two clients in one attribute.

```rust
#[toolkit::consumes(contract = [
    authz_resolver_sdk::AuthZResolverApi(from = "authz-resolver"),
    types_registry_sdk::PlatformTypesRegistryApi(from = "types-registry"),
])]
```

ToolKit generates a client registration for each entry. Gearbox reads the same source
to plan which gears run together. Its parser expects a single path after `contract =`
and stops at the opening bracket.

Even when both parsers accept an attribute, they can disagree. A provider can specify
`transports = [grpc]` and omit the local factory. Gearbox adds `local` to the set.
It can then plan an in-process call that the provider cannot serve.

## Decision Drivers

- A gear author should be able to use a new ToolKit attribute without waiting for
  someone to write a second parser.
- Gearbox needs to read a checkout before it knows which applications to build.
- Existing gears should compile unchanged and keep the same registrations.

## Considered Options

1. Keep two parsers and compare their results in CI.
2. Build the gears and inspect their runtime registrations.
3. Share the code that reads and validates declarations.

## Decision Outcome

Move the existing parsers for `gear`, `contract`, `provides` and `consumes` into
`libs/toolkit-macro-model`. Publish it as a regular Rust library named
`cf-gears-toolkit-macro-model`. Both proc-macro crates and Gearbox can depend on it.

The library takes Rust syntax trees and returns typed declarations or errors with
source spans. It has no dependency on the ToolKit runtime or Gearbox. It never
builds the gear or runs its code.

| Component | Responsibility |
| --- | --- |
| `toolkit-macro-model` | Parse arguments, check them against the annotated item, apply defaults and resolve per-contract overrides. |
| `toolkit-macros` and `toolkit-contract-macros` | Generate Rust code, trait checks and registrations from those declarations. |
| Gearbox | Find declarations, account for Cargo features and `cfg`, merge the facts with GDL and plan deployment. |

For Event Broker, the library returns two entries. Each has a contract path,
a provider name and the default client transport, REST. For a provider that
explicitly lists only gRPC, the library returns only gRPC. Both callers use
those results directly.

Some checks need more than the argument list. For example, ToolKit rejects
`gts_publication(...)` on a generic gear. The caller passes the annotated item's
generics to the same check in both tools. For `consumes`, the caller supplies the
attributes still visible at that point in macro expansion so the library can
derive the same owner name for the client configuration.

Keep facts that only one caller needs. For example, the library retains
`one_per_installation`. Gearbox checks it across processes. The macro has no
runtime check to generate for it.

### Consequences

ToolKit owns the grammar. A change to it ships with a library release.
Gearbox must update its dependency to read new syntax. An older reader should
report the unsupported declaration and its location without claiming that the
gear fails to compile.

The library exposes `syn` types. Gearbox must use the same major version of
`syn` at this boundary. It converts the result to its own catalogue types
before resolution. The lock format stays independent of `syn`.

Sharing a parser cannot prove that a particular build includes a gear behind
`cfg` or that a factory implements the required trait. Those checks still
depend on the build configuration and the Rust compiler.

### Confirmation

- Run the existing macro compile tests after each extraction. Check that invalid
  declarations still point to the offending argument.
- Compare the two provider names Gearbox reads from Event Broker with the
  `dep_gear` values in a test build's consumer registrations. Call each
  registration's `wire` function with an empty client hub and check that it
  returns `WireOutcome::Remote` (REST).
- Check that a gRPC-only provider has no local transport in either tool.
- Check that both callers reject a generic gear with `gts_publication(...)`.

## Pros and Cons of the Options

Separate parsers let the projects release independently, but a comparison test
only catches cases in its fixtures. Both teams still have to implement each rule.

Runtime registrations show what a particular build contains. They require a
build first and omit facts such as `one_per_installation`. They are useful for
testing the shared parser.

The shared library keeps source analysis available before the first build.
The cost is coordinating library and `syn` upgrades across repositories.

## More Information

Start with [gear arguments](../../../libs/toolkit-macros/src/lib.rs) and
[GTS publication](../../../libs/toolkit-macros/src/gts_publication.rs).
Then move the [contract parser](../../../libs/toolkit-contract-macros/src/parse.rs)
and the parsing parts of [provides](../../../libs/toolkit-contract-macros/src/provides.rs)
and [consumes](../../../libs/toolkit-contract-macros/src/consumes.rs).
Leave REST and gRPC method generation in place.

## Traceability

- [Contract source of truth](../../arch/toolkit-contract-binding/ADR/0001-cpt-cf-binding-adr-contract-source-of-truth.md)
- [Consumer wiring](../../arch/toolkit-contract-binding/ADR/0004-cpt-cf-binding-adr-consumer-wiring.md)
- [Shared parser work](https://github.com/constructorfabric/gears-rust/issues/6739) under [OoP readiness](https://github.com/constructorfabric/gears-rust/issues/6226)
