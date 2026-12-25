---
description: "For Gears: give each public API contract a maturity level with a clear promise."
status: proposed
date: 2026-12-14
---

# Give each public API contract a maturity level with a clear promise


<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Why these names](#why-these-names)
  - [What each level promises](#what-each-level-promises)
  - [Promotion](#promotion)
  - [Recommendation: API levels start at Incubating](#recommendation-api-levels-start-at-incubating)
  - [Operations inside a contract](#operations-inside-a-contract)
  - [How this relates to the other maturity words](#how-this-relates-to-the-other-maturity-words)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [A. Three levels per API surface](#a-three-levels-per-api-surface)
  - [B. One level per gear build](#b-one-level-per-gear-build)
  - [C. Two levels per API](#c-two-levels-per-api)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-adr-api-maturity`

## Context and Problem Statement

A single gear can expose an established API and a new one under evaluation. What should callers rely on for each contract?

This is the first of six API decisions. The others build on the levels defined here:

| ADR | Question |
|---|---|
| 0007 (this) | Which levels exist, and what does each promise? |
| [0008](0008-api-version-identifier.md) | What goes in the version identifier? |
| [0009](0009-api-compatibility.md) | What counts as a breaking change, and how is it checked? |
| [0010](0010-api-maturity-markers.md) | How does a client see the level? |
| [0011](0011-api-non-stable-access.md) | How does a client get access to Alpha and Beta? |
| [0012](0012-api-deprecation-removal.md) | How is an API deprecated and removed? |

## Decision Drivers

- Protect existing callers within a contract major.
- Expose work in development to willing integrators.
- Tell integrators when a contract is ready for external trials, and that it will not change in place from then on.
- Give each level a clear promise, so an integrator can plan for change.

## Considered Options

* **A. Three levels per API surface**
* **B. One level per gear build**
* **C. Two levels per API**

## Decision Outcome

Chosen option: "A. Three levels per API surface", because callers can assess a new operation while relying on an established API in the same build. Use **Alpha**, **Beta** and **Stable** for a named API surface: a contract major such as `/billing/v2`, or a single operation inside it.

A Graduated billing gear can serve a Stable `/billing/v1` while vendors test Beta `/billing/v2`. A release label on the binary tells consumers too little about those two APIs.

### Why these names

Use **Alpha → Beta → Stable**. These are the API maturity words most common in the [CNCF industry overview](cncf-rust-industry-overview.md), a sample of 56 CNCF projects, and in the [API maturity industry survey](api-maturity-industry-survey.md) of 30 projects:

| Project | CNCF level | API level words |
|---|---|---|
| [Kubernetes](https://kubernetes.io/docs/reference/using-api/#api-versioning) | Graduated | **Alpha → Beta → GA** (API versions and feature gates) |
| [etcd](https://github.com/etcd-io/etcd/blob/main/server/features/etcd_features.go) | Graduated | **Alpha → Beta → GA** (feature gates) |
| [Crossplane](https://github.com/crossplane/crossplane/tree/main/internal/features) | Graduated | **Alpha → Beta → v1** (`EnableAlpha*`, `EnableBeta*`) |
| [Dapr](https://docs.dapr.io/operations/support/support-preview-features/) | Graduated | **Alpha → Beta → Stable** (`/v1.0-alpha1/`, `/v1.0-beta1/`, `/v1.0/`) |
| [Istio](https://istio.io/latest/docs/releases/feature-stages/) | Graduated | Experimental → **Alpha → Beta → Stable** |
| [Argo CD](https://argo-cd.readthedocs.io/) | Graduated | **Alpha → Beta → Stable** (feature status) |
| [Backstage](https://backstage.io/docs/overview/versioning-policy) | Incubating | `@alpha` → `@beta` → `@public` |
| [OpenTelemetry](https://github.com/open-telemetry/opentelemetry-specification/blob/main/oteps/0232-maturity-of-otel.md) | Graduated | Components: Development → **Alpha → Beta** → RC → **Stable**. Signals and APIs: Development → Stable |

Across the sample:

- **Alpha/Beta** is the most common pair: 20 of 51 analyzer projects (39 %) use a three-word Alpha → Beta → Stable/GA vocabulary, and both four-level schemes (Istio, OpenTelemetry) contain it. These counts cover different subjects: API versions, feature gates, components and documentation labels. See the overview's [limitations](cncf-rust-industry-overview.md#1-method).
- **"Development"** as an API level is used only by OpenTelemetry's spec. **"Hardening"** is used by none of the 56 projects; only OpenFeature, which was not sampled, uses it. Either would need explaining to every integrator.
- **For the top level, "Stable"** (Istio, Dapr, Envoy, OpenTelemetry, Argo CD) is preferred over "GA" (Kubernetes, etcd). "GA" describes a release event rather than a contract promise.

**Alpha and Beta also name build stages** in crate versions ([ADR 0004](0004-crate-versions.md)). Kubernetes, etcd and Istio use the same words for both and separate them by context. Gears does the same:

- An API level is always written capitalised and attached to the API: "Alpha API", "Beta contract", "`/billing/v2` is Beta".
- A build stage is always written lower case and appears in a version: `2.0.0-beta.1`.
- The two are independent. A `2.0.0` final build can carry a Beta API, and a `2.1.0-alpha.1` build can carry only Stable APIs.
- The version identifier never contains the level (`v2`, not `v2beta1`), as [ADR 0008](0008-api-version-identifier.md) decides.

The other vocabularies stay separate:

- No API level reuses a project adoption word (Sandbox, Incubating, Graduated).
- No API level reuses "Unstable", which [ADR 0013](0013-gts-maturity.md) uses for schemas.
- Gears defines no level below Alpha. Istio's "Experimental" and OpenTelemetry's "Development" fall under Alpha here.

### What each level promises

These are the defaults. A gear may promise more than the table says, never less.

| | Alpha | Beta | Stable |
|---|---|---|---|
| **Use it for** | Trying an idea with consumers who opted in. No guarantees, in REST or in Rust | A temporary preview of the intended contract, likely replaced by a Stable one in the upcoming major | Production integrations |
| **Breaking changes within the major** | Any time | Never in place. A change is added as an Alpha operation or an Alpha contract major | Never. A break needs a new contract major |
| **Notice before a break** | None. Note it in the changelog | Not applicable | Not applicable |
| **Available by default** | No ([ADR 0011](0011-api-non-stable-access.md)) | Not served over REST and gRPC. The Rust items are always compiled ([ADR 0011](0011-api-non-stable-access.md)) | Yes |
| **Production support** | None | The owner fixes defects. Integrators accept that the preview will be replaced | Full, per the [support table](0014-release-line-support.md) |
| **Removal** | In any release | In a breaking release of the crate, once promoted or replaced ([ADR 0012](0012-api-deprecation-removal.md)) | Deprecate the major and name its replacement ([ADR 0012](0012-api-deprecation-removal.md)) |

[ADR 0009](0009-api-compatibility.md) defines what a breaking change is and how CI checks it.

### Promotion

| Step | Required evidence |
|---|---|
| Alpha → Beta | Reference docs describe the contract and list known gaps. Consumer contract tests exist. The owner accepts that the Beta contract is frozen. |
| Beta → Stable | Promote the Beta contract as it is in any release, or replace it with a Stable one in the next major. At least one consumer outside the owning team has integrated. Known gaps are closed or declared out of scope. The markers pass the checks in [ADR 0010](0010-api-maturity-markers.md). |

A level never decreases. Lowering Stable to Beta is a breaking change. Alpha work that will not progress is removed, not left in place.

### Recommendation: API levels start at Incubating

A Sandbox gear is exploratory as a whole ([ADR 0002](0002-maturity-names.md)), so splitting its APIs into levels usually adds gates without adding a promise. The recommendation is to declare API levels from Incubating on. It is not enforced:

- In a Sandbox gear, an API without a level marker is **unlevelled**. It has no promise, as Alpha has, but none of Alpha's gates: deploying the gear is the opt-in, so its code is always compiled and its routes are always served.
- An unlevelled API can break in REST in any release and needs no deprecation. Its Rust crate still follows Cargo's rules: a break takes a breaking version.
- A Sandbox gear may still mark an API Alpha, Beta or Stable, for example to rehearse the rules before promotion. A marked API follows the rules of its level, with its gates, as in an Incubating gear.
- ToolKit marks every unlevelled API of a Sandbox gear with `x-stability-level: alpha`, a Sandbox banner and the `Gears-API-Level: sandbox` header, and every operation of every gear with `x-gear-maturity` ([ADR 0010](0010-api-maturity-markers.md)). It reads the project level from `gear.gdl`.
- When the gear is promoted to Incubating, an API without a marker becomes Stable. The owner marks every API that is not ready as Alpha or Beta before the vote.

### Operations inside a contract

A contract major has one level. An operation can have a lower level than its contract, for example a new Alpha operation inside Stable `/billing/v1`. It can never have a higher level. Label the operation explicitly. Its changes must not alter the behavior of the contract's other operations.

### How this relates to the other maturity words

Each word answers its own question. Do not use one family's word for another family's subject.

| Subject | Words | Decided in | Where it is recorded |
|---|---|---|---|
| Project adoption | Sandbox, Incubating, Graduated | [ADR 0001](0001-project-maturity-levels.md), [ADR 0002](0002-maturity-names.md) | Gearbox catalogue |
| Build stage | alpha, beta, rc, final | [ADR 0004](0004-crate-versions.md) | Crate version |
| API contract | Alpha, Beta, Stable | This ADR | Contract declaration, OpenAPI, SDK docs ([ADR 0010](0010-api-maturity-markers.md)) |
| Managed schema | Unstable, Stable | [ADR 0013](0013-gts-maturity.md) | GTS identifier major |

Existing Gearbox manifests use `experimental` and `preview` as *project* values. [ADR 0002](0002-maturity-names.md) migrates them to the project words. Neither word is used for API levels, so the old manifest values cannot be mistaken for an API promise.

### Consequences

- Integrators can trial `/billing/v2` while it is Beta and rely on it not changing in place. They plan for its replacement in the next major.
- Owners carry real obligations: a frozen Beta contract, and a Stable contract served for as long as the support table promises. A contract that still needs in-place changes stays at Alpha.
- Changing a Beta contract means adding Alpha operations or an Alpha contract major, so contract majors can grow faster than in Kubernetes, which numbers Beta iterations (`v1beta2`). A contract major is not a crate major.

### Confirmation

Review a versioned API reference alongside its consumer tests. Check that operations at a lower level preserve the promises of their containing contract. Check that each promotion cites the evidence in the promotion table.

## Pros and Cons of the Options

### A. Three levels per API surface

* Good, because callers can distinguish experimentation, integration trials and a compatibility commitment.
* Good, because an operation can progress through review without changing the maturity of an existing contract.
* Good, because it matches the most common practice for public APIs: Kubernetes and Google's API guidelines (AIP-181) use three levels.
* Bad, because exceptions at operation level must be documented.
* Bad, because maintainers need clear rules for moving from Beta to Stable.

### B. One level per gear build

* Good, because a single release label is cheap to maintain.
* Good, because the label is visible even before a consumer reads the API reference.
* Bad, because it cannot describe Stable v1 and Beta v2 in the same binary.
* Bad, because it can give callers of an established API the wrong expectation when the build also introduces work in development.

### C. Two levels per API

* Good, because Alpha and Stable make a simple compatibility boundary.
* Good, because many cloud APIs work this way (Azure `-preview` api-versions, Microsoft Graph `/beta`).
* Bad, because integrators lose the signal that a contract is ready for external trials.
* Bad, because consumers may need to ask the owner which Alpha APIs are ready for a real integration.

## More Information

[Kubernetes API versioning](https://kubernetes.io/docs/reference/using-api/#api-versioning) · [Google AIP-181: Stability levels](https://google.aip.dev/181) · [OpenTelemetry versioning and stability](https://opentelemetry.io/docs/specs/otel/versioning-and-stability/) · [OpenFeature specification status](https://openfeature.dev/specification/) · [API maturity industry survey](api-maturity-industry-survey.md)

## Traceability

[Versioning guidelines](../../../guidelines/VERSIONING.md)

Related decisions: [api version identifier](0008-api-version-identifier.md) · [api compatibility](0009-api-compatibility.md) · [api maturity markers](0010-api-maturity-markers.md) · [api non-stable access](0011-api-non-stable-access.md) · [api deprecation and removal](0012-api-deprecation-removal.md) · [gts maturity](0013-gts-maturity.md).
