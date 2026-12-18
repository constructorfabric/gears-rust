---
description: "For Gears: version each crate by the contract it exposes."
status: proposed
date: 2026-12-11
---

# Version each crate by the contract it exposes


<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [A. Independent crate versions](#a-independent-crate-versions)
  - [B. Lockstep versions](#b-lockstep-versions)
  - [C. Shared breaking line](#c-shared-breaking-line)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-adr-gear-sdk-plugin-compatibility`

## Context and Problem Statement

A gear, its SDK and its plugins can change at different times. Which version should move when one of them changes its public API?

## Decision Drivers

- Deliver compatible fixes to existing consumers.
- Keep shared Rust type identities compatible across plugins.

## Considered Options

* **A. Independent crate versions**
* **B. Lockstep versions**
* **C. Shared breaking line**

## Decision Outcome

Chosen option: "A. Independent crate versions", because a consumer then sees a version change that matches the contract it uses. Give the gear, SDK and plugins independent Cargo versions. Declare the SDK requirement in each manifest. Document tested combinations for interfaces that cross crate boundaries. A shared major number alone cannot prove that two crates interoperate.

If an SDK removes a method in version 2, a gear using SDK 1 can still ship a fix on its existing line. A plugin that changes a publicly exposed SDK trait or type must assess the change against its own public API. Coordinate the consumers that exchange that type.

```text
Application
  +-- Gear A --> SDK 0.0.1
  +-- Gear B --> SDK 0.0.2
```

Cargo can resolve both SDK copies. Their Rust types and traits have separate identities. A provider registering a trait from one copy in ClientHub cannot satisfy a lookup using the other copy. Two exact pins to different alphas of one target from the same source can instead fail during resolution.

### Consequences

Test a real provider and consumer together using the packaged manifests. Include ClientHub registration and lookup for in-process plugins. For remote plugins, check the wire contract independently. Lockstep releases would force unchanged crates to move. Use a coordinated release only where the public contract needs one.

### Confirmation

Run a packaged provider and consumer together and verify the shared SDK trait can be registered and retrieved.

## Pros and Cons of the Options

### A. Independent crate versions

* Good, because each bump describes the contract that changed.
* Good, because an unchanged gear can ship a compatible fix while another consumer moves to the next SDK major.
* Bad, because maintainers must test and document combinations.
* Bad, because compatible-looking manifests can still resolve two copies of a shared SDK at different versions. A plugin using one trait identity cannot satisfy a lookup using the other.

### B. Lockstep versions

* Good, because one release number identifies a tested bundle.
* Good, because support staff can ask for one release number when diagnosing a reproducible installation.
* Bad, because an SDK break forces a major bump for an unchanged gear.
* Bad, because a patch in one crate can require releasing unchanged crates in the bundle.

### C. Shared breaking line

* Good, because minor and patch releases can ship independently.
* Good, because a common major gives readers a rough indication of which generation the crates target.
* Bad, because a shared major still cannot prove that a provider implements the trait a consumer expects.
* Bad, because a crate whose public contract stays compatible can still be forced to bump its major to follow a related crate.

## More Information

[ToolKit SDK and plugin model](../../toolkit_unified_system/03_clienthub_and_plugins.md) · [Cargo resolver](https://doc.rust-lang.org/cargo/reference/resolver.html#version-incompatibility-hazards)

## Traceability

[Versioning guidelines](../../../guidelines/VERSIONING.md)

Related decision: [api maturity levels](0007-api-maturity-levels.md).
