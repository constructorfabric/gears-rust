---
description: "For Gears: declare support and end dates for each release line."
status: proposed
date: 2026-12-11
---

# Declare support and end dates for each release line


<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [A. Explicit public support table](#a-explicit-public-support-table)
  - [B. Structured declarations in gear.gdl](#b-structured-declarations-in-geargdl)
  - [C. Infer coverage from versions or branches](#c-infer-coverage-from-versions-or-branches)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-adr-release-line-support`

## Context and Problem Statement

Several incompatible release lines can be in use at once. How can someone with an old SDK determine which fixes they can expect and for how long?

## Decision Drivers

- Make the answer accessible from an old published release.
- Distinguish bug-fix coverage from security-only coverage.

## Considered Options

* **A. Explicit public support table**
* **B. Structured declarations in gear.gdl**
* **C. Infer coverage from versions or branches**

## Decision Outcome

Chosen option: "B. Structured declarations in gear.gdl", because a README is free text that nothing validates and that drifts from what owners actually commit to. The gear's `gear.gdl` on `main` is the only place that declares support. Gearbox reads it and generates the public support table in the docs, and each published crate README links to that live, generated table, so a user reading an older release finds the current commitment. Each entry lists the package, release line, LTS flag, owner and dates. Group packages only when all these facts agree.

```text
support = [
    line(package = "cf-gears-billing-sdk", line = "0.7", lts = true,
         bugfix_until = "2027-03-31", security_until = "2027-08-01", owner = "Billing maintainers"),
    line(package = "cf-gears-billing-sdk", line = "0.9", lts = true,
         bugfix_until = "2027-06-30", security_until = "2027-09-30", owner = "Billing maintainers"),
],
```

The field names are illustrative until the GDL schema defines them. The generated table looks like this:

Example for one SDK (illustrative dates):

| Package | Line | LTS | Bug fixes through | Security fixes through | Owner |
|---|---|---|---|---|---|
| Billing SDK | 0.7.x | Yes | 2027-03-31 | 2027-08-01 | Billing maintainers |
| Billing SDK | 0.8.x | No | - | - | - |
| Billing SDK | 0.9.x | Yes | 2027-06-30 | 2027-09-30 | Billing maintainers |

Dates include the whole day in UTC. Through the bug-fix date, the owner ships applicable bug and security fixes. After that, only security fixes are covered through the security end date. After both dates the line is unsupported. Use a dash for a class of fixes the owner never offered. The security end date must cover any bug-fix period, and the security timeline includes the SBOM of the line. Keep expired rows visible. An unlisted line has no declared maintenance commitment.

**LTS (long-term support).** LTS is the label for a release line whose owner commits to the dates in the table. The gear vendor assigns it to a whole line, never to a single release. Only a line whose first release is `0.y.0` (a `0.y.x` line, `y ≥ 1`) or `x.0.0` (an `x.y.z` line, `x ≥ 1`) can be LTS. A `0.0.z` snapshot is its own line with no fix path ([ADR 0004](0004-crate-versions.md)), and a pre-release is not a line. A line marked `No`, or not listed, has no dates and no commitment (`0.8.x` in the example). A line is supported only while it is LTS and its dates have not passed. Each LTS line has its own dates, so lines can overlap. The vendor can mark a line LTS at any time, but an announced end date is not shortened.

A fix ships in a new compatible release on that line. A user on an older patch upgrades to receive it. A release on a supported line is a patch, so it never includes a database migration and the line's schema stays as its first release left it ([ADR 0016](0016-db-migration-versioning.md#backports-and-lts-lines)). In the example, even if 1.0 ships in March, a 0.7 user can expect a security fix in April. An ordinary bug found in April is outside coverage. Releasing another line does not shorten a published commitment.

Only the `gear.gdl` on `main` counts. A `gear.gdl` in an older release is history, not the current commitment, which is why crate READMEs link to the generated table instead of copying it.

### Consequences

Before offering coverage, the gear owner confirms a fix path with required SDK and ToolKit owners. If a dependency reaches end of support first, the gear owner remains responsible for arranging a backport or a compatible dependency upgrade. Each gear sets its actual dates and fix criteria in operating policy. Response times belong in its SLA. A fix that needs a database migration cannot reach an LTS line, so it ships on a newer line.

### Confirmation

Using the example, look up a bug and a security issue in April. Repeat after the security end date and verify that the answer changes.

## Pros and Cons of the Options

### A. Explicit public support table

* Good, because consumers can look up a package, line, owner and end dates immediately.
* Good, because overlapping lines can have different fix coverage without changing their versions or branch names.
* Bad, because owners must maintain the table as commitments change.
* Bad, because nothing validates a README, so it drifts from the real commitments.
* Bad, because free-form dates and package names are harder for automation to validate than structured records.

### B. Structured declarations in gear.gdl

* Good, because catalogue tools could query support directly.
* Good, because a shared schema could reject a security end date before the bug-fix cutoff during review.
* Bad, because it requires a GDL schema change and a generated view for external consumers.
* Neutral, because a `gear.gdl` in a historical release can be stale. Only `main` counts, and crate READMEs link to the generated table.

### C. Infer coverage from versions or branches

* Good, because a simple latest-line rule needs little metadata.
* Good, because clients can estimate coverage easily if every gear truly follows the same fixed policy.
* Bad, because it cannot represent overlapping end dates or an exceptional long-lived line.
* Bad, because a release delay or a change in cadence can shift the inferred end date while the consumer is still relying on the original commitment.

## More Information

[Tokio patching policy](https://github.com/tokio-rs/tokio#bug-patching-policy) · [Branching and backports](0015-branching-backports.md)

## Traceability

[Versioning guidelines](../../../guidelines/VERSIONING.md)

Related decision: [branching backports](0015-branching-backports.md).
