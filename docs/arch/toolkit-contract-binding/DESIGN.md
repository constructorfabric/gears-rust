# Technical Design — ToolKit Contract Binding

**Changing a gear?** Start with [before and after examples](ADR/0004-cpt-cf-binding-adr-consumer-wiring.md#developer-experience-and-migration-examples).
For SDK authoring and server choices, see [contract authoring and publication](#contract-authoring-and-publication).
For a client stored before its provider exists, see [lazy client bindings](#lazy-client-bindings).
For the proposed parallel startup and recovery rules, see the [prototype](#lazy-binding-prototype).
For a gear using `get()`, see [current wiring](#current-consumer-wiring).

## 1. Architecture Overview

### 1.1 Architectural Vision

The contract-binding system introduces a two-layer trait architecture for ToolKit gears. The first layer is the **base trait** -- a Rust trait carrying no transport annotations, which defines the domain contract. The second layer is the **transport projection** -- a trait that extends the base and carries transport-specific annotations (HTTP paths, methods, streaming). A proc macro processes the projection and generates a REST client, OpenAPI spec, and any transport-specific logic.

Four **contract types** encode operational semantics directly in the trait name. The contract type determines the failure domain, transaction scope, timeout requirements, and error handling strategy. There is no configuration file, no annotation, and no runtime flag that overrides what the name declares.

- **Api** -- the gear offers this across a boundary. Remote. Caller handles timeouts, retries, circuit breakers.
- **Embedded** -- the gear offers this in-process. Local. Shares the caller's failure domain and transaction scope.
- **Backend** -- the gear needs a plugin that operates across a boundary. Remote-capable. Transport projections provide the remote binding.
- **Extension** -- the gear needs a plugin that operates in-process. Local. Fast, deterministic, no transport.

Consumers always depend on the base trait (`Arc<dyn NotificationBackend>`). Whether the underlying implementation is a compile-time plugin or a generated REST client is invisible to the consumer.

```text
  Gear SDK crate
  ┌──────────────────────────────────────────────────────────────────┐
  │                                                                  │
  │  trait NotificationBackend          (base contract, zero annot.) │
  │    deliver()                                                     │
  │    stream_delivery()                                             │
  │                                                                  │
  │  #[toolkit::rest_contract]                                       │
  │  trait NotificationBackendRest: NotificationBackend              │
  │    #[post("/v1/deliver")]           (transport projection)       │
  │    deliver()                                                     │
  │    #[streaming] #[post("/v1/delivery/stream")]                   │
  │    stream_delivery()                                             │
  │                                                                  │
  └────────────┬──────────────────────────────┬──────────────────────┘
               │                              │
               │  compile-time plugin         │  macro-generated
               │  impl NotificationBackend    │  NotificationBackendRestClient
               │  directly                    │  impl NotificationBackend (HTTP dispatch)
               v                              v
  ┌─────────────────────┐       ┌──────────────────────────────────┐
  │  In-process plugin  │       │  Generated REST client           │
  │  (inventory reg.)   │       │  + route registration (OpenAPI)  │
  └─────────────────────┘       │  + SSE stream support            │
                                │  + Retry with backoff            │
                                └──────────────────────────────────┘
               │                              │
               └──────────────┬───────────────┘
                              │
                              v
                 ┌─────────────────────────┐
                 │  ClientHub              │
                 │  Arc<dyn Backend>       │
                 │  (binding-mode agnostic)│
                 └─────────────────────────┘
                              │
                              v
                 ┌─────────────────────────┐
                 │  Gear business logic  │
                 │  (same code regardless  │
                 │   of binding mode)      │
                 └─────────────────────────┘
```

### 1.2 Glossary

| Term | Definition |
|------|------------|
| Contract | A Rust trait that defines an interface between a gear and its consumers or plugins. Always a plain trait with zero transport annotations. |
| Transport projection | A trait that extends a contract with transport-specific annotations (HTTP paths, methods, streaming). Generates a client and OpenAPI spec via proc macro. Named `{Base}Rest` or `{Base}Grpc`. |
| Api | A contract the gear **offers** across a boundary. Caller assumes independent failure domain, timeouts, retries, error mapping. Cannot participate in the caller's ACID transaction. Trait name ends with `Api`. Example: `NotificationApi`. |
| Embedded | A contract the gear **offers** in-process. Shares the caller's failure domain and can participate in the caller's transaction. Has lifecycle (start/stop), state, background workers. If it fails, the caller fails. No timeout/retry needed. Trait name ends with `Embedded`. Example: `EventProducerEmbedded`. |
| Backend | A contract the gear **needs**, satisfied across a boundary. Same operational semantics as Api: independent failure domain, timeout, retry, circuit breaker. Cannot participate in the gear's ACID transaction. Trait name ends with `Backend`. Example: `NotificationBackend`. |
| Extension | A contract the gear **needs**, satisfied in-process. Shares the gear's failure domain. Can participate in the gear's transaction. Fast, deterministic, no retry. If it fails, the gear fails. Trait name ends with `Extension`. Example: `NotificationFormatterExtension`. |
| Offers | The gear implements the trait and serves it to consumers. |
| Needs | The gear depends on the trait and expects a plugin to implement it. |
| Base trait | The first layer -- a plain Rust trait defining the domain contract with no transport annotations. |
| Projection trait | The second layer -- extends the base with transport annotations. Processed by a proc macro to generate client code. |
| Binding mode | Whether a contract is satisfied by a compile-time plugin or a generated REST/gRPC client. Determined by which traits exist, not by an annotation. |

### 1.3 Operational Semantics

The four contract types are distinguished by their operational semantics, not deployment topology. The following table defines the invariants that each contract type carries:

| Dimension | Local contracts (Embedded / Extension) | Remote-capable contracts (Api / Backend) |
|-----------|----------------------------------------|------------------------------------------|
| Transaction scope | Can participate in caller's ACID transaction | Cannot participate -- independent transaction boundary |
| Failure domain | Same as caller -- if it fails, you fail | Independent -- the callee can fail without crashing the caller |
| Timeout / retry | Not applicable -- in-process call | Required -- network may be slow or unreachable |
| Circuit breaker | Not applicable | On by default in generated clients: per endpoint, counts transport failures only, fails fast with `ServiceUnavailable` + `retry_after` ([ADR-0009](./ADR/0009-cpt-cf-binding-adr-client-circuit-breaker.md)) |
| Error mapping | Rust errors directly | Problem Details over the wire, reconstructed via `ContractError` |
| Serialization | None (zero-copy, shared memory) | JSON / protobuf -- all data crosses a serialization boundary |
| Lifecycle | Shared with host process | Independent process with own lifecycle |
| Settings | Shared config context | Own config (URL, timeout, retry policy, circuit breaker) via `ClientConfig` |
| Dependencies | Shared DI context (ClientHub) | Own connection / HTTP client |

### 1.4 Naming Convention Matrix

Every trait name ends with its contract type suffix. One glance at the name tells you the operational semantics.

```text
              Local (in-process,           Remote-capable (boundary,
               tx-aware, shared fate)       independent failure domain)
              ----------------------       ---------------------------

Offers        {Noun}Embedded               {Noun}Api
              EventProducerEmbedded        NotificationApi
              (outbox, workers,            NotificationApiRest
               can participate in tx)      NotificationApiGrpc (future)

Needs         {Noun}Extension              {Noun}Backend
              NotificationFmtExtension     NotificationBackend
              (fast, in caller's tx,       NotificationBackendRest
               no timeout)                 NotificationBackendGrpc (future)
```

**Hard rules:**
- Every trait name ends with `Api`, `Embedded`, `Backend`, or `Extension`
- Transport projections append `Rest` or `Grpc` to the base name
- `Api` means remote-capable -- always. There is no "local Api"
- `Embedded` means local -- always. There is no "remote Embedded"
- `Backend` means remote-capable -- a `*Rest` projection may exist
- `Extension` means local -- always. No transport projections

**Transaction participation is a real capability, not aspirational.**

The claim "Embedded and Extension can participate in the caller's transaction" is grounded in concrete Rust patterns that already work today — it does not depend on any new compile-time machinery. Specifically:

- The outbox pattern is a direct application: an `EventProducerEmbedded` implementation writes to an `outbox` table using the caller's `&mut sqlx::Transaction<'_>` (or `&mut sea_orm::DatabaseTransaction`). The write commits atomically with the caller's business data. A background worker later relays the outbox rows to the external broker. The in-process contract *is* the transactional boundary.
- `sqlx::Transaction<'a>`, `sea_orm::DatabaseTransaction`, `tokio_postgres::Transaction` — all of these are ordinary Rust types passed by mutable reference with a lifetime bound to the enclosing scope. A method signature `fn produce(&self, tx: &mut Transaction<'_>, event: &Event)` cannot be called without a transaction. Rust's type and lifetime systems do the enforcement without any platform-level magic.
- Closure-table libraries, materialized-path libraries, and any read operation that must observe the caller's uncommitted state rely on the same mechanism. They pass the transaction handle through the call chain.

Remote contracts cannot participate in a local database transaction because the remote process does not have access to the handle. A remote method signature cannot accept `&mut Transaction<'_>` — there is no way to marshal a transaction across a process boundary in this design. This is the structural reason Api/Backend cannot claim tx participation, and it is why the split exists.

**TxGuard (see §7) is a separate idea** — a proposed compile-time mechanism that would *forbid* remote calls inside a transaction scope, as opposed to merely *allowing* local calls to participate in one. The tx-participation capability is already real. TxGuard would add the inverse enforcement: "inside a transaction, no remote calls allowed." The two are complementary, not the same.

**Segregation is based on signature, not implementation freedom.**

The hard rules above are about what the **signature promises** to the caller, not about what implementations are allowed to do. A signature-level promise is a subset relation:

- **Remote-capable → local is allowed.** A remote signature (Api, Backend) promises the caller will get timeout handling, retry, error mapping, independent failure domain. An implementation is free to skip the network entirely and do the work in-process — the caller's code is still correct because the remote promise is a *superset* of local behavior. This is the in-process plugin scenario.

- **Local → remote is NOT allowed.** A local signature (Embedded, Extension) promises the caller zero serialization overhead, shared failure domain, the ability to pass transaction handles, synchronous or near-synchronous latency. An implementation cannot secretly call over the network without breaking these promises. The caller did not write defensive code because none was needed; a hidden network call introduces timeouts, partial failures, and serialization semantics the caller never consented to.

The four-type segregation encodes this asymmetry in the type system. A migration from Embedded to Api is intentional — it changes the caller's contract and every caller must acknowledge the new obligations. A migration from Api to Embedded is implementation-level and requires no caller changes. Code reviewers and static analysis can trust the trait name as a contract, not as a hint.

**Alternative considered: umbrella interface (Java EE `@Local`/`@Remote` pattern).** A single interface with both local and remote views. Rejected because the umbrella obscures the operational contract at the call site — a caller holding `Arc<dyn FooService>` cannot tell whether defensive code is needed. Four explicit types force the caller to know what they are calling.

### 1.5 Architecture Drivers

| Requirement | Design Response |
|-------------|-----------------|
| `cpt-cf-binding-fr-base-trait-purity` | Base traits carry no transport annotations and no binding modes; compile-time plugins implement them directly. They do carry `#[toolkit::contract]` and `#[idempotency]` — see the principle for what "purity" does and does not cover. |
| `cpt-cf-binding-fr-transport-projection` | Transport traits extend the base and carry HTTP annotations. The `#[toolkit::rest_contract]` macro generates the REST client, OpenAPI spec, and SSE support. |
| `cpt-cf-binding-fr-compile-time-safety` | Redeclared methods in the transport trait are checked by the Rust compiler against the base trait signatures. Missing methods, wrong param types, wrong return types are caught at compile time. |
| `cpt-cf-binding-fr-contract-types` | Four contract types (Api, Embedded, Backend, Extension) encode operational semantics in the trait name suffix. The name IS the contract. |
| `cpt-cf-binding-fr-naming-convention` | Every trait ends with its contract type suffix. Transport projections append `Rest` or `Grpc`. Hard rules enforced by convention and future lint. |
| `cpt-cf-binding-fr-rest-client-gen` | `#[toolkit::rest_contract]` generates a `{Trait}Client` struct implementing both the base trait (HTTP dispatch) and the transport trait (default delegation). |
| `cpt-cf-binding-fr-openapi-gen` | Generated `register_<trait>_routes()` registers routes through `OperationBuilder` into the shared `OpenApiRegistry`, except `#[server_manual]` methods, which need explicit route and OpenAPI registration. The spec stays at `/.well-known/openapi.json`, and no per-trait spec function is emitted. |
| `cpt-cf-binding-fr-sse-streaming` | Methods annotated with `#[streaming]` generate framing-aware client code: the framing's `Accept` header and its parser into a typed `Stream`. The framing is selected by the marker's argument — `#[streaming]` / `#[streaming(sse)]` is `text/event-stream`, `#[streaming(multipart_mixed)]` is `multipart/mixed` with one JSON item per part. A `#[streaming] async fn` additionally makes the *open* a distinct, fallible operation returning `Result<Stream, E>`. **Under `sse`, only the default (`message`) channel carries typed items**: `done` terminates the stream, `error` is decoded as a `Problem`, and every other named `event:` kind is deliberately ignored, so that a server's `ping`-style keepalive does not surface as a spurious item or a decode error. A protocol that carries its *frame kind* in the `event:` line consequently cannot be read by the generated SSE client at all — for such a protocol the generated client is **`multipart/mixed`-only**, and the frame union belongs in the method's item type (a `#[serde(tag = "…")]` enum), not in the framing. |
| `cpt-cf-binding-fr-retryable` | Standalone projections use explicit `#[retryable]`. The [combined proposal](#retry-eligibility-and-endpoint-replacement) derives eligibility from idempotency. Client policy comes from `ClientConfig`. |
| `cpt-cf-binding-fr-contract-error` | `#[derive(ContractError)]` generates Problem Details conversion with an explicit per-variant `#[error_code("…")]` and `#[error_domain("…")]`. Round-trip serialization preserves the original variant **only where the contract method's declared error type is the `ContractError` enum itself** (with a `#[contract_error(fallback)]` variant, which is what generates the total `From<TransportError>`). Declaring `CanonicalError` and relying on the `Problem` round-trip does **not** work: `CanonicalError` has no field for `error_code`, `error_domain` or `context["data"]`, so the domain identity is stripped in both directions — and for the categories whose context type has required fields (`FailedPrecondition`, `ResourceExhausted`, `InvalidArgument`, `Aborted`) the *category* is lost too, a `400` arriving as `Internal` / `500`. Branch on a typed payload ⇒ declare the enum. |
| `cpt-cf-binding-fr-problem-details` | Runtime provides the `Problem` struct (`toolkit_canonical_errors`) for the RFC 9457 wire format with `error_code` and `error_domain` extension fields. |
| `cpt-cf-binding-fr-client-config` | Runtime provides `ClientConfig` carrying base URL, timeout, and retry policy. Generated clients accept `ClientConfig` for construction. Settings owned by a provider's SDK come from the `options` object of the consumer's client entry ([ADR-0004, SDK client options](./ADR/0004-cpt-cf-binding-adr-consumer-wiring.md#sdk-client-options)). |
| `cpt-cf-binding-fr-feature-gated` | `#[toolkit::rest_contract]` puts the generated REST client behind the declaring crate's `rest-client` feature and the routes behind `rest-server`. With `unconditional` it emits both in every build, as the SDKs in this repository do (§2.2 "Feature-Gated HTTP Dependencies"). |
| `cpt-cf-binding-fr-directory-contract` | Service directory trait defined for GTS ID resolution and OpenAPI validation at registration. Implementation out of scope (cluster work). |
| `cpt-cf-binding-fr-openapi-validation` | Target design: the directory fetches `/.well-known/openapi.json` and validates endpoints, methods and content types before registration. Deferred with the directory workstream; not on main. |
| `cpt-cf-binding-fr-clienthub-fallback` | `#[toolkit::consumes]` wiring binds the owner's ClientHub view to the co-located implementation when one is registered, otherwise to a per-owner discovery-resolving client (REST by default, gRPC opt-in). See §3 "Current consumer wiring". |
| `cpt-cf-binding-fr-proxy-wiring` | HostRuntime wires remaining application consumers after `init` and before `post_init`. Providers that must be visible earlier wire themselves explicitly in `init`. |
| `cpt-cf-binding-fr-consumer-agnostic` | Consumer code is binding-mode-agnostic. `hub.get::<dyn NotificationBackend>()` works identically whether backed by a compile-time plugin or a REST proxy. |
| `cpt-cf-binding-fr-versioning` | `#[non_exhaustive]` on request/response structs. Default trait methods for new methods. Breaking changes require new major version. |

> **Implementation note (streaming open shape, #4740).** For a `#[streaming]`
> method the macro now derives the *open shape* from the method's `asyncness`:
> a `#[streaming] async fn` selects the **fallible** open (emitted as
> `async fn … -> Result<Stream, E>`), while a non-`async` `#[streaming] fn`
> selects the **immediate** open (emitted as `fn … -> Stream`). The REST parser
> previously ignored `asyncness` entirely and normalised `async` away via
> `rewrite_streaming_signature`, so both spellings produced the immediate shape.
> The consequence to audit: an author who left a stray `async` on a REST
> streaming projection that was intended to be immediate now silently gets the
> fallible signature (and vice-versa). Existing `#[streaming]` REST projections
> should be checked so their `async`/non-`async` spelling matches the intended
> open shape. This aligns the REST parser with the base macro's rule
> (`parse.rs`) and with `cpt-cf-binding-fr-sse-streaming` above.

### 1.6 Architecture Layers

```text
  Gear business logic
         │
         │  hub.get::<dyn NotificationBackend>()
         v
  ┌──────────────────────┐
  │  ClientHub           │  binding-mode agnostic resolution
  │  (per-owner view:    │
  │   local → remote)    │
  └──────┬───────────────┘
         │
    ┌────┴────────────────────────────────────┐
    │                                         │
    v                                         v
  ┌──────────────────┐           ┌─────────────────────────────┐
  │ Compile-time     │           │ REST proxy (generated)      │
  │ plugin           │           │ impl NotificationBackend    │
  │ impl Base trait  │           │ via HTTP dispatch           │
  └──────────────────┘           └──────────┬──────────────────┘
                                            │
                                            │ HTTP + JSON
                                            v
                                 ┌─────────────────────────────┐
                                 │ Remote service              │
                                 │ /.well-known/openapi.json   │
                                 │ resolved via directory      │
                                 └─────────────────────────────┘
```

## 2. Principles & Constraints

### 2.1 Design Principles

#### Contract Type Encodes Operational Semantics

- [ ] `p1` - **ID**: `cpt-cf-binding-principle-contract-type-semantics`

The contract type suffix (Api, Embedded, Backend, Extension) is the operational contract. The name tells the caller what to expect: failure domain, transaction scope, timeout requirements. There is no configuration override. `Api` means remote -- always. `Extension` means local -- always. This is a hard rule, not a guideline.

**Decisions**: `cpt-cf-binding-decision-four-contract-types`

#### Base Trait Purity

- [ ] `p1` - **ID**: `cpt-cf-binding-principle-base-trait-purity`

Base traits carry zero **transport** annotations and zero binding-mode awareness. They define the domain contract in Rust, and compile-time plugins implement them directly without pulling in HTTP, serialization, or schema libraries.

> **Implementation note (current behavior).** "Zero macros" did not survive the
> design. A base trait carries `#[toolkit::contract(gear = .., version = ..)]`,
> which is what materializes the contract IR that validation, versioning, and
> spec generation all read; methods carry `#[idempotency(..)]`; and
> `#[streaming]` methods are *rewritten* by the macro (authored as
> `Result<Item, E>`, emitted as a stream type). So a base trait does depend on
> the macro crate. What holds — and what the principle is really about — is that
> nothing transport-specific leaks in: no paths, no verbs, no HTTP or gRPC
> types, and a consumer sees the same `Arc<dyn Base>` regardless of binding.

**Decisions**: `cpt-cf-binding-decision-two-layer-architecture`

#### Transport Is Additive

- [ ] `p1` - **ID**: `cpt-cf-binding-principle-transport-additive`

Adding a transport projection (`NotificationBackendRest`) is a non-breaking change. The base trait, all existing compile-time plugins, and all consumers are unaffected. Removing a transport projection is also non-breaking for consumers (they depend on the base trait). Transport is layered on top, never baked in.

**Decisions**: `cpt-cf-binding-decision-two-layer-architecture`

#### Structural Enforcement

- [ ] `p1` - **ID**: `cpt-cf-binding-principle-structural-enforcement`

The absence of a transport projection is a compile-time guarantee that the contract is local-only. If `NotificationFormatterExtension` has no `*Rest` trait, no REST client can be generated for it. The structure of the code enforces the constraint -- no runtime check, no configuration flag, no lint. An Extension with no projection is provably local.

**Decisions**: `cpt-cf-binding-decision-four-contract-types`

#### Consumer Binding-Mode Ignorance

- [ ] `p1` - **ID**: `cpt-cf-binding-principle-consumer-ignorance`

Consumer code never knows or cares whether the underlying implementation is a compile-time plugin or a REST proxy. The consumer depends on `Arc<dyn NotificationBackend>` and calls methods on it. ClientHub resolves the implementation. This enables swapping between binding modes without any consumer code change.

**Decisions**: `cpt-cf-binding-decision-clienthub-fallback`

### 2.2 Constraints

#### Compile-Time Signature Checking

- [ ] `p1` - **ID**: `cpt-cf-binding-constraint-signature-checking`

Every method redeclared in a transport projection must match the corresponding method in the base trait.

> **Implementation status.** Tier 1 (delegation-time checking) is emitted today
> and already catches parameter/return/error-type drift on redeclared methods
> and rejects extra projection methods absent from the base — feature-
> independently, since the delegating default bodies are type-checked when the
> projection trait compiles. The tier-2 `const _` **witness blocks** sketched
> below are **not** generated (they would be redundant with delegation, which
> achieves the same outcome). For the remaining direction — a base method with
> no projection binding — coverage is enforced three ways: the generated client
> `impl` (`E0046`, names the method) where the client is built; a startup
> `validate_http_binding` check via `#[toolkit::provides]`; and, when the
> projection opts in with `#[toolkit::rest_contract(require_full_coverage)]`, a
> macro-generated `cargo test`-time assertion that names any mismatched method.
> A purely `cargo check`-time, feature-independent, method-named full-coverage
> check is not achievable from the projection macro alone (it cannot see the
> base trait's method set at expansion time).

Enforcement is two-tiered (target design):

1. **Delegation-time check** (automatic, implemented): the macro generates a default method body `Base::method(self, params).await`. If the projection's signature diverges from the base, this delegation fails to type-check and the code does not compile. This catches most drift.

2. **Witness functions** (macro-generated, explicit — *not yet implemented*): the macro would also emit `const _` witness blocks that assert exact signature equality between projection and base methods. A witness block looks like:

```rust
const _: () = {
    fn _witness_deliver<T: NotificationBackendRest>(
        this: &T,
        req: &DeliverRequest,
    ) -> impl ::core::future::Future<Output = Result<DeliverResponse, GreeterError>> + '_ {
        <T as NotificationBackend>::deliver(this, req)
    }
};
```

If the projection's parameter types or return type diverge from the base, the witness fails with a clear error message naming the mismatch. This gives us true compile-time signature conformance — not just "catch-by-delegation."

**Note on the Rust trait system:** A `: Base` supertrait bound alone does NOT force signature equality for methods with shared names. Redeclared methods in the subtrait are distinct methods that happen to share a name with the base. The witness functions close this gap.

#### Feature-Gated HTTP Dependencies

- [ ] `p1` - **ID**: `cpt-cf-binding-constraint-feature-gated-http`

By default the macro puts the generated REST client behind the `rest-client` feature of the crate that declares the projection, and the route registration behind `rest-server`. The crate makes the dependencies of each side optional and requests them from that feature.

A projection with the `unconditional` argument has no such gate: the client and the routes are in every build of the crate, and their dependencies are plain ones. The SDKs in this repository with a generated REST projection use this form, because `toolkit` itself already links `toolkit-contract/rest-client` and `toolkit-http`, and a forgotten feature only showed up as a missing type in the consumer. A gear depends on such an SDK without naming a REST feature, and `default-features = false` does not remove REST. The SDKs keep `rest-client` and `rest-server` as empty features, so manifests that still name them resolve.

Generating the routes publishes nothing. A provider still needs `expose = [rest]` or explicit registration. SDKs with a hand-written client (Types Registry, Event Broker) keep `rest-client` opt-in, and gRPC stays behind `grpc-client`.

#### RFC 9457 Error Wire Format

- [ ] `p1` - **ID**: `cpt-cf-binding-constraint-rfc9457-errors`

All error responses from generated REST clients use RFC 9457 Problem Details with the `error_code` and `error_domain` extension fields. `error_code` is declared explicitly per variant with `#[error_code("…")]`, so renames are wire-stable. `error_domain` is a dot-separated gear namespace. Typed round trips preserve the variant when the contract declares the corresponding `ContractError` enum with a transport fallback. A generic `CanonicalError` can lose domain information.

#### Generated and Manual Server Routes

- [ ] `p1` - **ID**: `cpt-cf-binding-constraint-no-server-gen`

Decision D7 and ADR-0003 define server generation. The projection macro generates
`register_<trait>_routes()` from the same binding IR as the client. A method marked
`#[server_manual]` needs a hand-written route. Other languages can implement the contract independently.

#### Async Trait Strategy

- [ ] `p1` - **ID**: `cpt-cf-binding-constraint-async-trait`

All contract traits use `#[async_trait]` from the `async-trait` crate. This includes base traits, transport projections, and manually-implemented client structs. Rationale:

- **Trait objects are required.** The entire design rests on consumers holding `Arc<dyn Backend>`. Native `async fn in Trait` (stable since Rust 1.75) is not dyn-compatible without boxing the returned future, which `async_trait` does transparently.
- **The macro generates `async_trait`-compatible code.** The generated REST client is annotated `#[async_trait::async_trait]` and boxes returned futures accordingly. Native `async fn` in the same trait would require `#[trait_variant]` or `#[allow(async_fn_in_trait)]` gymnastics and would not be dyn-compatible.
- **Consistency across the codebase.** ToolKit SDK crates already use `async_trait`. This design keeps that convention.

The cost is one `Box<dyn Future>` allocation per async method call — negligible compared to HTTP serialization or network I/O. When native dyn-compatible `async fn` is stable and ergonomic, the platform can migrate, but that is not today.

#### Security Context on Remote Contracts

- [ ] `p1` - **ID**: `cpt-cf-binding-constraint-security-context`

Every method on a remote-capable contract (Api, Backend, and their `*Rest`/`*Grpc` projections) MUST accept a **plane context** as its first non-self argument — either `SecurityContext` (tenant plane) or `PlatformSecurityContext` (platform plane). This is a hard rule enforced by the `#[toolkit::rest_contract]` macro.

> **Implementation status.**
> - The REST and gRPC macros accept the context **by value or by reference** (`SecurityContext` and `&SecurityContext` are equivalent; detection is reference-transparent). A remote projection method whose first non-self argument is *not* a plane context is a **compile error**.
> - **Tenant plane** (`SecurityContext`) is fully wired: the client forwards the raw bearer token as a *sensitive* `Authorization: Bearer` header, and the full context is never serialized onto the wire.
> - **Platform plane** (`PlatformSecurityContext` → `X-ToolKit-Internal-Token`) is fully wired over **both REST and gRPC**: `PlatformSecurityContext` is recognized as a plane marker and excluded from the wire payload, and the generated client attaches the internal token — sourced from the process's bootstrap-selected `InternalCredential` via a runtime `InternalTokenProvider` on `ClientConfig`, **never** from the argument (which carries no secret). The credential is threaded in below the contract layer by `#[toolkit::provides]` from `GearCtx::internal_token_provider()`. The call is **permissive**: with no credential configured (`InternalCredential::None`, Profile 1 / in-process) the client attaches nothing, and the requirement is enforced server-side.

**The context type is the plane marker.** `SecurityContext` and `PlatformSecurityContext` are distinct types (per the [two-plane model](../toolkit-oop/ADR/0008-cpt-cf-adr-two-plane-auth.md)), so plane selection is a compile-time property of the signature. The macro maps the type to its carrier: `&SecurityContext` → `Authorization: Bearer <jwt>`; `&PlatformSecurityContext` → `X-ToolKit-Internal-Token` (mTLS+SPIFFE next phase, [ADR-0006](../toolkit-oop/ADR/0006-cpt-cf-adr-platform-plane-auth.md); native TLS, mesh and a secure profile are proposed separately in ADR-0013 and are not on main). A method takes exactly one. The client forwards the tenant bearer token but does **not** source the platform secret *from the argument* — the runtime injects it below the contract layer.

```rust
// Remote-capable, tenant plane — SecurityContext required.
pub trait NotificationBackend: Send + Sync {
    async fn deliver(
        &self,
        ctx: &SecurityContext,            // tenant plane → Authorization
        req: &DeliverRequest,
    ) -> Result<DeliverResponse, NotificationError>;
}

// Remote-capable, platform plane — PlatformSecurityContext required.
pub trait DirectoryRegistrationBackend: Send + Sync {
    async fn register_instance(
        &self,
        ctx: &PlatformSecurityContext,    // platform plane → X-ToolKit-Internal-Token
        req: &RegisterInstanceRequest,
    ) -> Result<RegisterInstanceResponse, DirectoryError>;
}

// Local — context optional (caller already has it in scope).
pub trait NotificationFormatterExtension: Send + Sync {
    async fn format(&self, message: &str, channel: &Channel) -> Result<String, FormatError>;
}
```

**Rationale:** Every cross-boundary call carries some authorization context — a bearer token, a service identity, a tenant scope. Making a plane context the first parameter ensures:

1. Authors cannot forget it or pick the wrong plane — a missing `ctx` is a compile error, and the wrong context type is a type error.
2. The macro maps the context type to its carrier (`Authorization` for tenant, `X-ToolKit-Internal-Token` for platform) in one place.
3. Review and audit are mechanical — every remote call shows `ctx`, and its type names the plane.
4. Middleware composes cleanly through a single, uniform slot.

Local contracts (Embedded, Extension) do not require `SecurityContext` because they run in the caller's scope and inherit the caller's context directly (task-local storage, explicit parameters, or gear-owned state). Authors MAY pass `SecurityContext` explicitly to local methods when the contract needs it.

#### OpenAPI at Well-Known Path

- [ ] `p1` - **ID**: `cpt-cf-binding-constraint-openapi-well-known`

Remote services expose their OpenAPI spec at `/.well-known/openapi.json`. Registration-time conformance checks are deferred. A successful discovery lookup does not prove that the expected route exists.

## 3. Key Decisions

### Contract authoring and publication

Follow [one invoice call](ADR/0004-cpt-cf-binding-adr-consumer-wiring.md#one-invoice-contract-from-sdk-to-provider)
from the SDK to the consumer. [D7](#d7-server-side-route-registration-via-operationbuilder)
describes the standalone API. The combined form is opt-in.

**Status (#6850).** Implemented: the combined declaration, generated or manual
servers, `expose = [rest]` with collision checks in both hosts, typed OData
routes, and typed field selection. `bind()` is implemented separately
([lazy client bindings](#lazy-client-bindings), #6851). Not implemented:
automatic provider wiring (`init()` still calls `self.wire_*`), individual
publication, and endpoint replacement by the resolver. No gear has migrated yet.

| Owner | Writes | ToolKit supplies |
|---|---|---|
| SDK | Base method, idempotency, HTTP verb and path, SDK models, exceptions to defaults | Base trait, REST projection, binding metadata and client |
| Provider | Local implementation, factory and `expose = [rest]`. Supply a registrar only for custom projections | Provider wiring, automatic REST capability and registration of routes and OpenAPI |
| Consumer | SDK dependency, `#[consumes]`, `bind()` and a typed call | Local or resolving handle with the consumer's settings |
| Host | Composition, transport, credentials and lifecycle choices | Publication gates, discovery and bounded waits |

#### From one declaration to HTTP

Expand the combined declaration into a transport-free base and the same
projection machinery used by standalone clients. Without `unconditional`, a
local-only SDK build must work without router dependencies: keep server
dependencies behind `rest-server`. Preserve public module paths, aliases and mock implementations.

- Bind path placeholders by name. Decode the declared query, body and typed
  OData inputs. Use SDK request and response types directly where the JSON
  representation matches. Preserve serde names, schema names and nullable
  fields. Use an explicit adapter when the public shapes differ.
- In generated mode use `OperationBuilder` for the handler and the shared
  OpenAPI registry. With `openapi_docs`, the first two doc paragraphs give
  the summary and description. Set tags, parameter descriptions and error
  lists once per projection. For example, `errors(400, 404, 500)` sets the
  default and `error_set(list, 400, 500)` defines a reusable replacement.
  A method uses `#[rest(errors(list))]` or an explicit list. This documents
  responses. Domain error mapping and middleware still determine the wire
  response. Pin published operation IDs when names change.
- With `server = manual` generate the client and HTTP metadata. The provider
  registers every operation and schema itself, including error responses,
  auth plane, limits and middleware. Reject generated OpenAPI options,
  `visibility`, `#[exposed]`, `#[internal]`, `#[anonymous]` and other per-method
  server settings in this mode: nothing would apply them. Use it for custom
  dispatch, response headers, streaming or unsupported extraction. No method hooks or automatic
  fallback. Existing standalone projections retain their explicit markers.
- gRPC stays opt-in under [ADR-0008](ADR/0008-cpt-cf-binding-adr-grpc-projection.md).
  Keep the separate protobuf mapping, generated client and hand-written
  tonic service. They share the base and lifecycle rules. HTTP metadata
  cannot describe protobuf compatibility or stream framing.

#### Retry eligibility and endpoint replacement

| Combined REST method | Client retry eligibility | Resolver replay |
|---|---|---|
| Unary `SafeRead` | On by default, `#[no_retry]` disables it | At most one eligible replay |
| Unary `IdempotentWrite` | Explicit `#[retryable]` requires server-side deduplication | Never |
| `NonIdempotentWrite` or stream | Reject `#[retryable]` | Never |

The retry column is enforced by the macro. The replay column is the target:
today a resolving client looks the endpoint up once per call and never replaces
it, so only the client policy decides the number of attempts.

Preserve explicit retry semantics for standalone projections. Compare attempt
counts before migrating. A retry marker permits the configured client policy.
It never grants the resolver permission to replay a write. In a resolving
client, use one shared attempt budget and deadline. A replacement read consumes
the retry allowance. Disable nested retries on that path. Require a replayable
request, a confirmed connection failure and a different serving endpoint.
A timeout or cancellation cannot trigger failover. Test dispatch counts with
both layers enabled, including zero retries under `#[no_retry]`.

#### Register several contracts and publish safely

Use `#[provides]` for two independent decisions. `transports` controls
which outbound client the configuration can select. `expose = [rest]`
asks the host to mount incoming HTTP routes. Apply it to the whole list
or only to individual entries. Without it, preserve the current behavior,
including any hand-written `RestApiCapability`. No listener opens just
because a gear links the SDK or enables a client feature.

1. For each exposed contract, require a concrete provider with an
   unconditional local factory and an available server registrar. Reject
   unsupported protocols, missing server support and conditional or manual
   wiring with a diagnostic. Leave those providers on explicit registration.
2. Resolve a typed registrar for the contract and projection. Generated
   projections provide it with `rest-server` or `unconditional`. A custom provider supplies
   the same interface for the whole projection. The generated server
   implements `toolkit::api::RestRegistrar` for `dyn Contract`, so aliases,
   re-exports and versioned modules work. A manual server or a standalone
   projection names a function with `rest_registrar = path`. The host checks
   that it registered every required operation of the HTTP binding.
3. Build the local service once during provider wiring. Retain it by
   provider and contract type. Share it with the provider's own SDK calls.
   Even if `clients.provides` selects a remote client, mount only the
   retained local service. Looking up the outbound client could send an
   incoming request back to the same endpoint.
4. Compose one REST capability per gear. Run the selected registrars
   against the same router and OpenAPI registry in deterministic order.
   Append any explicit capability for disjoint routes and preserve its
   health check and directory advertisement policy. Each route of an exposed
   contract has one owner. Reject a method/path pair or operation ID that it
   shares with another contract or a manual route before publication, and
   name both owners. The checks see what goes through `OperationBuilder`. A
   bare `Router::route` stays invisible to them and still panics in axum on
   a duplicate.
5. Exposing a contract changes nothing for hand-written capabilities. Each
   still receives the router built so far, so a `.layer()` it adds covers the
   same earlier routes as before, plus those of exposed contracts. Two
   hand-written routes that collide with each other are left to axum and the
   OpenAPI registry, as in a process without exposure. A contract's registrar
   gets a router of its own, and its layers cover that contract alone.

Prepare routes privately. Follow the [provider lifecycle](ADR/0004-cpt-cf-binding-adr-consumer-wiring.md#provider-lifecycle)
for both server modes. A prepared router does not authorize dispatch.
After the provider's required hooks and wiring succeed, expose only ready
targets with their required authentication. Advertise a remote endpoint
only once it can serve. Verify failed setup, missing authentication and
partial registration on a shared listener. An unrelated provider can still
be starting. Process readiness remains a separate check.

#### Resource Group provider example

This is the target of its migration, not the current gear. The gear author opts in once for the two REST contracts from [#6476](https://github.com/constructorfabric/gears-rust/pull/6476). This
excerpt omits consumer declarations and the struct body.

```rust
#[toolkit::gear(
    name = "resource-group",
    capabilities = [db],
    gts_publication(crates = [resource_group_sdk]),
)]
#[toolkit::provides(
    contract = [
        resource_group_sdk::ResourceGroupApi(local = Self::build_api),
        resource_group_sdk::PlatformResourceGroupReadApi(local = Self::build_platform_reads),
    ],
    transports = [local, rest],
    expose = [rest],
)]
pub struct ResourceGroup { /* service state */ }
```

The host mounts **17 operations**. The gear declares only
its database capability. Its REST capability follows from `expose`.
The SDK defines the shared request and response types. The gear keeps
its business logic, authorization and any custom HTTP behavior.

| Contract | Audience | Operations | Target registrar |
|---|---|---:|---|
| `ResourceGroupApi` | Tenant | 12 | Provider supplies the complete tenant registrar |
| `PlatformResourceGroupReadApi` | Internal | 5 | Generated |

Tenant deletion stays outside this declaration. Keep the ownership check
and cleanup in process until [#6534](https://github.com/constructorfabric/gears-rust/issues/6534).
That issue proposes a synchronous internal ownership check for soft deletion
and a tenant-erased event for hard deletion. Resource Group consumes the
event idempotently. Never expose a cleanup endpoint. Only the ownership
check would add an HTTP operation, bringing the total to 18.

The isolated prototype registered 19 operations on 15 paths, including two
experimental tenant lifecycle endpoints. It matched its own OpenAPI baseline
and kept inbound requests local under an outbound override. Those results
do not establish compatibility with the 17-operation release baseline.
See the [migration checks](#resource-group-migration-and-release-checks).

#### REST compatibility checks

The first generator change must cover the cases below. Test the new form
against the existing declarations in fixtures before migrating individual
gears. A successful expansion alone cannot establish compatible HTTP behavior.

`testing/rest-contract-parity` holds these fixtures for the six migration
targets. Its build script reads each SDK's published projection and generates a
combined-form twin, and the tests send the same calls through both. When a gear
migrates, remove its target there: the two sides would then be the same code.

| Case | What must remain observable |
|---|---|
| Provider exposure | With no `expose`, publish no additional routes. Exercise a list with only one exposed entry, parallel versions, a local-only client and a remote override. Verify that a missing registrar or duplicate route fails before publication. |
| API Contracts v1 | Separate SSE and multipart clients. Preserve the request Accept header, response media type, boundary handling, stream items and errors on open, including a missing boundary after HTTP 200. Keep the gRPC projection working. |
| API Contracts v2 | Generate both unary handlers. Preserve explicit retry for the keyed charge and the existing invoice read policy. |
| License Enforcement | Preserve all 32 methods including the two lists. Derive the query from the SDK type and retain typed filter and order descriptions for grants and packs. |
| Quota Resolver | Keep the single tenant operation custom with the existing rate-limit zone after authentication. Check the security context and gateway policy. Register the platform contract separately. |
| AuthN, AuthZ and License Resolver | Use `#[no_retry]` when converting `authenticate`, `evaluate`, `evaluate_batch` and both `is_licensed` methods. Count calls. Preserve the AuthN client exports, error handling and TLS settings. |
| Quota Enforcement | Mount all three projections on the same host. Verify distinct routes, operation IDs, access policies and client options. |

**Streaming.** The client must be able to select multipart independently
of server generation. Reject an unsupported framing at compile time. Never
silently choose SSE for a declared multipart feed. A transport-specific
selector in the combined declaration belongs to the emitted REST projection.
Keep the stream's immediate or fallible open semantics on the base. This
does not add generated streaming handlers.

**Compatibility gate.** Exercise local-only, client, server and combined
feature builds. Compile existing implementations, mocks and third-party-style
imports. Reject partial `#[server_manual]` in the new form and server metadata
in custom mode. Keep standalone declarations working. Compare captured
requests, attempt counts, negative responses and the published spec. Include
HTTP 429 and 504, timeouts and Retry-After on 503. A new resolver policy must
not multiply client retries. Merge compatible generator work separately
from examples and per-gear conversions.

#### OData compatibility matrix

**Required in the first generator PR.** For each operation record what the
server accepts, what it executes and what it documents. These can differ.
Derive the client encoding and generated route from the same operation
description. Apply the same tests to a custom registrar. Keep existing
standalone APIs and full-result calls compatible.

| Area | Behavior to preserve and test |
|---|---|
| Query decoding | Use the shared [HTTP extractor](../../../libs/toolkit/src/api/odata.rs) for plain and composite queries. Decode SDK-specific parameters alongside OData in one public query argument. Preserve names, escaping, defaults, duplicate and unknown parameter handling, validation order and HTTP 400 bodies. A malformed OData option is a problem. A malformed parameter of the gear gets the same status, headers and body as axum's `Query` beside `OData`, which hand-written lists use. |
| Expressions | Round-trip `eq`, `ne`, `gt`, `ge`, `lt`, `le`, `in`, `and`, `or`, `not`, precedence and grouping. Cover nested paths, null, UUIDs, timestamps, Unicode and escaped quotes. Retain per-field types, nullability, operator restrictions and length, depth and node limits. |
| Functions | Preserve each field's allowlist. On Resource Group, exercise `contains`, `startswith` and `endswith` on names. Expect 400 for `contains(id,'x')`. The parser can forward `length`, `concat`, `substring` and `tolower` even though this service rejects them. Preserve Event Broker's own evaluator and Graph Storage's dynamic payload paths. |
| Ordering and paging | Preserve `$orderby` fields, directions, tie breakers, defaults and page limits. Standard clients send `limit` and `cursor`. Preserve extractor aliases `$top` and `$skiptoken`. Omit explicit order when following a cursor. Reject conflicting spellings, raw cursor plus order, invalid cursors, zero limits and unsupported options such as `$skip` under the shared rules. Compare both cursor directions and reject changed filters where the cursor binds them. |
| Mixed queries | Exercise both License Enforcement lists using `ListQuery`, including permitted and denied `include_subtree`. Preserve Account Management's `recursive`, Types Registry's `pattern` and `depth`, and Usage Collector metadata keys. Keep each operation's rules for which arguments bind a cursor. Where a gear parses these itself, a generated route may refuse differently: Account Management takes the last of two `recursive` keys and answers a malformed one with its own problem, and Usage Collector's `metadata.<key>` names are not known in advance. Keep a custom registrar there. |
| Response selection | Compare absent, empty, unknown and repeated selections against each existing endpoint. Preserve [selection helper](../../../libs/toolkit/src/api/select.rs) behavior where used, including case-insensitive keys, whole objects, dotted paths and arrays. Check omitted keys versus explicit null, row order, page metadata, single-object reads, ETags, conditional GET and empty 304 responses where supported. Apply access rules before selecting fields. |
| OpenAPI | Compare names, types, descriptions, defaults, constraints, documented aliases, extra parameters, schemas and errors. Declare filter, order and select independently. Preserve `x-odata-filter` and `x-odata-orderby` with distinct field sets, as in License Enforcement, and Usage Collector's documented `$top`. Advertise only the published options. |

#### Model Registry field selection

[Option A at the call site](ADR/0004-cpt-cf-binding-adr-consumer-wiring.md#typed-field-selection)
adds a typed result to an existing operation. It creates no route, operation
ID, discovery identity or OpenAPI schema per consumer.

1. **SDK author.** Define the public response mapping once. Generate a typed
   field descriptor from selectable entries in that mapping. For example,
   `ModelFields::name` reads `entry.model.name` locally and uses JSON key
   `name`. The public name, wire path, Rust type and nullability must agree.
   Explicitly map nested shapes and renamed fields before exposing them.
2. **Consumer.** Derive `Projection` on a named result struct. The derive
   emits the field list, typed local accessors and a partial response decoder.
   Reject unknown names, incompatible types and empty projections at compile
   time. Reject an additional raw `$select` on this call as invalid input
   before dispatch. Preserve the caller's query and existing raw API behavior.
3. **Binding.** Generate a generic extension such as `ModelListExt` over an
   object-safe operation that accepts a validated field list. The binding
   must retain the selected local or REST implementation through lazy handles
   and resolving proxies. Dispatch before fetching a full page. Use the same
   caller context, deadline, retry policy and authorization as the original
   call. A local-only build needs no HTTP router. Keep the existing SDK
   trait, return types and mock requirements unchanged.
4. **Local.** Compute the same normalized filter hash as the HTTP extractor
   before paging. Map the authorized SDK results in memory and preserve
   `page_info`. This path makes no promise of fewer database reads.
5. **REST.** Add the derived `$select` to a copy of the query. Keep the
   filter, ordering and paging rules above. Decode selected keys directly
   into the requested shape. Ignore extra fields. Reject malformed values and missing
   selected keys by default. Accept explicit null only on nullable fields.
   Decode an omitted key as `None` only where the wire mapping explicitly
   encodes `None` by omission, as for Model Registry's `info.base_url`.
   Test omitted, null and present values against local results. Reject a
   missing required parent even if its child allows omission. Never fill
   missing full-model fields with defaults or retry with a wider selection.
   Keep the same rules for selected single objects without a page wrapper.

**As built.** The derive is `toolkit_odata_macros::Projection`. `toolkit-odata`
has the trait of the same name, the field map macro `selectable_fields!` and
the local and REST halves of the rules above. The
[example crate](../../../examples/toolkit/model-registry-select) applies them to
the model list, nested `info` and `approval` included. Its tests run the gear's
own router and service and compare the local, fixed-endpoint and resolving
clients. The SDK author writes the field map by hand, each entry checked
against the Rust type. Choosing the adapter through ClientHub or a lazy handle
remains implementation work, as do selected reads of single objects.

**Release checks.** Run the same consumer against both bindings, including
a resolving client. Capture actual queries and response keys. Test invalid
derives, conflicting selections and malformed partial responses. Compare
full and selected reads in Model Registry, Types Registry and CredStore
where supported. Include Resource Group as a control that returns full
rows even for an unknown selected field. Preserve its existing behavior.
Run old and new clients against both server versions with real credentials
and released binaries before switching a gear. If the mapping cannot
preserve an operation, keep its existing client path and the whole REST
projection's custom registrar.

#### Resource Group migration and release checks

Freeze the 17 operations from #6476 before switching registration.
Keep the public twelve-method `ResourceGroupApi` and its custom tenant
registrar. Generate the five platform reads. Switch these two contracts
to `expose = [rest]` and remove their previous mount calls in the same
migration PR. Keep the existing lifecycle until the host is ready.
Check the assembled router and OpenAPI for the absence of a tenant cleanup
endpoint. If #6534 has already added the platform ownership check, include
it in the baseline and verify its authentication and absence at the edge.

The experimental split generated 16 of 19 handlers. The remaining three
needed a creation Location header, force-delete dispatch and byte-length
validation. Keeping the public trait required two server views, repeated
signatures and route option forwarding. The tenant module shrank from 503
to 456 lines. The views add no discovery identities. Reserve separate public
contracts for APIs with independent consumers or versioning.

1. Compile SDK consumers, existing implementations and mocks across the
   client/server feature matrix. Check full method coverage, HTTP bindings
   and operation IDs against the composed router. Compare the full OpenAPI
   snapshot, including policy metadata.
2. Run old client against new server and the reverse. Exercise every baseline route,
   both auth planes, OData, response headers, JSON nulls, error bodies and
   actual request counts. Keep raw and middleware tests for malformed PUT
   on update (400) and a missing name (422). The generated variant changed
   plain text to Problem Details and changed the normalized problem type
   from `about:blank` to `invalid_argument` despite identical OpenAPI.
3. The custom tenant candidate passed 16 mixed-version scenarios locally
   with a common ToolKit build. Repeat with released binaries, production
   authentication and the startup matrix before rollout. Keep the previous
   registrar available in the prior release for rollback. Never mount both.

#### Integration with startup and protected transport

Enable individual publication only when the full path from factory to
authenticated dispatch works. Before preparing a router early, check for
providers such as AuthZ Resolver that resolve their own service with `get()`
during REST setup. Use a private local service or retain legacy ordering.
Check the RG and TR plugin lookups before moving their providers. A lazy
handle cannot stand in for a required registration. Verify remote tenant deletion only once #6534 provides the ownership
check and cleanup event. Recheck the full AM and TR split after moving the hierarchy plugin
and testing required and optional root configurations.

Follow [the ADR-0013 rollout in #6471](https://github.com/constructorfabric/gears-rust/pull/6471)
for both server modes. Check effective `require_tls` on custom clients and
every replacement endpoint. Verify Directory and proxy addresses, static
REST and gRPC addresses, FIPS clients using Kubernetes DNS, internal Flight
Control routes and the GTS job against new connections. A listener switch
can interrupt calls. A TLS failure never authorizes replay or downgrade.
Test native enforcement before enabling the secure profile in a native
deployment. Test declared mesh protection separately. Tenant and platform
authentication still apply in either case.

### Lazy client bindings

**Implemented (#6851).** `bind()` is opt-in per call. Everything that uses
`get()` keeps the [eager path](#current-consumer-wiring). Parallel `init()`,
automatic provider wiring, individual publication and replay after a failed
connection are not part of it. They remain in the [prototype](#lazy-binding-prototype).

```rust
#[toolkit::consumes(contract = billing_sdk::BillingApi, from = "billing")]
#[toolkit::gear(name = "orders")]
struct Orders { billing: OnceLock<Arc<dyn BillingApi>> }

// In init(). Billing may initialize later, or bind a client of Orders.
let billing = ctx.client_hub().bind::<dyn BillingApi>()?;
```

#### From a declaration to a target

`#[contract]` generates a forwarding client. `#[consumes]` submits a
`BindingDemand` and `#[provides]` a `ProviderRegistration`. Just before
application `init()`, HostRuntime turns each demand into a plan for one consumer
and one contract. A plan alone changes nothing. The first `bind()` installs the
handle, and later calls return the same one. `bind_scoped()` installs one handle
per scope from the same plan.

| Provider named by `from` | Target, fixed for the life of the handle |
|---|---|
| Runs here and offers `local`, or its `clients.provides` entry selects a transport | Only what that gear registers through its own hub view |
| Runs here, offers no `local` and has no configured transport | The consumer's own proxy from consumer wiring |
| Is not in this process | The consumer's own proxy, over REST or gRPC, discovered or with an explicit endpoint |

A local provider that is late or failed is therefore never replaced by a remote
call. `bind()` returns an error that names the reason in these cases:

- the gear does not declare the contract, or consumes it from two providers;
- the consumer or the provider is a system gear. Those are wired earlier, use `get()`;
- the provider runs here and its type has no `#[provides]` for the contract.
  A generic gear type submits no registration;
- the contract has no lazy client. It needs `#[contract]`, no supertraits
  other than `Send`, `Sync` and `'static`, `&self` methods without `where` or
  `cfg`, results that do not borrow from the provider, parameters that do not fix
  its lifetime, and error types that name no lifetime of the method and implement
  `From<CanonicalError>`. A contract without a lazy client still compiles and
  keeps `get()`. Its lifetimes have to be visible, `Name<'_>` and not `Name`. See
  `LazyContract` for the exact rules;
- the call uses the process-wide hub, or comes before planning or after shutdown.

#### Owner and peers

With a transport in `clients.provides`, `wire_<contract>` registers the transport
client and the local implementation as one entry. The view of the gear that
registered it gets the local one. Every other view and the process-wide hub get
the transport client. The rule covers `get`, `try_get`, `try_get_local`, the
scoped lookups and bound handles. Handwritten wiring gets it from
`register_with_local` and `register_scoped_with_local`.

The local factory now also runs under a transport override, once per
`wire_<contract>` call. With `expose = [rest]` the routes and the provider's own
clients share the instance it builds, whatever `clients.provides` selects.

If the factory fails under an override, the result depends on who needs the
local implementation:

| Provider | Factory fails under an override |
|---|---|
| Exposes the contract | `wire_<contract>` returns the error and startup fails. The routes have nothing else to serve |
| Consumes its own contract | Startup fails at the binding or wiring check |
| Neither | Wiring logs a warning and peers keep the transport. The provider's own lookups find nothing. They never fall back to the transport client or a proxy |

#### Replace a registration

Registering a contract again replaces its whole entry in the hub: the client for
peers and the owner's local client. It never changes published routes. They hold
the instance that `wire_<contract>` built before the host composed them, until the
process ends. Hot-swapping the implementation behind published routes is not
supported.

| After startup | Hub lookups and bound handles | Published routes |
|---|---|---|
| The provider calls `register_with_local` through its own view | The owner gets the new local client, peers the new peer client | Keep the first instance |
| The provider calls `register` through its own view | Everyone gets the new client, so a transport override no longer applies | Keep the first instance |
| The provider calls `wire_<contract>` again | The factory runs again and its result is registered as at startup | Keep the first instance |
| Another gear registers the contract | `get()` returns its client to every gear, the provider included. A handle bound to the provider reports `BINDING_PENDING` | Keep the first instance |

A client that a gear already got from `get()` also stays as it was. Only bound
handles look their target up again.

For an exposed contract, a new registration therefore splits the state of the
routes from that of the gear's own calls. Do not replace it. If the implementation
has to change at run time, keep the registered service and swap the state inside
it, so that routes and clients see the change together. Otherwise restart the
process. Tests register their mocks before the consumer looks them up.

#### Scopes

`bind_scoped()` uses exactly its scope: the provider gear's registration, or a
client that the consumer registered with `register_scoped_remote_proxy`, for
example one for an explicit endpoint. Register that client before the bind. It
then takes the place of the planned target and is seen by no other consumer,
scope or direct lookup. Consumer wiring creates only unscoped proxies, so a
scoped provider in another process needs such a client. Selection
[across gears](#select-an-instance-of-the-same-contract) is still a proposal.

#### Calls, waits and lifetime

A handle looks its target up on each call. It caches the target weakly, together
with the hub revision. Any registration, replacement or removal invalidates the
cache. Handles hold neither the hub nor a provider, so gears can bind each other
in a cycle.

| Situation | Result |
|---|---|
| Target missing, during startup or later | `BINDING_PENDING` at once |
| Same, `async` method within `with_binding_deadline(deadline, cancel, call)` | Waits for the registration. The consumer's own generated proxy also looks an absent provider up again until the deadline, even past its own client `timeout`. Other Directory errors end the call |
| Deadline or cancellation during the wait for a registration | `BINDING_DEADLINE_EXCEEDED` or `BINDING_CANCELLED`. Nothing was called |
| Deadline or cancellation after that, including discovery inside a proxy | `CALL_DEADLINE_OUTCOME_UNKNOWN` or `CALL_CANCELLED_OUTCOME_UNKNOWN`. The provider may have executed the call |
| Runtime shut down or hub dropped | `BINDING_EXPIRED`. Calls that wait for a registration or for an absent provider end. A call that found its provider, or is in its first Directory lookup, runs on |

All are `ServiceUnavailable` with that `reason`. The deadline is absolute and
covers the wait, the lookup and the call. A nested one only shortens it. A
spawned task does not inherit it. Synchronous methods and streams with an
immediate open never wait. The target is called once and the binding adds no retry.
The client `timeout` still bounds each Directory lookup and each attempt of the call.

Only the bound call waits for an absent provider. A client from `get()` within
the same deadline still reports it after one lookup, and so does a handwritten
client that calls `resolve_within` itself, such as the cluster SDK's.

Application `init()` is still sequential. Waiting there for a gear that has not
initialized yet cannot succeed and ends at the deadline. Store the handle, or
make the call in a spawned task or a later phase.

HostRuntime checks the targets bound during `init()`. Local and scoped targets
must exist when `init()` ends, unscoped proxies after consumer wiring. A missing
one fails startup. A first `bind()` after `init()` needs its target at once.
Handles are retired at the end of shutdown, after the stop phase, so a gear can
still call its bound clients in `stop()`.

#### Tests of a consumer

A unit test without a runtime has no plans. Install the handle, then register the mock
through the provider's view:

```rust
hub.for_gear("orders").install_binding::<dyn BillingApi>("billing")?;
hub.for_gear("billing").register::<dyn BillingApi>(mock);
```

The code is in `libs/toolkit/src/binding.rs`, `binding/deadline.rs`,
`binding/discovery_wait.rs` and `client_hub.rs`. Startup tests with both `init()` orders, a REST override,
explicit endpoints, late discovery and legacy consumers are `lazy_binding_cycle.rs`,
`lazy_binding_remote.rs` and `lazy_binding_discovery.rs` in `examples/toolkit/api-contracts/api-contracts/tests/`.
`exposed_own_client.rs` there covers exposed contracts under an override and after a replacement.

### Lazy binding prototype

**Under review in [ADR-0004](ADR/0004-cpt-cf-binding-adr-consumer-wiring.md#lazy-contract-bindings)
(#6286, implementation #6285).** This section describes the parallel lifecycle, publication and
recovery that would extend the implemented [lazy client bindings](#lazy-client-bindings). Where the two
differ, that section describes the code. The [existing path](#current-consumer-wiring)
remains the default for unmodified deployments.

#### What changes for a gear author

```diff
-// The provider must have registered before this line.
-let payments = ctx.client_hub().get::<dyn PaymentApiV2>()?;
+// In init(), acquire a handle even if the provider is still starting.
+let payments = ctx.client_hub().bind::<dyn PaymentApiV2>()?;
 // The call stays the same in embedded and remote deployments.
 let invoice = payments.get_invoice(caller, invoice_id).await?;
```

Keep the SDK declaration on the consumer. On the provider, keep `#[provides]`
and the factory. Remove the manual `wire_*` call when the contract is eligible
for automatic wiring. Keep setup work in `init()`. If no hooks remain, write
`impl Gear for MyGear {}`. The host supplies the default no-op hook.

#### What the host enables

These options belong to the PoC host. Gear authors do not set them.

| Host configuration | What a caller can rely on |
|---|---|
| Existing sequential lifecycle | Eager wiring keeps its current phases. A lazy handle alone cannot make a later provider run |
| `with_parallel_application_init()` | The prototype prepares proxies for absent application providers and gives async calls in application `init()` a waiting budget. A remote host can still hold routes behind its process barrier |
| `with_individual_publication(...)` | Also enables parallel init on that host. Selected providers can finish and publish independently. Enable this on the serving side for calls that must progress before its process barrier |

An in-process gear without a matching `#[provides]` declaration does not qualify
for the early remote-proxy step. Check its registration path before migrating.
The implicit waiting budget ends when `init()` returns. It does not cover
`post_init()` or `start()`.

#### How a one-way startup call works

A and B consume each other's contracts. A needs one read during startup. B only
stores a handle to A. This example starts A first, the case that an eager lookup
cannot handle without ordering.

```text
HostRuntime          A                             B
prepare plans        handle available on bind      handle available on bind
start eligible work  init()                        init()
                     bind(B) returns               bind(A) returns
                     read B, wait                  finish required hooks
                                                   wire enabled contracts
                                                   publish B
                     read completes <------------- B can serve
                     finish required hooks
                     wire and publish A
check process gates  /readyz can become 200 when all checks pass
```

If B finishes first, the read can proceed immediately. If C needs A during
`C.init()`, the same sequence unblocks C after A. If B also requires a call to
A before B can finish, neither can publish. The deadline bounds the wait.
An unhandled error fails startup. A retained legacy edge delaying A until B finishes also blocks a required call from B to A. The host does not promise a tie-break order
or attempt to infer cycles from application code.

#### Plan and resolve the target

Planning, targets and weak handles are [implemented](#from-a-declaration-to-a-target).
The parallel lifecycle adds two rules:

- For an absent provider, prepare the consumer's resolving proxy before its
  initializer can call it. Today consumer wiring creates it after `init()`.
- A conditional local contract that is disabled must not silently select a
  remote provider.

For a plugin chosen at call time, use [scoped binding](#select-an-instance-of-the-same-contract).

#### Publish each provider independently

Independent initializers can run concurrently. A retained `deps` edge still gates
its dependent. Start newly eligible work without waiting for unrelated peers.
The host owns the in-flight work and stops pending initialization on failure or
cancellation. A failed startup discards its hub.

[ADR-0004](ADR/0004-cpt-cf-binding-adr-consumer-wiring.md#provider-lifecycle)
distinguishes handle acquisition, private construction and publication.
Caller A can acquire its handle before, during or after provider B's startup.
Only B's hooks, automatic wiring and publication have a fixed order.

| Stage | What the host can expose |
|---|---|
| A acquires a handle | Resolve the declared binding plan. Returning a handle neither constructs B nor makes B callable. |
| B prepares its implementation | Run B's `init()`, `post_init()` and `start()` in order. Keep any service state created by those hooks private. Other completed providers may serve. |
| The host publishes B | After the hooks succeed, run automatic wiring. A local factory may return prepared state or create the implementation here. Publish B's registrations together after all required wiring succeeds. Install and advertise each remote surface only with its required authentication in place. |
| A later peer fails | Abort startup and withdraw serving state. Already executed calls may have changed state |

Stage all of B's automatic registrations privately. Validate required
targets against the staged set before exposing any of them to hub lookups
or waking waiting handles. On failure discard the set and abort startup.
This boundary covers one provider. It does not delay a completed peer.
Direct `ClientHub::register` is immediately visible and cannot implement
this staging by itself.

Automatic wiring runs in HostRuntime. Calling `Gear::init()` directly does not
run it. Evaluate conditional factories against initialized state. A registration
from the same owner can satisfy the step. Factories needing temporary inputs can
opt out with `auto_wire = false`. Check required targets after wiring. A missing
required registration fails startup. A missing discovered endpoint is a separate
readiness condition.

Individual publication changes the meaning of the old process-wide `post_init`
barrier. Only opt in providers whose hooks can finish independently. Do not mix
early manual registrations into this guarantee. Retain the existing barriers
for legacy gears. The PoC selects the participating surfaces explicitly and
restricts individual OoP publication to authenticated loopback hosts. Production
listener isolation and TLS integration still require verification.

#### Route calls by the owning gear

The split between the owner and its peers is [implemented](#owner-and-peers) for
hub lookups, bound handles and the incoming routes of an exposed contract,
generated or from a custom registrar. Automatic wiring and staged publication
are not.

Use the gear identity of the ClientHub view obtained from
`GearCtx`, independent of the request identity. Passing a handle to another
gear preserves its original binding. Keep domain and authorization checks.

| After B publishes | Default | B sets `clients.provides` to REST or gRPC |
|---|---|---|
| B's own view | Local service | Same local service |
| Generated incoming REST handler, if exposed | Local service | Same local service |
| Another gear's view or the process hub | Local service | Configured transport client |

For peers, `try_get_local` checks
the provider slot and can still return a transport client.

Run the local factory once during wiring even with an override and no
`expose`. Audit factories for new startup costs and side effects. If local
service is required by default routing, exposure or a required self-binding,
failure aborts startup. If only optional self-access needs it, log a warning
and keep the configured transport for peers. B's lookup remains unavailable
and must never fall back to a proxy. Single-client registrations, contracts
without a local implementation and absent providers keep their existing
routing.

The prototype verified the split for REST and gRPC and reused the same
local instance for incoming REST. It published one contract record at a
time. Staging multiple contracts together remains implementation work.

#### Select an instance of the same contract

**Proposed for Contracts 1.0 (Option B).** Keep `from` and `bind()` for
fixed dependencies. A gear can also consume a contract whose providers
have different gear names. Omit `from` only when the contract supplies a
typed adapter for dynamic binding. Reject unsupported omissions at compile
time. The adapter defines the stable contract key, scope encoding and
supported transports. Use the consumer's transport policy and credentials.
No provider name is needed to configure a dynamic lookup.

For example, the [rate aggregator](../../../gears/bss/rate-provider/rate-provider/src/infra/discovery.rs)
chooses a plugin instance from Types Registry by vendor and priority.
Its GTS instance ID identifies a source without telling us which gear
hosts it. The [consumer declaration and call](ADR/0004-cpt-cf-binding-adr-consumer-wiring.md#scopes-and-transport)
use the same Rust interface for local, REST and gRPC calls.

| Lookup | Selection |
|---|---|
| `get_scoped` or `try_get_scoped` | Read only the exact published provider entry. Apply the owner rule. A miss returns an error or `None`. |
| `bind_scoped` with a named provider | Require both scope and provider to match. Retain the original gear view across cache invalidation. |
| `bind_scoped` with an explicit consumer proxy | Use only its configured endpoint. Direct lookups cannot see this proxy. |
| `bind_scoped` without an explicit binding | Create a handle using the typed adapter. Resolve each call as described below. |

1. Check the exact contract and scope in the caller's gear view. For a
   published provider, the owner uses its local implementation and peers
   use the provider-selected client. Legacy single-client entries still
   share that client. A known local provider awaiting publication, a failed
   factory or a missing required local target cannot trigger remote fallback.
2. Only for an absent registration with remote discovery enabled, ask
   [Directory for the exact contract and scope](../toolkit-oop/DESIGN.md#cross-gear-discovery-for-scoped-contracts).
   Use the configured transport. Require exactly one eligible target.
   Never fall back to another scope, transport or ordinary client.
3. Apply the existing deadline, retry and authorization rules to the chosen
   source. Only the gear may select another plugin after failure. Obtaining
   a handle early creates no startup edge to every plugin and changes no
   publication phase. It also adds no startup probe or readiness gate. A miss
   fails the call. A gear that needs at least one source reports that through
   its health check (plugin policy in #6191 and #6179).

Key handles by consumer, contract and scope. Reject duplicate strict
registrations. Legacy `register_scoped` replaces the entry and invalidates
cached targets. If caching addresses, isolate selectors, protocols, gRPC
service names and consumer settings. Recheck local ownership before reuse.

**What the prototype verified.** Two processes ran
`bss-rate-provider-ecb-plugin` and `bss-rate-provider-http-json-plugin`.
Selecting their respective IDs returned `ecb` and `bank-x` over both REST
and the same test gRPC service (`fixture.Rates`). Each uncached lookup used
one Directory call. After ECB deregistration the aggregator selected
`bank-x`. Unknown and duplicate eligible sources failed closed.
The test used a SQLite-backed Types Registry, a gRPC Directory, hand-written
transport adapters, an explicitly installed factory and synthetic quotes.
It did not test generated BSS clients, production authentication or a
replicated Directory.

#### Readiness and Directory

A shared listener may serve B while A's routes remain unavailable. Install the
appropriate authenticator before exposing each surface. A process can return
503 on `/readyz` during this interval. Waiting for the entire process to become
ready would deadlock a caller that needs B to finish its own startup.

- **Contract availability** concerns a particular provider. Do not advertise
  unfinished operations to break a mutual wait.
- **Discovery** supplies a candidate address. Ordinary lookup prefers serving
  instances and retains the [startup fallback](ADR/0004-cpt-cf-binding-adr-consumer-wiring.md#discovery-and-readiness).
  The prototype host prompts lease renewal when startup completes and after a registration
  that was still reporting `Starting`. On main the change waits for the next renewal.
  A stale `Healthy` lease can outlive a process.
- **Process readiness** combines lifecycle, initial discovery and health.
  Local and static targets need no Directory probe. On main every outstanding
  target holds 503. In the [proposed policy](#readiness-policy-for-contracts-10) only
  selected targets do. A first successful resolution
  cannot prove continued reachability. Continue resolving calls after startup.
- **Domain readiness** belongs to the provider. For example, an AM hierarchy read
  must guard a required local root even if the service has a Directory entry.

#### Readiness policy for Contracts 1.0

**Proposed, opt-in (#6226, PR 1).** The rules are in
[ADR-0005](../toolkit-oop/ADR/0005-cpt-cf-adr-eventual-readiness.md#proposed-readiness-policy) and the
host design is in [OoP DESIGN](../toolkit-oop/DESIGN.md#readiness-policy-for-contracts-10). The policy
works with `get()` and `bind()` and does not depend on parallel `init()`. Consumer wiring supplies its input.

1. PR 1 must expose the declared provider, transport and versioned gRPC service on active
   consumer registrations before wiring. Today a registration only identifies the two gears
   and the wiring function. A `Local` outcome cannot distinguish services. Preserve existing
   registrations, but reject a critical selection that cannot be validated from metadata.
2. Validate every selected target against those declarations before starting system gears,
   migrations or admission. A misspelled service fails even when the provider runs locally.
3. Build the probe set from actual discovered `Remote` and `RemoteGrpc` outcomes across batches.
   Key it by provider, transport and gRPC service. A local or static override removes only its
   own consumer. After the last batch, report any valid selection with nothing to discover.
4. Share one initial probe per target. Stop it after first resolution. Calls continue to use
   the resolver. A later batch cannot reopen a resolved target.
5. Keep `bind_scoped` without a named provider out of the target set. It has no target until a call.

An ordinary named discovery target can report call failures and recovery on opt-in (P10 #6856).
Apply this also to targets selected for initial discovery, without reopening the gate.
Keep all scope-specific lookup failures out of these observations, even for named providers. See
[observed failures](ADR/0004-cpt-cf-binding-adr-consumer-wiring.md#observed-failures-after-startup).

#### Waiting and recovery

Async bound calls in parallel `init()` inherit cancellation and an absolute
deadline in the current task. A call cap or nested deadline may shorten the
remaining budget. Explicit scopes use `with_binding_deadline`. Spawned work
needs its own propagation. Without a waiting scope a missing local target
returns `BINDING_PENDING`. Synchronous methods and immediate stream opens do
not wait for local registration.

A caller still waiting for the local target or proxy installation has not dispatched.
Once the operation enters the remote proxy, even a timeout during discovery
may be reported conservatively as an unknown outcome. Never authorize a retry
from that error alone.

1. Reuse an address for a safe read only while its topology watch is confirmed
   and the cache entry is fresh. Invalidate the affected REST gear or gRPC service
   on change. Reset on a history gap. With an unavailable watch, resolve safe
   reads on demand. A typed absence can be awaited within budget. A Directory
   backend error ends recovery.
2. A confirmed socket disconnect on an eligible unary `SafeRead` can trigger
   one replacement lookup sequence. The request must be replayable by the
   generated client. This policy is opt-in and does not stack with explicit
   SDK retries. Application failures, status codes alone, TLS failures, writes
   and streams do not qualify.
3. Temporarily exclude the failing URI on that route. Ask Directory for a
   different serving address and require acknowledgement of filtering. An old
   server can answer ordinary discovery but cannot authorize this replay.
   Directory supports this through the
   [filtered lookups](../../../libs/system-sdks/sdks/directory/README.md#replace-a-failed-endpoint).
   A late failure from an excluded URI must not evict the replacement.
4. Concurrent retries share the filtered lookup within one resolver, route
   generation and exclusion set. Each caller retains its deadline. If the task
   doing the lookup is cancelled, another waiter can take over. Share a brief
   negative result or backend error too, so waiters do not queue separate RPCs.
5. Reapply the consumer's TLS and authentication policy to the new endpoint.
   Never downgrade to plaintext. A second disconnect ends this request. A later
   independent call can prefer another replica or use a recovered original URI.

The PoC uses a 1.5 s cache TTL, up to 750 ms for rediscovery inside the call
budget, and up to 16 failed URIs per route for 5 s. A filtered result can be
shared for 50 ms on success or 15 ms on absence or error. These are experimental
settings. There is no cross-process coordination of lookups.

#### Verification matrix

Run the following checks on generated clients. Exercise startup in embedded and
split hosts, then run transport failures over REST and supported gRPC paths.

| Scenario | Required observation |
|---|---|
| B pauses in `post_init()` or `start()` | A can hold a handle. B can use prepared private state. Observe zero dispatches to B until publication. Fail either hook and verify no publication. |
| B selects an outbound REST or gRPC override | B's lookups, declared handles and incoming handler share one local instance with zero outbound calls. Peer and process views use the configured transport. Repeat with both cache orders. After a [replacement](#replace-a-registration), lookups and handles follow it and the published handler keeps its instance. |
| Same trait, separate aggregator and source scopes | Test REST/REST, REST/gRPC, gRPC/REST and gRPC/gRPC. Count calls per endpoint. Removing the source must fail the single-source fetch without rerouting it to the aggregator. |
| Dynamic scope across two gears | Exercise both sources over REST and a shared gRPC service name. Reject unknown, ambiguous, unhealthy and wrong-service matches. Verify that only the aggregator switches sources after removal. |
| Scoped handles | Test owner and peer in both cache orders, removal, replacement, failed local construction and isolation of explicit remote proxies. |
| Local factory fails under an override | Optional self-access fails without remote fallback while peers retain their client. Exposure or required local access fails startup. |
| B stages two contracts and the second blocks then fails | No view or waiting handle can reach the first. Verify both become visible together on success. |
| Legacy provider registers explicitly in `init()` | Its existing lookup in `post_init()` still works. Verify consumed proxies are also installed before that hook. |
| Cyclic handles, one-way read and C → A → B | Both start orders converge when providers succeed within budget |
| Mutual waits or cancellation | Bounded exit without publishing an unfinished provider |
| Delayed or failed hooks, shared listener | No call reaches an unfinished gear. A completed peer can serve with AuthN while the process is unready |
| Mixed legacy and migrated consumers | Eager lookup, conditional wiring, settings isolation and shutdown still work |
| Concurrent disconnects | Exercise both one shared binding and distinct consumer proxies. Count discovery RPCs separately from dispatches |
| B1 then B2 die with valid leases | Two independent reads can recover via B2 then B3. No third dispatch for one read |
| Restart on the same address | No automatic replay to the same URI. A new call on the same handle can succeed |
| Directory stalls past cache expiry | The caller deadline can end lookup with zero provider dispatches |
| Provider stalls on an open connection | One dispatch, unknown outcome, no replay. A new read works after recovery |
| Ordinary B absent under the proposed policy | Unrelated C serves in both hosts. `/readyz` is 200 and `/health` shows the degradation in both. Only the worker's `/readyz` has a JSON body, with `state` set to `degraded`. Without the opt-in `/readyz` is 503 |
| REST and gRPC to one provider, only gRPC selected | The gRPC target holds 503. The REST target only degrades |
| One consumer static, another discovered | The static consumer calls B at once. The target stays outstanding for the other |
| Dynamic scope with no provider, check results held fixed | The call fails. `/readyz`, `/health` and probe counts do not change |
| Registered source health check, all sources removed | With no other blocking condition, a check that reports `Degraded` keeps `/readyz` at 200 and `Unhealthy` gives 503. No scope adds a gate of its own |
| B fails after its first resolution, then recovers | No new probe. With no blocking check, readiness stays 200. A failed lookup marks B, a successful call clears it and other targets keep their state |

The Directory and provider stall experiments pause and resume processes. They do not simulate every
network partition. Verify credential rotation, replicated discovery, deployment
policy and per-gear business invariants separately before production rollout.

### Current consumer wiring

Shipped on main and governed by [ADR-0004](ADR/0004-cpt-cf-binding-adr-consumer-wiring.md) (accepted):

- `#[toolkit::consumes]` generates a `ConsumerRegistration`. HostRuntime wires system and GTS publication clients early, then remaining consumers after application `init` and before `post_init`. A shared provider registration, including a provider-selected transport client, wins (`WireOutcome::Local`); otherwise the owner gets its own resolving client (`Remote` over REST by default, `RemoteGrpc` when declared `transport = grpc`) with its own `clients.consumes` tuning, including `require_tls`. The batch shares the discovery resolver unless overridden. The process supplies platform credentials. Unregistered owners use the process-wide hub. Consumers use `get()`/`try_get()` unchanged.
- A provider with a local implementation keeps calling it under its own transport override ([owner and peers](#owner-and-peers)). A consumer that needs a client before the provider registers uses `bind()` ([lazy client bindings](#lazy-client-bindings)).
- Only discovery-bound remote dependencies add discovery gates to `/readyz`. Local and static-endpoint (`endpoint`/`grpc_endpoint`) bindings are resolved at wiring time. The Contracts 1.0 target [narrows these gates](#readiness-policy-for-contracts-10) to selected targets, by opt-in.
- `#[toolkit::consumes]` adds no startup or drain edges. Legacy `#[toolkit::gear(deps = [...])]` still links the provider and orders initialization.
- What `#[toolkit::provides]` and `#[toolkit::consumes]` declare is read by `toolkit-macro-model` ([ADR toolkit/0006](../../adrs/toolkit/0006-toolkit-shared-macro-model.md)): one record per contract with its provider and transport. The model also derives the owner gear the runtime keys `clients.consumes` on (`source::Consumer`). The macros generate the wiring from those records; source tools read the same records without building the gear.
- An eager provider that must be visible before consumer wiring registers its implementation directly or calls its generated `wire_*` methods explicitly in `init`.

### D1: Two-Layer Trait Architecture

- [ ] `p1` - **ID**: `cpt-cf-binding-decision-two-layer-architecture`

**Decision**: Separate base traits (domain contract, no transport annotations) from transport projections (annotated traits extending the base). The Rust compiler checks that redeclared method signatures in the projection match the base trait.

**Rationale**: Decouples domain contracts from transport concerns. Compile-time plugins depend only on the base trait and never pull in HTTP or schema dependencies. Transport projections are additive and independently versionable.

**Alternatives considered**:

| Alternative | Why Rejected |
|-------------|-------------|
| Single-trait annotations (`#[toolkit_contract(binding = [compile, rest])]`) | Mixes transport with domain. REST annotations do not apply to gRPC. Compile-time plugins carry unnecessary annotation weight. Cannot add a new transport without modifying the base trait. |
| Separate gear for transport mapping (not a trait) | Loses compile-time signature checking. The mapping between base methods and HTTP endpoints would be a configuration file or a separate struct, not compiler-verified. A method rename in the base trait would silently break the mapping. |

### D2: Four Contract Types

- [ ] `p1` - **ID**: `cpt-cf-binding-decision-four-contract-types`

**Decision**: Four contract types -- Api (offers, remote), Embedded (offers, local), Backend (needs, remote-capable), Extension (needs, local). The suffix is the contract. The name encodes operational semantics.

**Rationale**: The distinction is not about deployment topology. It is about operational semantics. A `TokenValidator` doing local JWT parsing (microseconds, in your transaction) and one calling remote OAuth (network, timeout, own failure domain) have fundamentally different caller requirements. Collapsing to two types forces the caller to add timeout handling and retry for a local function call, or removes the signal that a remote call requires defensive code.

**Alternatives considered**:

| Alternative | Why Rejected |
|-------------|-------------|
| Two types (Api + Backend) | Collapses local and remote semantics. An `EventProducerEmbedded` with an internal outbox (participates in your DB transaction, commits atomically) gets the same contract as a remote HTTP ingestion endpoint. Retry logic wrapping a transactional commit is wrong. |
| No types (just traits) | No readability signal for operational semantics. The caller must read documentation or trace the implementation to know whether a call can timeout, whether it participates in a transaction, whether retry is needed. |

### D3: Transport Projection Default Delegation

- [ ] `p1` - **ID**: `cpt-cf-binding-decision-default-delegation`

In the [combined proposal](#contract-authoring-and-publication), the macro
writes the REST redeclaration described below. The same separation applies
after expansion. Authors can retain separate source files for standalone
projections.

**Decision**: The contract and its protocol projection are **two distinct Rust traits** in the SDK crate. The base trait (e.g., `NotificationBackend`) carries the domain contract with zero transport annotations. The protocol projection (e.g., `NotificationBackendRest`) **extends** the base via a `: Base` supertrait bound and redeclares each method with protocol-specific annotations (`#[post]`, `#[streaming]`, `#[retryable]`). The `#[toolkit::rest_contract]` macro converts the redeclared methods into default methods that delegate to the base trait via fully-qualified call syntax: `Base::method(self, ...)`. The generated REST client provides a single HTTP dispatch implementation of the base trait; the projection trait's empty impl picks up the delegating defaults.

**Why two traits, not one**:

1. **The contract is the domain, the projection is the wire format**. A compile-time plugin or an in-process implementation depends only on the base trait. It does not import `reqwest`, `axum`, or any transport crate. The base trait is what consumers write against (`Arc<dyn NotificationBackend>`). Mixing HTTP path annotations and streaming markers into the domain trait would pollute the plugin author's world with transport they don't care about.

2. **The projection is protocol-specific**. Multiple projections can coexist on the same base: `NotificationBackendRest` (HTTP), `NotificationBackendGrpc` (protobuf). Standalone projections can live in separate files with independent feature gates. Adding a projection is non-breaking — it introduces a new trait extending the existing base, leaves the base untouched, and generates its own client struct.

3. **Compile-time enforcement, not runtime convention**. Because the projection uses `: Base` as a supertrait, the Rust trait system enforces that implementors of the projection also implement the base. Because each method is redeclared, the compiler verifies that parameter types, return types, and error types in the projection match the base exactly. Drift between the two is impossible — the code will not compile.

4. **The generated client implements both traits**. The base impl is the real work (HTTP dispatch, error reconstruction, retry, SSE parsing). The projection impl is empty; it inherits the default methods the macro synthesized, which call back into the base. A consumer holding `Arc<dyn NotificationBackend>` gets direct HTTP dispatch. A caller who needs the protocol-specific surface (e.g., REST-only batch endpoints declared only in the projection) can also access it through the same concrete client type.

**What the developer writes vs what the macro emits:**

```rust
// 1. The contract — plain Rust trait, domain only, no transport awareness.
//    Lives in the SDK crate. This is what consumers and compile-time plugins depend on.
pub trait NotificationBackend: Send + Sync {
    async fn deliver(&self, ctx: &SecurityContext, req: &DeliverRequest) -> Result<DeliverResponse, Err>;
}

// 2. The protocol projection — extends the base with REST annotations.
//    Lives alongside the contract. `unconditional`: no Cargo feature for REST.
#[toolkit::rest_contract(unconditional)]
pub trait NotificationBackendRest: NotificationBackend {
    #[post("/v1/deliver")]
    async fn deliver(&self, ctx: &SecurityContext, req: &DeliverRequest) -> Result<DeliverResponse, Err>;
}
```

After macro expansion:

```rust
// The projection trait after the macro processes it — methods now have defaults
// that delegate to the base via fully-qualified call syntax.
pub trait NotificationBackendRest: NotificationBackend {
    async fn deliver(&self, ctx: &SecurityContext, req: &DeliverRequest) -> Result<DeliverResponse, Err> {
        NotificationBackend::deliver(self, ctx, req).await
    }
}

// The generated REST client struct carries config + HTTP client.
pub struct NotificationBackendRestClient {
    config: ClientConfig,   // base_url, timeout, retry policy
    http: toolkit_http::HttpClient,
}

// Single source of actual HTTP dispatch — on the BASE trait.
impl NotificationBackend for NotificationBackendRestClient {
    async fn deliver(&self, ctx: &SecurityContext, req: &DeliverRequest) -> Result<DeliverResponse, Err> {
        let url = format!("{}/v1/deliver", self.config.base_url);
        let mut builder = self.http.post(&url);   // toolkit_http::HttpClient::post(&str)
        if let Some(token) = ctx.bearer_token() { // tenant plane → Authorization
            builder = builder.bearer_auth(token.expose_secret());
        }
        let resp = builder.json(req)?.send().await?; // RequestBuilder::json returns Result
        if !resp.status().is_success() { return Err(self.parse_error(resp).await); }
        resp.json().await.map_err(Err::from_transport)
    }
}

// The projection impl is EMPTY. Default methods inherited from the trait
// delegate back to NotificationBackend::deliver, which is the HTTP dispatch above.
impl NotificationBackendRest for NotificationBackendRestClient {}
```

**Three call scenarios, three perspectives:**

The three diagrams below each answer a different question. They share a common vocabulary: the **base trait** (`NotificationBackend`) is the domain contract, the **projection trait** (`NotificationBackendRest`) is the protocol surface, and `*Client` is the macro-generated struct.

---

**Scenario 1: Consumer holding a trait object.** *Shows that the consumer calls the base trait and never sees the REST transport — the same code works for compile-time and REST bindings.*

```
  // Consumer code (e.g., the notification gear using a delivery plugin)
  let backend: Arc<dyn NotificationBackend> = hub.get();
  backend.deliver(&ctx, &req).await;
            │
            │   dynamic dispatch through Arc<dyn NotificationBackend>
            v
  impl NotificationBackend for NotificationBackendRestClient
      HTTP POST /v1/deliver → response → deserialize → error mapping
      (this is the only place HTTP actually happens)
```

Perspective: **consumer**. Point: the consumer sees one trait. Whether the implementation behind the trait object is a compile-time plugin or a macro-generated REST client is invisible.

---

**Scenario 2: A caller that needs the protocol surface.** *Shows that calling through the projection trait ends up in the same base impl — the default delegation prevents code duplication.*

```
  // Caller holding the concrete generated client type (rare — usually tests or
  // code that needs protocol-specific methods declared only on the projection)
  let client: NotificationBackendRestClient = ...;
  <_ as NotificationBackendRest>::deliver(&client, &ctx, &req).await;
            │
            │   dispatches to the projection trait
            v
  default method in NotificationBackendRest (synthesized by the macro):
      fn deliver(&self, ctx, req) -> ... {
          NotificationBackend::deliver(self, ctx, req).await
      }
            │
            │   delegates via fully-qualified call syntax
            v
  impl NotificationBackend for NotificationBackendRestClient
      (same HTTP POST /v1/deliver as Scenario 1 — ONE implementation)
```

Perspective: **code that uses the protocol-specific surface** (projection-only methods, testing hooks). Point: there is one real implementation of `deliver`, on the base trait. The projection trait's methods are thin delegating shims that the macro generates — no hand-written duplication, no drift.

---

**Scenario 3: A compile-time plugin.** *Shows that in-process plugins depend only on the base trait and know nothing about REST.*

```
  // Plugin crate — does NOT depend on toolkit-http, the toolkit-contract runtime,
  // or the projection trait. Depends only on the SDK crate's base trait.
  struct InProcEmailPlugin { /* SMTP client, whatever */ }

  impl NotificationBackend for InProcEmailPlugin {
      async fn deliver(&self, ctx, req) -> ... {
          // direct function call — no serialization, no HTTP, no retry wrapper
      }
  }

  // At wiring time:
  hub.register::<dyn NotificationBackend>(Arc::new(InProcEmailPlugin::new()));
```

Perspective: **plugin author**. Point: the plugin implements the base trait like any regular Rust trait. It has no awareness of transport projections, no macro involvement, no REST dependencies. This is the zero-cost path.

**What this guarantees:**

- Consumer code is identical regardless of binding mode (`Arc<dyn NotificationBackend>` always).
- The contract author writes the domain trait once; the protocol author writes the projection once. Neither has to duplicate the other's work.
- Signature drift between the contract and the projection is a compile error.
- Adding a gRPC projection later is purely additive — a new trait `NotificationBackendGrpc: NotificationBackend`, a new macro `#[toolkit::grpc_contract]`, a new generated client. The base trait and existing REST projection are untouched.
- A compile-time plugin that only implements the base trait works everywhere — because the projection trait's default delegation bridges the gap automatically.

**Manual implementation is always allowed.** The macro generates a default client for the common case (POST + JSON, SSE streaming, exponential-backoff retry). When a gear needs behavior the macro does not express — complex path templates, query parameter composition, custom authentication, connection pooling with per-tenant routing, bespoke retry strategies, request signing — the author can write a hand-crafted client that implements the same base trait directly. The consumer still gets `Arc<dyn NotificationBackend>`; the generated client and the hand-written client are indistinguishable from the consumer's perspective. The macro is a convenience for the common case, not a lock-in. Hand-written clients can coexist with macro-generated ones in the same codebase. A hand-written resolving client can also implement `toolkit::discovery::ConsumedClient` to read the consumer's [client options](./ADR/0004-cpt-cf-binding-adr-consumer-wiring.md#sdk-client-options).

### D4: ContractError Derive

- [ ] `p1` - **ID**: `cpt-cf-binding-decision-contract-error`

**Decision**: `#[derive(ContractError)]` on an error enum generates RFC 9457 Problem Details conversion onto the canonical `toolkit_canonical_errors::Problem`: `From<MyError> for Problem` on the server side and `TryFrom<Problem> for MyError` on the client side. Each variant declares `#[error_code("…")]` and a `#[canonical(<ProblemCategory>)]` category (which sets HTTP status, problem `type` and title); `#[error_domain("…")]` is set on the enum or per variant. The round trip preserves the variant and its structured context fields.

**Rationale**: Machine-readable error reconstruction across gear boundaries. The `error_code` + `error_domain` pair uniquely identifies the error variant; duplicate pairs are a compile error. An unknown code or domain makes `TryFrom` return the original `Problem`, so nothing is lost and nothing panics.

Example for an SDK with feature-gated clients, unlike the `unconditional` projection shown above:

```rust
#[derive(Debug, Clone, Serialize, Deserialize, ContractError)]
#[error_domain("cf.notification")]
#[non_exhaustive]
pub enum NotificationError {
    #[error_code("NOTIFICATION_NOT_FOUND")]
    #[canonical(NotFound)]
    NotificationNotFound { notification_id: String },

    #[error_code("DELIVERY_UNAVAILABLE")]
    #[canonical(ServiceUnavailable)]
    DeliveryUnavailable { channel: String, retry_after_seconds: Option<u64> },

    // Optional derive support for feature-gated clients only.
    #[error_code("UNKNOWN")]
    #[canonical(Internal)]
    #[contract_error(fallback)]
    Unknown { problem: Problem },
}
```

A generated client converts every failure with `From<TransportError> for NotificationError`. The derive emits that impl only when one variant is marked `#[contract_error(fallback)]` (a unit variant, or one named field of type `Problem` or `Box<Problem>`); a `Problem` that `TryFrom` cannot reconstruct, and any non-`Problem` transport error, lands there.

The derived impl is behind the crate's `rest-client` or `grpc-client` feature. An `unconditional` REST projection has its client in every build, so its error type needs an ungated conversion: `CanonicalError`, or an enum with no fallback variant and a hand-written `From<TransportError>`.

See `libs/toolkit-contract-macros/src/contract_error.rs` and `libs/toolkit-contract/tests/contract_error_derive.rs`.

### D5: OpenAPI at /.well-known/openapi.json

- [ ] `p1` - **ID**: `cpt-cf-binding-decision-openapi-well-known`

**Decision**: Remote services expose their OpenAPI spec at `/.well-known/openapi.json`. The deferred registration check would validate endpoint presence, HTTP methods, and content types against the expected contract spec generated by the macro.

**Status**: Serving at the well-known path is shipped; registration-time validation is deferred with the directory workstream.

**Rationale**: A single, predictable discovery point for the contract spec. Validation at registration time catches mismatches before any request is routed, not at runtime when the first call fails. The generated spec serves as a minimum conformance contract -- remote services may extend the API with additional endpoints.

### D6: Naming Convention as Hard Rule

- [ ] `p1` - **ID**: `cpt-cf-binding-decision-naming-convention`

**Decision**: Every trait name ends with `Api`, `Embedded`, `Backend`, or `Extension`. Transport projections append `Rest` or `Grpc`. `Api` means remote -- always, with no exceptions. There is no "local Api".

**Rationale**: The name IS the operational contract. A developer reading `fn process(backend: &dyn NotificationBackend)` knows immediately: this can timeout, this can fail independently, this needs retry logic, this cannot participate in my transaction. No need to open another file, check a configuration, or read documentation. The naming convention eliminates an entire class of architectural misunderstandings.

**Enforcement**: Implemented at macro-expansion time (stronger than the original "by convention"). `#[toolkit::contract]` rejects any trait whose name does not end in `Api`/`Embedded`/`Backend`/`Extension`; `#[toolkit::rest_contract]` requires the projection be named `{Base}Rest` and rejects a REST projection on an `Embedded`/`Extension` base (only `Api`/`Backend` are remote-capable). A Dylint lint could still add coverage for *plain* (non-`#[toolkit::contract]`) trait declarations.

**Trailing major-version marker**: a `V<digits>` tail is stripped before the suffix is classified, so `PaymentApiV2` is an `Api` contract exactly like `PaymentApi` (the parallel-version spelling chosen in [ADR-0007](./ADR/0007-cpt-cf-binding-adr-contract-versioning.md)). The rule is not weakened: the stripped name must still carry a contract-type suffix (`PaymentServiceV2` → `PaymentService` → rejected), and since local-only names end in `Embedded`/`Extension` with no trailing digits, stripping can never turn a local contract into a remote-capable one. When the trait carries a version marker it must agree with the declared `version = "vN"`.

### D7: Server-Side Route Registration via OperationBuilder

- [ ] `p1` - **ID**: `cpt-cf-binding-decision-server-codegen`

**Decision**: The `#[toolkit::rest_contract]` macro additionally generates a server-side registration function `register_<trait>_routes(router, openapi, svc)` that uses `OperationBuilder` internally. This function is the drop-in replacement for hand-written `routes.rs` files. The same IR that drives REST client generation drives server route registration — single source of truth.

**Rationale**: Eliminates manual duplication of path templates, HTTP verbs, and request/response schemas between the projection trait and server-side handler code. The HTTP binding IR (`HttpBindingIr`) generated for the client is now also used by the macro to emit `OperationBuilder` calls that register routes, collect OpenAPI specs, and attach Axum handlers.

**What the developer writes:**

```rust
// SDK crate — projection trait with HTTP annotations (unchanged)
#[toolkit::rest_contract(base_path = "/billing/v1")]
pub trait BillingApiRest: BillingApi {
    #[post("/payments/charge")]
    async fn charge(&self, ctx: SecurityContext, req: ChargeRequest) 
        -> Result<ChargeResponse, BillingError>;
}
```

**What the macro emits (new):**

```rust
/// Register all `BillingApi` REST routes on the given router.
pub fn register_billing_api_rest_routes(
    router: axum::Router,
    openapi: &dyn toolkit::api::OpenApiRegistry,
    svc: std::sync::Arc<dyn BillingApi>,
) -> axum::Router {
    let router = OperationBuilder::post("/billing/v1/payments/charge")
        .operation_id("billing.charge")
        .summary("Charge a payment")
        .authenticated()
        .no_license_required()
        .json_request::<ChargeRequest>(openapi, "")
        .handler({
            let svc = Arc::clone(&svc);
            move |Extension(ctx): Extension<SecurityContext>, 
                  Json(req): Json<ChargeRequest>| {
                let svc = Arc::clone(&svc);
                async move {
                    // `CanonicalError: IntoResponse` renders the RFC 9457
                    // Problem at the framework boundary — no explicit map_err.
                    svc.charge(ctx, req).await.map(Json)
                }
            }
        })
        .json_response_with_schema::<ChargeResponse>(openapi, StatusCode::OK, "")
        .standard_errors(openapi)
        .register(router, openapi);
    router
}
```

**Server-side usage (replaces `routes.rs`):**

```rust
impl RestApiCapability for MyGear {
    fn register_rest(&self, ctx: &GearCtx, router: Router, openapi: &dyn OpenApiRegistry) 
        -> anyhow::Result<Router> {
        let svc = ctx.client_hub().get::<dyn BillingApi>()?;
        Ok(api_contracts_sdk::rest::register_billing_api_rest_routes(router, openapi, svc))
    }
}
```

**Consequences:**

- The projection trait becomes the **primary source of REST API specification** — paths, HTTP methods, response schemas, authentication derive from it for every method the macro covers.
- Generation is **additive, not a replacement**. The generated `register_<trait>_routes()` and a hand-written `OperationBuilder::verb(..).register(router, openapi)` chain share the identical `axum::Router -> axum::Router` shape and compose on one router. The manual `OperationBuilder` path (used across `file-parser`, `mini-chat`, etc.) remains **first-class** and is not removed.
- **Per-method opt-out**: a projection method marked `#[server_manual]` is skipped by the generator (but stays in the client + IR). The author registers it by hand and chains it onto the generated router. This is the escape hatch for routes the macro cannot (yet) express.
- OpenAPI spec is assembled via a single `OpenApiRegistry` (utoipa) as routes are registered — generated and manual routes contribute to the same registry.
- Handler generation is synchronized with the IR — parameter binding order (`SecurityContext` → path → body → query) and error mapping (`CanonicalError: IntoResponse` → RFC 9457 `Problem`) follow from the binding metadata.
- `#[rest(odata(filter = F, orderby = F, select))]` on a method generates the typed OData decoding, documentation and `$select` narrowing. The service still evaluates the filter and authorizes the call.
- Current scope: unary HTTP verbs (`#[get]`, `#[post]`, `#[put]`, `#[patch]`, `#[delete]`) with path/query/body parameters; tenant-plane `authenticated()` by default, with `#[anonymous]` and platform-plane (`PlatformSecurityContext`) methods also generated. **Streaming (`#[streaming]`) server generation is deferred, under every framing** — such methods must be marked `#[server_manual]` and registered by hand (a non-opted-out streaming method raises a `compile_error!`). The hand-written side has a first-class runtime for both framings: `OperationBuilder::sse_json` + `toolkit::http::sse` for SSE, `OperationBuilder::multipart_json` + `toolkit::http::multipart::MultipartJsonStream` for `multipart/mixed`. Base↔projection parity is enforced (ADR-0003: delegating default methods at `cargo check`, `require_full_coverage` as a generated test). License scopes and multipart *uploads* are not generated; such routes stay hand-written.

**Trade-offs:**

- The macro's responsibility grows — now generating both client and server paths. Debugging becomes more complex.
- Server route generation is synchronous; async patterns in routes require manual composition with the generated function.
- For routes that cannot be expressed by the macro (streaming of any framing, license scopes, custom response shapes, multipart uploads), `#[server_manual]` + manual `OperationBuilder` calls compose alongside the generated function on the same router.

## 4. Crate Structure

| Crate | Type | Responsibility |
|-------|------|----------------|
| `cf-gears-toolkit-contract-macros` | proc-macro | `#[toolkit::rest_contract]` -- generates REST client struct, server route registration functions (`register_<name>_routes()`, `register_<name>_routes_with()`), HTTP binding IR, SSE streaming, retryable methods. There is no per-trait OpenAPI spec function: the route registration function registers each operation into the `OpenApiRegistry` it is given, through `OperationBuilder`. `#[derive(ContractError)]` -- generates Problem Details conversion with `error_code` + `error_domain`. Method annotations: `#[get]`, `#[post]`, `#[put]`, `#[delete]`, `#[patch]`, `#[streaming]`, `#[retryable]`. |
| `toolkit-contract` (package `cf-gears-toolkit-contract`), `runtime` module | lib | No separate runtime crate. `libs/toolkit-contract/src/runtime/`, behind the `runtime-client` feature (which `rest-client` enables): `ClientConfig` (base URL, timeout, retry policy) and `RetryConfig` in `runtime::config`, `retry_with_backoff` (exponential backoff) in `runtime::retry`, the SSE stream parser (byte stream to typed events) in `runtime::sse`. HTTP goes through `toolkit-http`. The crate root re-exports `Problem` from `toolkit_canonical_errors` (feature `canonical-errors`, `libs/toolkit-contract/src/lib.rs`). |
| Gear SDK crates (e.g., `notification-sdk`) | lib | Base traits (no transport annotations; they do carry `#[toolkit::contract]`). Transport projection traits declared `unconditional`, so every build has the generated REST client (HTTP via `toolkit-http`) and the route registration function (`register_<name>_routes()`, over `OperationBuilder` and `axum`). A projection without `unconditional` puts them behind the crate's `rest-client` and `rest-server` features. |
| `cf-toolkit` (modified) | lib | ClientHub per-owner views; HostRuntime wiring for remaining application consumers after `init`, before `post_init`; discovery-driven resolving clients and `/readyz` gating (ADR-0004). |
| `cf-toolkit-macros` (modified) | proc-macro | `#[toolkit::consumes]` and `#[toolkit::provides]` (ADR-0004), aligned with the gear/plugin declaration macros (PR #1380). |

### SDK Crate Layout (per gear)

```text
notification-sdk/
  src/
    lib.rs              -- re-exports
    types.rs            -- request/response structs (#[non_exhaustive])
    error.rs            -- #[derive(ContractError)] enum, hand-written From<TransportError> (see D4)
    api.rs              -- NotificationApi (base) + NotificationApiRest (projection)
    backend.rs          -- NotificationBackend (base) + NotificationBackendRest (projection)
    extension.rs        -- NotificationFormatterExtension (base only, no projection)
  Cargo.toml
    [dependencies]      -- for the `unconditional` projections
    toolkit-contract = { workspace = true, features = ["rest-client", "rest-server"] }
    toolkit-http, axum, secrecy, ...
```

## 5. Contract Enforcement

Contract integrity is enforced at multiple levels, from compile-time through to service registration:

| Tier | When | Mechanism | What It Catches |
|------|------|-----------|-----------------|
| 1. Compile-time | `cargo build` | Rust trait system (`: Base` supertrait), typed enums, `#[non_exhaustive]` on request/response structs | Signature mismatches between base and projection, missing methods, wrong param/return/error types, direct struct construction outside the crate |
| 2. Macro-time | `cargo build` | Duplicate `(verb, path)` detection; missing HTTP verb on a projection method. The macro cannot check coverage against the base — it does not see the base trait's method set at expansion time | Two methods bound to the same route; an unannotated projection method |
| 2b. Coverage | `cargo test` (opt-in) | `#[rest_contract(require_full_coverage)]` emits a test running `validate_http_binding` against the base `Contract` IR | Base trait methods with no REST binding, `version` ↔ `base_path` drift |
| 3. Test-time | `cargo test` | Round-trip tests for `ContractError` (serialize to Problem Details, deserialize back, assert variant match) | Error code drift, serialization schema changes, lost context fields |
| 4. Registration-time (deferred, not on main) | Service boot | Directory fetches `/.well-known/openapi.json` and validates endpoint presence, HTTP methods, content types against the expected spec | Missing endpoints on remote services, wrong HTTP methods, content type mismatches |
| 5. Design-time | Architecture | Naming convention (suffix = operational semantics), structural enforcement (no projection = local-only) | Architectural misuse (calling a remote contract in a transaction, adding a projection to an Extension) |

## 6. Risks / Trade-offs

### [Risk] Method Redeclaration Is Duplication

Every base trait method must be redeclared in the transport projection with HTTP annotations. This is textual duplication.

**Mitigation**: The Rust compiler rejects mismatches immediately. The duplication is enforced, not accidental. If the base trait changes a signature, the projection fails to compile until updated. This is strictly safer than a mapping file or configuration that can silently drift.

### [Risk] Proc Macro Complexity

The `#[toolkit::rest_contract]` macro must parse trait definitions, generate client structs, produce OpenAPI specs, handle SSE streaming, and implement retry logic. Proc macros are notoriously hard to debug.

**Mitigation**: The PoC (`toolkit-binding-poc`) proves feasibility for the common patterns: POST/GET endpoints, streaming, retryable methods, ContractError round-trip. Edge cases (generics, lifetimes, complex associated types) are explicitly out of scope for phase 1.

### [Risk] schemars Dependency

OpenAPI schema generation requires `schemars` as a dependency on all request/response types. This adds a transitive dependency tree.

**Mitigation**: Accepted cost. `schemars` and `utoipa` are not gated, because the same DTOs serve the server-side registry and local callers.

### [Trade-off] Four Types Add Naming Ceremony

Developers must choose the correct suffix for every trait. This adds cognitive overhead compared to "just write a trait."

**Justification**: Intentional friction. The name IS the operational contract. The alternative -- implicit semantics where you must trace the implementation to know if a call can timeout -- is worse for every subsequent reader of the code. The ceremony pays for itself on the first code review.

### [Trade-off] Server Generation Is Additive, Not Mandatory

The REST projection generates `register_<trait>_routes()` for the methods it can express (D7, [ADR-0003](./ADR/0003-cpt-cf-binding-adr-projection-server-gen.md)); `#[server_manual]` methods and streaming methods are registered by hand with `OperationBuilder` on the same router. The gRPC projection generates the client only; its `tonic` server is hand-written ([ADR-0008](./ADR/0008-cpt-cf-binding-adr-grpc-projection.md)).

**Justification**: Preserves server flexibility. Remote services may still be written in any language, use any HTTP framework, support multiple API versions, and extend the API surface beyond what the contract specifies. The generated OpenAPI spec serves as a minimum conformance contract, not a straitjacket.

### [Trade-off] gRPC Projection Is Client-Only

REST and gRPC projections are both supported. REST is the default for tenant-plane calls; gRPC is an explicit opt-in (`#[toolkit::consumes(.., transport = grpc)]`). `#[toolkit::grpc_contract]` ([ADR-0008](./ADR/0008-cpt-cf-binding-adr-grpc-projection.md), `libs/toolkit-contract-macros/src/grpc_contract.rs`) generates the gRPC client and resolving client; the server side is hand-written.

**Justification**: The two-layer architecture is transport-agnostic by design: the gRPC projection was added without changes to base traits, consumers, or the contract type system.

### [Constraint] Observability Hooks

- [ ] `p1` - **ID**: `cpt-cf-binding-constraint-observability`

The generated REST client carries retry, timeout, and error mapping. Without traces it is
unusable in production. Observability is therefore baked into the generated client from day one —
but through the platform's existing `tracing` / OpenTelemetry stack, **not** a bespoke
`ContractObservability` trait or new `ClientConfig` fields. See
[ADR-0006](./ADR/0006-cpt-cf-binding-adr-client-observability.md) for the decision and its rationale.

**Tracing (spans).** The `#[toolkit::rest_contract]` macro emits a per-method `tracing` span inside
every generated client method. Its name (`{Trait}.{method}`, e.g. `NotificationBackendRest.deliver`)
and its OTel-semantic fields (`otel.kind = "client"`, `rpc.system = "rest"`, `rpc.service`,
`rpc.method`, `http.method`, `http.route`, `error`) are baked as string literals at macro-expansion
time. The span is entered across the awaited dispatch, so it becomes the parent of `toolkit-http`'s
`outgoing_http` span (`libs/toolkit-http/src/layers/otel.rs`), which injects W3C `traceparent`
(`trace_id` + `span_id`) on the outbound request. Downstream propagation of `request_id`/`span_id`
therefore happens automatically via `Context::current()` — no manual threading, and no new field on
`ClientConfig`.

The span code is routed through a `#[doc(hidden)] pub use tracing as __tracing;` re-export in
`toolkit-contract`, so SDK crates need no direct `tracing` dependency.

**`request_id`.** The binding introduces no request-id of its own: a client→server call is correlated
by its `trace_id` (the W3C `traceparent` 32-hex trace-id), propagated automatically via `traceparent`
(above). The server-side error envelope derives that `trace_id` from the live `OTel` span context,
falling back to the inbound W3C `traceparent` (`toolkit::api::extract_trace_id`, in
`libs/toolkit-trace-context/src/lib.rs`).

Separately, the platform's `x-request-id` — the gateway's per-request id, used by the access log,
audit records, and response headers — is **forwarded** on outbound `toolkit-http` requests
made inline while the caller is serving a request that carried one: inbound middleware installs it
as a task-local (`toolkit_trace_context::with_request_id`) and the transport re-attaches it
(`inject_request_id`). The two identifiers stay distinct — `trace_id` tracks the span tree,
`x-request-id` the external request — but a gear-to-gear hop now joins both: the same
`request_id` appears in every gear's request span, and unlike `traceparent` injection this works
with or without the `otel` feature. Gears never mint the id themselves. Being a task-local, the id
is forwarded only on calls made inline in the serving task; `tokio::spawn` / `spawn_blocking` and
streamed bodies polled after the handler returns are uncorrelated unless the id is re-installed
there (see the `with_request_id` docs).

**Metrics.** RED metrics (`http.client.request.duration`, labeled by `client_type` = the projection
trait name) are **feature-gated on `otel`**. The `toolkit-contract` `otel` feature forwards
`toolkit-http/otel`; the client builder (`runtime::client::build_default_http_client`) has two
cfg variants, so with `otel` on it calls `.with_metrics(client_type)` (that builder method is itself
`#[cfg(feature = "otel")]` on `toolkit-http`) and with `otel` off it does not — no `opentelemetry`
dependency is forced onto SDKs that opt out. The rule is: **`otel` on ⇒ generated clients propagate
W3C `traceparent` *and* emit RED metrics; `otel` off ⇒ neither** (the per-method `tracing` span is
always present regardless). SDKs opt in through their own `otel` feature, which forwards
`toolkit-contract/otel`.

**Logs.** Errors are recorded on the span (`error = true`); request-level debug/warn logging composes
through the same span. No custom log-channel abstraction.

**What the macro emits (per unary method):**

```rust
impl NotificationBackend for NotificationBackendRestClient {
    async fn deliver(&self, ctx: SecurityContext, req: DeliverRequest)
        -> Result<DeliverResponse, NotificationError>
    {
        let __span = toolkit_contract::__tracing::info_span!(
            "NotificationBackendRest.deliver",
            otel.kind = "client",
            rpc.system = "rest",
            rpc.service = "NotificationBackendRest",
            rpc.method = "deliver",
            http.method = "POST",
            http.route = "/v1/deliver",
            error = toolkit_contract::__tracing::field::Empty,
        );
        toolkit_contract::__tracing::Instrument::instrument(async move {
            // ... build url, attach bearer, send_unary / retry_with_backoff ...
            let __result = /* dispatch */;
            if __result.is_err() {
                toolkit_contract::__tracing::Span::current().record("error", true);
            }
            __result.map_err(/* TransportError -> CanonicalError */)
        }, __span).await
    }
}
```

**Design decision.** Observability is not optional: the generated client always emits a `tracing`
span, whatever subscriber (if any) the binary installs. W3C context propagation activates when the
build enables `toolkit-http/otel` (opt-in by convention, consistent with the rest of the platform).
There is **no** `ContractObservability` trait and **no** `parent_span`/`metrics`/`observability`
fields on `ClientConfig` — so the client's public surface does not change and there is nothing new
for consumers to implement.

**Streaming (partial).** For unary methods the span is `Instrument`-ed across the whole awaited
dispatch, so it parents `toolkit-http`'s `outgoing_http` span and its `traceparent` is injected. For
`#[streaming]` methods the span is currently entered only per yielded item — the initial SSE connect
and inter-event polling are **not** yet parented by the contract span (so the connect's
`outgoing_http` span is not a child of it). Full poll-time parenting of the SSE connection is a
follow-up (ADR-0006).

**gRPC.** The gRPC projection currently propagates no trace context; a `TraceContextInterceptor` in
`toolkit-transport-grpc` plus per-method spans in the gRPC codegen are a follow-up that mirrors this
REST design (see ADR-0006).

**Consumer transparency.** Consumers never interact with observability directly.
`backend.deliver(ctx, req).await` automatically produces a span; whether telemetry is exported is a
binary-level concern (subscriber + `toolkit-http/otel`), not a call-site or `ClientConfig` concern.

## 7. Open Questions

### TxGuard -- Compile-Time Transaction Scope Restriction

A type-state mechanism that restricts which contracts can be called inside a transaction scope. Within a `TxGuard<'tx>`, only Embedded/Extension contracts are callable -- the compiler rejects calls to Api/Backend traits. This turns the operational semantics table from a naming convention into a compile-time guarantee.

```rust
async fn process_order(tx: &mut TxGuard<'_>, producer: &dyn EventProducerEmbedded) {
    // This compiles -- Embedded can participate in the transaction
    producer.produce_in_tx(tx, &event).await?;

    // This would NOT compile -- Backend cannot be called in a tx scope
    // payment_backend.charge(tx, &amount).await?;  // compile error
}
```

The guard would enforce that remote-capable contracts (Api, Backend) are never invoked within a transaction boundary, preventing a class of bugs where a remote call inside a transaction holds locks while waiting on the network. Needs its own ADR to design the type-state mechanism and how it interacts with database transactions (SeaORM/SQLx).

### Versioning and v1/v2 Coexistence

**Resolved — see [ADR-0007](./ADR/0007-cpt-cf-binding-adr-contract-versioning.md).** No longer an open question.

The decision is **additive-by-default within a major version, parallel traits for breaking changes** (the gRPC / Kubernetes model):

- **Additive changes stay in the current major and get no new version**: new optional fields on `#[non_exhaustive]` structs, new `#[non_exhaustive]` enum variants, new methods with default bodies (recorded as `optional` in the IR), new provider endpoints (the generated spec is a *minimum* conformance contract per ADR-0002).
- **Breaking changes introduce a parallel trait pair** — a new base trait plus its projection — served alongside the old one from **one SDK crate**. Each projection generates its own `register_<trait>_routes()`, and both compose onto the same router; `ClientHub` keys by the fully-qualified `type_name`, so `v1::NotificationBackend` and `v2::NotificationBackend` are distinct registrations and the consumer's version choice is a compile-time, type-level property.
- **Version spelling**: put the version as a **trailing marker on the trait name** — `NotificationBackendV2` + `NotificationBackendV2Rest`. The D6 suffix rule classifies the *contract type*, so the macro strips a trailing `V<digits>` before matching it; the rule stays strict (`PaymentServiceV2` → `PaymentService`, still rejected) and a local-only contract can never be widened (`FooEmbeddedV2` is still refused a projection). **Module-per-version (`v2::NotificationBackend`) is not recommended**: every generated identifier derives from the trait name alone, so two same-named traits emit duplicate `operationId`s into the shared OpenAPI document (silently), collide in `#[toolkit::provides]`/`#[toolkit::consumes]` (`wire_*` name and config key come from the path's last segment → `E0592`), and produce indistinguishable client spans.
- **`version` ↔ `base_path`**: the contract's `version = "vN"` must match the `/vN` segment of the projection's `base_path`; projections opting into `require_full_coverage` get this asserted by the generated coverage test.
- **Deprecation**: when vN+1 ships, vN traits are marked `#[deprecated]` with a documented sunset date, both versions are served for the migration window, and vN routes are removed only after it closes. Plugins may implement both traits during the window.

**Trait inheritance** (`V2: V1`) was rejected as a category error — it can only express additive changes, which need no new version — and **separate SDK crates per major** is retained only as an escape hatch for externally published SDKs (see ADR-0007 Pros/Cons).

The **remote-side requirement** is unchanged: remote services MUST preserve backwards compatibility within a major version. A service exposing `/v1/deliver` must continue to accept requests that the Rust `V1` trait generates for as long as `V1` is supported. This is an operational requirement, enforced mechanically by the `oasdiff breaking` CI gate (`.github/workflows/api_contracts.yml`), not by code generation.

### Remote Backend Unavailability

**Circuit breaking resolved — see [ADR-0009](./ADR/0009-cpt-cf-binding-adr-client-circuit-breaker.md) (`cpt-cf-binding-adr-client-circuit-breaker`).** The `#[retryable]` annotation handles failures that clear within one call; sustained unavailability is now handled by a circuit breaker in every generated client built through wiring (`#[toolkit::consumes]`, `#[toolkit::provides]`, REST and gRPC), on by default:

- It sits in the transport stack and runs once per attempt (REST: the `toolkit-http` attempt layer; gRPC: around the tonic channel), with state per endpoint, so one failing instance does not cut off the others.
- It counts transport failures only: connect/TLS errors, timeouts, 502/503/504 without a Problem body, gRPC `UNAVAILABLE`/`DEADLINE_EXCEEDED` without a Problem trailer. A canonical Problem, even a 503, is an answer, so breakers do not open up the call chain when one dependency deep down is out.
- An open breaker fails the call at once with `TransportError::CircuitOpen`, which maps to `ServiceUnavailable` with `retry_after`; a failing endpoint is looked up again in the directory on the next call.
- Thresholds are config (`clients.consumes.<dep>.circuit_breaker`, `clients.provides.<contract>.circuit_breaker`, or `clients.defaults.circuit_breaker`); the contract can only exempt a method with `#[circuit_breaker(skip)]`, e.g. a long poll.

Still open: fallback methods and degraded-mode behavior (fallback to a default implementation, or serving cached data while the provider is down). Those are domain decisions a generated client cannot make and would need their own ADR.

### gRPC Transport Projection — **shipped**

No longer an open question. `#[toolkit::grpc_contract]` follows the same
two-layer pattern and is implemented; see
[ADR-0008](./ADR/0008-cpt-cf-binding-adr-grpc-projection.md) for the decisions
that closed the questions this section used to list. In summary: code-first with
a committed `.proto` regenerated from the contract IR (`toolkit-contract-protogen`,
pinned by `proto.lock.toml`); `tonic` for the transport; server-streaming only;
and REST and gRPC projections do coexist on one base trait — the `api-contracts`
example ships both.

Since then the gRPC projection also generates the consumer side: a
`<Contract>GrpcResolvingClient` that `#[toolkit::consumes(.., transport = grpc)]`
wires and that resolves the provider by gRPC service name (see
[ADR-0004](./ADR/0004-cpt-cf-binding-adr-consumer-wiring.md)). Servers stay
hand-written.

Still open: client-streaming and bidirectional RPCs, and reconnect/idle-timeout
for server-streaming (the REST/SSE path has both, the gRPC path does not).

### Complex REST Annotations

Path variables and query parameters are **implemented**: a method parameter whose name matches a
`{param}` in the path template binds as a path parameter, the first remaining parameter on a
body-carrying verb (`POST`/`PUT`/`PATCH`) is the JSON body, and any other parameter binds as the
query parameter. Verb coverage is `#[get]`/`#[post]`/`#[put]`/`#[patch]`/`#[delete]`.

**Path parameters.** The client percent-encodes and substitutes *by name*; the generated server
route emits a single `Path<(..)>` tuple extractor, which axum fills *positionally* from the URL.
The macro therefore orders the tuple by the placeholders in the template, not by the trait's
parameter order — with two same-typed parameters, a mismatch would otherwise swap their values
silently. A placeholder with no matching parameter is a `compile_error!`.

**Query parameters.** One per method, and it must be a struct deriving
`toolkit_contract::QueryParams`. Client and server share one codec (`serde_html_form`), so the two
ends cannot disagree about the wire format:

- `Vec<T>` fields encode as repeated keys (`?tag=a&tag=b`, OpenAPI `style: form, explode: true`)
  and decode back into a sequence. A `Vec` field must carry `#[serde(default)]` — an empty vector
  emits no key at all — which the derive enforces.
- Every field's leaf type must implement `QueryScalar`. That bound is what keeps **nested structs**
  out: a query string is a flat key/value list and cannot represent them unambiguously. Implement
  `QueryScalar` for a unit-only enum or a string-like newtype to use it as a field.
- A **bare scalar** query parameter (`count: u64`) is rejected on a generated route: a query string
  deserializes as a map at the top level, so such a route would 400 on every request. Wrap it in a
  struct. A `#[server_manual]` method may still take a scalar, since the author writes the decoder.
- The derive also emits the OpenAPI parameter list the route registers, so the spec is generated
  from the same declaration as the wire format rather than inferred separately.

Still deferred: explicit parameter-level `#[path]`/`#[query]` annotations (classification is
by-convention today), header injection (`#[header]`), nested query objects, and multi-part request
bodies — these fall to a manual `impl Base for MyClient` (ADR-0002 escape hatch).

### Method Annotation Naming Collision

`#[post]`, `#[get]`, `#[streaming]` are short attribute names that may collide with other proc macro crates. If collisions arise, the annotations may need namespacing: `#[toolkit_post]`, `#[toolkit_get]`, `#[toolkit_streaming]`. The PoC uses the short names without issue, but production may require the longer forms depending on the dependency graph.

## 8. Traceability

- **PRD**: [`./PRD.md`](./PRD.md)
- **DESIGN** (this document): [`./DESIGN.md`](./DESIGN.md)
- **ADR-0001** — contract source of truth: [`./ADR/0001-cpt-cf-binding-adr-contract-source-of-truth.md`](./ADR/0001-cpt-cf-binding-adr-contract-source-of-truth.md)
- **ADR-0002** — OpenAPI spec limits: [`./ADR/0002-cpt-cf-binding-adr-openapi-spec-limits.md`](./ADR/0002-cpt-cf-binding-adr-openapi-spec-limits.md)
- **ADR-0003** — projection server generation: [`./ADR/0003-cpt-cf-binding-adr-projection-server-gen.md`](./ADR/0003-cpt-cf-binding-adr-projection-server-gen.md)
- **ADR-0004** — consumer wiring: [`./ADR/0004-cpt-cf-binding-adr-consumer-wiring.md`](./ADR/0004-cpt-cf-binding-adr-consumer-wiring.md)
- **ADR-0006** — client observability (tracing/OTEL): [`./ADR/0006-cpt-cf-binding-adr-client-observability.md`](./ADR/0006-cpt-cf-binding-adr-client-observability.md)
- **ADR-0007** — contract versioning (additive + parallel traits): [`./ADR/0007-cpt-cf-binding-adr-contract-versioning.md`](./ADR/0007-cpt-cf-binding-adr-contract-versioning.md)
- **ADR-0008** — gRPC transport projection: [`./ADR/0008-cpt-cf-binding-adr-grpc-projection.md`](./ADR/0008-cpt-cf-binding-adr-grpc-projection.md)
- **ADR-0009** — client-side circuit breaker (`cpt-cf-binding-adr-client-circuit-breaker`): [`./ADR/0009-cpt-cf-binding-adr-client-circuit-breaker.md`](./ADR/0009-cpt-cf-binding-adr-client-circuit-breaker.md)
- **PoC**: [striped-zebra-dev/toolkit-binding-poc](https://github.com/striped-zebra-dev/toolkit-binding-poc)
- **Gear/plugin declaration and resolution**: [PR #1380](https://github.com/constructorfabric/gears-rust/pull/1380)
