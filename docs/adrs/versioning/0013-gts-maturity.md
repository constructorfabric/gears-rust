---
description: "For Gears: use the managed GTS schema's existing stability profile."
status: proposed
date: 2026-12-11
---

# Use the managed GTS schema's existing stability profile


<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [A. Derive the profile from the GTS major](#a-derive-the-profile-from-the-gts-major)
  - [B. Store a separate maturity field](#b-store-a-separate-maturity-field)
  - [C. Inherit the gear level](#c-inherit-the-gear-level)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-adr-gts-maturity`

## Context and Problem Statement

A managed type can outlive the gear build that registered it. How should clients identify the rules governing changes to that schema?

## Decision Drivers

- Keep stored references interpretable over time.
- Use the evolution profile enforced by Types Registry.

## Considered Options

* **A. Derive the profile from the GTS major**
* **B. Store a separate maturity field**
* **C. Inherit the gear level**

## Decision Outcome

Chosen option: "A. Derive the profile from the GTS major", because the identifier already selects the rules enforced by Types Registry. Use **Unstable** for a managed Type Schema whose last GTS segment has major zero. Use **Stable** for the normal compatibility profile from major one. These names describe schema evolution. Types Registry already defines the checks. Adding a separate Preview flag would give authors two places to declare a promise.

| Identifier ending | What changes are allowed |
|---|---|
| `v0~` | The schema can change shape under the same ID. Owners handle the effect on stored data and consumers. |
| `v0.0~`, then `v0.1~` | Each minor-bearing schema is immutable. The next contiguous minor can change shape. |
| `v1~` or `v1.0~` | Normal managed compatibility rules apply. The first registration chooses the major-only or minor-bearing form for that major. |

A Stable schema cannot derive from or refer, even indirectly, to an Unstable managed schema. A Stable API ([ADR 0007](0007-api-maturity-levels.md)) cannot use an Unstable schema in its requests, responses or events either. To graduate, register a new major, migrate references and validate affected data. Consumers holding the old Registry Reference still point to the old entity. Changing the gear's adoption level or crate version does none of this work.

### Consequences

Major zero is refused on managed registered Instance IDs. Externally managed entities follow their source's rules. A project-wide maturity label would lose both distinctions.

A compatible schema change bumps the crate that registers the schema: a patch in `0.y.z` and a minor in `x.y.z`. A breaking schema change registers a new major identifier (`v1~` to `v2~`), which is a new type for consumers and takes the same bump. When generated or hand-written Rust types change, the Rust API rules ([ADR 0006](0006-gear-sdk-plugin-compatibility.md)) apply as well, and the larger bump wins. release-plz cannot see a schema, so `cargo gears` raises the bump ([ADR 0005](0005-maturity-version-constraints.md), [planned work](../../../guidelines/VERSIONING.md#42-cargo-gears)). A `0.0.z` crate takes the next snapshot.

### Confirmation

Compare the documented labels with the managed major-zero decision, including derivation, immutable minors and registered Instance IDs.

## Pros and Cons of the Options

### A. Derive the profile from the GTS major

* Good, because the identifier already selects the managed evolution checks.
* Good, because consumers can identify the managed evolution profile from a stored identifier without looking up project metadata.
* Bad, because graduation creates a new identity and requires consumer migration.
* Bad, because the identifier offers no separate signal for a schema that is ready for trials but still uses the Unstable profile.

### B. Store a separate maturity field

* Good, because a catalogue can display a descriptive level without parsing an ID.
* Good, because a separate field could distinguish an integration trial from an internal experiment under the same evolution profile.
* Bad, because a flag could contradict the checks enforced for that major.
* Bad, because changing a field in place could change what the catalogue appears to promise for references that already exist.

### C. Inherit the gear level

* Good, because owners would declare maturity once.
* Good, because the gear catalogue gives integrators a quick view of the project behind the schema.
* Bad, because one gear can own both evolving and stable schemas.
* Bad, because a gear promotion could appear to change schema guarantees even though consumers still hold the same registry references.

## More Information

[Types Registry major-zero decision](../../../gears/system/types-registry/docs/ADR/0015-cpt-cf-types-registry-adr-major-zero-unstable-profile.md) · [Managed identity and minor versions](../../../gears/system/types-registry/docs/ADR/0004-cpt-cf-types-registry-adr-gts-minor-version-identity-evolution.md)

## Traceability

[Versioning guidelines](../../../guidelines/VERSIONING.md)

Related decision: [api maturity levels](0007-api-maturity-levels.md).
