---
description: "Choose between two, three and four project maturity levels for Gears."
status: proposed
date: 2026-12-11
---

# Three adoption levels for a gear project


<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [A. Three levels](#a-three-levels)
  - [B. Four levels](#b-four-levels)
  - [C. Two levels](#c-two-levels)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-adr-project-maturity-levels`

## Context and Problem Statement

Project maturity describes adoption of a gear as a whole. How many levels should Gears use to describe it: two, three or four?

## Decision Drivers

- Show meaningful changes in adoption.
- Keep levels easy to tell apart and apply.
- Keep project maturity useful across releases.

## Considered Options

* **A. Three levels** (example labels: Incubating → Unstable → Stable). Group work with no adopters and early internal use, then distinguish limited cross-vendor use from public adoption.
* **B. Four levels** (example labels: Experimental → Incubating → Unstable → Stable). Give work with no adopters its own level, followed by internal use, limited cross-vendor use and public adoption.
* **C. Two levels** (example labels: Unstable → Stable). Use one level for all pre-public adoption and one for public adoption.

## Decision Outcome

Chosen option: "A. Three levels", because Gears needs to distinguish three grades of adoption. Two levels hide limited cross-vendor adoption. Four levels add a distinction between having no adopters and having a first internal user, which both fit the same early stage.

| Grade | Meaning |
|---|---|
| 1 | No adopters yet, or use limited to the developing team or its vendor. |
| 2 | Ready for integration by other vendors, typically through work with Steering Committee members. |
| 3 | Ready for public adoption. Teams outside the initial group can adopt the gear independently using public documentation and documented contracts. |

A grade states who the gear is ready to serve, and the promotion pull request shows that readiness with evidence. It does not require a counted number of adopters.

### Consequences

Record one level for the whole gear in `gear.gdl`. The evidence that the gear meets the target level goes into the pull request that changes the level, not into the README as Gears do not list adopters publicly. A gear can publish a crate or start a new release family while keeping its current project level.

### Confirmation

Check that the promotion pull request's evidence matches the target grade: for grade 2, documentation aligned with the implementation, enough for another vendor to integrate; for grade 3, public documentation and documented contracts enough for a team outside the initial group to adopt the gear without help. Check that publishing a crate alone leaves the level unchanged.

## Pros and Cons of the Options

### A. Three levels

* Good, because an internal experiment, early cross-vendor use and public adoption each have a visible place.
* Good, because maintainers can give early integrators different guidance from teams adopting the gear through public docs.
* Bad, because readers need the README to distinguish a project with no adopters from one in internal use.
* Bad, because two maintainers may classify similar pilots differently unless they record the evidence for the target level.

### B. Four levels

* Good, because a project can show progress when its first internal user starts using it.
* Bad, because that extra transition adds a classification decision with little value to adopters. Both stages still describe work that has yet to reach another vendor.
* Bad, because projects with different kinds of internal trials would need a common threshold for the first promotion.

### C. Two levels

* Good, because there is one transition to explain and maintain.
* Good, because projects with little adoption evidence can still agree on whether the gear has reached public use.
* Bad, because a gear already used across vendors would have the same level as work with no adopters.

## More Information

The option labels illustrate each model’s meaning. [ADR 0002](0002-maturity-names.md) selects the names to use in Gears.

## Traceability

[Versioning guidelines](../../../guidelines/VERSIONING.md)

Related decision: [maturity names](0002-maturity-names.md).
