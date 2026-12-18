---
description: "For Gears: declare API maturity once on the contract and derive every marker a client sees."
status: proposed
date: 2026-12-14
---

# Declare API maturity once and derive the markers clients see


<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [1. Declare the level on the contract](#1-declare-the-level-on-the-contract)
  - [2. OpenAPI markers](#2-openapi-markers)
  - [3. Rust SDK markers](#3-rust-sdk-markers)
  - [4. gRPC markers](#4-grpc-markers)
  - [5. Response header](#5-response-header)
  - [6. Where a client looks](#6-where-a-client-looks)
  - [7. Introduce a new Alpha or Beta API](#7-introduce-a-new-alpha-or-beta-api)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [A. Declare once in code, derive every marker](#a-declare-once-in-code-derive-every-marker)
  - [B. Label each place by hand](#b-label-each-place-by-hand)
  - [C. Keep levels in a separate per-gear manifest](#c-keep-levels-in-a-separate-per-gear-manifest)
  - [D. Also return the level in a response header](#d-also-return-the-level-in-a-response-header)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-adr-api-maturity-markers`

## Context and Problem Statement

[ADR 0007](0007-api-maturity-levels.md) gives each API surface a level, and [ADR 0008](0008-api-version-identifier.md) keeps it out of the identifier. A client meets the surface in the OpenAPI document, the Rust SDK, the gRPC projection and the reference docs. [ADR 0009](0009-api-compatibility.md) needs the level in the OpenAPI document for its gate. How should the level reach all of these places, so that clients, tools and checks see the same value?

## Decision Drivers

- One source of truth for the level of each surface.
- A client sees the level in the docs and tools it already uses.
- Existing tools read the level without a new checker.
- Existing contracts keep working without edits.
- Logs, gateways and clients can see non-Stable traffic at run time.

## Considered Options

* **A. Declare once in code, derive every marker**
* **B. Label each place by hand**
* **C. Keep levels in a separate per-gear manifest**
* **D. Also return the level in a response header**

## Decision Outcome

Chosen options: "A. Declare once in code, derive every marker", together with "D. Also return the level in a response header". The ToolKit already generates the OpenAPI document, the routes and the SDK traits from the contract declaration, so adding the level there means every marker is generated from one value and cannot drift. The header is derived from the same value and makes non-Stable traffic visible at run time, where the URL does not show it ([ADR 0008](0008-api-version-identifier.md#what-clients-lose-and-how-it-is-covered)).

### 1. Declare the level on the contract

Add a `maturity` argument to `#[toolkit::contract]` and a `#[toolkit::maturity(..)]` attribute for methods:

```rust
#[toolkit::contract(gear = "billing", version = "v2", maturity = "beta")]
pub trait PaymentApiV2: Send + Sync {
    async fn charge(&self, ctx: &SecurityContext, req: ChargeRequest)
        -> Result<Payment, PaymentError>;

    /// New operation, still being shaped.
    #[toolkit::maturity(alpha)]
    async fn split_charge(&self, ctx: &SecurityContext, req: SplitRequest)
        -> Result<Vec<Payment>, PaymentError> {
        /* default body: report the operation as unimplemented */
    }
}
```

- The values are `alpha`, `beta` and `stable`. They map to a `toolkit::api::ApiMaturity` enum.
- An omitted `maturity` means `stable`. Every existing contract is already guarded as Stable by the `oasdiff` gate, so nothing changes for them.
- A method can be at a lower level than its contract, never a higher one. The macro rejects `#[toolkit::maturity(stable)]` inside a `beta` contract, as [ADR 0007](0007-api-maturity-levels.md#operations-inside-a-contract) requires.
- An Alpha method in an existing trait must have a default body. The contract versioning ADR already requires this for additive methods. It keeps implementors compiling whether or not Alpha items are enabled ([ADR 0011](0011-api-non-stable-access.md)).
- `#[toolkit::contract]` implements a `ContractMaturity` trait next to `ContractVersion`, so projections and checks read the level from the type.
- Outside a `#[toolkit::contract]` trait, `#[toolkit::maturity(..)]` also marks plain SDK traits, REST projection methods, the gear's `impl` methods and DTOs. For `alpha` it then needs `gear = "…"` (§7).
- The gRPC projection inherits the level of its base contract (§4).
- Routes written by hand use `OperationBuilder::maturity(ApiMaturity::Beta)`. The default is `Stable`.

### 2. OpenAPI markers

Each generated operation carries two extensions and a description banner. `x-stability-level` and the banner come from `ApiMaturity`; `x-gear-maturity` comes from the gear's project level in `gear.gdl`:

```yaml
paths:
  /billing/v2/payments:
    post:
      operationId: payment_api_v2_rest_charge
      summary: Create a payment
      description: |
        **Beta.** Does not change in place; likely replaced by a Stable contract in the next major.
        Known gaps: refunds are not yet exposed.
      x-gear-maturity: graduated
      x-stability-level: beta
```

| `ApiMaturity` | `x-stability-level` | Banner |
|---|---|---|
| Alpha | `alpha` | `**Alpha.** Can change or disappear in any release.` |
| Beta | `beta` | `**Beta.** Does not change in place; likely replaced by a Stable contract in the next major.` |
| Stable | `stable` | none |
| none: unlevelled API of a Sandbox gear | `alpha` | `**Sandbox gear.** No compatibility promise. Can change or disappear in any release.` |

- `x-stability-level` carries the API level. Its name and values are oasdiff's vocabulary, so the gate in [ADR 0009](0009-api-compatibility.md) needs no custom checker. The name cannot change: oasdiff reads exactly this key. oasdiff's `draft` and `alpha` values behave identically, and Gears emits `alpha`.
- `x-gear-maturity` carries the gear's project level: `sandbox`, `incubating` or `graduated` ([ADR 0002](0002-maturity-names.md)). Every operation has it, so a client generator, a gateway or Gearbox can tell a Sandbox gear's API apart without reading `gear.gdl`. It describes the gear, never the operation.
- The banners state only the promise to clients. Whether a deployment serves the operation is an operator matter, so it is not in the public docs.
- The banner is there because Swagger UI and most viewers do not show vendor extensions. It is prepended to the author's description, which keeps the "known gaps" text.
- `deprecated: true` keeps its own meaning ([ADR 0012](0012-api-deprecation-removal.md)). A deprecated Stable operation shows `x-stability-level: stable` and `deprecated: true`.
- `info.version` remains the document version. The contract major stays in the path ([ADR 0008](0008-api-version-identifier.md)).
- The spec generator (`make openapi`) enables Alpha operations, so the committed `docs/api/api.json` lists every operation with its marker, even ones a default deployment does not serve.

### 3. Rust SDK markers

- The macro adds a rustdoc line to the trait and to each method whose level differs from its contract, for example `**Maturity: Beta.** See API maturity`, linking to the published policy. The level shows on docs.rs and in IDE hovers.
- Alpha items also carry `#[cfg_attr(docsrs, doc(cfg(gears_alpha_api = "<gear>")))]`, so docs.rs shows which `cfg` enables them ([ADR 0011](0011-api-non-stable-access.md)).

### 4. gRPC markers

The gRPC projection inherits the level from its base contract. The package keeps the major only (`billing.v2`). Generated `.proto` files carry the level as a leading comment on the service and on each RPC at a lower level.

### 5. Response header

Every response from an Alpha or Beta operation carries the level:

```http
HTTP/1.1 200 OK
Gears-API-Level: beta
```

- The values are `alpha` and `beta`, plus `sandbox` for every unlevelled operation of a Sandbox gear ([ADR 0007](0007-api-maturity-levels.md#recommendation-api-levels-start-at-incubating)). A Stable operation sends no header, so its absence means Stable.
- The header is on every response the operation produces, including errors. An operation that is not served returns `404` without it ([ADR 0011](0011-api-non-stable-access.md)).
- The generated route layer adds it from `ApiMaturity`, so authors never set it by hand. Routes written by hand get it from `OperationBuilder::maturity`.
- ToolKit lists it in `Access-Control-Expose-Headers`, so browser clients can read it.
- gRPC responses carry the same value as `gears-api-level` response metadata.
- The header informs. It never grants access: whether an operation is served is decided by the deployment ([ADR 0011](0011-api-non-stable-access.md)).
- A deprecated operation also sends the `Deprecation` header ([ADR 0012](0012-api-deprecation-removal.md#5-response-headers)).

### 6. Where a client looks

| Client | Where the level shows |
|---|---|
| REST, reading docs | Description banner in Swagger UI and the reference docs |
| REST, generating a client or running a gateway | `x-stability-level` and `x-gear-maturity` in `docs/api/api.json` |
| Rust SDK user | rustdoc banner on docs.rs and in the IDE; Alpha items do not compile without the `cfg` |
| gRPC user | Leading comment in the `.proto` file |
| Gearbox catalogue | `x-stability-level`, and `gear.gdl` for the project level |
| Logs, gateways, running clients | `Gears-API-Level` response header (REST), `gears-api-level` metadata (gRPC) |

### 7. Introduce a new Alpha or Beta API

Gears defines APIs in two ways, and the level is marked differently in each:

- **Contract-based:** a `#[toolkit::contract]` trait in the SDK crate, a `#[toolkit::rest_contract]` projection that generates the routes and the REST client, and the gear's `impl` of the trait. A few system gears use it.
- **Hand-written:** a plain `#[async_trait]` trait in the SDK crate for ClientHub callers, and REST routes registered with `OperationBuilder` in `src/api/rest/routes.rs`, each calling an axum handler. Most gears use it.

Where to put the level:

| Place | Alpha | Beta |
|---|---|---|
| Method in a `#[toolkit::contract]` trait | `#[toolkit::maturity(alpha)]` + default body | `#[toolkit::maturity(beta)]` + default body |
| Method in a plain SDK trait | `#[toolkit::maturity(alpha, gear = "<gear>")]` + default body | `#[toolkit::maturity(beta)]` + default body |
| Method in a `#[toolkit::rest_contract]` projection | `#[toolkit::maturity(alpha, gear = "<gear>")]` | `#[toolkit::maturity(beta)]` |
| The gear's `impl` of that method | `#[toolkit::maturity(alpha, gear = "<gear>")]` | nothing |
| DTOs used only by the new API | `#[toolkit::maturity(alpha, gear = "<gear>")]` | nothing |
| `OperationBuilder` route | `.maturity(ApiMaturity::Alpha)` | `.maturity(ApiMaturity::Beta)` |
| axum handler and the route registration | compiled out together with the route (example below) | nothing |
| Generated routes, OpenAPI, header, `.proto` | nothing: derived | nothing: derived |

- `#[toolkit::maturity(alpha, ..)]` expands to `#[cfg(any(gears_alpha_api = "all", gears_alpha_api = "<gear>"))]`, the `docsrs` hint and the doc banner. Outside a `#[toolkit::contract]` trait it needs `gear = "…"`, because a `cfg` value must be a literal written at the use site. `beta` only adds the doc banner: Beta code is always compiled.
- Every piece that refers to an Alpha item must be compiled out with it, or the build without the `cfg` fails. That is why the `impl`, the projection method, the handler and the DTOs carry the attribute too.
- The projection method repeats the level of the base method, and the generated coverage test checks that the two match.

**Hand-written example: a new Alpha endpoint in `file-parser`.**

```rust
// file-parser-sdk/src/client.rs: Rust API for ClientHub callers
#[async_trait]
pub trait FileParserClientV1: Send + Sync {
    async fn parse_local(&self, /* … */) -> Result<ParsedDocument, FileParserError>; // Stable

    #[toolkit::maturity(alpha, gear = "file-parser")]
    async fn parse_batch(&self, ctx: &SecurityContext, req: ParseBatchRequest)
        -> Result<ParseBatchResponse, FileParserError> {
        /* default body: report the operation as unimplemented */
    }
}

#[toolkit::maturity(alpha, gear = "file-parser")]
pub struct ParseBatchRequest { /* … */ }        // also ParseBatchResponse

// file-parser/src/domain/local_client.rs: the gear's implementation
#[async_trait]
impl FileParserClientV1 for FileParserLocalClient {
    #[toolkit::maturity(alpha, gear = "file-parser")]
    async fn parse_batch(&self, ctx: &SecurityContext, req: ParseBatchRequest)
        -> Result<ParseBatchResponse, FileParserError> {
        self.service.parse_batch(ctx, req).await
    }
}

// file-parser/src/api/rest/routes.rs: REST endpoint
pub fn register_routes(mut router: Router, openapi: &dyn OpenApiRegistry, /* … */) -> Router {
    // … existing Stable routes, unchanged …

    #[cfg(any(gears_alpha_api = "all", gears_alpha_api = "file-parser"))]
    { router = alpha::register(router, openapi); }
    router
}

#[toolkit::maturity(alpha, gear = "file-parser")]
mod alpha {
    pub(super) fn register(router: Router, openapi: &dyn OpenApiRegistry) -> Router {
        OperationBuilder::post("/file-parser/v1/parse-batch")
            .operation_id("file_parser.parse_batch")
            .maturity(ApiMaturity::Alpha)        // markers, header, 404 until enabled
            .summary("Parse several files in one call")
            .tag("File Parser")
            .authenticated()
            .handler(parse_batch)
            .json_request::<ParseBatchRequest>(openapi, "Files to parse")
            .json_response_with_schema::<ParseBatchResponse>(openapi, StatusCode::OK, "Parsed files")
            .standard_errors(openapi)
            .register(router, openapi)
    }

    async fn parse_batch(/* axum extractors */) -> ApiResult<Json<ParseBatchResponse>> {
        /* call the domain service, as any handler does */
    }
}
```

The registration call uses a plain `#[cfg]`, because Rust allows attribute macros on items but not on statements. For Beta, drop the `cfg` and the module, and use `.maturity(ApiMaturity::Beta)`. The handler and `impl` stay unmarked.

**Contract-based example: a new Alpha operation in `authz-resolver`.**

```rust
// authz-resolver-sdk/src/api.rs
#[toolkit::contract(gear = "authz-resolver", version = "v1")]
pub trait AuthZResolverApi: Send + Sync {
    // … Stable methods …
    #[toolkit::maturity(alpha)]                     // gear taken from the contract
    async fn explain(&self, ctx: PlatformSecurityContext, req: ExplainRequest)
        -> Result<ExplainResponse, CanonicalError> {
        /* default body: report the operation as unimplemented */
    }
}

// authz-resolver-sdk/src/rest.rs
#[toolkit::rest_contract(base_path = "/authz-resolver/v1")]
pub trait AuthZResolverApiRest: AuthZResolverApi {
    #[post("/explain")]
    #[toolkit::maturity(alpha, gear = "authz-resolver")]
    async fn explain(&self, ctx: PlatformSecurityContext, req: ExplainRequest)
        -> Result<ExplainResponse, CanonicalError>;
}

// authz-resolver/src/…: the gear's impl gets the same attribute; routes are generated
```

A new contract major sets the level once, for example `#[toolkit::contract(gear = "billing", version = "v3", maturity = "alpha")]`. Every method in it is Alpha. Its projection trait and `impl` then carry `#[toolkit::maturity(alpha, gear = "billing")]` on the trait or `impl` block as a whole.

What follows from the markers, with no further work by the author:

| | New Alpha API | New Beta API |
|---|---|---|
| Rust SDK | Compiled only with `--cfg gears_alpha_api="billing"` (or `"all"`); `**Maturity: Alpha.**` doc line | Always compiled and covered by Cargo SemVer; `**Maturity: Beta.**` doc line |
| OpenAPI (`make openapi`) | Operation listed with `x-stability-level: alpha` and the Alpha banner | Same with `beta` |
| CI (`oasdiff`, [ADR 0009](0009-api-compatibility.md)) | Adding the operation passes. Later breaks pass | Adding the operation passes. Later in-place breaks fail |
| `cargo gears` ([ADR 0005](0005-maturity-version-constraints.md)) | Allowed in any crate version | Allowed in any crate version |
| Crate version (release-plz) | From the `feat:` commit: `0.0.5 → 0.0.6`, `0.1.2 → 0.1.3`, `1.2.3 → 1.3.0` | The same |
| Serving ([ADR 0011](0011-api-non-stable-access.md)) | `404` until the deployment sets the operation or contract to `alpha` and the binary has the `cfg` | `404` until the deployment sets the operation or contract to `beta` |
| Responses | `Gears-API-Level: alpha` | `Gears-API-Level: beta` |

To promote the API later, change the value in every place from the table above: drop `#[toolkit::maturity(..)]` or set it to `beta`, change the contract's `maturity` argument, or change `.maturity(..)` on the builder. The path, the trait name and the `operationId` stay the same, so clients change nothing. Promoting Alpha to Beta or Stable makes the Rust item compile without the `cfg`, a Rust addition that release-plz bumps as in the table. Promoting to Stable also removes the `Gears-API-Level` header and makes the operation served by default.

### Consequences

- Contract owners declare a level in one place, and docs, OpenAPI, SDK, gRPC and CI follow from it.
- Every existing contract stays Stable and generates the same spec, apart from `x-stability-level: stable` on each operation. Stable responses are unchanged.
- Operators can count Alpha and Beta calls from access logs, with no knowledge of the OpenAPI document.
- ToolKit work: the `maturity` argument, the `#[toolkit::maturity]` attribute for contract and non-contract items (with `gear` for Alpha), `ApiMaturity`, `ContractMaturity`, `OperationBuilder::maturity`, the `x-stability-level` and `x-gear-maturity` extensions, the description and rustdoc banners, the `.proto` comments, and the `Gears-API-Level` header and gRPC metadata.

### Confirmation

- trybuild tests: a method above its contract's level fails to compile, an Alpha method without a default body fails to compile, and `#[toolkit::maturity(alpha)]` outside a contract without `gear` fails to compile.
- The `rest_contract` coverage test fails when a projection method's level differs from its base method.
- An `openapi_registry` unit test checks the mapping table in §2 for all three levels.
- An integration test checks that Alpha and Beta responses, including error responses, carry `Gears-API-Level`, and that Stable responses do not.

## Pros and Cons of the Options

### A. Declare once in code, derive every marker

* Good, because the docs, OpenAPI, SDK and gRPC levels cannot disagree.
* Good, because oasdiff and the reference docs read the level with little new tooling.
* Good, because existing contracts default to Stable and need no change.
* Bad, because it needs ToolKit macro and registry changes before any gear can declare a level.

### B. Label each place by hand

Prose labels in the docs, OpenAPI descriptions and SDK doc comments.

* Good, because it needs no ToolKit change.
* Bad, because the labels drift and nothing checks them.
* Bad, because oasdiff keeps treating every operation as Stable, so Beta breaks look identical to Stable breaks.

### C. Keep levels in a separate per-gear manifest

A file such as `gear.gdl` lists each surface and its level.

* Good, because Gearbox can read levels without parsing OpenAPI.
* Good, because levels can change without a code change.
* Bad, because it is a second source of truth next to the contract declaration, the same problem [ADR 0013](0013-gts-maturity.md) avoids for schemas.
* Bad, because the macros and the spec generator would have to load the manifest to emit markers and gate routes.

### D. Also return the level in a response header

`Gears-API-Level: beta` on every response from a non-Stable operation. The [industry survey](api-maturity-industry-survey.md#summary-by-category) finds a level header only in Docker (`Docker-Experimental` on `/_ping`); Kubernetes returns a `Warning` header for deprecated versions. Chosen together with A.

* Good, because logs, gateways and client SDKs can see and count non-Stable traffic at run time.
* Good, because it covers what a level in the URL would show, without changing the path.
* Good, because Stable responses are unchanged.
* Bad, because it adds bytes to every non-Stable response for a fact that is fixed per operation.
* Bad, because few projects do it, so client tools will not read it by default.

## More Information

[ToolKit contract versioning](../../arch/toolkit-contract-binding/ADR/0007-cpt-cf-binding-adr-contract-versioning.md) · [oasdiff](https://github.com/oasdiff/oasdiff) (`x-stability-level`) · [API maturity industry survey](api-maturity-industry-survey.md)

## Traceability

[Versioning guidelines](../../../guidelines/VERSIONING.md)

Related decisions: [api maturity levels](0007-api-maturity-levels.md) · [api compatibility](0009-api-compatibility.md) · [api non-stable access](0011-api-non-stable-access.md).
