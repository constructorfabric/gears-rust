---
description: "Define each ToolKit attribute once so macros and source tools can use the same typed declaration."
status: proposed
date: 2026-12-18
---

# Give ToolKit attributes a reusable Rust model

**ID**: `cpt-toolkit-adr-shared-macro-model`

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [What each reader does today](#what-each-reader-does-today)
  - [How the library works](#how-the-library-works)
  - [ToolKit Contracts 1.0](#toolkit-contracts-10)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

## Context and Problem Statement

ToolKit defines the meaning of its attributes inside two procedural macro crates.
A Rust tool can use those macros during compilation, but it cannot import their
parsers as library functions. To inspect a checkout before building it, the tool
has to work out the rules again.

Even within ToolKit, two macros read the same gear declaration. The `gear` macro
parses the gear name for registration. The `consumes` macro reads it again to
find the owner's client configuration. Gearbox maintains a third implementation
to predict which key the runtime will use.

## Decision Drivers

- A gear author should be able to use a new ToolKit attribute without waiting for
  someone to write a second parser.
- Gearbox needs to read a checkout before it knows which applications to build.
- Existing gears should compile unchanged and keep the same registrations.

## Considered Options

1. Keep separate parsers and compare their results in CI.
2. Build the gears and inspect their runtime registrations.
3. Share the code that reads and validates declarations.

## Decision Outcome

Publish `libs/toolkit-macro-model` as a regular Rust library named
`cf-gears-toolkit-macro-model`. Give each attribute a typed Rust model that
both the macro and source tools can read. Start with `gear`, `contract`,
`provides` and `consumes`.

### What each reader does today

| Attribute | ToolKit | Gearbox |
| --- | --- | --- |
| [`gear`](../../../libs/toolkit-macro-model/src/gear/mod.rs) | `GearDecl` validates names, capabilities and nested arguments. A lifecycle without an entry uses `serve`. | `GearArgs` parses a subset of the options and rejects `gts_publication(...)`. |
| [`contract`](../../../libs/toolkit-macro-model/src/contract/mod.rs) | `ContractDecl` derives the kind from the trait name and checks a trailing version marker against the declared version. | `project_contracts` strips the marker and classifies the trait using its own suffix rules. |
| [`provides`](../../../libs/toolkit-macro-model/src/contract/provides.rs) | `ProvidesDecl` defaults to local access only when the transport list is omitted. | `project_provides` adds local access even to an explicit gRPC-only list. |
| [`consumes`](../../../libs/toolkit-macro-model/src/contract/consumes.rs) | `ConsumesDecl` accepts a list and applies defaults and overrides per client. | `project_consumes` expects one path and discards the transport setting. |

Before P01 the ToolKit column lived inside the two proc-macro crates
(`GearConfig`, `parse_trait`, `ProvidesAttr`, `ConsumesAttr`).

### How the library works

Move the existing parsers into two modules. The `gear` module owns capabilities,
lifecycle and GTS publication. The `contract` module owns contract identity,
providers and consumers. Both follow the same steps.

1. Parse the attribute arguments with `syn` and keep their source spans.
2. Check the arguments against the annotated item. Return a `syn::Error` at
   the offending token if a rule fails.
3. Apply defaults and naming rules. For a list, apply each entry's overrides
   to the shared settings. Return one typed record per entry.

For example, a contract model carries the trait name, kind and version. A
consumer record for a fixed dependency carries the contract path, provider
name and client transport.
Adding support for another attribute means adding its model and checks. Callers
that already use the other models keep their existing APIs.

[Event Broker](../../../gears/system/event-broker/event-broker/src/module.rs) declares two clients in one attribute.

```rust
#[toolkit::consumes(contract = [
    authz_resolver_sdk::AuthZResolverApi(from = "authz-resolver"),
    types_registry_sdk::PlatformTypesRegistryApi(from = "types-registry"),
])]
```

The library returns two consumer records. Their providers are `authz-resolver`
and `types-registry`. Both use REST by default. The macro generates two
registrations. Gearbox records two dependencies. Neither caller needs to know
how the list was written.

Some checks need more than the argument list. For example, ToolKit rejects
`gts_publication(...)` on a generic gear. The caller passes the annotated item's
generics to the same check in both tools. For `consumes`, the caller supplies the
attributes still visible at that point in macro expansion so the library can
derive the same owner name for the client configuration.

Keep facts that only one caller needs. For example, the library retains
`one_per_installation`. Gearbox checks it across processes. The macro has no
runtime check to generate for it.

The library does no file discovery, macro expansion or code generation. It
does not load the ToolKit runtime or run the gear. The proc macros generate
trait checks and registrations. A linter can check one declaration in memory.
Gearbox finds the files, combines declarations with GDL and plans deployment.

### ToolKit Contracts 1.0

This decision starts the [Contracts 1.0 work in #6226](https://github.com/constructorfabric/gears-rust/issues/6226).
The first change, [P01](https://github.com/constructorfabric/gears-rust/issues/6739),
moves the existing rules for `gear`, `contract`, `provides` and `consumes` into
the library. Both macro crates must preserve the syntax, defaults, diagnostics
and registrations that existing gears rely on. Once both crates use the model,
P02 and P04 can proceed in parallel. Gearbox can adopt the published library
independently.

Later changes extend the model where they introduce new syntax.

- **[P02](https://github.com/constructorfabric/gears-rust/issues/6850)** adds
  the combined contract declaration and `expose = [rest]` from
  [the client and server design](https://github.com/constructorfabric/gears-rust/pull/6467).
  The model describes HTTP mappings, OData options and retry defaults.
  The macros generate clients, server handlers and route registration.
- **[P04](https://github.com/constructorfabric/gears-rust/issues/6851)** uses
  the declarations to build lazy client bindings. At runtime, `ClientHub`
  resolves the target for the calling gear, contract and scope.
- **[P08](https://github.com/constructorfabric/gears-rust/issues/6854)** adds
  [dynamic provider selection](https://github.com/constructorfabric/gears-rust/pull/6845).
  A fixed dependency keeps its provider name. A consumer may omit `from`
  only for a contract with a typed adapter for dynamic binding. The model
  preserves that distinction. Generated checks enforce the adapter requirement
  at compile time. The caller selects the instance at runtime.

### Consequences

ToolKit owns the grammar. A change to it ships with a library release.
Gearbox must update its dependency to read new syntax. A `syn::Error` does not
say whether a declaration is invalid or only newer than the reader. A reader
therefore reports, at the declaration's location, that its model version cannot
read the declaration.

The library exposes `syn` types. Gearbox must use the same major version of
`syn` at this boundary. It converts the result to its own catalogue types
before resolution. The lock format stays independent of `syn`.

Sharing a parser cannot prove that a particular build includes a gear behind
`cfg` or that a factory implements the required trait. Those checks still
depend on the build configuration and the Rust compiler.

### Confirmation

- Parse fixtures in a standalone library test without compiling a gear. Check
  lifecycle defaults, per-client overrides and the error for `PaymentApiV2`
  declared as `v1`.
- Run the existing macro compile tests after each extraction. Check that invalid
  declarations still point to the offending argument.
- Compare the two provider names Gearbox reads from Event Broker with the
  `dep_gear` values in a test build's consumer registrations. Call each
  registration's `wire` function with an empty client hub and check that it
  returns `WireOutcome::Remote` (REST).
- Check that a gRPC-only provider has no local transport in either tool.
- Check that both callers reject a generic gear with `gts_publication(...)`.

In gears-rust these checks are:

- the unit tests of [the library](../../../libs/toolkit-macro-model/README.md), for
  defaults, overrides, naming rules and diagnostics;
- [`workspace_gears.rs`](../../../libs/toolkit-macro-model/tests/workspace_gears.rs),
  which reads Event Broker, the gRPC-only cluster provider and service-discovery's
  `one_per_installation` from source;
- [`macro_model_parity.rs`](../../../gears/system/event-broker/event-broker/tests/macro_model_parity.rs),
  which compares that reading with a test build of Event Broker;
- the trybuild suites in `libs/toolkit-macros-tests` and
  `libs/toolkit-contract-macros-tests`. The existing cases are unchanged. Three
  fixtures were added: `pass/gear_model_declarations`, `fail/provides_missing_local`
  and `fail/provides_local_without_local_transport`.

Gearbox runs the same checks against its own catalogue when it adopts the
published library.

## Pros and Cons of the Options

Separate parsers let the projects release independently, but a comparison test
only catches cases in its fixtures. Each reader still has to implement every rule it uses.

Runtime registrations show what a particular build contains. They require a
build first and omit facts such as `one_per_installation`. They are useful for
testing the shared parser.

The shared library keeps source analysis available before the first build.
The cost is coordinating library and `syn` upgrades across repositories.

## More Information

The library is [`libs/toolkit-macro-model`](../../../libs/toolkit-macro-model/README.md).
Its `gear` module holds what was the gear argument parser in
`libs/toolkit-macros/src/lib.rs` and the `gts_publication(...)` parser. Its
`contract` module holds the contract identity rules from
`libs/toolkit-contract-macros/src/parse.rs` and the argument parsing of
`provides` and `consumes`. The contract method parser and REST and gRPC
method generation stay in the macro crate.

## Traceability

- [Contract source of truth](../../arch/toolkit-contract-binding/ADR/0001-cpt-cf-binding-adr-contract-source-of-truth.md)
- [Consumer wiring](../../arch/toolkit-contract-binding/ADR/0004-cpt-cf-binding-adr-consumer-wiring.md)
- [Shared parser work](https://github.com/constructorfabric/gears-rust/issues/6739) under [OoP readiness](https://github.com/constructorfabric/gears-rust/issues/6226)
