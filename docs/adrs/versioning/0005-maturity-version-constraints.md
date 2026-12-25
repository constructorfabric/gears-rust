---
description: "For Gears: how project and API maturity levels constrain crate versions."
status: proposed
date: 2026-12-14
---

# Maturity levels set minimum crate versions, never the reverse


<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Mandatory rules](#mandatory-rules)
  - [Recommended versions per project level](#recommended-versions-per-project-level)
  - [What is never derived](#what-is-never-derived)
  - [Where the inputs come from](#where-the-inputs-come-from)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [A. Minimum version per level](#a-minimum-version-per-level)
  - [B. Strict direct mapping](#b-strict-direct-mapping)
  - [C. Independent, no constraints](#c-independent-no-constraints)
  - [D. Advisory guidance only](#d-advisory-guidance-only)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-adr-maturity-version-constraints`

## Context and Problem Statement

Gears records maturity in three places, each decided by its own ADR:

- **Project adoption** (Sandbox, Incubating, Graduated) is recorded in `gear.gdl` ([ADR 0001](0001-project-maturity-levels.md), [ADR 0002](0002-maturity-names.md)).
- **Build stage and compatibility** are expressed by the crate version ([ADR 0004](0004-crate-versions.md)).
- **API surface maturity** (Alpha, Beta, Stable) is declared on each contract ([ADR 0007](0007-api-maturity-levels.md), [ADR 0010](0010-api-maturity-markers.md)).

The Gears committee is a sub-team of the developers, so one review can see all three. Should one of them determine another, so that a reader or a tool can infer maturity from the version? Or should they stay fully independent, at the risk of publishing combinations that contradict each other?

Some combinations are contradictory under Cargo's rules. Take a Stable API in a `0.0.z` crate. Stable promises no breaking change within the contract major. Cargo treats every `0.0.z` release as its own incompatible line, so a consumer cannot take even a fix without editing the manifest. The promise has no version that can carry it.

## Decision Drivers

- No published crate may make a promise that its version cannot express under Cargo's compatibility rules.
- Promoting a gear or an API must not force a breaking version bump when the code did not change.
- One build must be able to carry API surfaces at different levels, as ADR 0007 requires.
- A crate published to crates.io cannot be overwritten ([ADR 0003](0003-publication-channel.md)), so the check must run before publishing.
- The rules must be cheap for a single team to enforce, using inputs that already exist.

## Considered Options

* **A. Minimum version per level.** Levels set a minimum crate version. Versions never imply a level.
* **B. Strict direct mapping.** The version encodes the level, for example `0.0.x` = Sandbox, `0.y` = Incubating, `≥ 1.0` = Graduated.
* **C. Independent, no constraints.** Levels and versions are fully separate.
* **D. Advisory guidance only.** A recommended pairing table with no enforcement.

## Decision Outcome

Chosen option: "A. Minimum version per level", because it blocks the contradictions that Cargo cannot represent without tying releases to promotions. The rules are split into two parts:

- **Mandatory rules**, which follow from Cargo's semantics and cannot be waived or overridden.
- **A recommendation**, which pairs each project level with a typical version range. It is guidance, not checked and not mandatory.

### Mandatory rules

These apply to every crate with `publish = true`.

| If the crate exposes… | …its version must be | Why |
|---|---|---|
| Any **Stable** surface | `≥ 0.1.0` | Stable forbids breaking changes within the major. In `0.0.z` every release is breaking to Cargo, so the promise has no compatible line to live on. |
| **Beta** and **Alpha** surfaces, or no contract | any version, including `0.0.z` | Alpha promises nothing. Beta promises that its shape never changes in place, which `oasdiff` enforces at any version. Allowing both in `0.0.z` lets owners experiment with them in a Sandbox gear without bumping the version or promoting the gear. In `0.0.z`, consumers get each fix only by moving to the next snapshot. The compile-time `cfg` gate from [ADR 0011](0011-api-non-stable-access.md) controls access, not the version. |
| Unlevelled APIs of a **Sandbox** gear | any version, including `0.0.z` | An API without a level marker in a Sandbox gear promises nothing ([ADR 0007](0007-api-maturity-levels.md#recommendation-api-levels-start-at-incubating)). |

A Stable or Beta surface in a `1.x` crate needs nothing further. A breaking change to it bumps the major, as ADR 0004 and [ADR 0006](0006-gear-sdk-plugin-compatibility.md) already require.

### Recommended versions per project level

This is a recommendation. No check enforces it, and no gear needs a waiver to differ from it.

| If the gear is… | …a typical public SDK version is | Why |
|---|---|---|
| **Sandbox** | `0.0.x` | Work is exploratory. Every snapshot is its own compatibility line (ADR 0004), so the version says that nothing is promised. |
| **Incubating** | `0.x.y` | Other vendors start to depend on it. A `0.y` minor line lets patches reach them as ordinary updates, and a minor bump signals a break. |
| **Graduated** | `x.y.z` (`≥ 1.0.0`) | Teams outside the original group adopt the gear from public documentation. Full SemVer lets them take minor and patch releases without a break. |

The pairing is a default, not a rule. A young gear may reach `1.0` early if it can keep the promise. A Graduated gear may keep a `0.y` SDK while its surface settles. In the [CNCF industry overview](cncf-rust-industry-overview.md#5-current-version-vs-cncf-maturity-level), OpenTelemetry is Graduated with a `0.x` Rust crate and a `0.167` Collector, and 15 of 26 Sandbox projects ship `≥ 1.0`. Most Graduated projects still ship `≥ 1.0` main artifacts (17 of 19), so the recommendation follows the common pattern without forcing it.

The mandatory rules above still apply to every pairing. For example, an Incubating gear on `0.0.z` cannot carry a Stable surface.

"Public SDK crate" means the crate external consumers depend on to call the gear: the `*-sdk` crate under ADR 0006. Internal crates, plugins and the gear's own implementation crate keep independent versions and are not covered.

### What is never derived

The rules run in one direction only, from level to minimum version:

- A `1.0` crate does not make a gear Graduated, and does not make its APIs Stable.
- A `0.y` crate does not make a gear Sandbox.
- A pre-release suffix (`-alpha.N`, `-beta.N`, `-rc.N`) describes a build stage of the *target version* (ADR 0004). It says nothing about the API levels in that build. A `2.0.0-alpha.1` build may contain only Stable APIs. A `2.0.0` final build may contain Beta ones.
- Promotion changes a label, not a compatibility line. Promoting an API from Beta to Stable, or a gear from Incubating to Graduated, never requires a breaking version bump by itself. The exception is Sandbox to Incubating: APIs without a marker become Stable, so a published `0.0.z` crate must mark what is not ready as Alpha or Beta, or move to `0.1.0`. Following the recommendation at graduation may mean a `1.0.0` *release* when the SDK is still `0.y`. That release can be compatible in substance, but Cargo still treats it as a new line, so document the migration path in the gear README.

The CNCF evidence supports this direction. No verified project derives API stability from its release stage, and CNCF levels are independent of version numbers in both directions (see the overview's [§4 item 12](cncf-rust-industry-overview.md#4-observations-relevant-to-gears-rust) and [§5](cncf-rust-industry-overview.md#5-current-version-vs-cncf-maturity-level)).

### Where the inputs come from

| Input | Source of truth |
|---|---|
| Highest API level in a crate | `ContractMaturity` / `ApiMaturity` emitted by `#[toolkit::contract]` and `#[toolkit::maturity]` (ADR 0010). The check reads them from the generated OpenAPI `x-stability-level` values, or from rustdoc JSON for SDK crates |
| Crate version and publish flag | `Cargo.toml` (`version`, `publish`) |

No new source of truth is added. The check only reads values that the other ADRs already require.

### Consequences

- A gear with a Stable contract publishes its SDK at `0.1.0` or later. Exploratory `0.0.z` SDKs (ADR 0004 option A) can carry Alpha and Beta surfaces. Moving a surface to Stable coincides with leaving `0.0.z`, which is the step ADR 0004 already describes as "maturing API".
- Every existing contract defaults to Stable (ADR 0010). Before this check is enabled, any publishable SDK still on `0.0.z` with a contract must either move to `0.1.0` or mark its contracts Alpha.
- Gears are free to follow or ignore the recommended versions per project level. The README should explain a deliberate difference, for example a Graduated gear with a `0.y` SDK.
- The check runs in CI on pull requests that touch a publishable crate or `gear.gdl`, and again in the release-plz job before publishing. The second run is the one that matters, because publication cannot be undone.
- `cargo gears` must implement this check ([planned work](../../../guidelines/VERSIONING.md#42-cargo-gears)). Where an ADR asks for a bigger bump than release-plz proposes, for example for a GTS change ([ADR 0013](0013-gts-maturity.md)) or a database migration ([ADR 0016](0016-db-migration-versioning.md)), `cargo gears` raises the bump. It never lowers a bump below what Cargo and `cargo-semver-checks` require, so its result always follows Cargo's rules.

### Confirmation

- A unit-tested check, `cargo gears check maturity-versions`, fails for each mandatory-rule violation:
  - a `0.0.z` crate with a Stable contract.
- It passes for a `0.0.z` crate with only Alpha and Beta items.
- It does not fail a Graduated gear with a `0.y` SDK, or a Sandbox gear at `1.0`: the recommended versions are not checked.
- It skips the unlevelled APIs of Sandbox gears ([ADR 0007](0007-api-maturity-levels.md#recommendation-api-levels-start-at-incubating)): they are not Stable, and any version can carry them. An API a Sandbox gear marks Stable is checked as usual.
- It ignores crates with `publish = false`.
- A test confirms that a pre-release version (`1.0.0-rc.1`) is evaluated by its target version for the mandatory rules, and is not treated as a maturity signal.

## Pros and Cons of the Options

### A. Minimum version per level

* Good, because every mandatory rule follows from Cargo's compatibility semantics rather than preference.
* Good, because promotion never needs a breaking bump by itself, and one build can still carry Alpha, Beta and Stable surfaces.
* Good, because the inputs already exist (`gear.gdl`, contract markers, `Cargo.toml`), so a single team can enforce it cheaply.
* Bad, because the recommended versions per project level are guidance only and can drift from practice.
* Bad, because the check depends on the ToolKit markers from ADR 0010 being implemented.

### B. Strict direct mapping

For example, `0.0.x` = Sandbox, `0.y` = Incubating and `≥ 1.0` = Graduated. Or, for APIs, `0.0` = Alpha, `0.y` = Beta and `≥ 1` = Stable.

* Good, because the level is readable from the version alone, with no lookup.
* Good, because it is easy to explain in one sentence.
* Bad, because promotion forces a version bump that Cargo treats as breaking, even when no code changed. Every consumer edits a manifest for a label change.
* Bad, because a young gear cannot signal "patches are safe" (`1.0`) without also claiming Graduated.
* Bad, because one version cannot describe a build that serves Stable `/v1` and Beta `/v2`, which contradicts ADR 0007's per-surface levels.
* Bad, because it contradicts ADR 0002, where a Graduated gear publishes `2.0.0-alpha.1`.
* Bad, because no verified CNCF project does this (overview §5).

### C. Independent, no constraints

* Good, because it matches CNCF practice: maturity level and version number are independent there.
* Good, because there is nothing to implement or maintain.
* Bad, because a Stable API can be published in a `0.0.z` crate, where its promise cannot be expressed. The mistake is permanent once published.
* Bad, because reviewers must spot contradictions by hand across three files.

### D. Advisory guidance only

* Good, because it is flexible and needs no tooling.
* Good, because it documents intent for new maintainers.
* Bad, because nothing prevents a contradictory release, and published versions cannot be overwritten.
* Bad, because advice that is never checked tends to drift from practice.

## More Information

- Cargo [SemVer compatibility](https://doc.rust-lang.org/cargo/reference/semver.html) and [default requirements](https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html#default-requirements).
- [CNCF industry overview](cncf-rust-industry-overview.md): §4 item 12 (release stage and API stability are separate axes in every verified precedent) and §5 (current version vs CNCF maturity level).

## Traceability

[Versioning guidelines](../../../guidelines/VERSIONING.md)

Related decisions: [project maturity levels](0001-project-maturity-levels.md), [crate versions](0004-crate-versions.md), [gear sdk plugin compatibility](0006-gear-sdk-plugin-compatibility.md), [api maturity levels](0007-api-maturity-levels.md), [api maturity markers](0010-api-maturity-markers.md).
