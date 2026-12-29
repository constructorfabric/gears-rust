# ToolKit macro model

`cf-gears-toolkit-macro-model` (Rust name `toolkit_macro_model`) defines what the ToolKit
attributes mean, once. The proc macros in `cf-gears-toolkit-macros` and
`cf-gears-toolkit-contract-macros` parse their input with it and generate code from the
result. Source tools such as Gearbox or a linter read the same declarations without
compiling a gear. The decision is
[ADR toolkit/0006](../../docs/adrs/toolkit/0006-toolkit-shared-macro-model.md).

| Attribute | Model | What it holds |
| --- | --- | --- |
| `#[toolkit::gear]` | `gear::GearDecl` | Name, legacy `deps`, capabilities, `ctor`, `client`, `lifecycle(...)` with defaults, `gts_publication(...)` with the default publisher, `one_per_installation` |
| `#[toolkit::contract]` | `contract::ContractDecl` | Owner gear, version, trait name, kind from the name suffix; a version marker such as `V2` must match `version` |
| `#[toolkit::provides]` | `contract::provides::ProvidesDecl` | One record per contract: transports (`[local]` only when omitted), local factory, client and config-key names |
| `#[toolkit::consumes]` | `contract::consumes::ConsumesDecl` | One record per contract: provider (`from`), transport (REST by default), resolving client |

`source::read_struct` reads every ToolKit attribute on one struct in macro expansion order.
It derives the owner of each consumer the way the macro does: the `name` of a
`#[toolkit::gear]` written below `#[toolkit::consumes]`, else the kebab-case struct name.

## Read a gear without building it

```rust
let file = syn::parse_file(&std::fs::read_to_string("src/module.rs")?)?;
for item in &file.items {
    if let syn::Item::Struct(item) = item {
        let decls = toolkit_macro_model::source::read_struct(item)?;
        for consumer in &decls.consumers {
            println!("{} -> {}", consumer.owner_gear, consumer.contract.from);
        }
    }
}
```

The library finds no files, expands no macros and evaluates no `cfg`. Whether a build
includes a declaration, and whether a factory implements the required trait, are still
decided by Cargo and the compiler.

## Steps for every attribute

1. Parse the arguments with `syn` and keep their spans.
2. Check them against the annotated item. Report a `syn::Error` at the offending token.
3. Apply defaults, naming rules and per-entry overrides. Return one typed record per entry.

`GearDecl`, `ProvidesDecl` and `ConsumesDecl` implement `syn::parse::Parse` for their
argument lists. For `#[toolkit::contract]`, `ContractAttr` implements `Parse` and
`ContractDecl::new(attr, &item_trait)` checks it against the trait. Each declaration also
has a `from_attribute` constructor for a `syn::Attribute` read from source. Checks that need
the item take it explicitly: `GearDecl::check_item(&generics)` and
`ConsumesDecl::check_item(&attributes_below)`.

Some errors are about the attribute as a whole: a missing `name`, `contract` or `from`, the
single-form `local` rules, lifecycle rules, `gts_publication(...)` on a `system` gear. The
macros report them at their call site, which the compiler shows as the attribute. Through
`from_attribute` and `source::read_struct` they point at the attribute's tokens, so a source
tool gets a line and column too. The message is the same on both paths.

## Compatibility

- `syn` types are part of the API. A caller must use the same `syn` major version.
- Declaration structs are `#[non_exhaustive]`, so new syntax can add fields in a minor
  release. Read them by field; do not construct them.
- Enums such as `Capability` and the transports are exhaustive. A new variant is a breaking
  release, because a reader that ignores it would report a wrong deployment.
- ToolKit owns the grammar. A reader built against an older release reports new syntax as
  an error at its location.
- An error's source line and column need the `span-locations` feature of `proc-macro2`.
  This crate does not enable it for its consumers. A source tool that reports locations
  must enable it in its own dependencies. The crate turns it on only for its own tests.

## Known gap

A stop timeout or `ready_warn_after` in minutes or hours whose seconds overflow `u64`
(for example `"307445734561825861m"`) parses, but the generated `Duration::from_secs(N * 60)`
does not compile. The macros have always accepted it. Rejecting it adds a diagnostic, so it is
left for a grammar change; `HumanDuration::to_duration` saturates in the meantime.

## Tests

- Unit tests next to each module cover defaults, overrides, naming rules and every
  diagnostic the macros report.
- `tests/workspace_gears.rs` reads Event Broker, cluster and service-discovery from this
  checkout. It is excluded from the published package.
- `tests/source_locations.rs` checks that every error read from source has a location.
- `gears/system/event-broker/event-broker/tests/macro_model_parity.rs` compares the
  model's Event Broker consumers with the registrations of a test build.
- The trybuild suites in `libs/toolkit-macros-tests` and `libs/toolkit-contract-macros-tests`
  pin the diagnostics the macros report through this library.
