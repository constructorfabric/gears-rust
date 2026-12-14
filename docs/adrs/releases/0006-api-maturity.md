---
description: "For Gears: state the maturity of each public API contract."
status: proposed
date: 2026-12-14
---

# State the maturity of each public API contract


<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Why these names](#why-these-names)
  - [What each level promises](#what-each-level-promises)
  - [Promotion and removal](#promotion-and-removal)
  - [Operations inside a contract](#operations-inside-a-contract)
  - [Where the level is recorded](#where-the-level-is-recorded)
  - [How this relates to the other maturity words](#how-this-relates-to-the-other-maturity-words)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [A. Three levels per API surface](#a-three-levels-per-api-surface)
  - [B. One level per gear build](#b-one-level-per-gear-build)
  - [C. Two levels per API](#c-two-levels-per-api)
  - [D. Encode the level in the version identifier](#d-encode-the-level-in-the-version-identifier)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-adr-api-maturity`

## Context and Problem Statement

A single gear can expose an established API and a new one under evaluation. What should callers rely on for each contract?

## Decision Drivers

- Protect existing callers within a contract major.
- Expose work in development to willing integrators.
- Tell integrators when a contract is ready for external trials, before it is frozen.
- Give each level a promise with a time bound, so an integrator can plan for change.
- Let tools read the level, so compatibility checks and docs cannot disagree with it.

## Considered Options

* **A. Three levels per API surface**
* **B. One level per gear build**
* **C. Two levels per API**
* **D. Encode the level in the version identifier**

## Decision Outcome

Chosen option: "A. Three levels per API surface", because callers can assess a new operation while relying on an established API in the same build. Use **Development**, **Hardening** and **Stable** for a named API surface: a contract major such as `/billing/v2`, or a single operation inside it.

A Graduated billing gear can serve a Stable `/billing/v1` while vendors test Hardening `/billing/v2`. A release label on the binary tells consumers too little about those two APIs. Keep the version identifier major-only (`v2`, not `v2beta1`), as the [ToolKit contract versioning ADR](../../arch/toolkit-contract-binding/ADR/0007-cpt-cf-binding-adr-contract-versioning.md) requires. Record the level as metadata beside the major, as [ADR 0007](0007-api-maturity-markers.md) specifies.

### Why these names

The names follow two CNCF projects. Each one ships its packages with alpha, beta and rc versions, has a CNCF maturity level, and uses a third set of words for API stability:

| Project | CNCF level | Package release phases | API stability words |
|---|---|---|---|
| [OpenTelemetry](https://opentelemetry.io/docs/specs/otel/versioning-and-stability/) | Graduated (2026) | `-alpha`, `-beta`, `-rc` suffixes | **Development** → **Stable** → Deprecated |
| [OpenFeature](https://openfeature.dev/specification/) | Incubating | SDK pre-releases | Experimental → **Hardening** → **Stable** |

- **Development** comes from OpenTelemetry. OpenTelemetry renamed its "Experimental" status to "Development". It also forbids putting the stability word in package or import names, which matches the major-only identifiers chosen here.
- **Hardening** comes from OpenFeature, where it means the same as here: the API is usable in production, the focus is on settling the contract, and breaking changes are possible but rare.
- **Stable** appears in both projects with the meaning used here.

The names keep each vocabulary separate:

- No API level reuses a project adoption word (Sandbox, Incubating, Graduated).
- No API level reuses a build phase (alpha, beta, rc).
- No API level reuses the word "Experimental".
- No API level reuses "Unstable", which [ADR 0008](0008-gts-maturity.md) uses for schemas.

"Development" can be confused with a development environment. Write "Development level" or "Development API" when the context does not make it clear.

### What each level promises

These are the defaults. A gear may promise more than the table says, never less.

| | Development | Hardening | Stable |
|---|---|---|---|
| **Use it for** | Trying an idea with consumers who opted in | Integration trials of the intended contract | Production integrations |
| **Breaking changes within the major** | Any time | Allowed, with notice | Never. A break needs a new contract major |
| **Notice before a break** | None. Note it in the changelog | A changelog entry in an earlier release, at least 30 days before the break ships | Not applicable |
| **Available by default** | No. The deployer turns it on, and SDK users opt in when they build | Yes | Yes |
| **Production support** | None | The owner fixes defects. Integrators accept the risk of announced changes | Full, per the [support table](0009-release-line-support.md) |
| **Removal** | In any release | Only once it has been promoted or replaced, with 90 days' notice | Deprecate the major and name its replacement. Serve it for at least 12 months after the replacement becomes Stable, and no less than the support table promises for the lines that ship it |

Mark deprecation separately from maturity. A deprecated Stable major stays Stable until it is removed.

### Promotion and removal

| Step | Required evidence |
|---|---|
| Development → Hardening | Reference docs describe the contract and list known gaps. Consumer contract tests exist. The owner accepts the Hardening notice rule. |
| Hardening → Stable | No breaking change for at least one minor release and 60 days. At least one consumer outside the owning team has integrated. Known gaps are closed or declared out of scope. The markers pass the checks in [ADR 0007](0007-api-maturity-markers.md). |
| Any → removed | Follow the Removal row above. |

A level never decreases. Lowering Stable to Hardening is a breaking change. Development work that will not progress is removed, not left in place.

### Operations inside a contract

A contract major has one level. An operation can have a lower level than its contract, for example a new Development operation inside Stable `/billing/v1`. It can never have a higher level. Label the operation explicitly. Its changes must not alter the behavior of the contract's other operations.

### Where the level is recorded

The contract declaration in code is the source of truth. The OpenAPI document, the reference docs, the gRPC projection and the Rust SDK are all derived from it. [ADR 0007](0007-api-maturity-markers.md) defines the markers and the checks.

### How this relates to the other maturity words

Each word answers its own question. Do not use one family's word for another family's subject.

| Subject | Words | Decided in | Where it is recorded |
|---|---|---|---|
| Project adoption | Sandbox, Incubating, Graduated | [ADR 0001](0001-project-maturity-levels.md), [ADR 0002](0002-maturity-names.md) | Gearbox catalogue |
| Build stage | alpha, beta, rc, final | [ADR 0004](0004-crate-versions.md) | Crate version |
| API contract | Development, Hardening, Stable | This ADR | Contract declaration, OpenAPI, SDK docs |
| Managed schema | Unstable, Stable | [ADR 0008](0008-gts-maturity.md) | GTS identifier major |

Existing Gearbox manifests use `experimental` and `preview` as *project* values. [ADR 0002](0002-maturity-names.md) migrates them to the project words. Neither word is used for API levels, so the old manifest values cannot be mistaken for an API promise.

### Consequences

- Integrators can trial `/billing/v2` while it is Hardening and plan around announced changes, without waiting for Stable.
- Promotion to Stable keeps the same path, package and SDK trait, so Hardening integrators do not migrate when the contract freezes.
- Owners carry real obligations: a notice period for Hardening and a deprecation window for Stable. A gear that cannot keep them should stay at Development.
- Kubernetes likewise lets API versions at different maturity levels coexist. Unlike Kubernetes, Gears records the level beside the version instead of in it.

### Confirmation

Review a versioned API reference alongside its consumer tests. Check that operations at a lower level preserve the promises of their containing contract. Check that each promotion cites the evidence in the promotion table. The mechanical checks are in [ADR 0007](0007-api-maturity-markers.md).

## Pros and Cons of the Options

### A. Three levels per API surface

* Good, because callers can distinguish experimentation, integration trials and a compatibility commitment.
* Good, because an operation can progress through review without changing the maturity of an existing contract.
* Good, because it matches the most common practice for public APIs: Kubernetes and Google's API guidelines (AIP-181) use three levels, and the chosen names follow OpenTelemetry and OpenFeature.
* Bad, because exceptions at operation level must be documented.
* Bad, because maintainers need clear rules for moving from Hardening to Stable and must check that every projection gives consumers the same promise.

### B. One level per gear build

* Good, because a single release label is cheap to maintain.
* Good, because the label is visible even before a consumer reads the API reference.
* Bad, because it cannot describe Stable v1 and Hardening v2 in the same binary.
* Bad, because it can give callers of an established API the wrong expectation when the build also introduces work in development.

### C. Two levels per API

* Good, because Development and Stable make a simple compatibility boundary.
* Good, because maintainers only need one promotion rule and callers see a clear boundary for guarantees.
* Good, because many cloud APIs work this way (Azure `-preview` api-versions, Microsoft Graph `/beta`).
* Bad, because integrators lose the signal that a contract is ready for external trials.
* Bad, because consumers may need to ask the owner which Development APIs are ready for a real integration.

### D. Encode the level in the version identifier

Kubernetes style: `/billing/v2beta1`, gRPC package `billing.v2beta1`.

* Good, because the level is visible in every request and every stored reference.
* Good, because a client cannot use a Hardening contract without naming it.
* Bad, because promotion changes the identifier, so every Hardening integrator migrates even when nothing else changed.
* Bad, because the ToolKit ties `version = "vN"`, the `base_path` segment, the trait's `V<N>` suffix and the gRPC package major together. A beta suffix needs new rules in all four.
* Bad, because the same identifier would then carry both the compatibility line and its maturity, which change for different reasons.

## More Information

[ToolKit contract versioning](../../arch/toolkit-contract-binding/ADR/0007-cpt-cf-binding-adr-contract-versioning.md) · [Kubernetes API versioning](https://kubernetes.io/docs/reference/using-api/#api-versioning) · [Kubernetes deprecation policy](https://kubernetes.io/docs/reference/using-api/deprecation-policy/) · [Google AIP-181: Stability levels](https://google.aip.dev/181) · [OpenTelemetry versioning and stability](https://opentelemetry.io/docs/specs/otel/versioning-and-stability/) · [OpenFeature specification status](https://openfeature.dev/specification/)

## Traceability

[Release policy design](DESIGN.md#12-architecture-drivers)

Related decisions: [api maturity markers](0007-api-maturity-markers.md) · [gts maturity](0008-gts-maturity.md).
