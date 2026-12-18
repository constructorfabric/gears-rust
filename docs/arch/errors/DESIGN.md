# Technical Design — Canonical Error System

## 1. Architecture Overview

### 1.1 Architectural Vision

The canonical error system provides a single, universal error type (`CanonicalError`) that all Gears use to express failures. It replaces the ad-hoc `Problem::new()` / `ErrDef` / `declare_errors!` / `ErrorCode` patterns with a typed, transport-agnostic model.

**Canonical errors** are a closed set of 16 error categories (based on Google's canonical error codes). Each category has:
- A typed context struct carrying machine-readable error details
- A GTS compound type identifier for global uniqueness
- A fixed default HTTP status; the same RFC 9457 `Problem` envelope also travels over gRPC (binary trailer) and SSE (`event: error` frames) — see [§3.3](#33-api-contracts)

The `CanonicalError` enum has one variant per category. Every variant carries five fields: `ctx` (category-specific context type), `detail`, `resource_type`, `resource_name`, and `overrides` (`TransportOverrides`, see [§2.2 Transport Overrides](#transport-overrides)). The `Internal` variant is an exception — it carries only `ctx`, `detail` and `overrides`. Constructing an error uses the builder pattern — e.g., `CanonicalError::internal("db failure").create()` or `UserResourceError::not_found("User not found").with_resource("user-123").create()`. Using the wrong context type for a category is a compile error.

**Builder-only enforcement**: The enum and all variants are marked `#[non_exhaustive]`, preventing direct variant construction from outside the crate. Internal constructors and mutation methods (`with_detail`, `with_resource_type`, `with_resource`) are `pub(crate)`, ensuring the only external construction path is through the builder API (`ResourceErrorBuilder` or the three non-resource builders: `internal`, `service_unavailable`, `unauthenticated`).

Canonical errors construction examples:

```rust
// 1. Direct canonical error
let auth_err = CanonicalError::unauthenticated()
    .with_reason("TOKEN_EXPIRED")
    .create();

// 2. Library error propagation via ?
async fn process_data() -> Result<Data, CanonicalError> {
    let file = tokio::fs::read("data.json").await?;  // io::Error → Internal
    let data: Data = serde_json::from_slice(&file)?; // serde_json::Error → InvalidArgument
    Ok(data)
}

// 3. Resource-scoped error construction
use toolkit_canonical_errors::resource_error;

#[resource_error("gts.cf.core.users.user.v1~")]
struct UserResourceError;

async fn get_user(id: &str) -> Result<User, CanonicalError> {
    db.find_user(id)
        .await?  // DbErr → Internal
        .ok_or_else(|| UserResourceError::not_found("User not found")
            .with_resource(id)
            .create())
}

// 4. Validation error with multiple field violations
let validation_err = UserResourceError::invalid_argument()
    .with_field_violation("email", "Invalid email format", "INVALID_FORMAT")
    .with_field_violation("age", "Must be between 0 and 120", "OUT_OF_RANGE")
    .create();
```

**Resource-scoped errors** are a convenience layer for gear-owned resources. The `#[resource_error]` attribute macro declares a resource type and generates constructors that auto-tag every error with the resource's GTS identity:

```rust
use toolkit_canonical_errors::resource_error;

#[resource_error("gts.cf.core.users.user.v1~")]
struct UserResourceError;

// Generated constructors return builders — call .create() to produce CanonicalError:
UserResourceError::not_found("User not found")     // → builder (resource required)
    .with_resource("user-123").create();             // → CanonicalError::NotFound with resource_type set
UserResourceError::permission_denied()                // → builder (reason required)
    .with_reason("CROSS_TENANT_ACCESS").create();    // → CanonicalError::PermissionDenied with resource_type set
```

The attribute also accepts `gts_id!("cf.core.users.user.v1~")`, which prepends the configured GTS ID prefix; both forms are validated at compile time.

Non-resource errors (e.g., `service_unavailable`, `unauthenticated`) use `CanonicalError::` constructors directly.

The `Problem` struct (RFC 9457) is the wire envelope. A single `From<CanonicalError> for Problem` implementation handles all 16 categories.

### 1.2 Canonical Error Categories

GTS ID pattern: `gts.cf.core.errors.err.v1~cf.core.err.{category}.v1~`

| # | Category | HTTP | Use When |
|---|----------|------|----------|
| 1 | `cancelled` | 499 | Client cancelled the request before completion |
| 2 | `unknown` | 500 | Error doesn't match any other category |
| 3 | `invalid_argument` | 400 | Invalid request — malformed fields, bad format, constraint violations |
| 4 | `deadline_exceeded` | 504 | Server did not complete within the allowed time |
| 5 | `not_found` | 404 | Resource does not exist or filtered by access controls |
| 6 | `already_exists` | 409 | Resource the client tried to create already exists |
| 7 | `permission_denied` | 403 | Authenticated but insufficient permissions |
| 8 | `resource_exhausted` | 429 | Quota or rate limit exceeded |
| 9 | `failed_precondition` | 400 | Valid request but system state prevents execution |
| 10 | `aborted` | 409 | Concurrency conflict (optimistic lock, transaction) |
| 11 | `out_of_range` | 400 | Value syntactically valid but outside acceptable range |
| 12 | `unimplemented` | 501 | Operation recognized but not yet implemented |
| 13 | `internal` | 500 | Known infrastructure failure (DB, IO, serialization) |
| 14 | `service_unavailable` | 503 | Service temporarily unavailable (system-level only) |
| 15 | `data_loss` | 500 | Unrecoverable data loss or corruption |
| 16 | `unauthenticated` | 401 | No valid authentication credentials |

Note: this design keeps Google `unavailable` semantics, but uses the explicit platform name `service_unavailable` for the canonical category identifier.

The HTTP column above is the fixed **default** per category. A specific occurrence MAY override it via `TransportOverride` without changing its category — see [§2.2 Transport Overrides](#transport-overrides).

See [§ 4. Category Reference](#4-category-reference) for full definitions including context schemas, constructors, and JSON wire examples.

### 1.3 Architecture Drivers

#### Functional Drivers

| Requirement | Design Response |
|-------------|-----------------|
| `cpt-cf-errors-fr-transport-agnostic` | `CanonicalError` enum carries no transport details; `From` impls at boundaries |
| `cpt-cf-errors-fr-finite-vocabulary` | 16-variant enum with exhaustive `match` |
| `cpt-cf-errors-fr-structured-context` | Each variant carries a typed context struct |
| `cpt-cf-errors-fr-mandatory-trace-id` | `Problem.trace_id` field populated by middleware |
| `cpt-cf-errors-fr-public-private-isolation` | Internal details never included in production responses; `trace_id` used for correlation |
| `cpt-cf-errors-fr-compile-time-safety` | Typed enum + `#[resource_error]` macro |
| `cpt-cf-errors-fr-gts-identification` | `CanonicalError::gts_type()` returns one `gts_id!` constant per category; `gts_id!` and `#[resource_error]` validate identifiers at compile time. Types Registry registration is not implemented (see [§3.5](#35-gts-registration)) |
| `cpt-cf-errors-fr-single-line-construction` | One builder per category; `CanonicalError::category(detail).create()` or `ResourceError::category(detail).with_resource(id).create()` |
| `cpt-cf-errors-fr-resource-scoped-construction` | `#[resource_error]` macro generates constructors with auto-tagged `resource_type` |
| `cpt-cf-errors-fr-builder-only-construction` | `#[non_exhaustive]` on enum + variants; `pub(crate)` internal constructors and mutation methods |
| `cpt-cf-errors-fr-library-error-propagation` | Blanket `From` impls for common library errors (`io::Error`, `serde_json::Error`, `DbErr`) |
| `cpt-cf-errors-fr-schema-drift-prevention` | Showcase tests asserting the full `Problem` JSON per category; `cargo-semver-checks` in the release-plz workflow. Schema file diffing is not implemented |
| `cpt-cf-errors-fr-standard-adoption` | RFC 9457 Problem Details as REST wire format |

#### Key ADRs

| ADR ID | Decision Summary |
|--------|-----------------|
| `cpt-cf-errors-adr-canonical-error-categories` | 16 canonical categories based on Google's error codes |
| `cpt-cf-errors-adr-gts-error-identification` | GTS compound type identifiers for error categories |
| `cpt-cf-errors-adr-rfc9457-wire-format` | RFC 9457 Problem Details as REST wire format |
| `cpt-cf-errors-adr-typed-enum-impl` | Typed enum with category-typed constructors |
| `cpt-cf-errors-adr-sdk-canonical-projection` | SDKs return `CanonicalError` at the boundary; typed projection is opt-in |
| `cpt-cf-errors-adr-error-middleware-catchall` | Wrapper extractors plus a generic middleware fallback for responses never typed as `CanonicalError` |

### 1.4 Architecture Layers

```text
      Gear handler code
               │
               │  CanonicalError::category(detail).create()
               │  or ResourceError::category(detail).with_resource(id).create()
               v
      ┌─────────────────┐
      │  CanonicalError │ ← domain layer (transport-agnostic)
      │  (16 variants)  │
      └────────┬────────┘
               │  From<CanonicalError> for Problem
               v
      ┌─────────────────┐
      │ Problem         │ ← RFC 9457 envelope
      └────────┬────────┘
    ┌──────────┼──────────────────┐
    v          v                  v
  REST       gRPC                SSE
  body       x-toolkit-problem-  `event: error`
             bin trailer         data frame
```

- **REST**: `impl IntoResponse for CanonicalError` (feature `axum`, `libs/toolkit-canonical-errors/src/problem.rs`) renders `application/problem+json`.
- **gRPC**: `toolkit_transport_grpc::attach_problem` / `extract_problem` (`libs/toolkit-transport-grpc/src/lib.rs`) carry the `Problem` JSON in the `x-toolkit-problem-bin` trailer. The trailer is capped at 4096 bytes (`MAX_PROBLEM_TRAILER_BYTES`): a larger `Problem` is reduced to `type`, `title` and `status` and the `x-toolkit-problem-truncated: true` header is added; if even that projection exceeds the cap, no `Problem` trailer is sent and the client sees only the gRPC status code and message. A truncated `Problem` has no `context`, so for a category whose context has required fields (for example `InvalidArgument`) `TryFrom<Problem>` fails and the client falls back to a category derived from the HTTP status (`problem_to_canonical` in `libs/toolkit-contract/src/runtime/canonical.rs`), which maps `400` to `internal`. There is no shared `From<CanonicalError> for tonic::Status`; the server picks the status code and attaches the trailer (example: `gears/system/cluster/cluster-sdk/src/convert.rs`). Clients map `tonic::Status` with `toolkit_contract::grpc::map_tonic_status`.
- **SSE**: the client parser in `libs/toolkit-contract/src/runtime/sse.rs` reads the `data:` line after `event: error` as a `Problem`. The toolkit has no shared server-side emitter for these frames.
- **Client side**: `From<TransportError> for CanonicalError` (`libs/toolkit-contract/src/runtime/canonical.rs`) recovers the typed variant from the REST body or the gRPC trailer via `TryFrom<Problem>`, with status-code fallbacks for peers that send no envelope.

## 2. Principles & Constraints

### 2.1 Design Principles

#### Transport Agnosticism

- [ ] `p1` - **ID**: `cpt-cf-errors-principle-transport-agnosticism`

`CanonicalError` is the only error type accepted by API layers. It carries no gRPC codes or transport headers; the only transport data it holds is an optional per-occurrence HTTP status override (`TransportOverride`). Transport mapping goes through the single `From<CanonicalError> for Problem` conversion at the boundary.

**ADRs**: `cpt-cf-errors-adr-typed-enum-impl`

#### Single Error Gateway

- [ ] `p1` - **ID**: `cpt-cf-errors-principle-single-error-gateway`

There is no alternative path for returning errors. Every REST error response *this platform produces* is built from a `CanonicalError` via `From<CanonicalError> for Problem`. This eliminates inconsistent error formats across gears.

This is a producer guarantee, not a claim about what's accepted on ingestion: a response received from a genuinely foreign peer (proxied through `toolkit-gateway::Forwarder`, or returned by a contract-generated RPC client) was never constructed via `CanonicalError` and is not required to be - `canonical_error_middleware`'s fallback (`cpt-cf-errors-adr-error-middleware-catchall`) and `toolkit-contract`'s transport-error mapping both parse it as a plain RFC 9457 `Problem` instead. `Problem`'s own `Deserialize` accordingly follows RFC 9457 §3.1's actual optionality (`detail`/`context`/`title`/`type` all default, and `status` is `Option<u16>` rather than required, since the fields this platform always happens to emit aren't a requirement it can place on foreign peers) - the Base Error Schema below documents this platform's own emission contract, not a requirement placed on foreign peers. A response tagged `ForeignPassthrough` is a separate case still: it is relayed by a reverse-proxy/passthrough layer without being parsed as a `Problem` at all, so its original body (whatever shape that is) reaches the client unchanged - the guarantees in this section apply once a response is parsed and rewritten by the middleware, not to a passthrough response that bypasses that step entirely (`cpt-cf-errors-adr-error-middleware-catchall`).

**ADRs**: `cpt-cf-errors-adr-typed-enum-impl`, `cpt-cf-errors-adr-error-middleware-catchall`

#### Fixed Context Structures

- [ ] `p1` - **ID**: `cpt-cf-errors-principle-fixed-context-structures`

Each canonical category has exactly one associated context type with a fixed set of fields. This prevents ad-hoc metadata keys, ensures consumers can parse error details without guessing, and makes the error surface auditable at compile time.

**ADRs**: `cpt-cf-errors-adr-canonical-error-categories`

#### Catalog-First

- [ ] `p2` - **ID**: `cpt-cf-errors-principle-catalog-first`

Every canonical category has a GTS identifier assigned before any code is written. The catalog is the source of truth for error codes.

**ADRs**: `cpt-cf-errors-adr-gts-error-identification`

#### Fail-Safe Fallback

- [ ] `p2` - **ID**: `cpt-cf-errors-principle-fail-safe-fallback`

Any 5xx error that does not match a canonical category is mapped to `internal` with a trace ID - a 5xx is unambiguous (it's this platform's own fault regardless of specifics), so `internal` is a correct answer, not a guess. A 4xx that does not match a canonical category instead uses RFC 9457 §4.2.1's `about:blank` convention, since a bare 4xx genuinely does not determine one canonical category over another (e.g. a 400 could be `invalid_argument`, `failed_precondition`, or `out_of_range`) - asserting a specific GTS category there would misrepresent unrelated failures as one thing. Every error that reaches the middleware and is rewritten by it still becomes a syntactically valid `Problem` carrying a trace ID; "with a canonical category" is guaranteed for 5xx, and deliberately declined for an unattributable 4xx. A response tagged `ForeignPassthrough`, or a non-error (2xx/3xx) response that merely mislabeled its `Content-Type` as `application/problem+json`, is outside this guarantee - neither is rewritten by the middleware, so its body is whatever it originally was.

> **Note**: Enforced by `toolkit::api::canonical_error_middleware`'s generic-wrap fallback (`cpt-cf-errors-fr-middleware-catchall`, see `cpt-cf-errors-adr-error-middleware-catchall`) for any response that reaches it without already being `CanonicalError`-typed, and by compile-time enforcement (typed enum, builder typestate) plus the single `From<CanonicalError> for Problem` conversion path for everything constructed via the typed API.

### 2.2 Constraints

#### RFC 9457 Compliance

- [ ] `p1` - **ID**: `cpt-cf-errors-constraint-rfc9457`

All REST error responses this platform produces from a `CanonicalError` or rewrites use `Content-Type: application/problem+json` and include the RFC 9457 fields: `type`, `title`, `status`, `detail`, and `instance`. The `type` field carries the GTS URI for the error category, except for a response the platform could not attribute to any canonical category at all (an unattributable foreign 4xx caught only by the error-middleware catch-all fallback) - RFC 9457 §4.2.1's `"about:blank"` sentinel is used there instead, since asserting a specific GTS category from a bare, unattributable status code would be a guess, not a contract. A `ForeignPassthrough`-tagged response is excluded from this constraint entirely - it is relayed verbatim and was never a candidate for rewriting.

**ADRs**: `cpt-cf-errors-adr-rfc9457-wire-format`, `cpt-cf-errors-adr-error-middleware-catchall`

#### GTS Code Format

- [ ] `p1` - **ID**: `cpt-cf-errors-constraint-gts-code-format`

Error category GTS identifiers use the compound GTS type format:

```text
gts.cf.core.errors.err.v1~cf.core.err.{category}.v1~
```

where `{category}` is the lowercase canonical category name (e.g., `not_found`, `invalid_argument`).

**ADRs**: `cpt-cf-errors-adr-gts-error-identification`

#### No Internal Details in Production

- [ ] `p1` - **ID**: `cpt-cf-errors-constraint-no-internal-details`

In production, `internal` and `unknown` errors return an opaque message with a `trace_id` for correlation. The `detail` field for `internal` errors contains a generic message, never exception text or stack traces. Internal diagnostic information (stack traces, connection strings, file paths) is logged server-side with the `trace_id` for correlation and never included in the response.

#### Error Contract Stability

- [ ] `p1` - **ID**: `cpt-cf-errors-constraint-error-contract-stability`

Every error response consists of **contract parts** (fixed per category) and **variable parts** (per-occurrence).

**Contract parts** (part of public API surface — breaking change policy applies):
- Canonical category
- Context type schema (field names and types)
- GTS identifier
- HTTP status code
- Title

**Variable parts** (not part of the contract — may change freely):
- `detail` message
- `instance` path
- `trace_id`
- Context field values
- Per-occurrence transport override (e.g. `Http::status_code(..)`) — see below

**Breaking changes** (require major version bump of `cf-gears-toolkit-canonical-errors`):
- Removing or renaming a canonical category
- Changing the context type associated with a category
- Removing or renaming a field in a context type schema
- Changing the type of a field in a context type schema
- Changing the GTS identifier of a category
- Changing the HTTP status code mapped to a category

**Non-breaking changes** (minor version):
- Adding a new optional field to a context type
- Adding a new canonical category

#### Transport Overrides

- [ ] `p2` - **ID**: `cpt-cf-errors-constraint-transport-overrides`

A caller MAY attach a transport-specific override to a single `CanonicalError` occurrence, without changing that occurrence's canonical category, GTS type, title, or context schema — only the named transport's wire projection is affected. This is an escape hatch for cases where a specific call site needs to diverge from the category's default HTTP status (e.g. a `not_found` that must read as `410 Gone` for one legacy endpoint) while keeping the category correct for dispatch, classification, and the other transports.

```rust
use toolkit_canonical_errors::{CanonicalError, Http};

let err = UserResourceError::not_found("Resource permanently removed")
    .with_resource(id)
    .with_override(Http::status_code(410))
    .create();

assert_eq!(err.status_code(), 410);                 // wire status: overridden
assert_eq!(err.gts_type(), /* not_found GTS id */);  // category: unaffected
assert_eq!(err.title(), "Not Found");                // title: unaffected
```

`.with_override(TransportOverride)` is available on every error builder, at any point in the chain. `TransportOverride` is `#[non_exhaustive]`; the only variant today is `Http` (constructed via `Http::status_code(u16)`, a `const fn`), but the shape leaves room for future transports (gRPC, SSE) to add their own variant without a breaking change. Re-applying an override for the same transport replaces the prior value; overrides for different transports are independent of one another.

**Caller contract**: `type` and `title` remain the authoritative signal for programmatic dispatch even when `status` is overridden. Consumers that key behavior off the numeric `status` instead of the canonical `type` should be aware overrides exist and can make `status` diverge from the category's documented default.

**Round-trip**: no change to the `Problem` wire schema is needed to carry an override. `TryFrom<Problem> for CanonicalError` recovers it by comparing the wire `status` against the category's known default — if they differ, the reconstructed `CanonicalError` carries the override, so `status_code()` on the round-tripped value always matches the original wire `status`.

**Known limitation**: an override whose value equals the category's default (e.g. `Http::status_code(404)` on a `not_found` error) is indistinguishable on the wire from "no override was set." `status_code()` is unaffected (`404` either way), but `http_status_override()` on the round-tripped value returns `None` instead of `Some(404)`. This is the direct consequence of recovering the override from the wire `status` alone rather than adding a dedicated `Problem` field (see above) — accepted rather than fixed, since a wire schema change would undo that property.

**Wire validation**: `TryFrom<Problem>` rejects a `status` outside the RFC 9110 range (100-599) with `ProblemConversionError::InvalidStatus`, since that boundary accepts untrusted, out-of-process input. `Http::status_code` (local construction) does not range-validate — that path is trusted caller input, consistent with this crate's existing caller-contract-via-doc-comment style elsewhere (e.g. `ServiceUnavailableBuilder::with_detail`).

**Status-class consistency**: an override MUST stay within the same HTTP status-code class (first digit) as its category's default — an `invalid_argument` (4xx) error cannot be overridden into 5xx, and vice versa. Flipping class would silently change client retry semantics (5xx implies transient/retry-safe, 4xx implies the caller's fault) despite the category staying reported as client-fault or server-fault via `type`. This is enforced at two tiers matching the trust boundaries above: `TryFrom<Problem>` returns `ProblemConversionError::CategoryStatusMismatch` for untrusted wire input; local construction (`.create()` on both builders) uses `debug_assert!` — it catches the mistake in development and tests without adding a panic path to production release builds or changing `.create()`'s (infallible) signature.

#### Macro-Based GTS Construction

- [ ] `p1` - **ID**: `cpt-cf-errors-constraint-macro-gts-construction`

Resource types are declared via the `#[resource_error]` attribute macro that associates a GTS identifier with a named type. The macro generates error constructors for 13 canonical categories (all except `internal`, `service_unavailable`, and `unauthenticated`, which are not resource-scoped), and tags every generated constructor with `resource_type` automatically.

```rust
use toolkit_canonical_errors::resource_error;

#[resource_error("gts.cf.core.users.user.v1~")]
struct UserResourceError;

// Usage in a handler:
async fn get_user(Path(id): Path<String>) -> Result<Json<User>, CanonicalError> {
    let user = db.find_user(&id)
        .await?  // DbErr → CanonicalError::Internal via blanket From
        .ok_or_else(|| UserResourceError::not_found("User not found")
            .with_resource(&id)
            .create())?;
    Ok(Json(user))
}
```

## 3. Technical Architecture

### 3.1 Domain Model

**Technology**: Rust enums, GTS

**Location**: [`libs/toolkit-canonical-errors/src/`](../../../libs/toolkit-canonical-errors/src/)

**Core Entities**:

| Entity | Description |
|--------|-------------|
| `CanonicalError` | 16-variant enum — the universal error type |
| `Problem` | RFC 9457 envelope (`src/problem.rs`), used as the REST body, gRPC trailer and SSE error frame |
| Context types | One per category in `src/context.rs`: `CancelledV1`, `UnknownV1`, `InvalidArgumentV1`, `DeadlineExceededV1`, `NotFoundV1`, `AlreadyExistsV1`, `PermissionDeniedV1`, `ResourceExhaustedV1`, `FailedPreconditionV1`, `AbortedV1`, `OutOfRangeV1`, `UnimplementedV1`, `InternalV1`, `ServiceUnavailableV1`, `DataLossV1`, `UnauthenticatedV1`; shared item types `FieldViolationV1`, `QuotaViolationV1`, `PreconditionViolationV1`. Each has an unversioned alias (`NotFound`, `FieldViolation`, …) |
| `TransportOverride` | Per-occurrence transport override (`src/transport.rs`); only `Http` today |

### 3.2 Component Model

```text
┌─────────────────────────────────────────────────┐
│  libs/toolkit-canonical-errors                  │
│  (package cf-gears-toolkit-canonical-errors)    │
│  ┌───────────────┐  ┌─────────────────────────┐ │
│  │ CanonicalError│  │ Context Types           │ │
│  │ (16 variants) │──│ XxxV1 per category,     │ │
│  └───────┬───────┘  │ FieldViolationV1,       │ │
│          │          │ QuotaViolationV1,       │ │
│          │          │ PreconditionViolationV1 │ │
│          │          └─────────────────────────┘ │
│          v                                      │
│  ┌─────────────────┐                            │
│  │ REST Mapping    │  From<CanonicalError>      │
│  │ → Problem       │  for Problem; TryFrom back │
│  └─────────────────┘                            │
├─────────────────────────────────────────────────┤
│  libs/toolkit-canonical-errors-macro            │
│  ┌──────────────────────┐                       │
│  │ #[resource_error]    │ macro                 │
│  └──────────────────────┘                       │
├─────────────────────────────────────────────────┤
│  libs/toolkit/src/api/canonical_error_layer.rs  │
│  ┌──────────────────────────────┐               │
│  │ canonical_error_middleware   │ axum layer    │
│  └──────────────────────────────┘               │
└─────────────────────────────────────────────────┘
```

Architecture lint rules (below) are proposed and not implemented.

#### CanonicalError

- [ ] `p1` - **ID**: `cpt-cf-errors-component-canonical-error`

**Responsibility scope**:

Owns the 16 canonical error categories. Owns the mapping from category to GTS identifier, HTTP status code, and title. Each variant is a struct with five fields: `ctx` (category-specific context type), `detail: String`, `resource_type: Option<String>`, `resource_name: Option<String>`, `overrides: TransportOverrides` (the `Internal` variant carries only `ctx`, `detail` and `overrides`).

Provides builder-returning constructors (one per category) and public accessors (`detail()`, `resource_type()`, `resource_name()`, `retry_after_seconds()`, `diagnostic()`, `http_status_override()`, `gts_type()`, `status_code()`, `title()`). Internal mutation methods (`with_detail()`, `with_resource_type()`, `with_resource()`) are `pub(crate)` — used only by the builder's `.create()` implementation. The enum and all variants are `#[non_exhaustive]`, preventing direct variant construction from outside the crate.

Provides blanket `From` implementations for common library error types so that `?` propagates library errors into canonical categories without per-call-site mapping.

**Responsibility boundaries**:

Knows no transport beyond the default HTTP status per category and the optional HTTP override. Does not perform serialization. Does not enrich errors with trace IDs (that is the middleware's job).

##### Related components (by ID)

- `cpt-cf-errors-component-context-types` — provides the context structs carried by each variant
- `cpt-cf-errors-component-rest-mapping` — consumes `CanonicalError` and produces `Problem`

#### Context Types

- [ ] `p1` - **ID**: `cpt-cf-errors-component-context-types`

**Responsibility scope**:

Defines the structured payload types for each error category in `libs/toolkit-canonical-errors/src/context.rs`. All context types use versioned naming (`XxxV1`) with unversioned type aliases (e.g., `pub type NotFound = NotFoundV1;`). Each type is a plain `serde` struct (or, for `InvalidArgumentV1`, an untagged enum) with a fixed set of public fields and a constructor. `InternalV1::description` and `UnknownV1::description` are `#[serde(skip)]`, so they never reach the wire. Context types do not implement `GtsSchema` and carry no GTS identifier of their own.

**Responsibility boundaries**:

Context types are pure data. They do not perform validation, logging, or transport mapping.

##### Related components (by ID)

- `cpt-cf-errors-component-canonical-error` — uses context types as variant payloads

#### REST Mapping Layer

- [ ] `p1` - **ID**: `cpt-cf-errors-component-rest-mapping`

**Responsibility scope**:

Implements `From<CanonicalError> for Problem`, `TryFrom<Problem> for CanonicalError`, and (feature `axum`) `IntoResponse` for `Problem` and `CanonicalError`.

Maps each category to its HTTP status code and serializes the context type into the `context` JSON field. Injects `resource_type` and `resource_name` into the context JSON when present.

**Responsibility boundaries**:

Produces the `Problem` envelope that all transports carry; does not pick gRPC status codes or write gRPC trailers (see [§1.4](#14-architecture-layers)). Does not add `trace_id` or `instance` — those are set by the middleware.

##### Related components (by ID)

- `cpt-cf-errors-component-canonical-error` — consumed by this layer
- `cpt-cf-errors-component-error-middleware` — calls this layer to produce Problem responses

#### Error Middleware

- [ ] `p2` - **ID**: `cpt-cf-errors-component-error-middleware`

**Responsibility scope**:

Implemented as `toolkit::api::canonical_error_middleware` (`libs/toolkit/src/api/canonical_error_layer.rs`), layered on every gear router by the api-gateway gear (`gears/system/api-gateway/src/gear.rs`) and by OoP serving (`layer_serving` in `libs/toolkit/src/runtime/oop_serve.rs`). A handler's `CanonicalError` is rendered by its `IntoResponse` impl, which also stores a clone in the response extensions; the middleware then fills `trace_id` (live OpenTelemetry span, else W3C `traceparent`; left absent when neither exists) and `instance` (request URI path) on every `application/problem+json` response where they are not already set, and logs it. Also catches an error-status response that never went through `CanonicalError` at all (an axum extractor rejection, a tower-layer short-circuit, an unmatched route) when its body is unstructured - no `Content-Type` or `text/plain` (`is_unstructured_error_body`) - and wraps it into a valid `Problem`; an error response with any other content type (e.g. a hand-built JSON body such as api-gateway's `/health`) passes through unchanged so its fields are not destroyed. In the wrapped case a foreign 5xx becomes a real `internal` category error, a foreign 4xx becomes an `about:blank` `Problem` (see `cpt-cf-errors-adr-error-middleware-catchall`). Exception: a response tagged `ForeignPassthrough` is returned unchanged, regardless of status or `Content-Type` - a reverse-proxy/passthrough layer relaying a genuine upstream response verbatim.

**Responsibility boundaries**:

Does not construct domain errors. Does not decide which category to use for a `CanonicalError` already returned by a handler — that is the handler's job. For a response it never typed as `CanonicalError`, deciding `internal` (5xx) vs. `about:blank` (4xx) is exactly this middleware's job, since no handler ever saw the failure.

#### Resource Error Macro

- [ ] `p1` - **ID**: `cpt-cf-errors-component-resource-error-macro`

**Responsibility scope**:

The `#[resource_error("gts.cf.core.users.user.v1~")] struct UserResourceError;` attribute macro on a unit struct generates 13 associated functions (all categories except `internal`, `service_unavailable`, and `unauthenticated`). Each generated function returns a `ResourceErrorBuilder` whose typestate decides when `.create()` is available:
1. Pre-sets `resource_type` to the GTS identifier (e.g., `"gts.cf.core.users.user.v1~"`)
2. Accepts a `detail` string, except `permission_denied`, `cancelled`, `invalid_argument` and `failed_precondition`, which take no arguments and use a default message
3. For `not_found`, `already_exists`, and `data_loss`: requires `.with_resource(name)` before `.create()` to set the `resource_name`
4. For `permission_denied` and `aborted`: requires `.with_reason(code)`; for `deadline_exceeded`: accepts an optional `.with_reason(code)` that sets `context.reason`
5. For `invalid_argument`: requires `.with_field_violation(..)`, `.with_format(..)` or `.with_constraint(..)`; `out_of_range` requires `.with_field_violation(..)`, `failed_precondition` `.with_precondition_violation(..)`, `resource_exhausted` `.with_quota_violation(..)`

Missing required calls are compile errors, covered by the `trybuild` cases in `libs/toolkit-canonical-errors/tests/ui/`.

**Known defect (`out_of_range`)**: `out_of_range` shares the `NeedsFieldViolation` typestate with `invalid_argument`, so `.with_format(..)` and `.with_constraint(..)` also compile on it. `ResourceErrorBuilder::create()` (`libs/toolkit-canonical-errors/src/builder.rs`) builds `OutOfRange` from the field violations only, so the format or constraint context is dropped and the error carries an empty `field_violations` list; the message survives only as `detail`, which both methods overwrite.

**Responsibility boundaries**:

The macro is a code generator. It does not add new categories or context types. It does not perform any runtime logic beyond delegation to `CanonicalError` constructors.

#### Architecture Lint Rules

- [ ] `p1` - **ID**: `cpt-cf-errors-component-architecture-lint-rules`

**Status**: proposed, not implemented. The only error-related lint in `cargo gears lint` today is DE1302 `error_from_to_string` (cargo-gears repository, `crates/cargo-gears-lints/src/de13_common_patterns/de1302_error_from_to_string`), which flags `.to_string()` on the source error inside `From`/`TryFrom` impls. It does not enforce the rules below.

**Responsibility scope**:

A set of architecture lint rules (via `cargo gears lint`) that would reject code bypassing the canonical error system — e.g., constructing `Problem` directly or returning raw HTTP error responses.

**Proposed rules**:
1. **No direct `Problem` construction** — all `Problem` instances must originate from `CanonicalError` via the `From` impl
2. **No legacy error patterns** — usage of `Problem::new()`, `ErrDef`, `declare_errors!`, or `ErrorCode` is flagged. These APIs have since been removed from the workspace, so this rule is moot unless they come back
3. **No raw status-code error responses** — handlers must return `CanonicalError`, not ad-hoc HTTP error responses

**Responsibility boundaries**:

Architecture lint rules are static analysis only. They do not modify code, do not run at runtime, and do not define new error categories or context types.

##### Related components (by ID)

- `cpt-cf-errors-component-canonical-error` — the rules enforce that all errors flow through this type

### 3.3 API Contracts

#### RFC 9457 Problem Wire Format

- [ ] `p1` - **ID**: `cpt-cf-errors-interface-problem-wire-format`

**Technology**: JSON (`application/problem+json`)

Every REST error response the canonical middleware produces or rewrites follows this structure. A `ForeignPassthrough`-tagged response is exempt - it retains its original body verbatim.

| Field | Source | Part | Description |
|-------|--------|------|-------------|
| `type` | GTS URI from category, or `"about:blank"` for an unattributable foreign 4xx | **Contract** | Error type URI (e.g., `gts.cf.core.errors.err.v1~cf.core.err.not_found.v1~`); `"about:blank"` per RFC 9457 §4.2.1 when the error-middleware catch-all fallback could not attribute a canonical category |
| `title` | Static per category | **Contract** | Human-readable summary (e.g., "Not Found") |
| `status` | HTTP status from mapping, or a per-occurrence `TransportOverride` | **Contract** (default) / Variable (override) | HTTP status code as integer — see [§2.2 Transport Overrides](#transport-overrides) |
| `detail` | `CanonicalError.detail` | Variable | Human-readable explanation of this occurrence |
| `instance` | Request URI path | Variable | URI identifying this specific occurrence |
| `trace_id` | Request context | Variable | W3C trace ID for correlation |
| `context` | Serialized context type | Contract schema / Variable values | Category-specific structured details |
| `error_code` | `#[derive(ContractError)]` | Contract (per domain) | Typed variant identifier inside its domain; absent for plain canonical errors |
| `error_domain` | `#[derive(ContractError)]` | Contract (per domain) | Namespace owning `error_code` (e.g. `billing.v1`); absent for plain canonical errors |

**Base Error Schema**

The base error schema defines the common structure for all error categories, for a response the platform itself produces or rewrites via the canonical middleware - not a `ForeignPassthrough`-tagged response, which retains its original, unrelated shape.

```json
{
  "$schema": "http://json-schema.org/draft-07/schema#",
  "$id": "gts://gts.cf.core.errors.err.v1~",
  "type": "object",
  "required": ["type", "title", "status", "detail", "trace_id", "context"],
  "properties": {
    "type": {
      "type": "string",
      "description": "GTS type identifier for the error category, or \"about:blank\" (RFC 9457 §4.2.1) for an error the platform could not attribute to any canonical category - see the error-middleware catch-all ADR"
    },
    "title": {
      "type": "string",
      "description": "Human-readable error category title"
    },
    "status": {
      "type": "integer",
      "description": "HTTP status code"
    },
    "detail": {
      "type": "string",
      "description": "Human-readable explanation of this error occurrence"
    },
    "trace_id": {
      "type": "string",
      "description": "W3C trace ID for request correlation, injected by error middleware"
    },
    "context": {
      "type": "object",
      "description": "Category-specific structured error details"
    }
  }
}
```

**Production response example**:

```json
{
  "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.not_found.v1~",
  "title": "Not Found",
  "status": 404,
  "detail": "User not found",
  "instance": "/api/v1/users/user-123",
  "trace_id": "4bf92f3577b34da6a3ce929d0e0e4736",
  "context": {
    "resource_type": "gts.cf.core.users.user.v1~",
    "resource_name": "user-123"
  }
}
```

**Rust definition**:

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Problem {
    #[serde(rename = "type", default = "default_problem_type")] // "about:blank"
    pub problem_type: String,
    #[serde(default)]
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default)]
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(default = "default_context")] // {}
    pub context: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_domain: Option<String>,
}
```

`status` is `Option<u16>` (RFC 9457 §3.1 makes every member optional) and is omitted on serialization when it is `None` (`skip_serializing_if`). `Problem::from_error` always sets it, and `canonical_error_middleware` fills a missing `status` from the response status.

**Conversion functions**:

```rust
impl Problem {
    pub fn from_error(err: &CanonicalError) -> Result<Self, serde_json::Error>;
}

impl From<CanonicalError> for Problem {
    // Calls from_error; if the context fails to serialize, emits
    // `context: { "serialization_error": "..." }` instead.
    fn from(err: CanonicalError) -> Self;
}
```

`Problem` also has `from_error_debug`, `with_trace_id`, `with_instance`, `with_error_code`, `with_error_domain` and `contract_error`.

#### Round-Trip Deserialization

- [ ] `p2` - **ID**: `cpt-cf-errors-interface-problem-roundtrip`

**Technology**: `TryFrom<Problem> for CanonicalError`

SDK clients deserialize Problem responses back into `CanonicalError`, enabling transparent error propagation across gear boundaries.

```rust
impl TryFrom<Problem> for CanonicalError {
    type Error = ProblemConversionError;
    fn try_from(problem: Problem) -> Result<Self, Self::Error>;
}
```

The GTS type URI is matched against the known set of 16 GTS identifiers to dispatch to the correct variant.

#### REST client fallback

The [REST client](../../../libs/toolkit-contract/src/runtime/canonical.rs) preserves the category, context and status override of a valid canonical `Problem`. Its context alone supplies any retry hint in the resulting error. If the body is missing or cannot be converted to a canonical error, the HTTP response status takes precedence over any conflicting status in the body.

| HTTP status | Canonical category | Fallback context |
|---|---|---|
| 401 | `Unauthenticated` | Response preview as the reason |
| 403 | `PermissionDenied` | Synthetic resource, response preview as the reason |
| 404 | `NotFound` | Synthetic resource |
| 409 | `AlreadyExists` | Synthetic resource |
| 429 | `ResourceExhausted` | One provider quota violation with the optional retry hint |
| 503 | `ServiceUnavailable` | Optional retry hint in `context.retry_after_seconds` |
| 504 | `DeadlineExceeded` | The gateway timed out waiting for an upstream response |
| All others, including 502 | `Internal` | Server-side diagnostic only |

Synthetic resources use `unknown` for both type and name. For 429 and 503 the client accepts numeric [`Retry-After`](https://www.rfc-editor.org/rfc/rfc9110.html#section-10.2.3) values in seconds and raises zero to one second. Missing, malformed and HTTP-date values leave the hint unset. The client omits gateway text from the public details of 429, 503 and 504.

REST callers use these categories to distinguish throttling, temporary unavailability and timeouts. A bare 502 signals an upstream fault without identifying a time or capacity limit. A local client timeout also maps to `DeadlineExceeded`, even if no HTTP response arrived. The category alone cannot establish whether the provider processed a request.

The [gRPC fallback table](https://github.com/grpc/grpc/blob/master/doc/http-grpc-status-mapping.md) applies to gRPC calls missing `grpc-status`. It groups 429, 502, 503 and 504 under `UNAVAILABLE`. REST clients retain the distinctions above so callers can apply the appropriate retry policy and report the cause.

### 3.4 Construction Paths

Two entry points converge into the same `CanonicalError` type. These are the **only** construction paths — direct variant construction and internal constructors are inaccessible from outside the crate (enforced by `#[non_exhaustive]` on all variants and `pub(crate)` on internal constructors):

```text
Resource-scoped construction              Non-resource construction
─────────────────────────────             ─────────────────────────
#[resource_error("gts...")]               CanonicalError::internal(detail).create()
struct R;
UserResourceError::not_found(detail)      CanonicalError::service_unavailable().create()
  .with_resource(id).create()             CanonicalError::unauthenticated()
UserResourceError::permission_denied()      .with_reason(r).create()
  .with_reason(r).create()                            │
        │                                             │
        │  resource_type auto-tagged by macro         │  resource_type = None
        └─────────────────────┬───────────────────────┘
                              │
                              v
                     ┌─────────────────┐
                     │  CanonicalError │
                     │  (16 variants)  │  #[non_exhaustive]
                     └────────┬────────┘
                              │
                              │  From<CanonicalError> for Problem
                              v
                     Problem (RFC 9457) → REST body / gRPC trailer / SSE error frame
```

**Direct canonical error instantiation**:

```rust
use toolkit_canonical_errors::CanonicalError;

let err = CanonicalError::service_unavailable()
    .with_retry_after_seconds(30)
    .create();
```

**Resource-scoped error instantiation**:

```rust
use toolkit_canonical_errors::resource_error;

#[resource_error("gts.cf.core.users.user.v1~")]
struct UserResourceError;

let err = UserResourceError::not_found("User not found")
    .with_resource("user-123")
    .create();
```

### 3.5 GTS Registration

**Not implemented**: error categories and context types are not registered in the GTS Types Registry, and no JSON Schema is generated from the context types. The per-category JSON Schemas in [categories/](./categories/) are hand-written documentation. Registration remains the intent of `cpt-cf-errors-adr-gts-error-identification`.

**Error category GTS identifiers** are compile-time constants returned by `CanonicalError::gts_type()`. `gts_id!` validates the pattern and prepends the configured GTS ID prefix (`gts.` by default, overridable via `GTS_ID_PREFIX`):

```rust
pub fn gts_type(&self) -> &'static str {
    match self {
        Self::Cancelled { .. } => gts_id!("cf.core.errors.err.v1~cf.core.err.cancelled.v1~"),
        Self::NotFound { .. }  => gts_id!("cf.core.errors.err.v1~cf.core.err.not_found.v1~"),
        Self::Internal { .. }  => gts_id!("cf.core.errors.err.v1~cf.core.err.internal.v1~"),
        // ... all 16 variants
    }
}
```

`Problem.type` is `gts_uri!(err.gts_type())`, i.e. the identifier with a `gts://` scheme.

### 3.6 Internal Details Logging

Internal diagnostic information (stack traces, connection strings, file paths) is never included in the error response. Instead, the middleware logs error details server-side at `WARN` or `ERROR` level with the `trace_id` for correlation. Operators use the `trace_id` from the response to look up the corresponding log entries.

### 3.7 Interactions & Sequences

#### Error Construction → Wire Response

- [ ] `p1` - **ID**: `cpt-cf-errors-seq-error-to-wire`

```text
Handler                CanonicalError          Problem              Client
  │                        │                      │                   │
  │  ::not_found(d)       │                      │                   │
  │  .with_resource(id)   │                      │                   │
  │  .create()            │                      │                   │
  ├───────────────────────>│                      │                   │
  │                        │                      │                   │
  │  Err(canonical_error)  │                      │                   │
  ├────────────────────────┤                      │                   │
  │                        │                      │                   │
  │ IntoResponse for CanonicalError               │                   │
  │                        ├─────────────────────>│                   │
  │                        │                      │                   │
  │ canonical_error_middleware (problem+json resp)│                   │
  │                        │                      │  set trace_id     │
  │                        │                      │  set instance     │
  │                        │                      │                   │
  │                        │                      │  application/     │
  │                        │                      │  problem+json     │
  │                        │                      ├──────────────────>│
```

1. Handler constructs `CanonicalError` via builder + `.create()` or `#[resource_error]` macro builder + `.create()`
2. Handler returns `Err(canonical_error)` from the handler function
3. `impl IntoResponse for CanonicalError` converts it to a `Problem` response and stores a clone of the error in the response extensions
4. `canonical_error_middleware` sets `trace_id` from the trace context and `instance` from the request URI
5. Middleware logs error details server-side at WARN/ERROR; the log-correlation formatter splices the live trace id onto the record for correlation
6. Middleware returns `application/problem+json` response to client

#### Trace ID Injection

The `trace_id` and `instance` fields are **not** set by handler code. `impl IntoResponse for CanonicalError` (`libs/toolkit-canonical-errors/src/problem.rs`) builds the `Problem` without them; `canonical_error_middleware` (`libs/toolkit/src/api/canonical_error_layer.rs`) then fills them on the `application/problem+json` response.

**How trace_id is resolved**: the currently active OpenTelemetry span context if present, otherwise the W3C `traceparent` (32-hex trace-id segment). The live span is preferred so the wire id always matches the one the process's own logs carry (they agree when the inbound continuation succeeded, and on a fresh root the span's id is what the logs show). `x-request-id` and the tracing span handle are **not** used — they are different identifiers and would put a non-trace value on the wire. When neither source exists, `trace_id` is left absent.

**Middleware implementation example**:

```rust
use toolkit_canonical_errors::{CanonicalError, Problem};
use axum::http::{HeaderMap, Uri};

// In error middleware layer:
fn enrich(mut problem: Problem, uri: &Uri, headers: &HeaderMap) -> Problem {
    // live OTel span context -> traceparent; absent otherwise.
    problem.trace_id = extract_trace_id(headers);
    problem.instance = Some(uri.path().to_string());
    problem
}
```

The error-response log event does **not** carry its own `trace_id` field: the JSON log-correlation formatter splices the live span's `trace_id`/`span_id` onto the top level of every record, so a second nested copy would be a duplicate key.

**Handler code does NOT set trace_id**:

```rust
// ✅ Correct - handler returns CanonicalError without trace_id
async fn get_user(Path(id): Path<String>) -> Result<Json<User>, CanonicalError> {
    let user = db.find_user(&id)
        .await?
        .ok_or_else(|| UserResourceError::not_found("User not found")
            .with_resource(&id)
            .create())?;
    Ok(Json(user))
}
// canonical_error_middleware fills trace_id and instance on the problem+json response
```

### 3.8 Context Type Extensibility (`extra` field)

> **Out of scope**: Error extensibility rules are out of scope for the current phase (see PRD §4.2). This section documents the reserved extension point for future phases only. The `extra` field MUST NOT be populated by any p1 code.

In future phases, every context type will carry an optional `extra: Option<serde_json::Value>` field. In **p1 (current)** this field does not exist in the struct definitions — it is reserved for future use and will be added when the extensibility rules are implemented.

**Purpose**: `extra` provides an open-ended extension point for error categories. Rather than extending the 16 base categories with new fields, callers can attach category-specific structured data without breaking the base schema.

**p3+ — Derived GTS types**: Future versions may allow a handler to attach a *derived* GTS type identifier to an error, effectively sub-typing the error for a specific domain. The GTS type chain expresses this derivation:

```text
gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~cf.scripting._.invalid_script_format.v1~
```

The innermost segment (`cf.scripting._.invalid_script_format.v1~`) declares its own `extra` schema — e.g., `{ "script_line": 42, "expected_token": ";" }` — while the parent segments remain fully backward-compatible. A client that understands only the base `invalid_argument` type safely ignores `extra`; a client that recognises the innermost type can interpret it fully.

Constraints:
- `extra` is always a JSON **object** or absent — never a scalar or array
- Base context types never populate `extra` directly (that is the derived type's responsibility)
- The derived GTS type string MUST end with `~` and MUST be registered in the Types Registry

### 3.9 Database schemas & tables

Not applicable. Errors are transient in-memory values. No persistent storage.

### 3.10 Contract Enforcement Tiers

| Tier | When | Mechanism | What It Catches |
|------|------|-----------|-----------------|
| 1. Compile-time | `cargo build` | Typed enum variants, exhaustive `match`, `#[resource_error]` macro, `gts_id!` validation, builder typestate, `#[non_exhaustive]` on enum + variants, `pub(crate)` internal constructors | Wrong context type, missing required context, missing match arm, GTS typos, direct variant construction, bypassing builder API |
| 2. Test-time | `cargo test` | `tests/showcase.rs`: `assert_eq!` on the full Problem JSON for every category; `tests/ui/` `trybuild` cases for the typestate | Field renames, default message changes, status code changes, missing builder calls |
| 3. Release-time | release-plz workflow | `cargo-semver-checks` on published crates, including `cf-gears-toolkit-canonical-errors` | Removed types, changed signatures |
| 4. Design-time | Architecture | Single `Problem` conversion point; dedicated context constructors | Ad-hoc JSON construction, missing required fields |

Not implemented: architecture lint rules, JSON Schema assertions per context type, schema file diffing in CI.

## 4. Category Reference

Each section below defines one canonical error category: GTS ID, HTTP mapping, context type, constructor, JSON wire example, and similar categories.

All variants share the same structure: `{ ctx: ContextType, detail: String, resource_type: Option<String>, resource_name: Option<String>, overrides: TransportOverrides }` (the `Internal` variant carries only `ctx`, `detail` and `overrides`). Context schemas are documented where first introduced; subsequent categories using the same context type reference back.


### 4.1 `cancelled`

- [ ] `p1` - **ID**: `cpt-cf-errors-design-cancelled`

**GTS ID**: `gts.cf.core.errors.err.v1~cf.core.err.cancelled.v1~`
**HTTP Status**: 499
**Title**: "Cancelled"
**Context Type**: `Cancelled`
**Use When**: The client cancelled the request before the server finished processing.

→ [Full reference](./categories/01-cancelled.md)

### 4.2 `unknown`

- [ ] `p1` - **ID**: `cpt-cf-errors-design-unknown`

**GTS ID**: `gts.cf.core.errors.err.v1~cf.core.err.unknown.v1~`
**HTTP Status**: 500
**Title**: "Unknown"
**Context Type**: `Unknown`
**Use When**: An error occurred that does not match any other canonical category.

→ [Full reference](./categories/02-unknown.md)

### 4.3 `invalid_argument`

- [ ] `p1` - **ID**: `cpt-cf-errors-design-invalid-argument`

**GTS ID**: `gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~`
**HTTP Status**: 400
**Title**: "Invalid Argument"
**Context Type**: `InvalidArgument`
**Use When**: The client sent an invalid request — malformed fields, bad format, or constraint violations.

→ [Full reference](./categories/03-invalid-argument.md)

### 4.4 `deadline_exceeded`

- [ ] `p1` - **ID**: `cpt-cf-errors-design-deadline-exceeded`

**GTS ID**: `gts.cf.core.errors.err.v1~cf.core.err.deadline_exceeded.v1~`
**HTTP Status**: 504
**Title**: "Deadline Exceeded"
**Context Type**: `DeadlineExceeded`
**Use When**: The server did not complete the operation within the allowed time.

→ [Full reference](./categories/04-deadline-exceeded.md)

### 4.5 `not_found`

- [ ] `p1` - **ID**: `cpt-cf-errors-design-not-found`

**GTS ID**: `gts.cf.core.errors.err.v1~cf.core.err.not_found.v1~`
**HTTP Status**: 404
**Title**: "Not Found"
**Context Type**: `NotFound`
**Use When**: The requested resource does not exist or was filtered out by access controls.

→ [Full reference](./categories/05-not-found.md)

### 4.6 `already_exists`

- [ ] `p1` - **ID**: `cpt-cf-errors-design-already-exists`

**GTS ID**: `gts.cf.core.errors.err.v1~cf.core.err.already_exists.v1~`
**HTTP Status**: 409
**Title**: "Already Exists"
**Context Type**: `AlreadyExists`
**Use When**: The resource the client tried to create already exists.

→ [Full reference](./categories/06-already-exists.md)

### 4.7 `permission_denied`

- [ ] `p1` - **ID**: `cpt-cf-errors-design-permission-denied`

**GTS ID**: `gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~`
**HTTP Status**: 403
**Title**: "Permission Denied"
**Context Type**: `PermissionDenied`
**Use When**: The caller is authenticated but does not have permission for the requested operation.

→ [Full reference](./categories/07-permission-denied.md)

### 4.8 `resource_exhausted`

- [ ] `p1` - **ID**: `cpt-cf-errors-design-resource-exhausted`

**GTS ID**: `gts.cf.core.errors.err.v1~cf.core.err.resource_exhausted.v1~`
**HTTP Status**: 429
**Title**: "Resource Exhausted"
**Context Type**: `ResourceExhausted`
**Use When**: A quota or rate limit was exceeded.

→ [Full reference](./categories/08-resource-exhausted.md)

### 4.9 `failed_precondition`

- [ ] `p1` - **ID**: `cpt-cf-errors-design-failed-precondition`

**GTS ID**: `gts.cf.core.errors.err.v1~cf.core.err.failed_precondition.v1~`
**HTTP Status**: 400
**Title**: "Failed Precondition"
**Context Type**: `FailedPrecondition`
**Use When**: The request is valid but the system is not in the required state to perform it.

→ [Full reference](./categories/09-failed-precondition.md)

### 4.10 `aborted`

- [ ] `p1` - **ID**: `cpt-cf-errors-design-aborted`

**GTS ID**: `gts.cf.core.errors.err.v1~cf.core.err.aborted.v1~`
**HTTP Status**: 409
**Title**: "Aborted"
**Context Type**: `Aborted`
**Use When**: The operation was aborted due to a concurrency conflict. The client can retry.

→ [Full reference](./categories/10-aborted.md)

### 4.11 `out_of_range`

- [ ] `p1` - **ID**: `cpt-cf-errors-design-out-of-range`

**GTS ID**: `gts.cf.core.errors.err.v1~cf.core.err.out_of_range.v1~`
**HTTP Status**: 400
**Title**: "Out of Range"
**Context Type**: `OutOfRange`
**Use When**: A value is syntactically valid but outside the acceptable range.

→ [Full reference](./categories/11-out-of-range.md)

### 4.12 `unimplemented`

- [ ] `p1` - **ID**: `cpt-cf-errors-design-unimplemented`

**GTS ID**: `gts.cf.core.errors.err.v1~cf.core.err.unimplemented.v1~`
**HTTP Status**: 501
**Title**: "Unimplemented"
**Context Type**: `Unimplemented`
**Use When**: The requested operation is recognized but not implemented.

→ [Full reference](./categories/12-unimplemented.md)

### 4.13 `internal`

- [ ] `p1` - **ID**: `cpt-cf-errors-design-internal`

**GTS ID**: `gts.cf.core.errors.err.v1~cf.core.err.internal.v1~`
**HTTP Status**: 500
**Title**: "Internal"
**Context Type**: `Internal`
**Use When**: A known infrastructure failure occurred (database error, serialization bug, etc.).

→ [Full reference](./categories/13-internal.md)

### 4.14 `service_unavailable`

- [ ] `p1` - **ID**: `cpt-cf-errors-design-service-unavailable`

**GTS ID**: `gts.cf.core.errors.err.v1~cf.core.err.service_unavailable.v1~`
**HTTP Status**: 503
**Title**: "Service Unavailable"
**Context Type**: `ServiceUnavailable`
**Use When**: The service is temporarily unavailable.

→ [Full reference](./categories/14-service-unavailable.md)

### 4.15 `data_loss`

- [ ] `p1` - **ID**: `cpt-cf-errors-design-data-loss`

**GTS ID**: `gts.cf.core.errors.err.v1~cf.core.err.data_loss.v1~`
**HTTP Status**: 500
**Title**: "Data Loss"
**Context Type**: `DataLoss`
**Use When**: Unrecoverable data loss or corruption detected.

→ [Full reference](./categories/15-data-loss.md)

### 4.16 `unauthenticated`

- [ ] `p1` - **ID**: `cpt-cf-errors-design-unauthenticated`

**GTS ID**: `gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~`
**HTTP Status**: 401
**Title**: "Unauthenticated"
**Context Type**: `Unauthenticated`
**Use When**: The request does not have valid authentication credentials.

→ [Full reference](./categories/16-unauthenticated.md)

## 5. Non-Applicable Checklist Areas

- **Performance Architecture (PERF)**: Not applicable. Error construction is O(1) enum + struct allocation. No caching, pooling, or scaling concerns specific to the error system.
- **Data Architecture (DATA)**: Not applicable. Errors are transient; no persistent storage.
- **Operations (OPS)**: Not applicable. Error handling does not introduce deployment topology, infrastructure, or monitoring requirements beyond what the observability stack already provides.
- **Compliance (COMPL)**: Flexible fields (`resource_name`, `FieldViolation.field`) may carry user-provided identifiers. Gears MUST apply data minimization when populating these fields. The `cpt-cf-errors-constraint-no-internal-details` constraint prevents stack traces and internal detail leakage in production, but does not address PII in context fields. PII handling in error responses follows the platform's data classification policy.
- **Usability (UX)**: Not applicable. This design covers the API error wire format, not user-facing error display.

## 6. Traceability

- **PRD**: [PRD.md](./PRD.md)
- **ADRs**: [ADR/](./ADR/)
- **Existing implementation**: [`libs/toolkit-canonical-errors/src/problem.rs`](../../../libs/toolkit-canonical-errors/src/problem.rs)
- **Supersedes**: PR #290
