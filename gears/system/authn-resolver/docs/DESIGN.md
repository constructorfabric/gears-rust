---
description: "Technical design of the AuthN Resolver gear: the consumer and plugin contracts, the SDK result cache, plugin delegation and the out-of-process REST role."
---

# Technical Design — AuthN Resolver


<!-- toc -->

- [1. Architecture Overview](#1-architecture-overview)
  - [1.1 Architectural Vision](#11-architectural-vision)
  - [1.2 Architecture Drivers](#12-architecture-drivers)
  - [1.3 Architecture Layers](#13-architecture-layers)
- [2. Principles & Constraints](#2-principles--constraints)
  - [2.1 Design Principles](#21-design-principles)
  - [2.2 Constraints](#22-constraints)
- [3. Technical Architecture](#3-technical-architecture)
  - [3.1 Domain Model](#31-domain-model)
  - [3.2 Component Model](#32-component-model)
  - [3.3 API Contracts](#33-api-contracts)
  - [3.4 Internal Dependencies](#34-internal-dependencies)
  - [3.5 External Dependencies](#35-external-dependencies)
  - [3.6 Interactions & Sequences](#36-interactions--sequences)
  - [3.7 Database schemas & tables](#37-database-schemas--tables)
  - [3.8 Deployment Topology](#38-deployment-topology)
- [4. Additional context](#4-additional-context)
  - [4.1 SDK cache behaviour](#41-sdk-cache-behaviour)
  - [4.2 Rules for plugins](#42-rules-for-plugins)
  - [4.3 Guarantees and their limits](#43-guarantees-and-their-limits)
  - [4.4 Testing approach](#44-testing-approach)
  - [4.5 Known limitations](#45-known-limitations)
  - [4.6 Deferred](#46-deferred)
- [5. Traceability](#5-traceability)

<!-- /toc -->

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-design-authn-resolver`
## 1. Architecture Overview

### 1.1 Architectural Vision

Gears call `AuthNResolverApi` to validate a bearer or exchange client credentials for a service identity.
AuthN Resolver selects a vendor plugin through the Types Registry. The plugin validates credentials and
sets the reuse policy for successes and inbound rejections. The [platform authorization design](../../../../docs/arch/authorization/DESIGN.md)
defines how each hop uses the resulting `SecurityContext`.

The local binding delegates valid requests directly. The directory-resolving REST client can satisfy a request
from its own cache within the plugin's reuse window. The fixed-endpoint REST client has no SDK cache.

A credential refusal is a `Rejected` outcome. On the resolver's internal routes this is HTTP `200`.
A `401` there concerns the calling workload. The receiving gear returns `401` to its own caller for a rejected
bearer and `503` when a required validation cannot reach the resolver.

### 1.2 Architecture Drivers

#### Functional Drivers

| Requirement | Design Response |
|-------------|-----------------|
| `cpt-cf-authn-resolver-fr-authenticate` | `AuthNResolverApi::authenticate` delegates to the selected plugin and returns an outcome with the identity, a cache policy and an optional exchanged access token. |
| `cpt-cf-authn-resolver-fr-client-credentials` | `ServiceCredentials` binds configured credentials to `exchange_client_credentials`. Every successful exchange returns a service bearer. |
| `cpt-cf-authn-resolver-fr-rejection-outcome` | Outcome enums on both operations; the resolver normalises backend errors so that `401` can only come from workload authentication. |
| `cpt-cf-authn-resolver-fr-plugin-delegation` | The resolver selects a locally registered backend by vendor and priority (section 3.2). |
| `cpt-cf-authn-resolver-fr-local-and-remote` | One contract with a local binding (`LocalClient`) and a REST projection; `#[toolkit::consumes]` resolves either. |
| `cpt-cf-authn-resolver-fr-remote-role` | Only `rest.enabled: true` enables the two internal routes and directory advertisement, regardless of the host. |
| `cpt-cf-authn-resolver-fr-result-reuse` | `CachedAuthNResolver` in the directory-resolving client reuses results until the earliest of the three bounds (section 4.1). |
| `cpt-cf-authn-resolver-fr-fresh` | `fresh` bypasses stored results. A replacement digest takes precedence. During S2S backoff the SDK repeats the rejection or returns `ServiceUnavailable` for any error. |
| `cpt-cf-authn-resolver-fr-s2s-refresh` | The directory-resolving client renews on access by digest. A caching plugin coordinates replacement. |
| `cpt-cf-authn-resolver-fr-s2s-near-expiry-delivery` | Planned for the caching client. Delivery and outage handling depend on the open questions in PRD §13 (section 4.5). |
| `cpt-cf-authn-resolver-fr-downstream-rejection-recovery` | `ServiceCredentials::refreshed_security_context` sends the same digest predicate and refuses to return the rejected bearer. |
| `cpt-cf-authn-resolver-fr-bearer-adapter` | `AuthNResolverBearerAuthenticator` adapts the contract to the ToolKit bearer authenticator; a helper publishes it in a process without a local resolver. |
| `cpt-cf-authn-resolver-fr-test-double` | `MockAuthNResolver` under the SDK `test-util` feature. |

#### NFR Allocation

| NFR ID | NFR Summary | Allocated To | Design Response | Verification Approach |
|--------|-------------|--------------|-----------------|----------------------|
| `cpt-cf-authn-resolver-nfr-fail-closed` | A failure never becomes success, anonymity or "bad token" | Resolver service, REST clients, bearer adapter | Error normalisation at two boundaries; a nil subject, nil tenant or empty access token in a success is `Internal`; an unknown outcome is `Internal`; the consumer sees an unreachable resolver as `ServiceUnavailable` and its own expired deadline as `DeadlineExceeded`, and the bearer adapter maps both to "unavailable" | Boundary tests per error category; remote e2e with a stopped resolver |
| `cpt-cf-authn-resolver-nfr-secret-hygiene` | Tokens, secrets, digests and cache keys never reach diagnostics | All components | Secret types with redacted `Debug`; errors rebuilt from category only; parse errors without input echo; hashed and keyed cache keys | Tests search a synthetic secret in Problems, `Debug`, spans, logs and mock messages |
| `cpt-cf-authn-resolver-nfr-bounded-resources` | Bounded memory and load under a token flood | SDK cache | LRU entry stores, in-flight limits, single-flight per key, pinned S2S retry delays, jittered backoff | Unit tests on controlled time |
| `cpt-cf-authn-resolver-nfr-issuance-economy` | About one IdP issuance per key and refresh cycle per replica with shared S2S issuance | SDK cache, OIDC plugin | The SDK sends the token digest. The OIDC cache coordinates replacement per credential and scope set. | Deterministic remote tests counting resolver calls and IdP requests separately |
| `cpt-cf-authn-resolver-nfr-compatibility` | Stable wire and type evolution | SDK models | `#[non_exhaustive]` types with constructors; unknown wire values degrade safely | Golden JSON |
| `cpt-cf-authn-resolver-nfr-transport-security` | Credentials in transit are protected | REST clients, deployment | TLS or a trusted mesh on the AuthN hop; `require_tls` refuses a plaintext endpoint before the body is sent | Default and explicit TLS refusal tests for both REST clients |

#### Key ADRs

| ADR ID | Decision Summary |
|--------|------------------|
| [`cpt-cf-authn-resolver-adr-cache-levels`](./ADR/0001-cpt-cf-authn-resolver-adr-cache-levels.md) | Plugins own shared S2S token caching and coordinate issuance on each resolver replica. |

**Platform decisions**

| Decision | ADR |
|----------|-----|
| AuthN and AuthZ are separate resolvers | [ADR-0002](../../../../docs/arch/authorization/ADR/0002-split-authn-authz-resolvers.md) |
| Minimalist AuthN interface; a rejection is an outcome | [ADR-0003](../../../../docs/arch/authorization/ADR/0003-authn-resolver-minimalist-interface.md) |
| REST first for out-of-process gears | [ADR-0002 (toolkit-oop)](../../../../docs/arch/toolkit-oop/ADR/0002-cpt-cf-adr-rest-first-oop.md) |
| Two planes; every hop validates the bearer it received; remote AuthN topology | [ADR-0008 (toolkit-oop)](../../../../docs/arch/toolkit-oop/ADR/0008-cpt-cf-adr-two-plane-auth.md) |

### 1.3 Architecture Layers

- [ ] `p3` - **ID**: `cpt-cf-authn-resolver-tech-stack`

```mermaid
graph TD
    C[Consumer gear] -->|AuthNResolverApi| B{binding}
    B -->|local| L[LocalClient]
    B -->|directory| S[CachedAuthNResolver] --> R[REST client] -->|internal routes| H[REST surface]
    B -->|fixed endpoint| R
    H --> L
    L --> V[Resolver service] -->|AuthNResolverPluginBackend| P[Plugin] --> I[IdP]
```

| Layer | Responsibility | Technology |
|-------|---------------|------------|
| SDK (`cf-gears-authn-resolver-sdk`) | Contracts, models, REST projection and clients, result cache, `ServiceCredentials`, bearer adapter, test double | Rust, `#[toolkit::contract]`, `#[toolkit::rest_contract]`, Tokio, `secrecy` |
| Resolver (`cf-gears-authn-resolver`) | Plugin selection, delegation, error normalisation, internal REST routes | Rust gear, ClientHub, Types Registry platform API |
| Plugins (`plugins/*`) | Token validation, credential exchange, their own caches, the reuse policy | Rust gears registered under a GTS instance scope |

## 2. Principles & Constraints

### 2.1 Design Principles

#### A rejection is an outcome

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-principle-rejection-is-outcome`

A rejected token or rejected credentials are `Rejected` with a reason and no diagnostic text. `CanonicalError` is for
call failures only and is classified by category, never by its text. On the wire, `401` comes only from workload
authentication: a missing or invalid workload credential, or a request that mixes it with an `Authorization` header.

#### The plugin owns the reuse policy

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-principle-plugin-owns-reuse`

The plugin sets `CachePolicy` (`NoStore` or `MaxAge(remaining)`) for each success based on its validation method,
revocation visibility and knowledge of the credential's lifetime. Whether it stores the result is independent of
this permission. There are no cache tags, push invalidation or keys derived from request metadata.

**ADRs**: `cpt-cf-authn-resolver-adr-cache-levels`

#### No layer extends a lifetime

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-principle-no-lifetime-extension`

Reuse ends at the earliest of the plugin's `MaxAge`, the SDK's `max_ttl` and the credential's `expires_at`. A result
past its `expires_at` is never handed out, from a cache or from a shared load.

#### Fail closed

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-principle-fail-closed`

A call failure cannot authenticate a caller or invalidate a credential. Only ordinary requests can fall back
to an independently validated, still eligible token. A caller requesting fresh issuance or explicit replacement
gets the failure. Section 4.5 covers the separate case of an ordinary miss near expiry.

#### Secrets never surface

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-principle-secrets-never-surface`

Bearer tokens, client secrets, issued tokens, token digests, cache keys and secret fingerprints never appear in logs,
`Debug`, spans, Problems or test-double messages. Text written by a peer or a backend is never forwarded.

### 2.2 Constraints

#### Plugins run in the resolver's process

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-constraint-plugins-in-resolver-process`

A plugin registers its `AuthNResolverPluginBackend` in ClientHub under its GTS instance scope and the resolver looks
it up there. A plugin cache is therefore per resolver replica.

#### Adding a contract method is a breaking change

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-constraint-contract-evolution`

`#[toolkit::contract]` emits no default method bodies, so a new method breaks every plugin implementation. New data
goes into optional fields of the `#[non_exhaustive]` request and result types. A new wire `outcome` variant needs a
rollout in which clients learn it before any server sends it. Older peers ignore unknown request fields. A field
that changes behaviour therefore requires a coordinated rollout to the resolver and its consumers.

#### One attempt per call

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-constraint-single-attempt`

The contract client never retries: `exchange_client_credentials` issues a token at the IdP and is declared
non-idempotent. The SDK never replays a consumer's downstream call either.

#### Client options are not configurable through consumes wiring

- [ ] `p3` - **ID**: `cpt-cf-authn-resolver-constraint-options-wiring`

The resolving client takes only transport tuning from the generated `consumes` wiring, so the cache runs with default
`AuthNClientOptions`; `with_options` is for manual construction and tests. The framework carries per-dependency
options ([#6106](https://github.com/constructorfabric/gears-rust/issues/6106)) to clients that implement
`toolkit::discovery::ConsumedClient`; the AuthN client does not implement it yet.

## 3. Technical Architecture

### 3.1 Domain Model

**Technology**: Rust structs with serde and OpenAPI schemas; GTS for the plugin specification.

**Location**: [authn-resolver-sdk/src/models.rs](../authn-resolver-sdk/src/models.rs)

**Core Entities**:

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-entity-wire-models`

| Entity | Description |
|--------|-------------|
| `AuthenticationRequest` | `bearer_token` (string without the `Bearer ` prefix) and optional `fresh` (boolean, default `false`). |
| `ClientCredentialsRequest` | Required strings `client_id` (nonblank printable ASCII) and `client_secret` (nonempty). Optional `scopes`, `fresh` (default `false`) and `replace_if_token_sha256`. |
| `ScopeSet` | Optional `scopes` is a nonempty array of case-sensitive RFC 6749 scope tokens. Both SDK and server reject whitespace, sort by ascending ASCII byte order and deduplicate. Omission requests the IdP defaults. |
| `TokenSha256` | SHA-256 of exact bearer bytes without the prefix. Encode as 43 canonical unpadded base64url characters in `replace_if_token_sha256`. |
| `AuthenticationOutcome` / `ClientCredentialsOutcome` | JSON object tagged by `outcome`. Success is `authenticated` or `issued` respectively. Both allow `rejected` with a `reason`. For inbound rejections, optional `cache` defaults to `NoStore`. Unknown outcomes fail decoding. |
| `RejectionReason` | `invalid`, `expired` for authentication. `invalid_client`, `invalid_scope`, `unauthorized_client` for exchange. Unknown reasons remain rejections. |
| `AuthenticationResult` / `ClientCredentialsResult` | Success requires `security_context` and `cache` alongside `outcome`. An `issued` outcome requires a nonempty `access_token` string. For `authenticated` the field is optional and must be nonempty when present. |
| `WireSecurityContext` | UUIDs `subject_id` and `subject_tenant_id`, string array `token_scopes` (empty grants nothing, `["*"]` grants all), optional `subject_type` (string) and `expires_at` (RFC 3339, normalize offsets to UTC). |
| `CachePolicy` | `cache` is `{"mode":"no-store"}` or `{"mode":"max-age","max_age_ms":30000}` for 30 s remaining. Round down to whole milliseconds (u64). Treat unknown modes as `NoStore`. |
| `AuthNClientOptions` | SDK cache settings for the remote client. |
| `AuthNResolverPluginSpecV1` | GTS plugin specification `gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~`, derived from the base plugin type; instances carry vendor and priority. |

**Relationships and rules**:

- The SDK builds a `SecurityContext` from the wire identity. For `authenticate`, an exchanged `access_token`
  becomes the downstream bearer. Otherwise the SDK uses the presented bearer, which the resolver omits from the response.
- An S2S success with a missing or null `access_token` fails decoding. The static plugin requires a
  nonempty `bearer_token` without whitespace for each S2S mapping, checked at startup after variable expansion.
- A nil subject or tenant UUID or an empty `access_token` on either success yields `Internal`.
- `replace_if_token_sha256` takes precedence over `fresh`. Neither field contributes to the cache key.
- `expires_at` is an absolute upper bound independent of reuse policy. For OIDC issuance take the earlier of JWT
  `exp` and the deadline derived from `expires_in`, when supplied. Reuse never changes this timestamp.
  Omission means unknown. Callers can use this bound to limit a cached authorization decision or a long-lived
  connection. The timestamp alone cannot establish validity because revocation can occur earlier (section 4.2).
- Only after receiving an outcome can a caller opt into `into_result()`, which maps `Rejected` to a local
  `Unauthenticated` error. Inspect the outcome first to distinguish credential rejection from a workload failure.

### 3.2 Component Model

```mermaid
graph LR
    subgraph Consumer process
        G[Consumer gear] --> SC[ServiceCredentials]
        G --> BA[Bearer adapter]
        SC --> CA[SDK cache]
        BA --> CA
        CA --> RC[Directory-resolving REST transport]
    end
    subgraph Resolver process
        RS[REST surface] --> SV[Resolver service]
        SV --> PL[Plugin]
    end
    RC --> RS
    PL --> IDP[IdP]
```

This diagram shows the directory-resolved path. The fixed-endpoint client calls the REST surface directly.
In process, `LocalClient` calls the resolver service without REST or an SDK cache.

#### Contracts and models

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-component-contracts`

`AuthNResolverApi` for consumers and `AuthNResolverPluginBackend` for plugins: the same two operations, shared by every
implementation and transport. With them come the models of section 3.1, `Rejection` and the GTS plugin specification.
The contracts hold no state and validate nothing; every other component uses them.

#### SDK cache

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-component-sdk-cache`

`CachedAuthNResolver` is a decorator over `AuthNResolverApi` with an inbound cache and an S2S cache. It exists because
with a remote resolver every authentication is a network hop, and S2S tokens must be renewed before they expire. It
owns reuse lifetimes, single-flight, limits, backoff and background refresh (section 4.1). Whether a result may be
reused is decided by the plugin through `CachePolicy`, not by the cache. The cache wraps the directory-resolving REST
client only: the in-process binding and the server side have none.

#### REST clients

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-component-rest-clients`

Two clients reach a resolver in another process. `AuthNResolverApiRestResolvingClient` is the one
`#[toolkit::consumes]` constructs: the SDK cache over ToolKit's `DirectoryResolvingClient`.
`AuthNResolverApiRestClient` targets a fixed endpoint and has no cache. Both call the REST surface once, without
retries, rebuild every remote error from its category and retry hint, so no text written by the peer is forwarded, and
refuse an unusable success.

Both use the generated HTTP binding and ToolKit's `send_unary` runtime. The SDK handles
`TransportError` before the shared conversion to `CanonicalError` so it can distinguish a local
deadline (`DeadlineExceeded`) from a gateway `502` or `504` without a recognised Problem
(`ServiceUnavailable`). A recognised Problem keeps its category.

#### Service credentials

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-component-service-credentials`

A gear binds `ClientCredentialsConfig` to its client with `ServiceCredentials::new`. Expand `${VAR}` for
`client_id` and `client_secret`, reject blank values and validate optional `scopes` as in section 3.1.
Call `security_context()` when needed and `refreshed_security_context(&rejected)` for recovery (section 3.6).
The helper retains the credentials and client. Token storage belongs to the caches.

#### Bearer adapter

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-component-bearer-adapter`

ToolKit authenticates tenant requests through `DynBearerAuthenticator` and must not depend on this SDK.
`AuthNResolverBearerAuthenticator` adapts an `Arc<dyn AuthNResolverApi>` to that trait, and
`publish_bearer_authenticator` publishes it into the process-wide ClientHub unless an authenticator is already
configured. Only a `Rejected` outcome becomes "invalid token"; a workload rejection or an unknown outcome never does.

The adapter and API Gateway call the SDK's `bearer::authenticate_bearer`. It builds the effective
security context or returns a `BearerFailure` with safe diagnostic labels. The adapter translates
that failure to `AuthNError`. The gateway owns HTTP challenges, retry headers and logging.

#### Resolver service

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-component-resolver-service`

The service validates input before delegation and checks successful identities on both bindings. It stores
no authentication results.

Plugin selection follows three steps:

1. List all plugin instances from the Types Registry.
2. Keep instances matching the configured `vendor` (default `constructorfabric`) with a locally registered
   scoped backend in ClientHub.
3. Select the lowest numeric priority, breaking ties by catalogue order.

The first call that needs a plugin triggers selection, regardless of `rest.enabled`.
Both operations share one `GtsPluginSelector`. Its 30 s discovery budget covers waiting
for a concurrent lookup and listing the catalogue pages. The service caches a successful
instance ID and looks up its scoped client on each call. If selection fails, the call fails
and the next call can try again. There is no background retry loop.

#### REST surface

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-component-rest-surface`

The remote AuthN role: two internal routes in front of the resolver service, mounted only with `rest.enabled: true`,
with a per-route body limit, `Cache-Control: no-store` on handler responses and directory advertisement of the
resolver. The caller is identified by its workload credential, never by a user bearer. The routes are served
by a gear-owned `LocalClient` and never proxy to another resolver: a provider wiring that selects REST for the
resolver's own contract is refused at boot.

#### Plugins

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-component-plugins`

Before application `init`, ToolKit publishes the resolver's plugin schema and each plugin's configured instances
through `gts_publication`. Admission failure prevents startup. In `init` each plugin binds its
`AuthNResolverPluginBackend` under the admitted GTS instance ID in ClientHub. It implements both operations
and sets `CachePolicy` on success (section 4.2). See the [OIDC design](../plugins/oidc-authn-plugin/docs/DESIGN.md)
for JWT validation, key discovery and S2S issuance. Remote plugins are a separate proposal ([#6198](https://github.com/constructorfabric/gears-rust/issues/6198)).

#### Test double

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-component-test-double`

The SDK's `test-util` feature provides `MockAuthNResolver` and a controlled clock (`cache::CacheTime`).
The mock implements `AuthNResolverApi` with independent settings for each operation, call inspection and redacted
diagnostics. An unconfigured call returns an error. Production builds omit this feature.

### 3.3 API Contracts

**Interfaces**: `cpt-cf-authn-resolver-interface-consumer-api`, `cpt-cf-authn-resolver-interface-plugin-backend`,
`cpt-cf-authn-resolver-interface-rest`

- **Technology**: Rust contracts (`#[toolkit::contract]`, version `v1`) and their REST projection.
- **Location**: [authn-resolver-sdk/src/contract.rs](../authn-resolver-sdk/src/contract.rs),
  [authn-resolver-sdk/src/rest.rs](../authn-resolver-sdk/src/rest.rs). Usage is in the
  [SDK README](../authn-resolver-sdk/README.md).

Both Rust operations take a `PlatformSecurityContext` marker. On REST the middleware authenticates the
workload and supplies this marker. It is absent from JSON. Authentication is a safe read and exchange
is a non-idempotent write.

**Endpoints Overview** (base path `/authn-resolver/v1`):

| Method | Path | Description | Stability |
|--------|------|-------------|-----------|
| `POST` | `/authenticate` | `200` with `authenticated` or `rejected` | unstable |
| `POST` | `/exchange-client-credentials` | `200` with `issued` or `rejected` | unstable |

Rules common to both routes:

- **Visibility**: platform workloads only. If Flight Control hosts these routes on its edge listener,
  the gateway must require a valid `X-ToolKit-Internal-Token` and reject mixed credentials with
  `401 MIXED_CREDENTIALS`. A tenant bearer alone must never grant access. Flight Control verification
  is tracked in [#6287](https://github.com/constructorfabric/gears-rust/issues/6287).
- **Encoding**: send `Content-Type: application/json`. Put credentials in the POST body, never in the URL.
- **Body limit**: `rest.max_body_bytes` defaults to 64 KiB. With REST enabled, accept 32 801 bytes to 1 MiB
  as settings. Above the configured limit return `413` before token checks. The minimum covers 16 KiB doubled
  by JSON quote or backslash escaping plus 33 bytes for the SDK envelope. Clients escaping non-ASCII as
  `\uXXXX` can use three bytes per input byte (49 185 bytes total), within the default limit.
- **Bearer rule**: on valid requests with a decoded body, the resolver returns `InvalidArgument` for an empty
  `bearer_token` (HTTP `400`). Both REST clients pass empty input to the resolver. Over 16 KiB of decoded UTF-8
  bytes or any C0 byte (`0x00`–`0x1F`) yields `Rejected(invalid)` (HTTP `200`). Both REST clients return that
  rejection locally. The in-process binding applies the same checks before delegation. At the public edge,
  the gateway rejects missing or malformed bearer headers with `401` before calling AuthN.
- **Responses**: `application/json` on HTTP `200`, including rejections. Handlers set `Cache-Control: no-store`.
  SDK reuse follows the result's `cache` policy. HTTP intermediaries must never store these responses.
- **Retries**: one attempt per RPC. A conditional replacement is a separate exchange. The resolver never redirects.

**Wire examples** (synthetic values). Success fields are at the top level.

| Route | Request body | HTTP 200 body |
|-------|--------------|---------------|
| `/authenticate` | `{"bearer_token":"example"}` | `{"outcome":"authenticated","security_context":{"subject_id":"00000000-0000-4000-8000-000000000001","subject_tenant_id":"00000000-0000-4000-8000-000000000002","token_scopes":[]},"cache":{"mode":"max-age","max_age_ms":30000}}` |
| `/authenticate` | `{"bearer_token":"expired-example"}` | `{"outcome":"rejected","reason":"expired","cache":{"mode":"max-age","max_age_ms":30000}}` |
| `/exchange-client-credentials` | `{"client_id":"demo","client_secret":"example"}` | `{"outcome":"issued","security_context":{"subject_id":"00000000-0000-4000-8000-000000000001","subject_tenant_id":"00000000-0000-4000-8000-000000000002","token_scopes":["read"]},"cache":{"mode":"no-store"},"access_token":"example-token"}` |

**Error surface.** RFC 9457 `application/problem+json` carries `type`, `title`, `status`, `detail` and `context`.
The canonical type URI is `gts://gts.cf.core.errors.err.v1~cf.core.err.<category>.v1~` with a snake_case category.
Workload failures carry `context.reason` (for example `MIXED_CREDENTIALS`). A `503` may include
`context.retry_after_seconds` and the same integer delay in the `Retry-After` header.
Both SDK registration functions apply `RedactJsonErrors` to the resolver routes. JSON extraction
failures keep their status and reason code and use fixed descriptions so credentials in values
or field names stay out of the Problem and its logs.

| Status | Category | When |
|--------|----------|------|
| `400` | `InvalidArgument` | Malformed JSON, empty bearer or secret, client ID blank or outside printable ASCII, invalid plugin input |
| `401` | `Unauthenticated` | Missing or invalid workload credential, or mixed credentials (`MIXED_CREDENTIALS`) |
| `413` | `InvalidArgument` | Body above the limit |
| `415` | `InvalidArgument` | Wrong content type |
| `422` | `InvalidArgument` | Wrong JSON shape or types, empty or malformed scopes, malformed `replace_if_token_sha256` |
| `501` | `Unimplemented` | The plugin does not support the operation |
| `503` | `ServiceUnavailable` | No plugin; plugin or IdP unavailable or timed out; IdP `429` or `5xx` |
| `500` | `Internal` | Malformed registered plugin instance, unusable success or unexpected backend category, including `Unauthenticated` |

The resolver preserves `InvalidArgument`, `Unimplemented`, `ServiceUnavailable` and `Internal`, converts plugin
`DeadlineExceeded` to `ServiceUnavailable` and maps other errors to `Internal`. The client rebuilds errors from
category and retry hints only. It counts a Problem as a response for the circuit breaker. A success missing
a required field such as `cache` fails decoding as `Internal`. A present but unknown cache mode means `NoStore`.

| Result at the receiving gear | Bearer adapter | HTTP response to the original caller |
|---|---|---|
| `Rejected` from credential validation | `InvalidToken` | `401` |
| `ServiceUnavailable` (including network failure, missing endpoint or open circuit) or client `DeadlineExceeded` | `Unavailable` | `503` |
| Resolver workload `401` (`Unauthenticated`), malformed success (`Internal`) or other unexpected error | `Other` | `500` |

A client deadline is a local `DeadlineExceeded` (`504` in the canonical mapping). The table shows how
the gateway and HTTP bearer middleware translate it when authenticating an incoming request.

### 3.4 Internal Dependencies

| Dependency Gear | Interface Used | Purpose |
|-------------------|----------------|----------|
| types-registry | `PlatformTypesRegistryApi`, GTS publication | Publish the plugin specification; list plugin instances for selection |
| ToolKit security | `SecurityContext`, `PlatformSecurityContext`, bearer authenticator traits | The identity type and the adapter target |
| ToolKit contract and runtime | Contract macros, directory-resolving client, `provides` / `consumes` wiring | Bindings and discovery |
| api-gateway and other consumers | `AuthNResolverApi` | Consume the contract; api-gateway forwards exactly one effective bearer taken from the `SecurityContext` |

Consumers declare `#[toolkit::consumes(contract = authn_resolver_sdk::AuthNResolverApi, from = "authn-resolver")]`.
Remote proxies are wired after `init`. Resolve the client in `post_init` or on first use. The gateway
takes its local or remote client in `post_init`, before final REST middleware installation. Orders
binds configured seller credentials in `post_init` and exchanges them on demand. Mini Chat takes its
client in `start` for OAGW provisioning. Both use the same contract with either binding.

### 3.5 External Dependencies

#### Identity provider

The gear has no external dependency of its own. Plugins talk to the IdP (discovery, JWKS, the token endpoint); protocols
and failure handling are in the plugin designs.

### 3.6 Interactions & Sequences

#### Remote authentication

**ID**: `cpt-cf-authn-resolver-seq-remote-authenticate`

**Use cases**: `cpt-cf-authn-resolver-usecase-inbound-request`

**Actors**: `cpt-cf-authn-resolver-actor-consumer-gear`, `cpt-cf-authn-resolver-actor-plugin`, `cpt-cf-authn-resolver-actor-idp`

```mermaid
sequenceDiagram
    participant G as Consumer gear
    participant C as SDK cache
    participant R as Resolver (REST)
    participant P as Plugin
    participant I as IdP
    G->>C: authenticate(token)
    alt ordinary request with a reusable entry
        C-->>G: Cached verdict, MaxAge(remaining)
    else miss
        C->>R: POST /authenticate (workload credential)
        R->>P: authenticate
        opt the plugin cannot decide from what it holds
            P->>I: signing keys, introspection or exchange of the credential
            I-->>P: keys or verdict
        end
        P-->>R: authenticated or rejected, with reuse policy
        R-->>C: 200 outcome
        C-->>G: outcome (stored only with live MaxAge)
    end
```

**Description**: with inbound caching enabled, concurrent ordinary misses for the same token share one call.
The SDK keeps successes and rejections in independent LRUs. OIDC can validate JWTs with cached signing keys. An introspecting plugin
may need an IdP call on each miss.

#### S2S background refresh

**ID**: `cpt-cf-authn-resolver-seq-s2s-background-refresh`

**Use cases**: `cpt-cf-authn-resolver-usecase-s2s-call`

**Actors**: `cpt-cf-authn-resolver-actor-consumer-gear`, `cpt-cf-authn-resolver-actor-plugin`, `cpt-cf-authn-resolver-actor-idp`

```mermaid
sequenceDiagram
    participant G as Consumer gear
    participant C as SDK cache
    participant P as Plugin (via resolver)
    participant I as IdP
    G->>C: exchange (past the refresh point)
    C-->>G: current token
    C->>P: exchange + replace_if_token_sha256(current)
    alt plugin holds a different live token
        P-->>C: that token
    else same token or none
        P->>I: token request (one per key at a time)
        I-->>P: new token
        P-->>C: new token
    end
    Note over C: Entry replaced. Any error keeps the current entry<br/>until its reuse ends. A rejection retires it.
```

**Description**: callers continue to receive the current token during background refresh. This sequence shows
shared S2S issuance with the OIDC token cache enabled. Consumers of one replica share the replacement.

#### Recovery after a downstream rejection

**ID**: `cpt-cf-authn-resolver-seq-downstream-rejection-recovery`

**Use cases**: `cpt-cf-authn-resolver-usecase-s2s-rejected-downstream`

**Actors**: `cpt-cf-authn-resolver-actor-consumer-gear`, `cpt-cf-authn-resolver-actor-plugin`

```mermaid
sequenceDiagram
    participant G as Consumer gear
    participant S as ServiceCredentials
    participant C as AuthN client
    G->>S: refreshed_security_context(rejected)
    S->>C: exchange with digest of rejected bearer
    alt issued a different bearer
        C-->>S: issued
        S-->>G: replacement context
    else issued the same bearer
        C-->>S: issued
        S-->>G: StillRejected
    else rejection or call failure
        C-->>S: rejected or error
        S-->>G: Rejected or Call
    end
```

**Description**: without a bearer in the original context, the helper returns `NoRejectedBearer` before exchange.
Only a different bearer permits replay. The consumer must know the downstream service rejected the bearer
on that hop. An ambiguous `401`, including a possible workload failure, is insufficient. Verify the operation
still applies to the replacement subject and tenant. If unsure, stop. The consumer may replay only the failed
call, at most once and within its original deadline. The SDK never replays it automatically.

### 3.7 Database schemas & tables

Not applicable: the gear and its SDK keep no persistent state. Caches are in memory: one SDK cache per consuming gear,
and the plugin's caches per resolver replica.

### 3.8 Deployment Topology

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-topology-in-process-and-remote`

**Choosing a deployment topology.** Production workers use embedded OIDC by default. A worker built
without a local resolver uses the directory to reach a remote resolver
([ADR-0008](../../../../docs/arch/toolkit-oop/ADR/0008-cpt-cf-adr-two-plane-auth.md#remote-authn-topology)).

| Aspect | Local binding | Remote binding |
|---|---|---|
| Deployment | Each host runs the resolver and plugin. There is no separate AuthN service to operate. | A designated host runs the remote role, either Flight Control or a dedicated service. |
| Consumer binding | ClientHub returns `LocalClient`. | On a host without a local resolver, `consumes` finds the remote resolver through the directory. |
| Plugin updates | Rebuild, test and roll out every host that bundles the plugin. | For wire-compatible changes, rebuild, test and roll out only the resolver hosts. Consumer binaries need no plugin dependencies. |
| Latency | No network hop between consumer and resolver. | The SDK serves eligible hits locally. Inbound misses and fresh validations require a network call. |
| Availability | A local resolver failure affects its host. The plugin may still need the IdP to fetch keys or issue tokens. | If all replicas are unreachable, every consumer relying on them can be affected. Eligible cache hits still work. Required remote bearer checks fail with `503`. |
| Scaling | Resolver capacity scales with the hosts. | A dedicated service scales independently. A co-hosted resolver scales with its host. Each additional replica has its own plugin cache and can increase IdP traffic. |
| Resource usage | Each host loads the plugin and maintains its own plugin caches. | Consumers share plugin resources per replica. Each consuming gear using directory resolution also maintains its own SDK cache. |
| IdP traffic | Each host performs discovery, key retrieval and token issuance as needed. | Consumers of one replica can share discovery, signing keys and S2S issuance when the plugin supports it. |
| IdP access | Each host needs the plugin configuration and any required IdP connectivity. | Only resolver hosts need plugin configuration and IdP connectivity. Consumers retain their own S2S credentials. |
| Credential transport | Credentials stay in process on the consumer-to-resolver hop. | The remote hop requires workload authentication and protected transport for bearer tokens, client secrets and issued tokens. |
| S2S renewal | No SDK background renewal. | Directory-resolving clients support background renewal with S2S caching enabled. |
| Traffic controls | Each host manages its own IdP traffic. | A resolver can coordinate work across consumers. Issuance rate limits remain [deferred](#46-deferred). |
| Revocation | Each host depends on its local plugin's view and caches. | Consumers depend on the selected replica's view and their own reuse window. |

None of the [included plugins](#42-rules-for-plugins) checks revocation online in either topology.
[Shared S2S issuance](#43-guarantees-and-their-limits) is coordinated per replica, with no fleet-wide bound.

**Prefer a local resolver when**

- Minimising authentication latency and network dependencies is a priority.
- Hosts must keep authenticating independently of a shared resolver service.
- The deployment has few hosts or the plugin rarely permits result reuse (`NoStore`).
- Operating an additional service would introduce disproportionate complexity.

**Prefer a remote resolver when**

- Many hosts use the same identity provider integration.
- Independent plugin deployment and centralised configuration are important.
- Sharing IdP work or restricting direct IdP access to resolver hosts is desirable.
- Consumers need SDK-managed early S2S renewal. Choose a dedicated service for independent scaling.

Check [Known limitations](#45-known-limitations) before choosing. The example dedicated binary
bundles only the development plugin.

**Cache scope.** The directory-resolving SDK client avoids a network call when it can reuse a result
(section 4.1). The resolver service delegates both operations without storing results. The OIDC plugin shares
one S2S token cache across local and remote callers of the same replica. It compares token digests locally
and coordinates requests to the IdP for each set of credentials and scopes (section 4.2).

**Selecting the remote host.** Set `gears.authn-resolver.config.rest.enabled: true` only on the chosen
deployment and its replicas. This mounts the [internal routes](#33-api-contracts) and advertises
`authn-resolver` in the directory. The default (`false`) does neither.

- To host the role in **Flight Control**, keep the local binding for its own gears and configure the gateway
  to verify workload credentials on the shared listener (`internal_auth.verify` for Kubernetes). See
  [current limitations](#45-known-limitations).
- **Dedicated deployments** run `authn-resolver-oop` with the role enabled. Leave it disabled in
  Flight Control so the two deployments do not advertise the same name. To use the dedicated resolver
  at the gateway too, [build Flight Control without AuthN plugins](../../../../apps/cf-gears-flight-control/README.md#remote-authn-at-the-gateway).
  Its directory and types registry can serve the resolver before the gateway is ready for tenant traffic.

**Startup and transport**

- The host publishes the GTS manifests and plugins bind their clients during initialization
  (section 3.2). The resolver does not query the catalogue to select a plugin during startup.
  Enabling REST adds the internal routes and directory advertisement.
- Directory discovery can satisfy a worker's readiness check before any plugin has been selected.
  If no bound plugin matches the vendor or the registry is unavailable during selection, the
  resolver returns `ServiceUnavailable` (HTTP 503). A malformed bound instance yields `Internal`
  (HTTP 500). Neither failure admits the request or falls back to another vendor.
  Verify plugin configuration with a request that reaches the backend.

- For the dedicated example, set `TOOLKIT_DIRECTORY_ENDPOINT` on both processes to the deployment's Flight Control directory endpoint.
  With `oop_http.internal_auth.provider: shared_secret`, set matching `oop_http.internal_auth.secret` values.
  ToolKit sends the secret in `X-ToolKit-Internal-Token`. See the local [resolver](../../../../config/oop-authn-resolver.yaml)
  and [worker](../../../../config/oop-api-contracts-consumer-remote-authn.yaml) examples.
- The example `authn-resolver-oop` links only the static development plugin. For OIDC, link
  `cf-gears-oidc-authn-plugin` into the host's gear inventory. Configure [trusted issuers and S2S discovery](../plugins/oidc-authn-plugin/docs/config-example.yaml)
  under `gears.oidc-authn-plugin.config` (default vendor `constructorfabric`, priority `100`). Match
  `gears.authn-resolver.config.vendor` to that vendor. Configuration alone cannot load an absent plugin.
- Both AuthN REST clients require HTTPS by default because `exchange_client_credentials` sends the
  `client_secret` in the request body. Only opt out (`require_tls: false`) for loopback tests or a trusted
  mesh that authenticates both peers, encrypts traffic and blocks direct access to the resolver.
- An OoP worker serving tenant routes without a resolver publishes the bearer adapter in a bridge gear's `post_init`,
  after proxy wiring and before middleware attachment. See the [bridge example](../../../../examples/toolkit/api-contracts/api-contracts-consumer/src/authn_bridge.rs).

## 4. Additional context

### 4.1 SDK cache behaviour

Each `consumes` binding to a directory-resolved client has independent inbound and S2S caches.
The following `AuthNClientOptions` defaults apply to generated clients. For manual clients, durations are at most
24 h, entry and backoff limits are 1–100 000 and `max_in_flight` is 1–4096. Backoff and acquisition timeout must be
positive, with `min_backoff` at most `max_backoff` (see [SDK options](../authn-resolver-sdk/README.md#options)).

| Setting | Default | Meaning |
|---------|---------|---------|
| `cache.inbound.max_ttl` | 300 s | Ceiling of the reuse window; `0` turns the inbound cache off |
| `cache.inbound.acquisition_timeout` | 35 s | Bound on discovery and validation together |
| `cache.inbound.max_entries` / `max_in_flight` | 10 000 / 256 | Stored authentications / concurrent loads |
| `cache.inbound.negative.max_ttl` / `max_entries` | 30 s / 10 000 | Additional time limit and separate LRU capacity for inbound rejections. Zero TTL disables only rejection reuse. |
| `cache.s2s.max_ttl` | 1 h | Ceiling of the reuse window; `0` turns the S2S cache off |
| `cache.s2s.max_entries` / `max_in_flight` | 1024 / 256 | Stored tokens (LRU) / exchanges not yet settled |
| `cache.s2s.max_backoffs` | 1024 | Open retry delays (never evicted); also remembered failure counts (LRU) |
| `cache.s2s.safety_margin` | 30 s | Subtracted from the token's `expires_at` |
| `cache.s2s.min_backoff` / `max_backoff` | 1 s / 60 s | Backoff window after an error or a rejection |
| `cache.s2s.acquisition_timeout` | 30 s | Bound of one load |

**Keys.** The inbound cache uses SHA-256 of the bearer token. The S2S cache uses the client ID, scopes and
`HMAC-SHA-256(k, client_secret)`. Each enabled SDK S2S cache and each OIDC plugin cache generates its own random
key `k`. The plugin also needs this key at zero TTL to group concurrent requests for the same credentials.
Fingerprints stay local, so the caches need no shared key. If a fingerprint leaks into diagnostics, it alone cannot
confirm guesses about a weak client secret. The token digest in `replace_if_token_sha256` still uses SHA-256
because both sides must compute the same value.

A new secret produces a new cache key. There is no public invalidation. An entry ends by its lifetime, by a failure
or by a replacement request.

**Reuse lifetime** (the PRD's reuse window).

- An inbound success uses the shortest of the plugin's `MaxAge`, `inbound.max_ttl` and time to `expires_at`.
- An inbound rejection uses the shortest of explicit plugin `MaxAge`, `inbound.max_ttl` and
  `inbound.negative.max_ttl`. A missing policy or a locally generated rejection means `NoStore`.
- S2S: the earliest of three bounds: the plugin's `MaxAge`; `max_ttl`; `expires_at − safety_margin`. The margin applies
  to the expiry only.
- `MaxAge` and `max_ttl` count from the start of the call, so the time a response spent in transit is never added.
  Deadlines are tracked on both the monotonic and the wall clock.
- `NoStore`, or an unknown expiry without `MaxAge`, is not stored. A hit returns `MaxAge(remaining)`.

**Delivery check.** A result past its `expires_at` is never delivered, whether it comes from the cache, from a shared
load or with `NoStore`. Inbound answers `Rejected(expired)` instead; for S2S it counts as a failed load. A live result
whose reuse lifetime ran out in transit is still delivered to the callers of that load.

**Shared loads.** Compatible requests for one key share a load. Waiters that joined before the policy was
known receive the result even with `NoStore`. A subsequent call loads again. Cancelling one caller leaves the
load running for others. A late response cannot overwrite a newer result.
An inbound or S2S load superseded by a newer check or cache reset can only deliver a result with `NoStore`.
The resolver and SDK clear reuse permission on S2S rejections. Only exchange backoff can repeat them.

**Kinds of load.**

S2S callers request ordinary, forced or conditional exchanges. Only the cache can start a background
load, while serving an ordinary hit.

| Kind | Trigger | Sent to the plugin | Callers meanwhile |
|------|---------|--------------------|-------------------|
| Ordinary | Miss | plain request | wait |
| Background (S2S) | First call past a jittered 70–80% point of the reuse lifetime; no timers | digest of the current token | get the current entry |
| Forced | `fresh` without a digest | `fresh` | wait while the SDK bypasses the entry |
| Conditional (S2S) | `.replacing(&token)` | digest of that token | wait, then compare the returned bearer; the current entry is set aside |

- The SDK only joins a `fresh` request to another forced load. The plugin may combine calls when it knows
  a new issuance is in progress (section 4.2). During a forced or conditional S2S load, the SDK sets aside the
  entry and makes ordinary callers wait. A forced inbound check invalidates the stored verdict.
- Outside backoff, a conditional caller first accepts a reusable bearer whose digest differs. Otherwise it can
  join a conditional load for the same digest, or compare the result of a running ordinary, background or forced
  load. If a successful result from the latter lacks a different reusable bearer, the caller requests a conditional
  load. Callers behind a different conditional load recheck after it settles. Four unsuccessful rounds of
  rechecking end with `ServiceUnavailable`.
- Ordinary misses behind a conditional load wait and recheck. A forced caller can start a separate forced load.
  The SDK delivers the result of the requested conditional exchange even when the IdP returns identical bytes.
  `ServiceCredentials` checks the bearer before allowing recovery (section 3.6).
- **No progress.** A background load may return the same bearer, or a token whose reuse deadline is not later than the
  current one. The returned cache policy is applied first (`NoStore` retires the entry); then the next background
  attempt is made no earlier than `min_backoff` from now. This is not failure backoff: other calls are not held back.

**Limits.** Each inbound LRU evicts its own least recently used entry. Rejections cannot displace successes.
A `fresh` check invalidates the token in both stores. Errors are never cached. Distinct invalid tokens still
consume load slots. At the load limit a new load returns `ServiceUnavailable`.

The SDK checks three S2S limits without scanning all keys.

- `max_entries` bounds ready tokens. Inserting a new token at capacity evicts the least recently used token.
  A forced or conditional exchange holds its fallback token outside the LRU. A background refresh retains
  the original digest and reuse deadline so it can detect a lack of progress even after eviction.
- `max_in_flight` bounds running exchanges, including superseded ones. If a delivered token can expire, the SDK
  tracks its generation until the last waiter takes the result or cancels. A late expiry retires that generation
  and counts as a failure only once if it is still current. Running exchanges and tracked deliveries together
  cannot exceed `2 × max_in_flight`.
- `max_backoffs` bounds active retry delays and reservations for running exchanges and tracked deliveries.
  Each new exchange reserves room for a possible failure. Active delays are never evicted. A separate LRU
  remembers failure counts for up to `max_backoffs` keys after their delays end. Eviction resets the count.

At the exchange or retry limit the SDK returns `ServiceUnavailable` for new exchanges and defers background
refresh until a later hit. Eligible hits and callers joining a running exchange need no new reservation.

**Switches and timeouts.** Setting `max_ttl = 0` disables the selected SDK cache, including call sharing,
its capacity limits and any background renewal or backoff. A conditional exchange still sends its digest with
`fresh = true` so an implementation that ignores the digest still bypasses stored results. The digest takes
precedence when supported. Even with caching disabled, the directory-resolving client bounds
each validation or S2S exchange by its own `acquisition_timeout`, including directory discovery. Exceeding that
budget yields `ServiceUnavailable`. The directory lookup has a separate deadline equal to the HTTP
timeout (30 s by default). A lookup timeout leaves the endpoint unresolved and yields `ServiceUnavailable`.
If the HTTP request to the resolver times out first, the client returns `DeadlineExceeded`.
For HTTP timeouts above 30 s, the generated client sets the total inbound budget to the HTTP
timeout plus a 5 s margin, capped at 24 h. If discovery takes longer than 5 s, the HTTP request
has less than its full timeout remaining. Manual `with_options` clients use the supplied limits.

**Failures (S2S).** The failed load returns its actual rejection or error to the waiting caller.
Unless a newer load has superseded it, the failure starts a retry delay for the key and the SDK handles
the entry as follows.

| Failure | Background refresh | Ordinary, forced or conditional load |
|---|---|---|
| `Rejected` | Retire | Retire |
| `ServiceUnavailable` or `DeadlineExceeded` | Retain | Retain |
| Any other error | Retain | Retire |

Retain only reusable entries, restoring them if set aside and still held.

A background refresh error (including a proxy's bare 429 or 500) provides no evidence against the current
token. The SDK logs one event per failed refresh with the error category and whether the entry was retained.

Start the retry delay at `min_backoff`, double on successive failures up to
`max_backoff` and reset on success. Set `upper = min(2 × delay, max_backoff)` and draw the interval from
`[max(min_backoff, upper / 2), upper]` (30–60 s at the default cap). During this monotonic interval the
SDK sends no exchange for the key.

- Ordinary callers can use a retained entry while it remains reusable.
- All others, including forced and conditional callers, receive the last rejection or `ServiceUnavailable`
  with `retry_after` for any error, including `Unimplemented` or workload failure. This describes a suppressed
  call. It does not change the error returned by the original RPC.

Inbound authentication, local calls and the fixed-endpoint client have no SDK backoff.

**Safety margin.** The margin limits SDK reuse. For a 60 s token and a 30 s margin, the client can reuse a
newly issued token for at most 30 s. A second client obtaining the same token 40 s after issuance receives it
with 20 s remaining and stores nothing. Section 4.5 describes the planned near-expiry safeguard.

### 4.2 Rules for plugins

**All plugins**

- Return `expires_at` when known (including JWT `exp`). Check validity before returning a success.
  The resolver rechecks known expiry before delivery on both bindings. An expired bearer yields
  `Rejected(expired)` with `NoStore`, and an expired issuance yields `ServiceUnavailable`.
  Omit an unknown expiry and choose `MaxAge` conservatively.
- The plugin sets `CachePolicy` for each result whether or not it stores the result itself. A plugin without a
  result cache runs the operation on every call it receives, including exchanges with `fresh` or a token digest.
- An explicit credential refusal is `Rejected`. A missing or malformed IdP response is an error.
- Every plugin supporting exchange returns a nonempty `access_token` on success.
  A plugin that cannot exchange credentials returns `Unimplemented`.

**Plugins that cache results**

- Return the remaining lifetime on a hit and bypass the result cache for `fresh` unless a replacement digest is present.
- **Concurrent requests.** A plugin can combine requests when one operation satisfies all of them.
  A `fresh` exchange can join a new issuance in progress ([ADR-0001](./ADR/0001-cpt-cf-authn-resolver-adr-cache-levels.md)).
- **Compare-and-refresh.** Look up the client ID, secret fingerprint and canonical scopes together. Compare
  `replace_if_token_sha256` atomically with the live entry's token digest. Return a different live token if present.
  Otherwise start or join one issuance per key. A digest takes precedence over `fresh`. Never log the digest,
  credentials or cache key.
- **Why a digest.** Early renewal and recovery after a downstream `401` both identify the held token by its
  exact bytes. Sending its digest avoids retransmitting the bearer and lets staggered callers share one replacement.
- In the plugin's cache a failed issuance keeps the entry and returns the error; an issued token that fails validation
  or is already expired is such an error (`Internal`; in the OIDC plugin `ServiceUnavailable` when the expiry is found
  at storing or delivery, or the validation keys cannot be fetched). A `Rejected` removes exactly the entry it would have replaced.
  The SDK cache has its own rules for its entry (section 4.1).

**Plugin behaviour**

| Plugin | Inbound policy | Exchange |
|--------|----------------|----------|
| OIDC | `jwt.authenticate_result_cache_ttl` (default 30 s, at most 300 s) bounds successful checks and rejections for expired JWTs or unsupported token formats. Successes also end at `exp`. Other rejections use `NoStore`. The plugin checks each call locally. | Bounded token cache with compare-and-refresh; `MaxAge(remaining)` up to the earliest of `expires_in`, the JWT `exp` and `s2s_oauth.token_cache.ttl` (default 300 s; `0` stores nothing and answers `NoStore`) |
| Firebase | `NoStore`, `expires_at` from the verified token | `Unimplemented` |
| Static (development only) | `NoStore`, expiry unknown | `NoStore`, required configured bearer |

**Caching and revocation.** `MaxAge` limits result reuse. Revocation visibility depends on the plugin's
validation method. `fresh` bypasses result caches in both the SDK and the plugin but does not guarantee
online revocation detection.

- **Stateless validation (local JWT).** A revoked token can remain valid until `exp`. Signing key removal
  becomes visible after the plugin refreshes its keys and cached results expire.
- **Stateful validation.** Staleness is bounded by the plugin's source freshness plus the remaining `MaxAge`.

Additional delay from reuse is bounded by `MaxAge` for inbound results and by both the plugin's token-cache
lifetime and the SDK ceiling for S2S tokens. Neither permits use past expiry. See individual plugin designs
for configured limits.

### 4.3 Guarantees and their limits

The OIDC plugin provides shared S2S issuance when `s2s_oauth.token_cache.ttl` is positive. Consumers of one
resolver replica cause about one IdP issuance per key and refresh cycle.
This holds while the replica's replacement stays current and reusable. It is not a bound: an IdP that returns the same
bytes, an ambiguous IdP response, eviction or a restart can add issuances. There is no fleet-wide bound: each replica
has its own plugin cache, and a replica holding an older live token answers a conditional request with its own.

The directory-resolving client sends a digest with `fresh = false` for background renewal and `fresh = true` for
a conditional recovery load. The plugin always gives the digest precedence. While the replacement is in flight,
the plugin can serve the current live token to ordinary callers. An SDK hit during background renewal also returns
immediately. A miss behind a conditional recovery waits (section 4.1).

### 4.4 Testing approach

- Cache behaviour is tested on controlled time (`CacheTime`), never with sleeps or wall-clock polling. Remote
  acceptance tests wait on declared arrivals at the resolver and the mock IdP and count resolver calls and IdP requests
  separately.
- The same scenarios run through the local and the REST binding and compare the resulting contexts.
- Verify the HTTP status, Problem and OpenAPI entry separately for each documented error. Check that every successful exchange includes a nonempty bearer.
- The `testing/e2e/suites/authn_resolver` suite runs a dedicated resolver. Its edge `404` check
  (AUTHN-REM-003) applies because Flight Control has the remote role disabled in this deployment.
  AUTHN-REM-006 runs Flight Control without a local resolver and tests gateway authentication on its
  own directory route, including readiness, rejection, outage and recovery.

### 4.5 Known limitations

- **S2S without an SDK cache.** Local calls and fixed-endpoint REST calls can receive a cached OIDC token
  close to expiry. Neither client initiates early renewal. The planned near-expiry safeguard applies only
  to the directory-resolving client with S2S caching enabled.
- **Per-replica guarantee.** Shared issuance is limited to one replica. There is no issuance rate limit (section 4.3).
- **Near-expiry delivery.** On an ordinary miss the SDK delivers a live token inside the safety margin
  without storing it. The [planned near-expiry safeguard](./PRD.md#near-expiry-s2s-delivery-planned) would request one
  replacement by digest for the same credentials and scopes. Only the original ordinary caller could receive
  the first token after a confirmed temporary IdP outage and a final expiry check. A generic
  `ServiceUnavailable` or `DeadlineExceeded` cannot establish that cause. Before implementation, resolve
  PRD §13 and define how this exchange counts against the client's S2S limits and backoff.
- **Remote production rollout.** [#6287](https://github.com/constructorfabric/gears-rust/issues/6287) tracks
  Flight Control configuration and end-to-end coverage with `rest.enabled: true`, directory name protection
  and worker startup checks. Flight Control hosting is unverified until that coverage is in place.
- **Packaging of the dedicated resolver.** `authn-resolver-oop` links only the static plugin and has no `k8s-auth`
  or `otel` features, no `deploy/components.yaml` entry and no chart. It serves the remote-topology E2E suite;
  a production image needs the OIDC plugin, `k8s-auth` (for `internal_auth.provider: kube`) and `otel`.
- **Host dependencies.** An embedded resolver requires a REST host even with `rest.enabled: false`.
  Linking a consumer crate can introduce a readiness dependency even without a registered consumer gear.
- **Workload permissions.** Any authenticated workload can check any bearer and submit any client ID.
  The SDK's backoff only affects callers using that cache. The server has no per-caller limit (section 4.6).
- **First-party scopes.** The OIDC plugin maps a first-party client to unrestricted scopes on every hop, whatever
  scopes the exchange requested. Its S2S claim mapping may also differ from the inbound one, so the identity returned
  by an exchange equals what the next hop derives from the same token only when the two mappings agree.

### 4.6 Deferred

| Topic | Note |
|-------|------|
| Client options through `consumes` | Implement `toolkit::discovery::ConsumedClient` for the resolving client, so that it reads `AuthNClientOptions` from the consumer's `options`. |
| In-process S2S renewal | Reuse SDK refresh logic in the local binding independently of REST and inbound caching. Define first-delivery behaviour inside the safety margin. |
| Reusable S2S cache implementation | Share storage and coordination code across plugins while preserving per-plugin cache ownership and issuance rules ([ADR-0001](./ADR/0001-cpt-cf-authn-resolver-adr-cache-levels.md)). |
| Resolver-managed caching | Reuse completed results under `CachePolicy` for equivalent inputs. Coordinating new issuances requires explicit plugin participation and concurrency rules (§4.2). |
| Issuance rate limit at the resolver | The fleet-wide bound |
| Near-expiry S2S delivery | Planned for ordinary misses with S2S caching enabled (section 4.5). |
| Plugin extensions | Composition ([#6005](https://github.com/constructorfabric/gears-rust/issues/6005)), scoped registration ([#6197](https://github.com/constructorfabric/gears-rust/issues/6197)), trusted client address ([#6006](https://github.com/constructorfabric/gears-rust/issues/6006)) and `VerifiedPrincipal` (ADR-0005) require separate design. |
| Token exchange (RFC 8693) | Impersonation and delegation ([#5643](https://github.com/constructorfabric/gears-rust/issues/5643), [#5972](https://github.com/constructorfabric/gears-rust/issues/5972)) require a separately versioned contract or a coordinated upgrade. |
| Audience zones ([#6433](https://github.com/constructorfabric/gears-rust/issues/6433)) | Neither v1 operation accepts a target. Target-specific issuance and cross-zone exchange need a versioned interface that rejects unsupported targets before returning a token. |
| Multi-factor authentication ([#2600](https://github.com/constructorfabric/gears-rust/issues/2600)) | Not designed yet |
| RFC 7662 introspection endpoint for external resource servers | A separate exposed adapter over the same contract. `authenticate` is not that endpoint: it returns a mapped platform identity, not token claims |
| Cache metrics ([#6430](https://github.com/constructorfabric/gears-rust/issues/6430), split from [#5523](https://github.com/constructorfabric/gears-rust/issues/5523)) | Names to be agreed with the observability catalogue |
| Workload controls | Authorize routes and client IDs per caller ([#6440](https://github.com/constructorfabric/gears-rust/issues/6440)), limit failures and concurrent work ([#6441](https://github.com/constructorfabric/gears-rust/issues/6441)), and audit caller identity ([#6430](https://github.com/constructorfabric/gears-rust/issues/6430)). |

## 5. Traceability

- **PRD**: [PRD.md](./PRD.md)
- **ADRs**: [ADR/](./ADR/)
- **Platform design**: [docs/arch/authorization/DESIGN.md](../../../../docs/arch/authorization/DESIGN.md)
