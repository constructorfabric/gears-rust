---
description: "For Gears: define a breaking API change per level and check it with oasdiff and cargo-semver-checks."
status: proposed
date: 2026-12-17
---

# Define a breaking API change per level and check it with existing tools


<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [What counts as breaking](#what-counts-as-breaking)
  - [What clients must tolerate](#what-clients-must-tolerate)
  - [Outcome per level](#outcome-per-level)
  - [REST and gRPC gate](#rest-and-grpc-gate)
  - [Rust SDK gate](#rust-sdk-gate)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [A. oasdiff and cargo-semver-checks, driven by the level](#a-oasdiff-and-cargo-semver-checks-driven-by-the-level)
  - [B. A custom Gears compatibility checker](#b-a-custom-gears-compatibility-checker)
  - [C. Review only](#c-review-only)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-adr-api-compatibility`

## Context and Problem Statement

[ADR 0007](0007-api-maturity-levels.md) says a Beta contract never changes in place and a Stable contract never breaks within its major. CI already runs `oasdiff breaking` on the OpenAPI document (`.github/workflows/api_contracts.yml`), and release-plz runs `cargo-semver-checks` on SDK crates. What counts as a breaking change, and how should these tools apply the level?

## Decision Drivers

- One definition of "breaking" that owners, reviewers and tools share.
- Existing tools enforce it without a new checker.
- A label can acknowledge an allowed break, never hide a forbidden one.
- REST, gRPC and the Rust SDK follow the same promise.

## Considered Options

* **A. oasdiff and cargo-semver-checks, driven by the level**
* **B. A custom Gears compatibility checker**
* **C. Review only**

## Decision Outcome

Chosen option: "A. oasdiff and cargo-semver-checks, driven by the level", because both tools already run in CI, and oasdiff reads the `x-stability-level` extension that [ADR 0010](0010-api-maturity-markers.md) emits.

### What counts as breaking

A change is breaking when a client that worked before can fail after it. For REST, use oasdiff's `breaking` rules as the definition, so the list is maintained upstream. In summary:

| Breaking | Not breaking |
|---|---|
| Removing or renaming an operation, path, field or enum value a client sends | Adding an operation |
| Adding a required request field or parameter | Adding an optional request field or parameter |
| Changing a field's type or format, or narrowing what a request accepts | Widening what a request accepts |
| Removing a response field, or making a required response field optional | Adding a response field |
| Changing the success status code or the error format | Adding documentation |
| Changing documented behavior in a way a client can observe | Fixing a defect so the behavior matches the docs |

For the Rust SDK, use Cargo SemVer as `cargo-semver-checks` applies it.

### What clients must tolerate

Clients ignore response fields they do not know. Adding a response field is therefore not breaking, and the reference docs say so.

### Outcome per level

| Change | Alpha | Beta | Stable |
|---|---|---|---|
| Breaking change in place | Allowed. Note it in the changelog | Not allowed. Add an Alpha operation or an Alpha contract major | Not allowed. Add a new contract major |
| Removal | Allowed | Allowed only in a breaking release of the crate, with the label ([ADR 0012](0012-api-deprecation-removal.md)) | Not within a major ([ADR 0012](0012-api-deprecation-removal.md)) |
| Lowering the level | Not applicable | Always fails | Always fails |
| Compatible change | Allowed | Allowed | Allowed |

The unlevelled operations of a Sandbox gear carry `x-stability-level: alpha`, so they follow the Alpha column ([ADR 0007](0007-api-maturity-levels.md#recommendation-api-levels-start-at-incubating)).

### REST and gRPC gate

With `x-stability-level` in place, oasdiff 1.12.8 behaves as follows (checked locally):

| Change | oasdiff result | Policy outcome |
|---|---|---|
| Break in an `alpha` operation | Not reported | Merges |
| Break in a `beta` operation | Reported as an error | Fails, even with the label, unless it is a removal |
| Removal of a `beta` operation | Reported as an error | Passes only with the `breaking-api-acknowledged` label in a breaking release of the crate |
| Break in a `stable` operation | Reported as an error | Fails |
| `stable` → `beta` or `alpha` | `api-stability-decreased` | Always fails, even with the label |

Change the workflow in two ways. `api-stability-decreased` fails even when the label is present. A break in a `beta` operation fails even when the label is present, unless the break is the removal of the operation. The label then acknowledges a Beta removal and cannot hide a demotion or an in-place Beta change.

The gRPC projection is derived from the same contract as the REST projection, so the REST gate covers it.

### Rust SDK gate

- `cargo-semver-checks` builds without the Alpha `cfg` ([ADR 0011](0011-api-non-stable-access.md)), so Alpha items are invisible to it, which matches their "no promise" level.
- Beta and Stable items are always compiled and follow Cargo SemVer. Removing a Beta item is a Cargo break, so it ships only in a breaking release of the crate: a major in `x.y.z`, a minor in `0.y.z` ([ADR 0004](0004-crate-versions.md)).
- `cargo update` therefore never pulls in a Beta or Stable break silently.

### Consequences

- The existing oasdiff gate starts telling Alpha, Beta and Stable apart, with two rules added to the workflow.
- Every existing contract stays Stable and is checked as today.
- Owners can break Alpha freely, so Alpha changelogs carry the notice.

### Confirmation

- A workflow test PR that lowers `x-stability-level` fails even with the `breaking-api-acknowledged` label.
- A workflow test PR that changes a `beta` operation in place fails even with the label. One that removes a `beta` operation passes only with the label.
- A workflow test PR that breaks an `alpha` operation passes without the label.

## Pros and Cons of the Options

### A. oasdiff and cargo-semver-checks, driven by the level

* Good, because both tools already run in CI and are maintained upstream.
* Good, because oasdiff understands `x-stability-level` natively.
* Bad, because two workflow rules must be added on top of oasdiff's defaults.
* Bad, because observable behavior changes that do not show in the spec still need review.

### B. A custom Gears compatibility checker

* Good, because it can encode every Gears rule exactly.
* Bad, because it duplicates oasdiff and must be maintained by Gears.

### C. Review only

* Good, because it needs no tooling.
* Bad, because breaks slip through, and Beta and Stable breaks look the same to a reviewer.

## More Information

[oasdiff breaking changes](https://github.com/oasdiff/oasdiff/blob/main/docs/BREAKING-CHANGES.md) · [oasdiff stability level](https://github.com/oasdiff/oasdiff) (`x-stability-level`) · [cargo-semver-checks](https://github.com/obi1kenobi/cargo-semver-checks) · [Cargo SemVer compatibility](https://doc.rust-lang.org/cargo/reference/semver.html)

## Traceability

[Versioning guidelines](../../../guidelines/VERSIONING.md)

Related decisions: [api maturity levels](0007-api-maturity-levels.md) · [api maturity markers](0010-api-maturity-markers.md) · [crate versions](0004-crate-versions.md).
