---
description: "For Gears: publish public Gear crates on crates.io."
status: proposed
date: 2026-12-11
---

# Publish public Gear crates on crates.io


<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [A. Public crates.io releases](#a-public-cratesio-releases)
  - [B. Git revisions](#b-git-revisions)
  - [C. Separate registry for early releases](#c-separate-registry-for-early-releases)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-adr-publication-channel`

## Context and Problem Statement

Vendors need to install gear crates before and after general adoption. Where should maintainers distribute releases that may be shared publicly?

## Decision Drivers

- Support normal Cargo builds and public downstream crates.
- Keep confidential packages out of public distribution.

## Considered Options

* **A. Public crates.io releases**
* **B. Git revisions**
* **C. Separate registry for early releases**

## Decision Outcome

Chosen option: "A. Public crates.io releases", because external consumers can keep the same package identity from their first evaluation onward. Use crates.io for distributable gear, SDK and plugin crates, including early releases approved for public distribution. Keep one package name across project levels and release families. Every published package name has the `cf-gears-` prefix. A published version is available to anyone. Its README should name its intended audience.

Use workspace paths for local development. Keep private crates and test helpers out of the public publish set with `publish = false`. If distribution must be restricted, use controlled access. A prerelease suffix provides no access control.

### Consequences

Before publishing, check packaged files and dependency versions. Published versions cannot be overwritten. Use a new version for a correction and yank a bad version when appropriate.

### Confirmation

Inspect the packaged files and resolve a sample consumer using the published dependency declarations.

## Pros and Cons of the Options

### A. Public crates.io releases

* Good, because vendors use the same registry and package name throughout adoption.
* Good, because consumers can resolve published dependencies through Cargo without credentials for a second registry.
* Bad, because an accidentally published version cannot be overwritten.
* Bad, because anyone can download an early package, so maintainers must check what can be shared before publishing it.

### B. Git revisions

* Good, because an internal pilot can pin a commit with little release setup.
* Good, because an integrator can test an exact code change before maintainers prepare a package.
* Bad, because a published normal dependency needs a registry version.
* Bad, because builds depend on continued access to that repository and revision.

### C. Separate registry for early releases

* Good, because registry access can be restricted.
* Good, because pilot users can exercise package releases and version requirements while access stays restricted.
* Bad, because each consumer must configure another source and migrate on promotion.
* Bad, because the team must operate registry access and availability for every pilot.

## More Information

[Cargo publishing guide](https://doc.rust-lang.org/cargo/reference/publishing.html) · [Repository release process](../../web-docs/contribute/release-process.md)

## Traceability

[Versioning guidelines](../../../guidelines/VERSIONING.md)

Related decision: [crate versions](0004-crate-versions.md).
