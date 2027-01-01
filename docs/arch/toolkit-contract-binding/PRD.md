# PRD -- ToolKit Contract Binding System

## 1. Overview

### 1.1 Purpose

A two-layer contract-binding system for Gears Toolkit that separates gear contracts (plain Rust traits) from their transport projections (transport-annotated traits), enabling gears to expose and consume interfaces across process boundaries without coupling domain logic to transport details.

### 1.2 Background / Problem Statement

A gear can depend on an SDK contract while its provider runs locally or in a separate process.
The SDK generates transport clients. HostRuntime wires the appropriate client into the consumer's
view of ClientHub. A separately deployed provider can evolve independently, so discovering its
endpoint alone cannot prove contract compatibility.

[ADR-0004](ADR/0004-cpt-cf-binding-adr-consumer-wiring.md) describes the current API.
A gear can also store a client before its provider exists ([lazy client bindings](DESIGN.md#lazy-client-bindings)).
The [rest of the proposal](ADR/0004-cpt-cf-binding-adr-consumer-wiring.md#lazy-contract-bindings),
parallel initialization and individual publication, is not implemented.

### 1.3 Goals (Business Outcomes)

- Gear developers define contracts once as plain Rust traits and get remote bindings (REST clients, OpenAPI specs) generated automatically.
- Consumers of a contract interact with it identically whether the backing implementation is compile-time or remote -- binding-mode-agnostic code.
- Four contract types with distinct operational semantics (Api, Embedded, Backend, Extension) make the caller's obligations explicit from the trait name alone.
- Compile-time enforcement prevents signature drift between base traits and transport projections.
- Deferred goal — check OpenAPI compatibility at registration for independent implementations.

### 1.4 Glossary

| Term | Definition |
|------|------------|
| Contract | A plain Rust trait with zero transport annotations that defines an interface between a gear and its consumers or plugins. Always named with one of the four suffixes: `Api`, `Embedded`, `Backend`, `Extension`. |
| Transport projection | A trait that extends a contract with transport-specific annotations (HTTP paths, methods, streaming). Named `{Base}Rest` or `{Base}Grpc`. Generates a client implementation and OpenAPI spec via proc macro. |
| Api | A contract the gear **offers** across a boundary. Trait name ends with `Api`. Caller assumes independent failure domain, timeouts, retries, error mapping. Cannot participate in the caller's ACID transaction. Remote always -- there is no "local Api". |
| Embedded | A contract the gear **offers** in-process. Trait name ends with `Embedded`. Shares the caller's failure domain and can participate in the caller's transaction. Has managed lifecycle (start/stop, background workers). Local always -- there is no "remote Embedded". No transport projections. |
| Backend | A contract the gear **needs**, satisfied across a boundary. Trait name ends with `Backend`. Same operational semantics as Api: independent failure domain, timeout, retry, circuit breaker. Cannot participate in the gear's ACID transaction. Transport projections (`BackendRest`, `BackendGrpc`) provide the remote binding. |
| Extension | A contract the gear **needs**, satisfied in-process. Trait name ends with `Extension`. Shares the gear's failure domain. Can participate in the gear's transaction. Fast, deterministic, no timeout. Local always -- no transport projections. |
| Offers | The gear implements the trait and serves it to consumers. Contracts with `Api` or `Embedded` suffix. |
| Needs | The gear depends on the trait and expects a plugin to implement it. Contracts with `Backend` or `Extension` suffix. |

## 2. Actors

### 2.1 Human Actors

#### Gear Developer

**ID**: `cpt-cf-binding-actor-gear-developer`

- **Role**: Defines base contract traits and transport projection traits for gears. Writes handler code that implements or consumes contracts.
- **Needs**: A simple, type-safe mechanism to define contracts once and get remote bindings generated without writing HTTP client code, error mapping, or retry logic by hand.

#### Plugin Developer

**ID**: `cpt-cf-binding-actor-plugin-developer`

- **Role**: Implements Backend or Extension contracts either as compile-time plugins or as standalone remote services.
- **Needs**: Clear contract definitions with compile-time enforcement, generated OpenAPI specs as the conformance target for remote implementations.

#### API Consumer

**ID**: `cpt-cf-binding-actor-api-consumer`

- **Role**: Calls gear APIs exposed via transport projections.
- **Needs**: Consistent error responses (Problem Details), discoverable endpoints (OpenAPI), and reliable retry semantics.

### 2.2 System Actors

#### CI Pipeline

**ID**: `cpt-cf-binding-actor-ci-pipeline`

- **Role**: Runs automated checks on every PR to detect signature drift, schema changes, and contract violations.

#### Gear Host Runtime

**ID**: `cpt-cf-binding-actor-host-runtime`

- **Role**: Executes the gear lifecycle including plugin discovery, compile-time registration, proxy wiring, and post-init phases.

#### Service Directory

**ID**: `cpt-cf-binding-actor-service-directory`

- **Role**: Resolves GTS IDs to client configurations and validates remote service compatibility via OpenAPI spec comparison.

#### LLM Agent

**ID**: `cpt-cf-binding-actor-llm-agent`

- **Role**: Generates gear code that defines or consumes contracts.
- **Needs**: Discoverable naming conventions, finite contract vocabulary, compile-time safety.

## 3. Operational Concept & Environment

The contract-binding system operates within the standard Gears Toolkit runtime. Contracts are defined at compile time as Rust traits. Transport projections generate clients and route registration code. The shared OpenAPI registry builds the served document. HostRuntime wires system and GTS publication clients in earlier batches and remaining application consumers after `init`, before `post_init`. Tenant calls use REST in 1.0. Supported gRPC scenarios opt in through `transport = grpc`.

The four contract types encode fundamentally different operational semantics that affect how callers write code:

```
                      Local contracts              Remote-capable contracts
                      (Embedded / Extension)       (Api / Backend)
----------------------------------------------------------------------
Transaction scope     can participate in caller's   cannot participate (ACID)
Failure domain        same as caller               independent
Timeout / retry       not applicable               required
Circuit breaker       not applicable               on by default (ADR-0009)
Error mapping         Rust errors directly          Problem Details over wire
Serialization         none (zero-copy)             JSON / protobuf
Lifecycle             shared with host             independent process
Settings              shared config                own config (url, timeout, retry)
Dependencies          shared DI context            own connection / client
```

Collapsing to fewer contract types would force callers into unnecessary defensive code (timeout/retry for local calls) or mask critical operational differences (transactional participation for remote calls).

## 4. Scope

### 4.1 In Scope

- Four contract types (Api, Embedded, Backend, Extension) with naming convention enforcement
- Base trait definition as plain Rust traits with zero transport annotations
- REST transport projection via `#[toolkit::rest_contract]` proc macro
- REST client code generation implementing both base and transport traits
- OpenAPI 3.1 spec generation from transport projection traits
- SSE streaming support via `#[streaming]` annotation
- Retryable method support via `#[retryable]` annotation with exponential backoff
- Error mapping via `#[derive(ContractError)]` generating RFC 9457 Problem Details with `error_code` and `error_domain`
- Runtime support: RFC 9457 wire type (`toolkit_canonical_errors::Problem`), SSE parser, `ClientConfig`, retry helper
- Service directory trait definition (interface only, implementation out of scope)
- OpenAPI spec validation at service registration time
- ClientHub resolution: co-located implementation first, otherwise a per-owner remote client
- Consumer-wiring lifecycle phase in gear host (after `init`, before `post_init`)
- Generated REST client and routes behind `rest-client` and `rest-server`, or always built with `unconditional`
- `#[non_exhaustive]` on request/response structs for additive non-breaking changes
- Default trait methods for new transport projection methods

### 4.2 Out of Scope

- Service directory implementation -- delivered by cluster service discovery workstream
- Transaction guard (TxGuard) compile-time mechanism -- open design question, separate ADR
- Transaction context propagation for Embedded/Extension contracts -- separate ADR
- Fallback methods and degraded-mode behavior for remote backend unavailability -- future work (the client-side circuit breaker shipped: ADR-0009, `cpt-cf-binding-adr-client-circuit-breaker`)
- Compile-only and REST-only enforcement at build/boot time -- future work

## 5. Functional Requirements

### 5.1 Contract Types & Naming Convention

#### Four Contract Types

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-four-contract-types`

The system MUST support exactly four contract type suffixes: `Api`, `Embedded`, `Backend`, and `Extension`. Every contract trait name MUST end with one of these suffixes. The suffix determines the operational semantics of the contract.

- **Rationale**: The four types encode fundamentally different caller obligations (transaction participation, failure domain, timeout/retry). The suffix makes these obligations readable from the trait name alone.
- **Actors**: `cpt-cf-binding-actor-gear-developer`, `cpt-cf-binding-actor-llm-agent`

#### Naming Convention Matrix

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-naming-convention`

The system MUST enforce the following naming convention:

```
              Local (in-process,           Remote-capable (boundary,
               tx-aware, shared fate)       independent failure domain)
              ----------------------       ---------------------------
Offers        {Noun}Embedded               {Noun}Api
Needs         {Noun}Extension              {Noun}Backend
```

Transport projections MUST append `Rest` or `Grpc` to the base name (e.g., `NotificationBackendRest`, `NotificationApiRest`).

- **Rationale**: One glance at the trait name tells you the operational semantics -- no need to check other files or follow implicit conventions.
- **Actors**: `cpt-cf-binding-actor-gear-developer`, `cpt-cf-binding-actor-plugin-developer`

#### Api Means Remote Always

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-api-remote-always`

A trait with `Api` suffix MUST represent a remote-capable contract. There is no "local Api". If the gear offers an in-process interface, it MUST use the `Embedded` suffix instead.

- **Rationale**: Hard rule prevents ambiguity. When a caller sees `Api`, they know to write defensive code (timeout, retry, error mapping).
- **Actors**: `cpt-cf-binding-actor-gear-developer`

#### Embedded Means Local Always

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-embedded-local-always`

A trait with `Embedded` suffix MUST represent an in-process contract. It MUST NOT have transport projections. The implementation shares the caller's failure domain and can participate in the caller's ACID transaction.

- **Rationale**: Hard rule prevents accidental remote calls inside transaction scopes.
- **Actors**: `cpt-cf-binding-actor-gear-developer`

#### Extension Means Local Always

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-extension-local-always`

A trait with `Extension` suffix MUST represent an in-process contract. It MUST NOT have transport projections. The implementation shares the gear's failure domain.

- **Rationale**: Extensions are fast, deterministic, in-process plugins (request transforms, credential resolution, message formatting). No transport overhead.
- **Actors**: `cpt-cf-binding-actor-gear-developer`

### 5.2 Base Trait (Layer 1)

#### Base Trait as Plain Rust Trait

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-base-trait-plain`

The base trait exposed to consumers and plugins MUST define the domain
contract without transport annotations or binding-mode concerns. For the
combined declaration proposed in #6467, this requirement applies after macro
expansion. The author may write HTTP attributes alongside a method signature.
The macro uses those HTTP attributes to generate the REST projection and
strips them from both emitted traits.

- **Rationale**: Clean separation of domain logic from transport. Compile-time plugins implement the base trait directly. Consumers depend on `Arc<dyn Trait>`.
- **Actors**: `cpt-cf-binding-actor-gear-developer`, `cpt-cf-binding-actor-plugin-developer`

#### Base Trait Send + Sync Bound

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-base-trait-send-sync`

All base contract traits MUST have `Send + Sync` supertraits to support sharing across async tasks and thread-safe registration in ClientHub.

- **Rationale**: Required for `Arc<dyn Trait>` usage in async contexts.
- **Actors**: `cpt-cf-binding-actor-gear-developer`

### 5.3 Transport Projection (Layer 2)

#### REST Transport Projection Macro

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-rest-macro`

The `#[toolkit::rest_contract]` proc macro SHALL generate a REST client struct and OpenAPI spec function from a trait that extends a base contract trait. When a trait annotated with `#[toolkit::rest_contract]` extends a base trait (e.g., `trait FooApiRest: FooApi`), the macro SHALL generate a `FooApiRestClient` struct that implements both the base trait (with HTTP dispatch logic) and the transport trait.

- **Rationale**: Eliminates hand-written HTTP client code, ensures generated clients conform to the contract.
- **Actors**: `cpt-cf-binding-actor-gear-developer`

#### Compiler-Checked Signature Conformance

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-signature-check`

Redeclared methods in the transport projection trait MUST be compile-time checked against the base trait signatures. If a transport projection redeclares a method with a different parameter type, return type, or error type than the base trait, the Rust compiler MUST reject the code with a type mismatch error.

- **Rationale**: Prevents silent signature drift between the domain contract and its transport binding.
- **Actors**: `cpt-cf-binding-actor-gear-developer`, `cpt-cf-binding-actor-ci-pipeline`

#### Missing Method Handling

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-missing-method`

When a base trait has a method that is not redeclared in the transport projection, the macro SHALL either generate a default delegation or emit a compile error.

- **Rationale**: Ensures complete coverage -- no base trait method silently lacks a transport binding.
- **Actors**: `cpt-cf-binding-actor-gear-developer`

#### HTTP Method and Path Annotations

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-http-annotations`

Transport projection methods MUST declare their HTTP method and path via annotations: `#[get(...)]`, `#[post(...)]`, `#[put(...)]`, `#[patch(...)]`, `#[delete(...)]`. The generated client SHALL dispatch to the configured base URL plus the declared path.

- **Rationale**: HTTP routing is explicit in the trait, not in configuration or convention.
- **Actors**: `cpt-cf-binding-actor-gear-developer`

#### Parameter Annotations

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-param-annotations`

Transport projection methods MUST bind parameters by real Rust type rather than by separate strings, so a mismatch between the path template and the parameter list is a compile error.

> **Implementation note (current behavior).** Binding is **by convention**, not
> by explicit annotation: a parameter whose name matches a `{placeholder}` in
> the path template is a path parameter, the first remaining parameter on a
> body-carrying verb is the JSON body, and any other parameter is the query
> parameter (`classify_params`, `libs/toolkit-contract-macros/src/rest_contract.rs`).
> A template placeholder with no matching parameter is a `compile_error!`. Header injection requires a manual implementation.
> A query parameter must be a struct deriving `QueryParams`.

- **Rationale**: Type-safe parameter binding prevents runtime mismatches between path templates and parameter types.
- **Actors**: `cpt-cf-binding-actor-gear-developer`

#### Annotation Stripping

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-annotation-stripping`

The macro MUST read transport annotations (`#[post(...)]`, `#[get(...)]`, `#[streaming]`, `#[retryable]`) for code generation and strip them from the emitted trait definition.

- **Rationale**: Annotations are metadata for the macro, not part of the trait's Rust interface.
- **Actors**: `cpt-cf-binding-actor-gear-developer`

#### REST Projection Surface

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-rest-only-methods`

A projection SHALL reject a method missing from the base trait at macro expansion.
Register REST-specific convenience routes separately with `OperationBuilder` (ADR-0003).

- **Rationale**: The base trait defines every operation available through the typed client.
- **Actors**: `cpt-cf-binding-actor-gear-developer`

### 5.4 OpenAPI Generation

The runtime serves `/.well-known/openapi.json`. The registration-time checks and reports below
are deferred requirements for independently released providers. Discovery on main does not
perform these conformance checks.

#### OpenAPI 3.1 Spec Generation

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-openapi-generation`

Generated `register_<trait>_routes()` code SHALL register operations and schemas through
`OperationBuilder`. The shared `OpenApiRegistry` builds the document and marks its minimum
conformance scope with `x-toolkit-spec-scope`.

**Proposed extension in #6467.** A gear author can declare a REST method once
and choose generated or custom registration for each projection. In both
modes the provider must cover the published operations in the shared spec
and verify the actual HTTP responses against released clients. An SDK can
select SSE or multipart for a custom streaming server. For generated list
routes it can preserve typed OData filters and ordering alongside additional
query fields. Keep existing clients and separate projections usable during
migration. See the
[compatibility checks](DESIGN.md#contract-authoring-and-publication).

- **Rationale**: OpenAPI spec is the conformance target for remote implementations and enables spec validation at registration.
- **Actors**: `cpt-cf-binding-actor-gear-developer`, `cpt-cf-binding-actor-service-directory`

#### OpenAPI Spec Validation at Registration

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-openapi-validation`

The service directory SHALL validate remote service compatibility at registration time by fetching `/.well-known/openapi.json` from the service and checking that all required endpoints exist with correct HTTP methods and content types. Registration SHALL be rejected if validation fails, with a clear error listing missing endpoints.

- **Rationale**: Prevents incompatible remote services from entering the cluster and causing runtime failures.
- **Actors**: `cpt-cf-binding-actor-service-directory`

#### Validation Report

- [ ] `p2` - **ID**: `cpt-cf-binding-fr-validation-report`

The service directory SHALL produce a detailed validation report listing each check (endpoint presence, HTTP method, content type) with pass/fail status and total checks passed.

- **Rationale**: Enables operators to diagnose registration failures quickly.
- **Actors**: `cpt-cf-binding-actor-service-directory`

#### Optional Endpoint Handling

- [ ] `p2` - **ID**: `cpt-cf-binding-fr-optional-endpoints`

Endpoints marked as optional (description contains "MAY omit") SHALL NOT cause registration failure when absent from the remote service's OpenAPI spec.

- **Rationale**: Allows progressive implementation of optional transport-only methods.
- **Actors**: `cpt-cf-binding-actor-service-directory`

### 5.5 Error Mapping

Use `toolkit_canonical_errors::Problem` as the wire envelope. Declare the typed error enum on
the contract method when callers must recover its original variant. A `#[contract_error(fallback)]`
variant enables conversion from transport errors in generated REST clients. Duplicate domain and
code pairs are compile errors.

#### ContractError Derive Macro

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-contract-error-derive`

The `#[derive(ContractError)]` macro SHALL generate RFC 9457 Problem Details conversion (`From<MyError> for Problem` and `TryFrom<Problem> for MyError`) from an annotated error enum. Each variant SHALL declare its error code explicitly with `#[error_code("…")]`; the error domain SHALL be declared with `#[error_domain("…")]` on the enum or the variant.

- **Rationale**: Consistent, machine-readable error responses across all gear boundaries without hand-written conversion code.
- **Actors**: `cpt-cf-binding-actor-gear-developer`

#### Error Round-Trip Serialization

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-error-round-trip`

A `ContractError` converted to a `Problem` (`From<MyError> for Problem`), serialized to JSON, deserialized and converted back (`TryFrom<Problem> for MyError`) MUST result in the same error variant with all structured context fields preserved.

- **Rationale**: Enables reliable error reconstruction on the client side without lossy manual mapping.
- **Actors**: `cpt-cf-binding-actor-api-consumer`

#### Unknown Error Fallback

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-unknown-error-fallback`

When `TryFrom<Problem>` receives an `error_code` or `error_domain` that does not match any known variant, it SHALL return the original `Problem` as its error, so no information is lost. A variant marked `#[contract_error(fallback)]` additionally receives transport and protocol failures the generated client cannot map to a typed variant.

- **Rationale**: Graceful degradation when the server adds new error variants that the client does not yet know about.
- **Actors**: `cpt-cf-binding-actor-api-consumer`

#### Variant HTTP Status and Problem Type

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-variant-annotations`

Each error enum variant SHALL be annotated with a canonical category (`#[canonical(<ProblemCategory>)]`, e.g. `#[canonical(NotFound)]`), which determines the HTTP status, the problem `type` and the title. The macro SHALL generate a `category()` accessor from the same annotation.

- **Rationale**: HTTP status mapping is explicit in the error definition, not in framework middleware.
- **Actors**: `cpt-cf-binding-actor-gear-developer`

#### Structured Context in Problem Details

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-structured-context`

The `context` field in Problem Details SHALL carry the variant's associated data as a JSON object. Named fields SHALL be serialized to context, and `TryFrom<Problem>` SHALL deserialize the context back into the variant's fields.

- **Rationale**: Machine-readable error context enables programmatic error handling beyond status code matching.
- **Actors**: `cpt-cf-binding-actor-api-consumer`

### 5.6 SSE Streaming

#### Streaming Method Generation

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-streaming`

Methods annotated with `#[streaming]` in a transport projection SHALL generate SSE-aware REST client code. The generated client SHALL send `Accept: text/event-stream` header, parse server-sent events into a native Rust `Stream`, and the OpenAPI spec SHALL declare the endpoint with `text/event-stream` content type. SSE comment lines (`:keepalive`) SHALL be silently discarded.

- **Rationale**: Streaming is a first-class transport concern for event-driven gears (chat, notifications, telemetry).
- **Actors**: `cpt-cf-binding-actor-gear-developer`

### 5.7 Retryable Methods

#### Retryable Method Generation

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-retryable`

For standalone projections, methods annotated with `#[retryable]` SHALL generate retry logic with exponential backoff. On transient HTTP failures (429, 502, 503, 504), the generated client SHALL retry. Retry policy (max retries, base delay, max delay) SHALL be configured via `ClientConfig`. Standalone methods without `#[retryable]` SHALL return errors without a client retry.

**Proposed combined REST declaration in #6467.** Unary `SafeRead` methods
are eligible by default. `#[no_retry]` disables retries. A unary
`IdempotentWrite` requires explicit `#[retryable]` and server deduplication.
Streams and non-idempotent writes cannot opt in. Preserve attempt counts
when migrating. Client eligibility never grants the resolver an additional
write retry. See [retry eligibility and endpoint replacement](DESIGN.md#retry-eligibility-and-endpoint-replacement).

- **Rationale**: Retry semantics are a property of the method, not the caller. Declaring retryability at the contract level prevents inconsistent retry behavior across callers.
- **Actors**: `cpt-cf-binding-actor-gear-developer`

### 5.8 Runtime Support

#### Problem Details Type

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-problem-details-type`

The runtime SHALL provide one struct for the RFC 9457 wire format with fields: `type`, `title`, `status`, `detail`, `error_code`, `error_domain`, `context`, and `trace_id` (when present). Satisfied by `toolkit_canonical_errors::Problem` (re-exported as `toolkit_contract::Problem`), which also carries `instance`.

- **Rationale**: Shared type for generated client error deserialization and server error serialization.
- **Actors**: `cpt-cf-binding-actor-gear-developer`, `cpt-cf-binding-actor-api-consumer`

#### SSE Stream Parser

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-sse-parser`

The runtime crate SHALL provide an SSE stream parser that converts a `toolkit-http` response body stream into typed deserialized events. The parser SHALL handle multi-line `data:` fields and silently discard comment lines.

- **Rationale**: Shared parser for all generated streaming clients, avoiding per-client SSE implementation.
- **Actors**: `cpt-cf-binding-actor-gear-developer`

#### ClientConfig

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-client-config`

The runtime crate SHALL provide a `ClientConfig` carrying base URL, timeout, and retry policy (`RetryConfig`). Generated REST clients SHALL accept `ClientConfig` for construction (e.g., `FooApiRestClient::new(config)?`).

- **Rationale**: Uniform configuration for all generated clients. Service directory produces `ClientConfig`, clients consume it.
- **Actors**: `cpt-cf-binding-actor-gear-developer`, `cpt-cf-binding-actor-service-directory`

#### Retry Helper

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-retry-helper`

The runtime crate SHALL provide a `retry_with_backoff(&RetryConfig, f)` helper implementing exponential backoff. It SHALL respect `max_retries` and `max_delay` from `RetryConfig`. Non-retryable errors SHALL fail immediately without waiting.

- **Rationale**: Shared retry logic for generated clients and manual usage.
- **Actors**: `cpt-cf-binding-actor-gear-developer`

#### REST Client Feature Gate

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-feature-gate`

By default the macro SHALL put the generated REST client behind the `rest-client` Cargo feature of the crate that declares the projection, and the route registration behind `rest-server`. A crate built without one of these features SHALL NOT compile the code behind it.

A projection declared `unconditional` SHALL generate both in every build of its crate, whatever features are selected. The SDKs in this repository with a generated REST projection SHALL use this form, so that a gear does not select transport features. They SHALL keep `rest-client` and `rest-server` as empty features for existing manifests. SDKs with a hand-written client, such as Types Registry and Event Broker, keep `rest-client` opt-in.

> **Implementation note (current behavior).** `toolkit` already depends on
> `toolkit-contract/rest-client`, so `toolkit-http` may be linked even without
> the SDK's `rest-client`. `schemars` and `utoipa` are **not**
> gated — DTOs derive their schemas unconditionally, since the same types are
> used by the server-side registry and by local callers.

- **Rationale**: A gear should not have to know which transport features an SDK needs. Crates that want a build without generated REST code keep the gated form.
- **Actors**: `cpt-cf-binding-actor-gear-developer`, `cpt-cf-binding-actor-plugin-developer`

### 5.9 ClientHub Fallback & Proxy Wiring

#### ClientHub Fallback Resolution

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-clienthub-fallback`

The runtime SHALL prefer an existing provider registration, including a provider-selected
transport client. Otherwise a remote-capable contract gets a per-owner proxy using the declared
transport and a configured endpoint or discovery.

- **Rationale**: Seamless transition from compile-time to remote binding without consumer code changes.
- **Actors**: `cpt-cf-binding-actor-host-runtime`

#### Registration Failures and Discovery Delays

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-missing-backend-fail`

A missing required always-local implementation or an invalid wiring configuration SHALL fail
startup. In the current default, a missing Directory endpoint for a valid remote client SHALL leave
readiness at 503. Only discovery-bound targets need probes. Local registrations and static addresses
resolve at wiring time. Without a Directory client, outstanding discovery targets remain unresolved.

> **Proposed amendment (not implemented, #6226, PR 1: #6519, #5752, #6852).** In a host that opts in to the
> [readiness policy](../toolkit-oop/ADR/0005-cpt-cf-adr-eventual-readiness.md#proposed-readiness-policy),
> an ordinary discovery miss alone SHALL degrade the process and leave `/readyz` at 200 after startup.
> The application composition MAY select an exact target to hold 503 until first resolution. `#[consumes]` SHALL carry no
> criticality. A dynamic scope SHALL affect only the call that uses it. Startup failures are unchanged.

- **Rationale**: Peers can start independently. A later registration cannot fix invalid local wiring.
- **Actors**: `cpt-cf-binding-actor-host-runtime`

#### Proxy Wiring Lifecycle Phase

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-proxy-wiring-phase`

In the default lifecycle, HostRuntime SHALL wire remaining application consumers after application `init` and before
`post_init`. System and registry clients needed for publication have earlier wiring phases.
Eager providers explicitly register their clients. Legacy `deps` still links and orders gears.
`#[toolkit::consumes]` adds no startup or drain edges.

A gear MAY store a client with `bind()` during `init`, before its provider registers. A target bound
there and still missing after `init` and wiring SHALL fail startup. A missing or failed local
provider SHALL NOT be replaced by a remote one. A provider SHALL keep calling its own local
implementation when a transport is configured for its peers.

> **Proposed amendment (not implemented; [ADR-0004 § Lazy contract bindings](ADR/0004-cpt-cf-binding-adr-consumer-wiring.md#lazy-contract-bindings), #6286, delivery #6285).**
> Participating application gears MAY initialize concurrently. Async calls through a bound
> client during `init()` SHALL inherit a deadline and cancellation. Publish each provider only after its own required hooks and wiring
> succeed. Missing required registrations SHALL fail startup. Keep legacy wiring intact.

- **Rationale**: Independent providers can serve startup calls while legacy plugins keep their lifecycle prerequisites.
- **Actors**: `cpt-cf-binding-actor-host-runtime`

#### Binding-Mode-Agnostic Consumer Code

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-binding-agnostic`

Consumers SHALL call the same trait methods for local and remote targets. Use `hub.get::<dyn Trait>()` after registration, or `hub.bind::<dyn Trait>()` at any time from `init` on. The consumer SHALL NOT need to handle or be aware of the binding mode.

- **Rationale**: Decouples consumer code from deployment topology decisions.
- **Actors**: `cpt-cf-binding-actor-gear-developer`

### 5.10 Service Directory Contract

#### Service Directory Trait

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-directory-trait`

The system SHALL define a trait for service directory resolution. Given a GTS ID (or prefix), the directory SHALL return a `ClientConfig` if a matching service is registered, or `None` otherwise. Implementation is out of scope -- delivered by cluster service discovery.

- **Rationale**: The binding system needs a well-defined interface to the directory without coupling to its implementation.
- **Actors**: `cpt-cf-binding-actor-service-directory`, `cpt-cf-binding-actor-host-runtime`

### 5.11 Versioning & Non-Exhaustive Types

> **Major-version strategy — see [ADR-0007](./ADR/0007-cpt-cf-binding-adr-contract-versioning.md).**
> The two requirements below are the *additive* primitives: within a major
> version only additive changes are allowed, and they do not get a new version.
> A **breaking** change introduces a **parallel trait pair** (new base trait +
> projection) served alongside the old one from the same SDK crate, with the
> version spelled as a **trailing marker on the trait name** (`PaymentApiV2` +
> `PaymentApiV2Rest`). The trait-name suffix rule still applies — the macro
> strips a trailing `V<digits>` before classifying the contract type, so
> `PaymentServiceV2` is still rejected and a local-only contract is never widened.
> Module-per-version (`v2::PaymentApi`) is **not** recommended: identical trait
> names produce duplicate `operationId`s and collide in `#[toolkit::provides]`.
> The contract's `version = "vN"` must match the `/vN` segment of the
> projection's `base_path` (and the trait-name marker), which
> `require_full_coverage` asserts. Breaking changes are detected in CI by
> `oasdiff breaking` (`.github/workflows/api_contracts.yml`).

#### Non-Exhaustive Request/Response Types

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-non-exhaustive`

All request and response structs used in contracts MUST be annotated with `#[non_exhaustive]`. Additive field changes are non-breaking. Breaking changes require a new major version.

- **Rationale**: Prevents downstream compile failures when new fields are added to shared types.
- **Actors**: `cpt-cf-binding-actor-gear-developer`, `cpt-cf-binding-actor-plugin-developer`

#### Default Methods for New Transport Methods

- [ ] `p1` - **ID**: `cpt-cf-binding-fr-default-methods`

New methods added to transport projection traits MUST have default implementations. Existing plugins that implement only the base trait SHALL compile unchanged.

- **Rationale**: Additive transport methods must not break existing in-process plugins.
- **Actors**: `cpt-cf-binding-actor-gear-developer`

## 6. Non-Functional Requirements

### 6.1 Gear-Specific NFRs

#### Macro Expansion Transparency

- [ ] `p2` - **ID**: `cpt-cf-binding-nfr-macro-transparency`

The generated code from `#[toolkit::rest_contract]` MUST be inspectable via `cargo expand`. Generated struct names, method names, and trait implementations MUST follow predictable naming conventions (e.g., `{Trait}Client` for the client struct).

- **Rationale**: Developers and LLM agents must be able to understand and debug generated code.

#### Feature-Gated Compile Time

- [ ] `p2` - **ID**: `cpt-cf-binding-nfr-compile-time`

A crate whose projection is not `unconditional` MUST NOT add compile time for the generated REST client while its `rest-client` feature is disabled.

> **Implementation note.** `schemars`, `utoipa` and the HTTP stack that `toolkit`
> already links are outside this gate. `unconditional` projections accept the
> cost — see `cpt-cf-binding-fr-feature-gate`.

- **Rationale**: Crates that keep the gated form should not pay build time for generated REST code they do not use.

## 7. Constraints & Assumptions

### 7.1 Constraints

- The system is built on Gears Toolkit framework and uses its ClientHub, inventory-based plugin discovery, and gear lifecycle.
- REST was the first transport; gRPC followed the same two-layer pattern and has since shipped (`#[toolkit::grpc_contract]`, ADR-0008).
- The service directory implementation is delivered by a separate workstream. This change defines only the interface trait.
- Alignment with the gear/plugin declaration macros (PR #1380) and with consumer wiring ([ADR-0004](./ADR/0004-cpt-cf-binding-adr-consumer-wiring.md)) is required.
- REST is the default transport for tenant-plane calls; gRPC is supported only as an explicit opt-in.
- Native TLS, mesh integration and a secure deployment profile are proposed separately (ADR-0013) and are not on main.

### 7.2 Assumptions

- Gear developers adopt the four-suffix naming convention for all new contract traits.
- Remote services expose `/.well-known/openapi.json` for spec validation.
- `schemars` can derive JSON schemas for all request/response types used in contracts.
- The gear host runtime supports adding new lifecycle phases (proxy wiring) without breaking existing gears.

### 7.3 Open Design Questions

- **Transaction guard (TxGuard)**: A compile-time mechanism that restricts which contracts can be called inside a transaction scope. Within a `TxGuard<'tx>`, only Embedded/Extension contracts would be callable -- the compiler would reject calls to Api/Backend traits. This would enforce the operational semantics table at the type level, not just by naming convention. Needs its own ADR to design the type-state mechanism and interaction with database transactions (SeaORM/SQLx). Not a requirement for this change.
- **Remote backend unavailability**: Fallback methods and degraded-mode behavior when remote plugins are temporarily down. Circuit breaking is resolved by ADR-0009 (`cpt-cf-binding-adr-client-circuit-breaker`): every generated client built through wiring has a per-endpoint breaker, on by default.
- **Transaction context propagation**: How Embedded/Extension contracts receive and participate in the caller's transaction scope.

## 8. Prior Art

| Reference | Relevance |
|-----------|-----------|
| Working PoC: [striped-zebra-dev/toolkit-binding-poc](https://github.com/striped-zebra-dev/toolkit-binding-poc) | Validated the two-layer approach, transport projection generation, and ClientHub fallback resolution |
| Gear/plugin declaration and resolution: [PR #1380](https://github.com/constructorfabric/gears-rust/pull/1380) | Typed gear/plugin resolution -- the binding system complements this |
| WCF (Windows Communication Foundation) | Two-layer contract/binding model: service contract (interface) + binding (transport). Similar separation of domain interface from transport projection |
| OSGi Remote Services | Service interfaces published locally, discovered and proxied remotely via generated stubs. Similar compile-time-first with remote fallback pattern |
| Hexagonal Architecture (Ports and Adapters) | Contracts as ports, transport projections as adapters. The base trait is the port; the REST projection is an adapter |

## 9. Traceability

- **PRD** (this document): [`./PRD.md`](./PRD.md)
- **Design**: [`./DESIGN.md`](./DESIGN.md)
- **ADR-0001** — contract source of truth: [`./ADR/0001-cpt-cf-binding-adr-contract-source-of-truth.md`](./ADR/0001-cpt-cf-binding-adr-contract-source-of-truth.md)
- **ADR-0002** — OpenAPI spec limits: [`./ADR/0002-cpt-cf-binding-adr-openapi-spec-limits.md`](./ADR/0002-cpt-cf-binding-adr-openapi-spec-limits.md)
- **ADR-0004** — consumer wiring: [`./ADR/0004-cpt-cf-binding-adr-consumer-wiring.md`](./ADR/0004-cpt-cf-binding-adr-consumer-wiring.md)
- **ADR-0006** — client observability (tracing/OTEL): [`./ADR/0006-cpt-cf-binding-adr-client-observability.md`](./ADR/0006-cpt-cf-binding-adr-client-observability.md)
- **ADR-0008** — gRPC transport projection: [`./ADR/0008-cpt-cf-binding-adr-grpc-projection.md`](./ADR/0008-cpt-cf-binding-adr-grpc-projection.md)
- **ADR-0009** — client-side circuit breaker: [`./ADR/0009-cpt-cf-binding-adr-client-circuit-breaker.md`](./ADR/0009-cpt-cf-binding-adr-client-circuit-breaker.md)
- **PoC**: [striped-zebra-dev/toolkit-binding-poc](https://github.com/striped-zebra-dev/toolkit-binding-poc)
