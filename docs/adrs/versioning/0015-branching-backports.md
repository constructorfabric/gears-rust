---
description: "For Gears: cut maintenance branches when a supported line needs a fix."
status: proposed
date: 2026-12-11
---

# Cut maintenance branches when a supported line needs a fix


<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [A. Cut branches on demand](#a-cut-branches-on-demand)
  - [B. Keep a branch for every line](#b-keep-a-branch-for-every-line)
  - [C. Fix forward only](#c-fix-forward-only)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-adr-branching-backports`

## Context and Problem Statement

Consumers on a supported older line need compatible fixes after the trunk has moved on. When should maintainers create a release branch?

## Decision Drivers

- Keep ordinary development on one trunk.
- Deliver a scoped fix from a reproducible baseline.

## Considered Options

* **A. Cut branches on demand**
* **B. Keep a branch for every line**
* **C. Fix forward only**

## Decision Outcome

Chosen option: "A. Cut branches on demand", because only a supported line with an actual fix needs a maintenance branch. Develop on `main`. Keep an identifiable baseline for each supported release line. Cut a branch from the verified release commit when a fix is needed. A gear line can contain several crates with different versions. Record the exact crate versions at its baseline.

```text
main      1.4.2 ---- 2.0.0 ---- fix
            |                    |
            +-- release/gear-1.x +-- cherry-pick --> 1.4.3
```

Merge ordinary fixes on main first and backport them to affected supported lines. For an old-line-only defect, explain why the change applies there. For an embargoed vulnerability, prepare fixes privately for all affected supported lines and coordinate publication with the security owner.

Check each changed crate against its latest published version on that line. Test the affected API, schema or plugin contracts. A backport never includes a database migration ([ADR 0016](0016-db-migration-versioning.md#backports-and-lts-lines)). A fix that needs one ships on a newer line. Publish only the intended crates, handle partial publication on retry, and keep maintenance images and prereleases from moving the default image tag.

Use the [release-line support record](0014-release-line-support.md) to decide which lines need a backport. Only an LTS line has a commitment, so only an LTS line gets a maintenance branch. A fix for any other line ships on a newer line. The branch can be cut later, when the first fix is ready.

### Consequences

Each 0.0.x snapshot is its own compatibility line. Ship the next snapshot for a fix.

A release from a maintenance branch is always a patch. `cargo gears` must fail it when it adds a migration or carries a breaking change ([planned work](../../../guidelines/VERSIONING.md#42-cargo-gears)).

### Confirmation

Rehearse publishing an older patch after a newer major. Verify the baseline, package allowlist, retry behavior and default image tag.

## Pros and Cons of the Options

### A. Cut branches on demand

* Good, because a line can remain supported without a branch until a fix arrives.
* Good, because the published baseline gives maintainers a known starting point for reproducing the issue.
* Bad, because the first backport must reconstruct and verify that baseline.
* Bad, because if an old baseline no longer builds or publishes with the current tooling, maintainers must recover that path during the first backport.

### B. Keep a branch for every line

* Good, because the branch is immediately available when a fix arrives.
* Good, because maintainers can routinely check that active lines still build and remain publishable before a fix is urgent.
* Bad, because idle lines still need protection and maintenance.
* Bad, because maintainers must manage more branch rules and release jobs even for lines that rarely change.

### C. Fix forward only

* Good, because every fix goes through one release path.
* Good, because maintainers avoid cherry-pick conflicts and duplicated release work.
* Bad, because consumers may need a breaking upgrade to receive a security fix.
* Bad, because a consumer who needs to qualify a new major may stay on a known-broken line while that work is in progress.

## More Information

[Rust backporting](https://forge.rust-lang.org/release/backporting.html) · [Repository security policy](../../../SECURITY.md) · [Release process](../../web-docs/contribute/release-process.md)

## Traceability

[Versioning guidelines](../../../guidelines/VERSIONING.md)

Related decision: [release line support](0014-release-line-support.md).
