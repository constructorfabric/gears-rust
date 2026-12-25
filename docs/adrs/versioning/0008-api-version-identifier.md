---
description: "For Gears: keep the API version identifier major-only and record maturity beside it."
status: proposed
date: 2026-12-17
---

# Keep the API version identifier major-only


<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [The identifier](#the-identifier)
  - [When a new major is needed](#when-a-new-major-is-needed)
  - [What clients lose, and how it is covered](#what-clients-lose-and-how-it-is-covered)
  - [When this decision should be revisited](#when-this-decision-should-be-revisited)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [A. Major only; level as metadata](#a-major-only-level-as-metadata)
  - [B. Level and iteration in the path](#b-level-and-iteration-in-the-path)
  - [C. Channel in the path](#c-channel-in-the-path)
  - [D. Version in a header or query parameter](#d-version-in-a-header-or-query-parameter)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-adr-api-version-identifier`

## Context and Problem Statement

[ADR 0007](0007-api-maturity-levels.md) gives each contract a level: Alpha, Beta or Stable. A client names a contract by its identifier: the REST path segment (`/billing/v2`), the gRPC package (`billing.v2`) and the SDK trait suffix (`PaymentApiV2`). Should the identifier also carry the level, as in `/billing/v2beta1`?

## Decision Drivers

- Promotion from Beta to Stable should not force clients to change code when the contract did not change.
- One identifier should mean one compatibility line.
- An identifier must be able to hold operations at different levels ([ADR 0007](0007-api-maturity-levels.md#operations-inside-a-contract)).
- Keep the existing ToolKit binding rules: `version = "vN"`, the `base_path` segment, the trait's `V<N>` suffix and the gRPC package major move together.

## Considered Options

* **A. Major only; level as metadata**
* **B. Level and iteration in the path**
* **C. Channel in the path**
* **D. Version in a header or query parameter**

## Decision Outcome

Chosen option: "A. Major only; level as metadata", because a Beta contract becomes Stable without any client change, and one identifier can carry a Stable contract with Alpha operations inside it. This is the visibility-based strategy of Google's [AIP-185](https://google.aip.dev/185), and it is what the [ToolKit contract versioning ADR](../../arch/toolkit-contract-binding/ADR/0007-cpt-cf-binding-adr-contract-versioning.md) already requires.

### The identifier

- REST: `/{gear}/v{N}/...`, for example `/billing/v2/payments`. Never `/billing/v2beta1`, `/billing/v2-beta` or `/billing/beta/...`.
- gRPC: package `billing.v2`.
- Rust SDK: trait `PaymentApiV2`, declared with `version = "v2"`.
- The level is metadata beside the identifier, as [ADR 0010](0010-api-maturity-markers.md) specifies.
- A contract major is not a crate major. A crate can ship `/billing/v1` and `/billing/v2` together, and a crate major does not change the contract majors it ships.

### When a new major is needed

| Change | New contract major? |
|---|---|
| Promote Beta to Stable unchanged | No. Same identifier |
| Break a Stable contract | Yes |
| Change a Beta contract | Yes, as an Alpha major, or add Alpha operations to the existing one |
| Replace a Beta contract with a different Stable one | Yes |
| Break an Alpha contract or operation | No |
| Add an operation or an optional field | No ([ADR 0009](0009-api-compatibility.md)) |

### What clients lose, and how it is covered

The [industry survey](api-maturity-industry-survey.md#summary-by-category) finds the level in the URL in 14 of 30 projects, the most common single pattern. Option A gives up three things that a URL marker provides:

| Lost | How Gears covers it |
|---|---|
| The level is visible where the call is made | The SDK doc banner, the OpenAPI description banner, and the `Gears-API-Level` response header ([ADR 0010](0010-api-maturity-markers.md)) |
| A gateway or log can filter by level with a path rule | The `Gears-API-Level` response header and `x-stability-level` in the OpenAPI document ([ADR 0010](0010-api-maturity-markers.md)). A non-Stable operation is not served unless the deployer turns it on ([ADR 0011](0011-api-non-stable-access.md)) |
| Familiar to Kubernetes, Google Cloud and Microsoft Graph users | This ADR and the reference docs explain the choice |

### When this decision should be revisited

Option B fits when a Beta contract is supported for a long time next to its Stable successor, and the server converts between them, as Kubernetes does with storage versions and conversion webhooks. A Gears Beta contract is a temporary preview that is usually replaced in the next major, and ToolKit has no conversion layer, so option B would add cost without that benefit.

### Consequences

- Beta → Stable promotion changes no path, package or SDK trait. Beta integrators do nothing.
- A Beta change needs a new Alpha major or new Alpha operations, so contract majors can grow faster than in Kubernetes, which numbers Beta iterations (`v1beta2`).
- Tools and clients read the level from metadata, never from the identifier.

### Confirmation

- The `#[toolkit::contract]` macro rejects a `version` value other than `v<N>`, with a trybuild test. Today it checks only that the trait suffix, `version` and `base_path` agree, so this is ToolKit work.
- Review checks that a new contract major cites a row of the table above.

## Pros and Cons of the Options

### A. Major only; level as metadata

Google AIP-185 "visibility-based". Used by Twilio (`x-maturity`), Atlassian (`x-experimental`), Elasticsearch (`x-state`) and others in the survey.

* Good, because promotion changes nothing for clients.
* Good, because one identifier carries operations at different levels.
* Good, because it keeps the ToolKit binding rules unchanged.
* Bad, because the level is not visible in the request itself.
* Bad, because it is less familiar to Kubernetes users.

### B. Level and iteration in the path

Google AIP-185 "release-based": `/billing/v2beta1`, gRPC package `billing.v2beta1`. Used by Kubernetes, Istio and the Gateway API.

* Good, because the level is visible in every request and every stored reference.
* Good, because a client cannot use a Beta contract without naming it.
* Bad, because promotion changes the identifier, so every Beta integrator migrates even when nothing else changed.
* Bad, because old and new paths must be served side by side, which needs a conversion layer ToolKit does not have.
* Bad, because the ToolKit ties `version = "vN"`, the `base_path` segment, the trait's `V<N>` suffix and the gRPC package major together. A beta suffix needs new rules in all four.
* Bad, because a path cannot mark a single Alpha operation inside a Stable contract, so metadata is still needed.

Google calls release-based versioning "not commonly used for new services".

### C. Channel in the path

Google AIP-185 "channel-based": `/billing/v2alpha`, `/billing/v2beta`, `/billing/v2`, each channel updated in place. Similar to Microsoft Graph `/beta` and Dapr `/v1.0-alpha1/`.

* Good, because the level is visible and there is only one path per channel.
* Bad, because promotion still changes the identifier.
* Bad, because a Beta channel updated in place contradicts the frozen Beta of [ADR 0007](0007-api-maturity-levels.md#what-each-level-promises).

### D. Version in a header or query parameter

Azure `?api-version=2026-12-01-preview`, Stripe `Stripe-Version: 2026-12-01.preview`.

* Good, because a client pins a whole API surface by date.
* Bad, because it replaces major versions with date versions, a much larger change than this policy needs.
* Bad, because the version is invisible in the path, logs and SDK trait names.

## More Information

[Google AIP-185: API versioning](https://google.aip.dev/185) · [ToolKit contract versioning](../../arch/toolkit-contract-binding/ADR/0007-cpt-cf-binding-adr-contract-versioning.md) · [Kubernetes API versioning](https://kubernetes.io/docs/reference/using-api/#api-versioning) · [API maturity industry survey](api-maturity-industry-survey.md)

## Traceability

[Versioning guidelines](../../../guidelines/VERSIONING.md)

Related decisions: [api maturity levels](0007-api-maturity-levels.md) · [api maturity markers](0010-api-maturity-markers.md).
