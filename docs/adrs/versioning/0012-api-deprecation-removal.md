---
description: "For Gears: mark deprecated APIs in the spec and the SDK, and remove them only in a breaking release of the crate."
status: proposed
date: 2026-12-17
---

# Mark deprecated APIs where clients look, and remove them only in a breaking release


<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [1. Removal per level](#1-removal-per-level)
  - [2. How to deprecate](#2-how-to-deprecate)
  - [3. How long a deprecated API is served](#3-how-long-a-deprecated-api-is-served)
  - [4. How to remove](#4-how-to-remove)
  - [5. Response headers](#5-response-headers)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [A. Markers in spec and SDK; removal tied to a breaking release and the support table](#a-markers-in-spec-and-sdk-removal-tied-to-a-breaking-release-and-the-support-table)
  - [B. Fixed deprecation periods](#b-fixed-deprecation-periods)
  - [C. Also send Deprecation and Sunset response headers](#c-also-send-deprecation-and-sunset-response-headers)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-adr-api-deprecation`

## Context and Problem Statement

A contract or operation is eventually replaced. [ADR 0007](0007-api-maturity-levels.md) says when each level may be removed, and [ADR 0009](0009-api-compatibility.md) says a removal is a breaking change. How does a client learn that an API is going away, and when may the owner remove it?

## Decision Drivers

- A client sees a deprecation in the docs and tools it already uses, before the removal ships.
- Removal follows Cargo: a client that does not take a breaking release keeps the API.
- No time-based promise that Gears cannot keep. The support table sets dates ([ADR 0014](0014-release-line-support.md)).
- Deprecation is separate from maturity.
- A running client, gateway or log sees a deprecation, not only a developer reading docs.

## Considered Options

* **A. Markers in spec and SDK; removal tied to a breaking release and the support table**
* **B. Fixed deprecation periods**
* **C. Also send Deprecation and Sunset response headers**

## Decision Outcome

Chosen options: "A. Markers in spec and SDK; removal tied to a breaking release and the support table", together with "C. Also send Deprecation and Sunset response headers". A reuses the standard OpenAPI and Rust markers, and Cargo plus the support table already decide how long a client keeps an API. C uses two IETF standards to tell running clients too. `Sunset` is sent only when the owner has announced a date, so Gears still sets no fixed period.

### 1. Removal per level

These rules apply to every API with a level. The unlevelled APIs of a Sandbox gear ([ADR 0007](0007-api-maturity-levels.md#recommendation-api-levels-start-at-incubating)): change or remove them in any release with a changelog note; deprecation markers are optional. Its Rust crates still take a breaking version for a Rust break.

| Level | Deprecate first? | When it can be removed |
|---|---|---|
| Alpha | No. Note the removal in the changelog | In any release |
| Beta | Recommended, naming the replacement | In a breaking release of the crate (a major in `x.y.z`, a minor in `0.y.z`), once promoted or replaced. A deployment may stop serving it earlier ([ADR 0011](0011-api-non-stable-access.md)) |
| Stable | Yes, in a release before the one that removes it, naming the replacement | Never within a contract major. The whole major is removed in a breaking release of the crate, after its replacement is Stable |

Grouping removals into a planned major is recommended ([ADR 0004](0004-crate-versions.md#grouping-breaking-changes-into-a-planned-major)).

### 2. How to deprecate

Deprecation is a compatible change, so it ships in any release.

| Where | Marker |
|---|---|
| Contract declaration | `#[toolkit::deprecated(since = "1.4.0", date = "2026-12-17", note = "use PaymentApiV3")]` on the trait or method. `since` is the crate version, `date` the deprecation date for the header, and optional `sunset` and `link` feed §5 |
| OpenAPI | `deprecated: true` on each operation, and a description banner naming the replacement. `x-stability-level` keeps the level ([ADR 0010](0010-api-maturity-markers.md)) |
| Rust SDK | The attribute emits `#[deprecated(since, note)]`, so `cargo build` warns every caller. `since` stays a crate version, because Clippy's `deprecated_semver` lint rejects a date there |
| gRPC | `option deprecated = true;` on the service or RPC |
| Responses | `Deprecation`, `Link` and optionally `Sunset` headers (§5) |
| Changelog | A `Deprecated` entry naming the replacement and the gear's next-major tracking issue |

Deprecation never changes the level. A deprecated Stable major stays Stable until it is removed.

### 3. How long a deprecated API is served

- Gears sets no fixed period. A crate line that ships an API keeps it, so a client keeps it for as long as that line is supported ([ADR 0014](0014-release-line-support.md)).
- A Stable contract major stays in every crate line that shipped it. Removing it from `main` affects only the next breaking release.
- An owner may promise more in the gear's `gear.gdl` support entries, never less.

### 4. How to remove

- Remove the operation or contract in a breaking release of the crate. `cargo-semver-checks` detects the Rust removal, and `oasdiff` reports the REST removal.
- A Beta removal needs the `breaking-api-acknowledged` label ([ADR 0009](0009-api-compatibility.md)).
- The changelog lists the removal under `Removed` and names the replacement.

### 5. Response headers

Every response from a deprecated operation, or from any operation of a deprecated contract major, carries:

```http
HTTP/1.1 200 OK
Deprecation: @1797465600
Link: <https://docs.example.com/billing/v3-migration>; rel="deprecation"
Sunset: Wed, 30 Jun 2027 00:00:00 GMT
```

- **`Deprecation`** ([RFC 9745](https://www.rfc-editor.org/rfc/rfc9745)) carries the `date` from the attribute as a Unix timestamp. A date in the future means the operation will be deprecated then.
- **`Link` with `rel="deprecation"`** (RFC 9745) points to the `link` from the attribute, or to the gear's reference docs when it is omitted.
- **`Sunset`** ([RFC 8594](https://www.rfc-editor.org/rfc/rfc8594)) is sent only when the owner set `sunset`. The date is never earlier than the support-table end date of any supported line that ships the operation ([ADR 0014](0014-release-line-support.md)). Without an announced date there is no `Sunset` header.
- The headers are on every response the operation produces, including errors. ToolKit lists them in `Access-Control-Expose-Headers`.
- gRPC responses carry the same values as `deprecation`, `link` and `sunset` response metadata.
- A deprecated Alpha or Beta operation sends `Gears-API-Level` as well ([ADR 0010](0010-api-maturity-markers.md#5-response-header)).

### Consequences

- Clients see deprecations as compiler warnings, in Swagger UI, in the `.proto` files and in response headers at run time.
- A client that never takes a breaking release keeps every API for the life of its line.
- Operators and gateways can find callers of deprecated operations from access logs before a removal ships.
- ToolKit work: the `#[toolkit::deprecated]` attribute and an `OperationBuilder` deprecation setting, which does not exist today; `deprecated: true` and the banner in OpenAPI; `option deprecated` in generated `.proto` files; and the `Deprecation`, `Link` and `Sunset` headers and gRPC metadata.

### Confirmation

- An `openapi_registry` unit test checks that `#[toolkit::deprecated]` on a method produces `deprecated: true` and keeps `x-stability-level`.
- An integration test checks that a deprecated operation returns `Deprecation` and `Link` on success and error responses, returns `Sunset` only when one is set, and that other operations return none of them.
- Review checks that every Stable removal was deprecated in an earlier release and names its replacement.

## Pros and Cons of the Options

### A. Markers in spec and SDK; removal tied to a breaking release and the support table

* Good, because it uses markers that OpenAPI tools, Swagger UI, rustc and protoc already understand.
* Good, because Cargo and the support table already define how long a client keeps an API.
* Bad, because a running client sees no warning at run time.

### B. Fixed deprecation periods

Kubernetes: 12 months or 3 releases for GA, 9 months or 3 releases for Beta. Earlier drafts of this policy had T-12, T-6 and T-3 month milestones.

* Good, because a client can plan by date.
* Bad, because Gears cannot guarantee dates for every gear and vendor.
* Bad, because it duplicates the support table, and the two can disagree.

### C. Also send Deprecation and Sunset response headers

[RFC 9745](https://www.rfc-editor.org/rfc/rfc9745) `Deprecation` and [RFC 8594](https://www.rfc-editor.org/rfc/rfc8594) `Sunset`, as Kubernetes does with its `Warning` header.

Chosen together with A, with `Sunset` only when the owner announced a date.

* Good, because a running client, gateway or log sees the deprecation.
* Good, because the headers are standards and some clients already handle them.
* Bad, because `Sunset` needs a date, so most deprecations will not have one.
* Bad, because it needs ToolKit support on every deprecated route.

## More Information

[Kubernetes deprecation policy](https://kubernetes.io/docs/reference/using-api/deprecation-policy/) · [RFC 9745: Deprecation header](https://www.rfc-editor.org/rfc/rfc9745) · [RFC 8594: Sunset header](https://www.rfc-editor.org/rfc/rfc8594) · [OpenAPI `deprecated`](https://spec.openapis.org/oas/v3.1.0#operation-object)

## Traceability

[Versioning guidelines](../../../guidelines/VERSIONING.md)

Related decisions: [api maturity levels](0007-api-maturity-levels.md) · [api compatibility](0009-api-compatibility.md) · [crate versions](0004-crate-versions.md) · [release line support](0014-release-line-support.md).
