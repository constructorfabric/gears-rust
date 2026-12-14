---
description: "For Gears: names for projects, release builds and contracts."
status: proposed
date: 2026-12-11
---

# Names for projects, release builds and contracts


<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [A. Sandbox, Incubating, Graduated](#a-sandbox-incubating-graduated)
  - [B. Incubating, Preview, Stable](#b-incubating-preview-stable)
  - [C. Unpublished, Unstable, Stable](#c-unpublished-unstable-stable)
  - [D. Alpha, Beta, RC](#d-alpha-beta-rc)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-adr-maturity-names`

## Context and Problem Statement

A mature gear can ship an early build of its next major while consumers still use the current release. Which names let a vendor describe both accurately?

## Decision Drivers

- Use distinct words for project adoption and build readiness.
- Choose names a consumer can interpret without inspecting the crate version.

## Considered Options

* **A. CNCF: Sandbox, Incubating, Graduated**
* **B. Own: Incubating, Preview, Stable**
* **C. Own: Unpublished, Unstable, Stable**
* **D. Standard: Alpha, Beta, RC**

## Decision Outcome

Chosen option: "A. CNCF: Sandbox, Incubating, Graduated", because these labels still describe the project when the release cycle starts again. Use **Sandbox → Incubating → Graduated** for project adoption. The names and rules comes from CNCF, and Gears defines what each stage means for its adopters. [CNCF project stages](https://www.cncf.io/projects/) · [Gears adoption grades](0001-project-maturity-levels.md)

```text
Gear project: Graduated
  +-- 1.x line     1.8.2 final ----> 1.8.3 final
  +-- 2.0 target   alpha.1 --> beta.1 --> rc.1 --> 2.0.0 final
                    |
                    +-- may carry an existing Stable API and a new Hardening API
```

Record build stages in crate versions. Record API promises in the [contract docs](0006-api-maturity.md) and derive managed GTS schema profiles from the [GTS identifier](0008-gts-maturity.md).

### Consequences

**Migration.** Proposed catalogue values are `sandbox`, `incubating` and `graduated`. Existing manifests include `experimental` and `preview`. Reconcile the Gearbox vocabulary and the open maturity guideline first. Then update readers, classify each gear by its actual audience, and migrate manifests. Keep retirement visible as its own lifecycle fact.
**Process.** Follow CNCF process and conventions.

### Confirmation

Check that a Graduated gear can publish an alpha without changing its catalogue level.

Check if the CNCF process and conventions are suitable for Gears and adoption levels.

## Pros and Cons of the Options

### A. Sandbox, Incubating, Graduated

* Good, because Graduated describes project adoption even during early testing of the next release.
* Good, because the conventions are familiar from CNCF projects.
* Good, because the project labels stay distinct from the words used for build stages.
* Bad, because each maturity level needs an additional explanation for the Rust/Gears users.
* Bad, because it might imply additional governance or certification beyond what Gears initially required.

### B. Incubating, Preview, Stable

* Good, because the words are easy for product teams to use in release notes and user-facing docs.
* Bad, because Stable is ambiguous when the next build is an alpha.
* Bad, because applying Stable to a project can make a Development API in that project look covered by the same promise.

### C. Unpublished, Unstable, Stable

Same as option "B", but also:

* Bad, because "Unpublished" and "Unstable" can be even more misleading since Unpublished create can be technically published somewhere else, and Unstable doesn't mean "not ready for production" either.

### D. Alpha, Beta, RC

* Bad, because the naming actually conflates build stages with project maturity levels.
* Bad, because Alpha, Beta, and RC are normally supposed to be a short-living build stage.

## More Information

[Proposed Gears maturity guideline](https://github.com/constructorfabric/gears-rust/pull/5534)

## Traceability

[Release policy design](DESIGN.md#12-architecture-drivers)

Related decision: [project maturity levels](0001-project-maturity-levels.md).
