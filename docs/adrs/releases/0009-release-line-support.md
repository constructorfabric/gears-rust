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

Chosen option: "A. Explicit public support table", because owners can state overlapping commitments that clients can check from any release. The gear owner keeps one public support table in the gear README on `main`. Each published crate README links to that live table so a user reading an older release can find the current commitment. List the package, release line, owner and dates. Group packages only when all four facts agree.

Example for one SDK (illustrative dates):

| Package | Line | Bug fixes through | Security fixes through | Owner |
|---|---|---|---|---|
| Billing SDK | 0.8.x | 2027-03-31 | 2027-08-01 | Billing maintainers |
| Billing SDK | 0.9.x | 2027-06-30 | 2027-09-30 | Billing maintainers |

Dates include the whole day in UTC. Through the bug-fix date, the owner ships applicable bug and security fixes. After that, only security fixes are covered through the security end date. After both dates the line is unsupported. Use a dash for a class of fixes the owner never offered. The security end date must cover any bug-fix period. Keep expired rows visible. An unlisted line has no declared maintenance commitment.

A fix ships in a new compatible release on that line. A user on an older patch upgrades to receive it. In the example, even if 1.0 ships in March, a 0.8 user can expect a security fix in April. An ordinary bug found in April is outside coverage. Releasing another line does not shorten a published commitment.

A structured list in `gear.gdl` could serve catalogue tools, but needs a shared schema and reader support. The README works for consumers today and follows Tokio's practice of publishing covered lines and dates. If tooling later needs structured data, move the records to GDL and generate the same public table from them. Keep one source of truth.

### Consequences

Before offering coverage, the gear owner confirms a fix path with required SDK and ToolKit owners. If a dependency reaches end of support first, the gear owner remains responsible for arranging a backport or a compatible dependency upgrade. Each gear sets its actual dates and fix criteria in operating policy. Response times belong in its SLA.

### Confirmation

Using the example, look up a bug and a security issue in April. Repeat after the security end date and verify that the answer changes.

## Pros and Cons of the Options

### A. Explicit public support table

* Good, because consumers can look up a package, line, owner and end dates immediately.
* Good, because overlapping lines can have different fix coverage without changing their versions or branch names.
* Bad, because owners must maintain the table as commitments change.
* Bad, because free-form dates and package names are harder for automation to validate than structured records.

### B. Structured declarations in gear.gdl

* Good, because catalogue tools could query support directly.
* Good, because a shared schema could reject a security end date before the bug-fix cutoff during review.
* Bad, because it requires a shared schema and a view accessible to external consumers.
* Bad, because a declaration in a historical manifest can be stale. Clients still need a live view of current commitments.

### C. Infer coverage from versions or branches

* Good, because a simple latest-line rule needs little metadata.
* Good, because clients can estimate coverage easily if every gear truly follows the same fixed policy.
* Bad, because it cannot represent overlapping end dates or an exceptional long-lived line.
* Bad, because a release delay or a change in cadence can shift the inferred end date while the consumer is still relying on the original commitment.

## More Information

[Tokio patching policy](https://github.com/tokio-rs/tokio#bug-patching-policy) · [Branching and backports](0010-branching-backports.md)

## Traceability

[Release policy design](DESIGN.md#12-architecture-drivers)

Related decision: [branching backports](0010-branching-backports.md).
