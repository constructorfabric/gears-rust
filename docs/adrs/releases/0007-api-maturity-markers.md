---
description: "For Gears: carry API maturity from the contract declaration into OpenAPI and the Rust SDK."
status: proposed
date: 2026-12-14
---

# Declare API maturity once and derive the OpenAPI and Rust markers


<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [1. Declare the level on the contract](#1-declare-the-level-on-the-contract)
  - [2. OpenAPI markers](#2-openapi-markers)
  - [3. Compatibility gate](#3-compatibility-gate)
  - [4. Serving Development operations](#4-serving-development-operations)
  - [5. Rust SDK markers](#5-rust-sdk-markers)
  - [6. gRPC projection](#6-grpc-projection)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [A. Declare once in code, derive every marker](#a-declare-once-in-code-derive-every-marker)
  - [B. Label each place by hand](#b-label-each-place-by-hand)
  - [C. Keep levels in a separate per-gear manifest](#c-keep-levels-in-a-separate-per-gear-manifest)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-adr-api-maturity-markers`

## Context and Problem Statement

[ADR 0006](0006-api-maturity.md) gives each API surface a level: Development, Hardening or Stable. A consumer meets that surface in the OpenAPI document, the Rust SDK, the gRPC projection and the reference docs. CI checks compatibility with `oasdiff breaking`, and release-plz runs `cargo-semver-checks` on SDK crates. How should the level reach all of these places, so that consumers, tools and checks see the same value?

## Decision Drivers

- One source of truth for the level of each surface.
- Existing tools enforce the level without a new checker.
- An SDK consumer cannot use Development items by accident, including through a dependency.
- Cargo's SemVer resolution keeps meaning what consumers expect.
- Existing contracts keep working without edits.

## Considered Options

* **A. Declare once in code, derive every marker**
* **B. Label each place by hand**
* **C. Keep levels in a separate per-gear manifest**

## Decision Outcome

Chosen option: "A. Declare once in code, derive every marker", because the ToolKit already generates the OpenAPI document, the routes and the SDK traits from the contract declaration. Adding the level there means every marker is generated from one value and cannot drift.

### 1. Declare the level on the contract

Add a `maturity` argument to `#[toolkit::contract]` and a `#[toolkit::maturity(..)]` attribute for methods:

```rust
#[toolkit::contract(gear = "billing", version = "v2", maturity = "hardening")]
pub trait PaymentApiV2: Send + Sync {
    async fn charge(&self, ctx: &SecurityContext, req: ChargeRequest)
        -> Result<Payment, PaymentError>;

    /// New operation, still being shaped.
    #[toolkit::maturity(development)]
    async fn split_charge(&self, ctx: &SecurityContext, req: SplitRequest)
        -> Result<Vec<Payment>, PaymentError> {
        /* default body: report the operation as unimplemented */
    }
}
```

- The values are `development`, `hardening` and `stable`. They map to a `toolkit::api::ApiMaturity` enum.
- An omitted `maturity` means `stable`. Every existing contract is already guarded as Stable by the `oasdiff` gate, so nothing changes for them.
- A method can be at a lower level than its contract, never a higher one. The macro rejects `#[toolkit::maturity(stable)]` inside a `hardening` contract, as [ADR 0006](0006-api-maturity.md#operations-inside-a-contract) requires.
- A Development method in an existing trait must have a default body. The contract versioning ADR already requires this for additive methods. It keeps implementors compiling whether or not Development items are enabled (see §5).
- `#[toolkit::contract]` implements a `ContractMaturity` trait next to `ContractVersion`, so projections and checks read the level from the type.
- Routes written by hand use `OperationBuilder::maturity(ApiMaturity::Hardening)`. The default is `Stable`.

### 2. OpenAPI markers

Each generated operation carries two extensions and a description banner, all derived from `ApiMaturity`:

```yaml
paths:
  /billing/v2/payments:
    post:
      operationId: payment_api_v2_rest_charge
      summary: Create a payment
      description: |
        **Hardening.** The contract can change with notice. See API maturity.
        Known gaps: refunds are not yet exposed.
      x-toolkit-maturity: hardening
      x-stability-level: beta
```

| `ApiMaturity` | `x-toolkit-maturity` | `x-stability-level` | Banner |
|---|---|---|---|
| Development | `development` | `draft` | `**Development.** Off by default. Can change or disappear in any release.` |
| Hardening | `hardening` | `beta` | `**Hardening.** The contract can change with notice.` |
| Stable | omitted | `stable` | none |

- `x-toolkit-maturity` uses the Gears words. Gearbox, the reference docs and client generators read it. It follows the existing `x-toolkit-*` naming in `docs/api/api.json`.
- `x-stability-level` uses the vocabulary `oasdiff` understands, so the existing CI gate enforces the level without a custom checker (§3). Both values come from the same enum, so they cannot disagree. Its values (`draft`, `beta`, `stable`) are oasdiff's tool vocabulary. They never appear in docs, banners or SDK markers, so they do not compete with the build phases. `draft` is used instead of `alpha` for that reason. oasdiff treats the two the same.
- The banner is there because Swagger UI and most viewers do not show vendor extensions. It is prepended to the author's description, which keeps the "known gaps" text.
- `deprecated: true` keeps its own meaning. A deprecated Stable operation shows `x-stability-level: stable` and `deprecated: true`.
- `info.version` remains the document version. The contract major stays in the path, as today.
- The spec generator (`make openapi`) enables Development operations, so the committed `docs/api/api.json` lists every operation with its marker, even ones a default deployment does not serve.

### 3. Compatibility gate

`.github/workflows/api_contracts.yml` already runs `oasdiff breaking` against the base branch. With `x-stability-level` in place, oasdiff 1.12.8 behaves as follows (checked locally):

| Change | oasdiff result | Policy outcome |
|---|---|---|
| Break in a `draft` (Development) operation | Not reported | Merges. Note it in the changelog |
| Break in a `beta` (Hardening) operation | Reported as an error | Needs the `breaking-api-acknowledged` label, plus a changelog notice that meets the [ADR 0006](0006-api-maturity.md#what-each-level-promises) notice rule. The reviewer checks the notice |
| Break in a `stable` operation | Reported as an error | Not allowed within a major. Add a new contract major instead |
| `stable` → `beta` or `draft` | `api-stability-decreased` | Always fails |

Change the workflow so that `api-stability-decreased` fails even when the label is present. The label then acknowledges a Hardening break and cannot hide a demotion.

### 4. Serving Development operations

- The generated `register_<trait>_routes()` skips Development operations unless the gear's configuration enables them: `api.development_operations: true`, off by default. A deployment that has not opted in returns `404` for them, as if they did not exist.
- Hardening and Stable operations are always registered.
- No response header carries the level. The OpenAPI document and the SDK are the places a consumer checks it.

### 5. Rust SDK markers

**Doc banner.** The macro adds a rustdoc line to the trait and to each method whose level differs from its contract, for example `**Maturity: Hardening.** See API maturity`, linking to the published policy. The level shows on docs.rs and in IDE hovers.

**Development items are gated by a `cfg`, not a Cargo feature.**

```rust
// generated by #[toolkit::maturity(development)]
#[cfg(gears_development_api)]
#[cfg_attr(docsrs, doc(cfg(gears_development_api)))]
async fn split_charge(/* … */) -> Result<Vec<Payment>, PaymentError> { /* default */ }
```

```bash
RUSTFLAGS="--cfg gears_development_api" cargo build
```

- Cargo unifies features across the dependency graph. If any crate in the tree turned on an opt-in feature, every crate would see the Development API, without the binary's author choosing that. A `cfg` set by the top-level build is a choice only the binary's builder can make. Tokio uses the same mechanism for `tokio_unstable`.
- Add `cfg(gears_development_api)` to `unexpected_cfgs` in `[workspace.lints.rust]` next to `coverage_nightly`. The name avoids `unstable`, which [ADR 0008](0008-gts-maturity.md) uses for schemas.
- Publishable SDK crates add `rustc-args` and `rustdoc-args` with `["--cfg", "gears_development_api"]` to `[package.metadata.docs.rs]`, so docs.rs shows Development items with their banner.
- `cargo-semver-checks`, run by release-plz, builds without the `cfg`. Development items are therefore invisible to it, which matches their "no promise" level.

**Hardening items follow Cargo SemVer.** A breaking change to a Hardening item in the SDK bumps the crate version as [ADR 0004](0004-crate-versions.md) and [ADR 0005](0005-gear-sdk-plugin-compatibility.md) require. release-plz detects it like any other break. The wire contract may change with notice under ADR 0006. The SDK reports that change through its version, so `cargo update` never pulls in a breaking change silently. A gear that expects frequent Hardening breaks in a 1.x SDK has two choices: keep the surface Development, or ship the Hardening major in a separate SDK crate, the escape hatch in the contract versioning ADR.

### 6. gRPC projection

The gRPC projection inherits the level from its base contract. The package keeps the major only (`billing.v2`). Generated `.proto` files carry the level as a leading comment on the service and on each RPC at a lower level. Development RPCs follow the same `cfg` and configuration gates as REST.

### Consequences

- Contract owners declare a level in one place, and docs, OpenAPI, SDK, gRPC and CI follow from it.
- The existing oasdiff gate starts telling Development, Hardening and Stable apart, with only the stability-decrease rule added to the workflow.
- Every existing contract stays Stable and generates the same spec, apart from `x-stability-level: stable` on each operation.
- Development SDK items need `--cfg gears_development_api` in each build that uses them, including CI jobs and Docker images. That friction is deliberate.
- ToolKit work: the `maturity` argument and attribute, `ApiMaturity`, `ContractMaturity`, `OperationBuilder::maturity`, the two vendor extensions, route gating and the doc banners.

### Confirmation

- trybuild tests: a method above its contract's level fails to compile, and a Development method without a default body fails to compile.
- An `openapi_registry` unit test checks the mapping table in §2 for all three levels.
- A workflow test PR that lowers `x-stability-level` fails even with the `breaking-api-acknowledged` label.
- CI builds the workspace once without and once with `--cfg gears_development_api`.
- An integration test checks that a Development route returns `404` unless `api.development_operations` is enabled.

## Pros and Cons of the Options

### A. Declare once in code, derive every marker

* Good, because the docs, OpenAPI, SDK and gRPC levels cannot disagree.
* Good, because oasdiff and cargo-semver-checks enforce the level with little new tooling.
* Good, because existing contracts default to Stable and need no change.
* Bad, because it needs ToolKit macro and registry changes before any gear can declare a level.
* Bad, because two OpenAPI extensions carry the same fact in two vocabularies.

### B. Label each place by hand

The approach in the first draft of ADR 0006: prose labels in the docs, OpenAPI descriptions and SDK doc comments.

* Good, because it needs no ToolKit change.
* Bad, because the labels drift and nothing checks them.
* Bad, because oasdiff keeps treating every operation as Stable, so Hardening breaks look identical to Stable breaks.
* Bad, because a Cargo feature for Development items can be enabled by any dependency.

### C. Keep levels in a separate per-gear manifest

A file such as `gear.gdl` lists each surface and its level.

* Good, because Gearbox can read levels without parsing OpenAPI.
* Good, because levels can change without a code change.
* Bad, because it is a second source of truth next to the contract declaration, the same problem [ADR 0008](0008-gts-maturity.md) avoids for schemas.
* Bad, because the macros and the spec generator would have to load the manifest to emit markers and gate routes.

## More Information

[ToolKit contract versioning](../../arch/toolkit-contract-binding/ADR/0007-cpt-cf-binding-adr-contract-versioning.md) · [oasdiff](https://github.com/oasdiff/oasdiff) (`x-stability-level`) · [Tokio unstable features](https://docs.rs/tokio/latest/tokio/#unstable-features) · [Cargo feature unification](https://doc.rust-lang.org/cargo/reference/features.html#feature-unification)

## Traceability

[Release policy design](DESIGN.md#12-architecture-drivers)

Related decisions: [api maturity](0006-api-maturity.md) · [crate versions](0004-crate-versions.md).
