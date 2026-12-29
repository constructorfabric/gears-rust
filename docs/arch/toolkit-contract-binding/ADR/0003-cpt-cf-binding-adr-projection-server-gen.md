---
status: accepted
date: 2026-06-02
---

# Extend Projection Traits to Generate Server Routes and Enforce Base-Projection Parity

> **Implementation:** `libs/toolkit-contract-macros/src/rest_contract.rs` (`generate_server_registration`, `generate_full_coverage_check`) and `projection.rs` (`build_delegation_body`); remaining gaps are listed in [Implementation status](#implementation-status-poc).

**ID**: `cpt-cf-binding-adr-projection-server-gen`

## Combined declaration and route exposure

The rules under [Decision Outcome](#decision-outcome) describe the separate
projection API. The combined form (#6467, #6850) adds the following rules. It
is opt-in and leaves standalone projections as they are.

1. **Authoring.** Keep a standalone projection or write the signature once
   with optional `rest(...)` on `#[toolkit::contract]`. The macro removes REST
   attributes from the base and emits the same two layers. This revisits the
   source syntax discussed in [ADR-0005](0005-cpt-cf-binding-adr-single-trait-unified.md).
   Adding inline HTTP metadata edits the SDK source. Authors who need an
   independently maintained projection can continue to use separate files.
2. **Server ownership.** One registrar owns the entire REST projection.
   Generated is the default. With `server = manual` the gear owns all handlers
   and OpenAPI registration. Both modes retain the HTTP binding and generated
   client. A gear can expose multiple contracts with different modes.
3. **Mounting routes.** Add `expose = [rest]` to `#[toolkit::provides]` to
   have the host call the projection's registrar. A registrar adds routes and
   their OpenAPI operations to the host. ToolKit generates it for a generated
   server. For a custom server the provider supplies it for the whole
   projection. Automatic mounting changes neither handler ownership nor the
   generated clients. It introduces no per-method hooks.
   Without `expose`, existing manual registration stays in effect.
   `transports = [local, rest]` alone never publishes an endpoint.

See [Resource Group provider example](../DESIGN.md#resource-group-provider-example)
for a gear that combines the two modes on one listener.

Keep existing per-method `#[server_manual]` users on the legacy path during
migration. Reject mixed ownership in the new form. Unsupported generated
methods fail compilation. A per-operation callback API would add a second
handler interface and still leave authors responsible for response semantics.
Splitting a published trait just to gain generation can also break external
implementations. Prefer a custom registrar in that case.

See the [SDK example](0004-cpt-cf-binding-adr-consumer-wiring.md#one-invoice-contract-from-sdk-to-provider)
and [registration and compatibility rules](../DESIGN.md#contract-authoring-and-publication).
The extension changes REST authoring and registration. The accepted gRPC
decision and existing standalone syntax remain in force.

**Where the registrar comes from.** With the SDK's `rest-server` feature a
generated server in the combined form implements `toolkit::api::RestRegistrar`
for `dyn Contract`, so exposure does not depend on module paths or re-exports.
`expose = [rest]` on a contract without it fails to compile and names both
remedies. A `server = manual` or standalone projection passes a function
instead: `rest_registrar = path::to::register`.

**What exposure leaves alone.** Hand-written `RestApiCapability` code runs on
the same router as before, so its layers cover the same routes. Only a
collision with an exposed contract stops the host. `server = manual` rejects
visibility and authentication markers, which only a generated route applies.
Standalone projections keep accepting them beside `#[server_manual]`.

### OData compatibility

**Decide per operation which queries the service supports.** Preserve the
published parameters, field restrictions, permissions and actual responses.
The SDK describes filtering, ordering, selection and paging independently.
The generated client encodes these options in either server mode. Generated
handlers use the shared HTTP extractor and register the operation's OpenAPI
metadata. The gear still owns authorization and expression evaluation.

Accepting `$select` alone proves nothing about the response. Resource Group
can return complete rows even when the caller supplies it. Model Registry
can return partial rows. For operations that actually select fields, offer
[consumer-defined result types](0004-cpt-cf-binding-adr-consumer-wiring.md#typed-field-selection)
alongside the full SDK method. Reuse the public response mapping for both
paths. Never infer selectable fields from database columns or filter metadata.

The first generator PR must exercise the [OData compatibility matrix](../DESIGN.md#odata-compatibility-matrix).
Keep the existing registrar for the whole REST projection until its HTTP
behavior, client decoding and OpenAPI match. This adds no third server mode.

### Compatibility boundary

**Preserve the client even when the provider owns HTTP.** A custom server
still needs the request encoding, response framing and retry policy in its
SDK. For example, the v1 payments feed must request multipart data and
report a failed open. Dropping its framing would silently select SSE.
Keep the framing on the HTTP projection and the fallible open on the base.
The combined syntax must express both without putting HTTP types on the
base trait. Streaming handlers remain custom.

**Preserve the wire contract when generating a route.** License Enforcement
needs a typed list query with both OData and an additional subtree flag.
Use the same filter and ordering metadata, pagination aliases, validation
and authorization as the existing routes. Treat failure to reproduce any
of these as a reason to keep the existing projection until it can migrate.

**Migrate independently.** Add the new form alongside the old one.
Move a working SDK in a separate change once both client and server pass
the [compatibility checks](../DESIGN.md#rest-compatibility-checks).
If a change cannot land compatibly, include the affected repository users
in the same PR. Preserve public consumers outside the repository through
compatible exports or the existing API. A repository-wide edit alone cannot
protect external users.

## Table of Contents

1. [Context and Problem Statement](#context-and-problem-statement)
2. [Decision Drivers](#decision-drivers)
3. [Considered Options](#considered-options)
4. [Decision Outcome](#decision-outcome)
5. [Pros and Cons of the Options](#pros-and-cons-of-the-options)
6. [More Information](#more-information)

## Context and Problem Statement

ADR-0001 introduced a two-layer architecture: a clean **base trait** (zero transport annotations)
and a **projection trait** (`*Rest`, `*Grpc`) that carries transport annotations and is processed
by `#[toolkit::rest_contract]`. The macro currently generates a REST client struct from the
projection. Two gaps remain unfixed.

**Gap 1 — no parity enforcement.** There is no compile-time guarantee that the projection trait
agrees with the base. A rename or new parameter on the base that is not propagated to the
projection silently creates a stale client — the old method signature is still compiled, the
mismatch is invisible until a runtime call fails.

Note that "parity" has two independent directions, and they are **not** equally desirable to
enforce:

* *No drift* — every projection method must exist on the base with the same signature. This is
  always wanted; a projection method that does not correspond to a base method is by definition a
  stale client.
* *Full coverage* — every base method must appear in the projection. This is **not** universally
  wanted. A projection is a transport surface, and an author may deliberately expose only part of
  the domain contract over REST. Enforcing it by default would be wrong.

The decision below closes the first direction unconditionally and makes the second opt-in. See
[Parity: what is enforced, and when](#parity-what-is-enforced-and-when).

**Gap 2 — two independent OpenAPI sources.** Server-side handler code (`routes.rs`,
`handlers.rs`) is written by hand against `OperationBuilder`, duplicating every path, HTTP verb,
and schema already declared in the projection. The macro generates an IR used for the client;
`OperationBuilder` is called separately for the server. The two are not structurally connected and
will drift.

This ADR decides how to close both gaps while keeping the two-layer design intact.

## Decision Drivers

* **Keep base trait clean** — the base trait is the domain interface; it must carry zero transport
  annotations. Authors and IDE users reading the base trait see only the domain contract.
* **Scale across multiple transports** — a contract may have both a REST and a gRPC projection;
  if annotations for all transports were placed on the base, every method would accumulate a stack
  of per-transport attributes. Each projection must remain a self-contained, transport-specific file.
* **Single OpenAPI source of truth** — the same IR that drives REST client generation must also
  drive server route generation; the two must share one definition and cannot diverge.
* **Parity enforced at compile time** — a method missing from the projection, or with a mismatched
  signature, must be caught at `cargo check`, not at runtime.
* **Zero migration cost** — existing projection traits must continue to compile unchanged; new
  features are additive.
* **Preserve the escape hatch** — ADR-0001 and ADR-0002 promise manual implementation as an
  opt-out; that promise is kept.
* **Preserve ADR-0002 scope** — the macro covers the same narrow REST subset; the annotation
  vocabulary grows only by the additions already anticipated in ADR-0002 § Phase 2.

## Considered Options

* **Option A**: Extend the `#[toolkit::rest_contract]` projection macro to (a) enforce method-set
  parity against the base at compile time and (b) additionally generate a server-side
  `register_<name>_routes()` function alongside the existing client struct.
* **Option B**: Collapse HTTP annotations onto the base trait; remove projection traits; a single
  `#[toolkit::contract]` macro generates client, server routes, and OpenAPI in one pass.
* **Option C**: Retain projection traits unchanged; commit an `openapi.json` per SDK crate; add a
  CI diff check that regenerates and compares it on every PR.

## Decision Outcome

Chosen option: **Option A — Extended projection macro.**

The `#[toolkit::rest_contract]` macro gains two new responsibilities while leaving the two-layer
design and the base trait untouched.

### 1. Compile-time base-projection parity check

The macro receives the projection trait token stream. It has access to the declared supertrait
bound (e.g., `: BillingApi`) and to the list of methods redeclared in the projection. It emits
a `const _` validation block that, for each method declared in the projection, verifies:

* The method name exists on the base trait (Rust enforces signature compatibility through the
  `: Base` supertrait; the macro's job is to catch the *coverage* direction).
* No extra methods exist in the projection that are absent from the base (those would generate
  unreachable client dispatch code).

A `#[rest_contract(require_full_coverage)]` opt-in causes the macro to also error when a method
exists on the base but is absent from the projection (i.e., no REST binding declared for it).
Without this flag the missing method is silently skipped (useful during incremental adoption).

### Parity: what is enforced, and when

As built, the no-drift direction is enforced by the **delegating default methods** the macro
installs on the projection trait, not by the separate `const _` blocks sketched above. Each
projection method's body becomes `<Self as Base>::method(self, args…).await`
(`projection.rs::build_delegation_body`), so name and signature agreement is checked by ordinary
name resolution and type checking when the projection trait itself compiles — no feature flag, no
test run.

| Property | How | When |
|---|---|---|
| Projection method exists on the base | `E0576` — the delegating body cannot resolve the name | always, at `cargo check` |
| Projection signature matches the base | `E0308` from the delegation call | always, at `cargo check` |
| Every base method has a REST binding | `E0046` on the generated client `impl` | only with `rest-client` |
| ↳ same, without `rest-client` | `validate_http_binding` against the base `Contract` IR | opt-in: `require_full_coverage` (a generated `#[test]`), or at startup via `#[toolkit::provides]` |
| Contract `version` matches the `base_path` version segment | `version_matches_base_path` | opt-in, same generated test |
| Duplicate `(verb, path)` in one projection | macro error | always |

The practical consequence: **partial projections are the default and compile fine.** A gear that
exposes three of its five contract methods over REST needs no flag and gets no warning. Only an
author who wants the stricter guarantee opts in.

### Reshaping and aggregation live above the projection

A projection method is a strict 1:1 delegation to a base method. Three properties make this
binding, and they are worth stating because they rule out a shape people reasonably expect:

* A projection method whose name is absent from the base fails with `E0576`.
* Every projection method must carry an HTTP verb attribute, so a non-transport helper cannot be
  declared on the projection at all.
* An author-written default body on a projection method is **discarded** — the parser reads it only
  as a presence flag and the macro overwrites it with the delegation.

So a method that combines two contract operations, renames one, or reshapes its arguments cannot be
a projection method. That is deliberate: such a method is not a wire operation, and it should not
appear in `HttpBindingIr`, the OpenAPI document, or the generated routes.

The place for it is **above** the generated client — an extension trait over the base contract:

```rust
#[async_trait]
pub trait BillingApiExt: BillingApi {
    /// Convenience: charge, then fetch the resulting invoice.
    async fn charge_and_fetch(&self, ctx: SecurityContext, req: ChargeRequest)
        -> Result<Invoice, CanonicalError>
    {
        let resp = self.charge(ctx.clone(), req).await?;
        self.get_invoice(ctx, &resp.invoice_id).await
    }
}
impl<T: BillingApi + ?Sized> BillingApiExt for T {}
```

Because it is blanket-implemented over the base trait, it composes identically over the local
in-process impl, the generated REST client, and the directory-resolving client. It is also
invisible to `require_full_coverage`, so opting into strict coverage does not conflict with
shipping convenience APIs.

### 2. Server-side `register_<name>_routes()` generation

From the same IR pass that builds `HttpBindingIr` for the client, the macro additionally emits:

```rust
/// Register all `BillingApi` REST routes on the given router.
pub fn register_billing_api_routes(
    router: axum::Router,
    openapi: &dyn toolkit::openapi::OpenApiRegistry,
    service: std::sync::Arc<dyn BillingApi>,
) -> axum::Router { /* generated OperationBuilder calls */ }
```

This function is the drop-in replacement for the hand-written `routes.rs`. The same IR that
produces the client's URL template and method verb drives the `OperationBuilder` call sequence.

### Before / After

> Illustrative. For the names and defaults the macro uses today, see
> [Implementation status](#implementation-status-poc).

**Before (current state):**

```rust
// base trait — clean; zero annotations
#[toolkit::contract(module = "billing", version = "v1")]
pub trait BillingApi: Send + Sync {
    /// Charge a payment method.
    #[idempotency(NonIdempotentWrite)]
    async fn charge(
        &self, req: ChargeRequest, #[secctx] ctx: SecurityContext,
    ) -> Result<ChargeResponse, BillingError>;
}

// projection — generates client only; no parity check; no server routes
#[toolkit::rest_contract(base_path = "/billing/v1")]
pub trait BillingApiRest: BillingApi {
    #[post("/payments/charge")]
    async fn charge(
        &self, req: ChargeRequest, #[secctx] ctx: SecurityContext,
    ) -> Result<ChargeResponse, BillingError>;
}

// routes.rs — hand-written; independently duplicates path and schema
pub fn routes(service: Arc<dyn BillingApi>) -> Router {
    OperationBuilder::new()
        .post("/billing/v1/payments/charge")
        .summary("Charge a payment method")
        // ... 25 more lines, maintained manually
        .build(handler, service)
}
```

**After (extended projection):**

```rust
// base trait — UNCHANGED; still zero transport annotations
#[toolkit::contract(module = "billing", version = "v1")]
pub trait BillingApi: Send + Sync {
    /// Charge a payment method.
    #[idempotency(NonIdempotentWrite)]
    async fn charge(
        &self, req: ChargeRequest, #[secctx] ctx: SecurityContext,
    ) -> Result<ChargeResponse, BillingError>;
}

// projection — generates client AND register_billing_api_routes()
// compile error if method absent from base or signature mismatches
#[toolkit::rest_contract(base_path = "/billing/v1", require_full_coverage)]
pub trait BillingApiRest: BillingApi {
    /// Charge a payment method.
    /// Creates a new payment in `pending` status and returns its identifier.
    #[post("/payments/charge")]
    #[rest(status = 201, tag = "payments")]
    async fn charge(
        &self, req: ChargeRequest, #[secctx] ctx: SecurityContext,
    ) -> Result<ChargeResponse, BillingError>;
}

// routes.rs — DELETED; register_billing_api_routes() is now generated
```

### Metadata resolution for generated `OperationBuilder` calls

> Original design. As built, doc comments are used only with `openapi_docs`,
> operation IDs default to `<trait_snake>_<method>`, and there is no
> `license` override; see [Implementation status](#implementation-status-poc).

| `OperationBuilder` field | Source (in priority order) |
|--------------------------|----------------------------|
| `summary` | First line of the projection method's `///` doc-comment |
| `description` | Remaining lines of the projection method's `///` doc-comment |
| `operation_id` | `"<module>.<method_name>"` |
| `tag` | `#[rest(tag = "…")]`, or default `"<Module>"` |
| `.authenticated()` | Always emitted when a `#[secctx]` parameter is present |
| `.path_param(…)` | One call per `#[path]`-annotated parameter |
| `.query_param(…)` | One call per `#[query]`-annotated parameter (scalar / flat-struct; as built, at most one flat struct per generated route, see [Implementation status](#implementation-status-poc)) |
| Request body | `.json_request::<ReqType>()` when a Body binding exists |
| Success response | `.json_response_with_schema::<OkType>()`, overrideable with `#[rest(status = N)]` |
| Error responses | `.standard_errors()` always — mirrors `ContractError → Problem Details` |
| SSE response | `.sse_json::<ItemType>()` when `#[streaming]` is present |
| License | `.no_license_required()` default; `#[rest(license = "…")]` override |

Doc-comments on projection methods are optional. When absent the macro synthesizes a summary from
the method name (e.g., `charge` → `"Charge"`). Authors who want richer OpenAPI descriptions add
`///` lines to the projection method; these supplement, not replace, the base trait's doc-comments
which remain the canonical domain documentation.

### gRPC projection — unchanged, still additive

Adding gRPC means adding a separate `BillingApiGrpc` projection processed by
`#[toolkit::grpc_contract]`. Each projection is a self-contained file with only its own transport's
annotations. No method accumulates annotations from multiple transports in one place.

```rust
// grpc/mod.rs — independent from rest/mod.rs
#[toolkit::grpc_contract(package = "billing.v1")]
pub trait BillingApiGrpc: BillingApi {
    #[grpc(name = "ChargePayment")]   // optional; defaults to PascalCase of method name
    async fn charge(
        &self, req: ChargeRequest, #[secctx] ctx: SecurityContext,
    ) -> Result<ChargeResponse, BillingError>;
}
```

### Consequences

* The two-layer design from ADR-0001 is preserved and extended, not replaced. No migration
  required; existing projection traits compile unchanged.
* `register_<name>_routes()` is a new generated symbol; existing hand-written `routes.rs` files
  must be deleted or delegated to the generated function. The transition is per-SDK-crate and can
  be done incrementally.
* `require_full_coverage` is opt-in to allow incremental adoption; new SDK crates are expected to
  use it by default.
* The method-level annotation vocabulary grows by `#[path]`, `#[query]` (scalar / flat-struct),
  the bare marker `#[server_manual]`, and the value-carrying group `#[rest(status, tag, license)]`.
  These were already anticipated in ADR-0002 § Phase 2. The base trait annotation vocabulary is
  unchanged.
* `#[server_manual]` on a projection method excludes that method from `register_<name>_routes()`
  while keeping it in the client and the binding IR. The author writes a manual `OperationBuilder`
  call and composes it with the generated function.
* ADR-0002 scope is preserved: union bodies, `multipart/form-data` requests and general multipart
  document assembly, response headers, and per-status schemas still require a manual
  `impl Base for MyClient`; the macro does not gain new coverage. The one narrowing since is
  ADR-0002's own amendment: `multipart/mixed` **response streaming** — one JSON item per part,
  selected by `#[streaming(multipart_mixed)]` — is in scope for the *client* and the binding IR.
  Its server side is still hand-written, like SSE's.

#### Attribute shape: bare marker vs. `#[rest(...)]` group

A method annotation is **bare** (`#[streaming]`, `#[retryable]`, `#[server_manual]`) or lives inside
the value-carrying **`#[rest(...)]`** group (`#[rest(status = 201, tag = "Payments", license = "…")]`).
The rule for choosing:

* **Bare attribute** — a boolean, argument-less per-method *marker*: presence alone carries the full
  meaning, there is no value to attach. New boolean flags join `#[streaming]` / `#[retryable]` as bare
  attributes for consistency. `#[server_manual]` is one of these.
* **`#[rest(key = value, …)]`** — REST-projection *configuration that carries a value* (a status code,
  a tag string, a license scope). Grouping these under one attribute keeps the method signature quiet
  when several are set and namespaces them as projection config rather than contract semantics. A bare
  flag gains nothing from the group, so it stays out of it.

A marker may take an argument of its own without becoming `#[rest(...)]` config, where that argument
is *intrinsic to what the marker means* rather than orthogonal projection configuration:
`#[streaming(sse | multipart_mixed)]` selects the stream's wire framing, and a stream has no meaning
apart from a framing — which is why the framing parameterises `#[streaming]` instead of joining the
`#[rest(...)]` group, where it would read as an independently-settable knob that could be present
without a stream or absent with one.

Rationale: the existing `#[get("…")]` / `#[streaming]` / `#[retryable]` vocabulary already splits this
way (value-carrying verb vs. bare markers); the rule just makes the split explicit and forward-looking.
The attribute *name* is part of the SDK's public surface — moving a flag between bare and grouped form
later is a breaking change across every SDK crate — so the shape is fixed by this rule at introduction
time, not deferred. (An earlier draft of this ADR mis-filed `server_manual` inside the `#[rest(...)]`
group; the implemented form is the bare `#[server_manual]`, per this rule.)

### Implementation status (PoC)

Server-side generation is on `main`. What it actually builds (the macro crate is `toolkit-contract-macros`, attribute `#[toolkit::rest_contract]`):

* **Generated symbol**: `register_<trait_snake>_routes(router, openapi, svc)` —
  e.g. `register_payment_api_rest_routes`. Signature
  `fn(axum::Router, &dyn toolkit::api::OpenApiRegistry, Arc<dyn Base>) -> axum::Router`,
  gated behind the SDK `rest-server` feature. Implemented in
  `libs/toolkit-contract-macros/src/rest_contract.rs::generate_server_registration`.
* **Per-method opt-out is a bare `#[server_manual]`** marker attribute, per the *Attribute shape*
  rule above (boolean markers are bare; the `#[rest(...)]` group is reserved for value-carrying
  config and is itself deferred). A method marked `#[server_manual]` is skipped by the generator but
  stays in the client and the binding IR. Parsed in `rest_contract_parse.rs` alongside `#[retryable]`
  / `#[streaming]`.
* **Manual `OperationBuilder` remains first-class and additive.** The generated function and a
  hand-written `OperationBuilder::verb(..).register(router, openapi)` chain share the identical
  `Router -> Router` shape and compose on one router with no global state. This is the explicit
  guarantee that the prior manual path (used across `file-parser`, `mini-chat`, etc.) is preserved,
  not replaced.
* **Unary handlers** are generated: `SecurityContext` via `Extension`, path params via `Path`, body
  via `Json` (first non-ctx/non-path param on POST/PUT), remaining params via `Query`. The handler
  calls `svc.method(ctx, ..).await.map(Json)`; the error type (`CanonicalError`) renders the RFC 9457
  `Problem` via its existing `IntoResponse`.
* **Query parameters are limited** (`check_query_params` in `rest_contract.rs`): a method may carry
  at most one query parameter, and on a generated route it must be a struct deriving
  `toolkit_contract::QueryParams`, decoded with `QueryParamsExtractor`. A bare scalar (`count: u64`)
  or a second query parameter is a `compile_error!` that suggests the wrapper struct (trybuild
  fixture `rest_scalar_query_param.rs`). A `#[server_manual]` method may keep a single scalar,
  because its author writes the decoding side.
* **Streaming server-handler generation is deferred, for every framing.** A `#[streaming]` method
  that is *not* `#[server_manual]` raises a `compile_error!` directing the author to opt out and
  register it by hand. This is unchanged by the framing selector: `#[streaming(multipart_mixed)]`
  gets a generated *client* and binding IR, and its server side is registered by hand via
  `OperationBuilder::multipart_json` plus `toolkit::http::multipart::MultipartJsonStream`, exactly
  as SSE's is via `sse_json`. That is the intended shape until handler generation is picked up, not
  an interim measure. The `api-contracts` PoC marks its streaming methods `#[server_manual]` and
  keeps the hand-written routes.
* **PoC migration is hybrid**: `api-contracts` registers `charge` + `get_invoice` via the generated
  function and `list_payments` via a manual `register_manual_routes()` chained on the same router,
  composed by `register_routes()`.
* **`require_full_coverage` is implemented**, but as a generated `cargo test`-time assertion rather
  than the `cargo check`-time compile error this ADR originally proposed: the projection macro
  cannot see the base trait's method set at expansion time. `generate_full_coverage_check`
  (`rest_contract.rs`) emits a `#[test]` that runs `validate_http_binding` against the base
  `Contract` IR and also asserts the contract `version` matches the `base_path` version segment
  (ADR-0007 §3). The signature / no-extra-method direction *is* enforced at compile time and
  feature-independently — by the delegating default methods, rather than by the separate `const _`
  witness blocks the DESIGN sketched.
* **Documentation settings are implemented for both forms** (`rest_config.rs`). They are opt-in, so
  a projection without them publishes the same document as before:

  | Projection | Method `#[rest(...)]` |
  |---|---|
  | `openapi_docs`: the first two doc paragraphs are the summary and description | `summary = ".."`, `description = ".."` |
  | `errors(400, 500)`; `standard_errors` when absent. `error_set(name, 400, 409)` | `errors(404)` or `errors(name)` |
  | `tag = ".."`, `params(id = "..")` | the same keys, for one method |
  | `operation_id_prefix = ".."`; default ID `<trait_snake>_<method>` | `operation_id = ".."` |
  | | `status = 201`, `response = ".."`, `request = ".."` |
  | | `response_type = T` |
  | | `odata(filter = F, orderby = F, select, limit = "..", cursor = "..", params(..))` |

  `odata(...)` decodes the query struct next to the shared `OData` extractor, documents only the
  listed options and, with `select`, narrows the response.

  `response_type = T` separates the published response from the contract's type where their JSON
  differs. The route sends and documents `T`, converted with `From` before `select` applies; for a
  `Page` each item is converted. The contract, its binding metadata and the generated client do not
  change, so the contract's type must decode `T`'s JSON.
* **The combined form is implemented** (`combined.rs`): `#[toolkit::contract(.., rest(..))]` emits
  the base and the same projection the standalone macro does.
* **Not yet implemented** (follow-up): a `license` setting, and streaming-handler generation
  (for SSE and `multipart/mixed` alike — the client and IR sides of both are done).

### Confirmation

* Compatibility: `testing/rest-contract-parity` generates a combined-form twin of each of the six
  migration targets from its SDK source and compares requests, attempt counts, errors and the
  OpenAPI document with the published projection. Its `odata_matrix.rs` covers the OData matrix.
  Exposure and collision checks run through both hosts in `libs/toolkit/tests/exposed_rest.rs`.
* Codegen tests: `libs/toolkit-contract/tests/rest_server_codegen.rs` exercises path and query
  binding end to end through the generated client and server, and checks visibility and security
  requirements only as OpenAPI metadata. It does not test enforcement: its harness inserts an
  anonymous `SecurityContext` into every request in place of the gateway. Macro errors are covered
  by the trybuild suite in `libs/toolkit-contract-macros-tests`.
* Parity test: a projection method absent from the base fails to compile, naming the offending
  method — `E0576` from the delegating default body. Covered by the trybuild fixture
  `libs/toolkit-contract-macros-tests/tests/ui/fail/rest_extra_projection_method.rs`; signature drift is covered by
  `rest_sig_drift_param_type.rs` (`E0308`).
* Coverage test: `require_full_coverage` on a projection that omits a base method fails, listing
  the uncovered method. This is a **generated `#[test]` that panics**, not a compile error — see
  [Implementation status](#implementation-status-poc) for why the macro cannot do it at
  `cargo check` time.
* Integration test: `register_billing_api_routes` for the `api-contracts` example produces an
  OpenAPI JSON fragment equal to the hand-written `routes.rs` fragment it replaces.
* Regression: all existing projection traits (`BillingApiRest` without `require_full_coverage`)
  continue to compile and produce an identical client struct to today's output.

## Pros and Cons of the Options

### Option A: Extended Projection Macro (chosen)

Extend `#[toolkit::rest_contract]` to enforce parity and emit server routes from the same IR.

* Good, because base trait stays clean — zero transport annotations, unchanged from ADR-0001.
* Good, because each transport's projection is a self-contained file; adding gRPC does not add
  any annotations to the REST projection or to the base.
* Good, because zero migration cost — no existing code changes required; new capabilities are
  strictly additive.
* Good, because parity enforcement closes the silent-stale-client failure mode.
* Good, because server routes and OpenAPI spec derive from the same IR as the client — single
  source of truth.
* Neutral, because projection methods must still be redeclared (signatures duplicated from base).
  Mitigated: parity check turns signature drift from a silent bug into a loud compile error.

### Option B: Collapse Annotations onto Base Trait

HTTP annotations move onto the base trait. Projection traits are removed. One macro, one trait.

* Good, because each method is defined exactly once.
* Bad, because the base trait accumulates annotations from all transports in use. A REST + gRPC
  contract results in HTTP path attributes, gRPC name overrides, `#[path]`/`#[query]` inline on
  parameters, and `#[rest(…)]` overrides all on the same method — the trait becomes a transport
  configuration file, not a domain interface.
* Bad, because the annotation stack grows with each transport added; REST-only contracts start
  clean but are one gRPC addition away from becoming noisy.
* Bad, because migration requires rewriting every existing projection trait in the repository.
* Neutral, because the base trait emitted to consumers is clean (annotations stripped at expansion
  time), but authors reading the source see the full annotation stack.

### Option C: Retain Projection Traits + CI OpenAPI Diff

Commit `openapi.json` per SDK crate; CI regenerates and diffs on every PR.

* Good, because no code changes required.
* Good, because drift is caught in CI.
* Bad, because the root causes (no parity check, two independent OpenAPI generators) are not fixed.
* Bad, because committed `openapi.json` files become noisy regeneration artifacts on every method
  change.
* Bad, because two separate OpenAPI generators persist; CI enforces agreement but does not
  eliminate the duplication.

## More Information

* ADR-0001 — contract source of truth:
  [`0001-cpt-cf-binding-adr-contract-source-of-truth.md`](./0001-cpt-cf-binding-adr-contract-source-of-truth.md)
  — two-layer design is preserved; this ADR extends the projection macro's responsibilities.
* ADR-0002 — OpenAPI spec limits:
  [`0002-cpt-cf-binding-adr-openapi-spec-limits.md`](./0002-cpt-cf-binding-adr-openapi-spec-limits.md)
  — Phase 1 scope is unchanged; `#[path]`, `#[query]`, `#[rest(…)]` are the Phase 2 additions
  already anticipated there.
* Vision ADR-0003 (PR #1957) `cpt-cf-adr-rest-first-oop` — OoP modules each serve their own HTTP
  server with `OperationBuilder` routes; `register_<name>_routes()` is the generated function that
  satisfies that requirement.
* Vision ADR-0004 (PR #1957) `cpt-cf-adr-rest-client-generation` — Phase 2 (proc-macro from
  annotated trait) is implemented here via the extended projection macro.
* Implementation: `libs/toolkit-contract-macros/src/rest_contract.rs` (client and server generation);
  `examples/toolkit/api-contracts/api-contracts/src/api/rest/routes.rs` (generated routes plus the
  hand-written streaming routes, composed on one router).
