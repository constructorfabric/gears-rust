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

AuthN Resolver makes authentication vendor-agnostic: gears call one contract, and a vendor plugin behind the resolver
integrates with the identity provider. The gear turns a bearer token into a validated `SecurityContext` and exchanges a
gear's client credentials for a service `SecurityContext`. It holds no authentication logic itself: it selects one
vendor plugin through the Types Registry and delegates both operations to it. The platform model it belongs to (PDP/PEP, token scopes, per-hop
validation) is described in the [authorization design](../../../../docs/arch/authorization/DESIGN.md); this document
covers how the gear and its SDK deliver the AuthN part.

Consumers see one contract, `AuthNResolverApi`, and do not know whether the resolver runs in their process or in a
dedicated one. In process, every call reaches the plugin. Out of process, each call is a network hop, so the SDK's
directory-resolving REST client carries a result cache. The plugin alone decides whether a result may be reused and for
how long; the SDK and the credential's expiry can only shorten that.

A "no" is an answer, not a failure. A rejected token or rejected credentials come back as a `Rejected` outcome; a
`CanonicalError` means only that the call itself failed. This keeps the two apart on the wire (`200 rejected` against
`401` for the calling workload) and lets every caller fail closed on errors without treating them as bad credentials.

### 1.2 Architecture Drivers

#### Functional Drivers

| Requirement | Design Response |
|-------------|-----------------|
| `cpt-cf-authn-resolver-fr-authenticate` | `AuthNResolverApi::authenticate` delegates to the selected plugin and returns an outcome with the identity, a cache policy and an optional exchanged access token. |
| `cpt-cf-authn-resolver-fr-client-credentials` | `AuthNResolverApi::exchange_client_credentials` delegates to the plugin; `ServiceCredentials` binds a gear's config section to the call. |
| `cpt-cf-authn-resolver-fr-rejection-outcome` | Outcome enums on both operations; the resolver normalises backend errors so that `401` can only come from workload authentication. |
| `cpt-cf-authn-resolver-fr-plugin-delegation` | The resolver service lists plugin instances in the Types Registry, selects the instance of the configured `vendor` with the lowest priority value, and calls its scoped `AuthNResolverPluginBackend`. |
| `cpt-cf-authn-resolver-fr-local-and-remote` | One contract with a local binding (`LocalClient`) and a REST projection; `#[toolkit::consumes]` resolves either. |
| `cpt-cf-authn-resolver-fr-remote-role` | A resolver with `rest.enabled: true` serves two internal routes and advertises itself in the directory; embedded resolvers do neither. |
| `cpt-cf-authn-resolver-fr-result-reuse` | `CachedAuthNResolver` in the directory-resolving client reuses results until the earliest of the three bounds (section 4.1). |
| `cpt-cf-authn-resolver-fr-fresh` | `fresh` forces a new load in the SDK cache and bypasses the plugin's result cache. Inside an S2S backoff window the last failure or rejection is returned instead. |
| `cpt-cf-authn-resolver-fr-s2s-refresh` | Background refresh in the SDK cache sends the digest of the token it holds; a caching plugin applies compare-and-refresh. |
| `cpt-cf-authn-resolver-fr-downstream-rejection-recovery` | `ServiceCredentials::refreshed_security_context` sends the same digest predicate and refuses to return the rejected bearer. |
| `cpt-cf-authn-resolver-fr-bearer-adapter` | `AuthNResolverBearerAuthenticator` adapts the contract to the ToolKit bearer authenticator; a helper publishes it in a process without a local resolver. |
| `cpt-cf-authn-resolver-fr-test-double` | `MockAuthNResolver` under the SDK `test-util` feature. |

#### NFR Allocation

| NFR ID | NFR Summary | Allocated To | Design Response | Verification Approach |
|--------|-------------|--------------|-----------------|----------------------|
| `cpt-cf-authn-resolver-nfr-fail-closed` | A failure never becomes success, anonymity or "bad token" | Resolver service, REST clients, bearer adapter | Error normalisation at two boundaries; a nil subject or tenant in a success is `Internal`; an unknown outcome is `Internal`; the consumer sees an unreachable resolver as `ServiceUnavailable` and its own expired deadline as `DeadlineExceeded`, and the bearer adapter maps both to "unavailable" | Boundary tests per error category; remote e2e with a stopped resolver |
| `cpt-cf-authn-resolver-nfr-secret-hygiene` | Tokens, secrets, digests and cache keys never reach diagnostics | All components | Secret types with redacted `Debug`; errors rebuilt from category only; parse errors without input echo; hashed and keyed cache keys | Tests search a synthetic secret in Problems, `Debug`, spans, logs and mock messages |
| `cpt-cf-authn-resolver-nfr-bounded-resources` | Bounded memory and load under a token flood | SDK cache | Entry and in-flight limits, single-flight per key, S2S unit budget, jittered backoff | Unit tests on controlled time |
| `cpt-cf-authn-resolver-nfr-issuance-economy` | About one IdP issuance per key and refresh cycle per resolver replica | SDK cache, caching plugin | Refresh by digest; one shared replacement per key in the plugin | Deterministic remote tests counting resolver calls and IdP requests separately |
| `cpt-cf-authn-resolver-nfr-compatibility` | Stable wire and type evolution | SDK models | `#[non_exhaustive]` types with constructors; unknown wire values degrade safely | Golden JSON |
| `cpt-cf-authn-resolver-nfr-transport-security` | Credentials in transit are protected | REST clients, deployment | TLS or a trusted mesh on the AuthN hop; `require_tls` refuses a plaintext endpoint before the body is sent | Remote test with `require_tls: true` |

#### Key ADRs

| ADR ID | Decision Summary |
|--------|-----------------|
| `cpt-cf-authn-resolver-adr-cache-levels` | Results are cached in the SDK remote client and, optionally, in the plugin; not in the resolver, not in the in-process binding, not in `ServiceCredentials`. Only the plugin grants reuse. |

Platform decisions this design builds on:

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
    B -->|remote| S[CachedAuthNResolver] --> R[REST client] -->|internal routes| H[REST surface]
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

Only the plugin knows whether its check can see revocation and what lifetime a token without an expiry has. It states
the policy per result through `CachePolicy` (`NoStore` or `MaxAge(remaining)`). There are no cache tags, no push
invalidation and no cache keys built from request metadata.

**ADRs**: `cpt-cf-authn-resolver-adr-cache-levels`

#### No layer extends a lifetime

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-principle-no-lifetime-extension`

Reuse ends at the earliest of the plugin's `MaxAge`, the SDK's `max_ttl` and the credential's `expires_at`. A result
past its `expires_at` is never handed out, from a cache or from a shared load.

#### Fail closed

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-principle-fail-closed`

A failure never becomes a success, an anonymous context or an "invalid token" verdict. A caller that asked to replace a
token, or asked for a fresh one, never receives the old token because the issuance failed.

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
rollout in which clients learn it before any server sends it. A new request field that changes behaviour is ignored by
an older peer, so such a change (`replace_if_token_sha256` was one) is deployed to the resolver and its consumers together.

#### One attempt per call

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-constraint-single-attempt`

The contract client never retries: `exchange_client_credentials` issues a token at the IdP and is declared
non-idempotent. The SDK never replays a consumer's downstream call either.

#### Client options are not configurable through consumes wiring

- [ ] `p3` - **ID**: `cpt-cf-authn-resolver-constraint-options-wiring`

The generated `consumes` wiring passes only transport tuning to the resolving client, so the cache runs with default
`AuthNClientOptions`; `with_options` is for manual construction and tests. This holds until the framework carries
per-dependency options (issue #6106).

## 3. Technical Architecture

### 3.1 Domain Model

**Technology**: Rust structs with serde and OpenAPI schemas; GTS for the plugin specification.

**Location**: [authn-resolver-sdk/src/models.rs](../authn-resolver-sdk/src/models.rs)

**Core Entities**:

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-entity-wire-models`

| Entity | Description |
|--------|-------------|
| `AuthenticationRequest` | The bearer token (without the `Bearer ` prefix) and `fresh`. |
| `ClientCredentialsRequest` | `client_id`, `client_secret`, optional `ScopeSet`, `fresh`, optional `replace_if_token_sha256`. Absent scopes mean the IdP defaults; an empty list is invalid. |
| `TokenSha256` | SHA-256 over the exact bearer bytes; 43 unpadded base64url characters on the wire, decoded strictly. |
| `AuthenticationOutcome` / `ClientCredentialsOutcome` | `Authenticated` or `Issued` with a result, or `Rejected` with a `Rejection`. Wire tag `outcome`. |
| `RejectionReason` | `invalid`, `expired` for authenticate; `invalid_client`, `invalid_scope`, `unauthorized_client` for exchange. An unknown wire value is still a rejection. |
| `AuthenticationResult` / `ClientCredentialsResult` | `WireSecurityContext`, `CachePolicy`, optional `access_token`. |
| `WireSecurityContext` | Subject, optional subject type, tenant, token scopes, optional `expires_at`. Never the bearer. |
| `CachePolicy` | `NoStore` or `MaxAge(remaining lifetime at response time)`. An unknown wire mode is `NoStore`. |
| `ScopeSet` | A validated, canonical, bounded set of scopes. |
| `AuthNClientOptions` | SDK cache settings for the remote client. |
| `AuthNResolverPluginSpecV1` | GTS plugin specification `gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~`, derived from the base plugin type; instances carry vendor and priority. |

**Relationships and rules**:

- The presented bearer is never sent back. The SDK rebuilds a `SecurityContext` from `WireSecurityContext` and sets its
  bearer. For `authenticate` the bearer is `access_token` when the plugin exchanged the presented credential for
  another one, otherwise the presented token; no current plugin does such an exchange. For
  `exchange_client_credentials` the bearer is the issued `access_token`; a plugin may issue none (the static plugin
  without a configured bearer), and the context then has no bearer.
- A success whose subject or tenant is the nil UUID is unusable: the resolver answers `Internal`, and the SDK refuses it
  before caching.
- `replace_if_token_sha256` takes precedence over `fresh` and is not part of any cache key.
- `expires_at` is the expiry of the credential itself (for a JWT its `exp`; for an issued token the earlier of `exp` and
  the IdP's `expires_in`), independent of `CachePolicy`, and it does not change when a result is reused. It travels in
  the `SecurityContext`, next to the identity and the bearer, so that code that holds only a context can bound a
  lifetime by it: a cache of authorization decisions, a long-lived connection. Today the SDK caches and the plugins
  read it.
- Reading `expires_at`: it is an upper bound, never a reason to keep something that long, so a cache takes the earlier
  of its own TTL and `expires_at`. It is not proof of validity: a token can be revoked earlier, and only validating the
  bearer says that it is accepted. An absent value means "unknown", not "never expires". It is optional because some
  credentials have no expiry or do not reveal it (static tokens, API keys, opaque tokens whose introspection returns no
  `exp`, contexts not built from a token), and it does not cross the binary `x-secctx-bin` header: that codec, owned
  by `toolkit-security`, encodes its own v1 layout, which has no such field.
- `outcome.into_result()` maps `Rejected` to `Unauthenticated` for in-process callers that prefer `?`; that error never
  crosses the network.

### 3.2 Component Model

```mermaid
graph LR
    subgraph Consumer process
        G[Consumer gear] --> SC[ServiceCredentials]
        G --> BA[Bearer adapter]
        SC --> CA[SDK cache]
        BA --> CA
        CA --> RC[REST clients]
    end
    subgraph Resolver process
        RS[REST surface] --> SV[Resolver service]
        SV --> PL[Plugin]
    end
    RC --> RS
    PL --> IDP[IdP]
```

In process the consumer holds `LocalClient` and calls the resolver service directly; the SDK cache and the REST
components are not in the path.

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
`#[toolkit::consumes]` constructs: the SDK cache over the generated directory-resolving client.
`AuthNResolverApiRestClient` targets a fixed endpoint and has no cache. Both call the REST surface once, without
retries, rebuild every remote error from its category and retry hint, so no text written by the peer is forwarded, and
refuse an unusable success.

#### Service credentials

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-component-service-credentials`

Gears that act as themselves share one config section and one call. `ClientCredentialsConfig` carries the client id,
the secret and optional scopes, with variable expansion and validation. `ServiceCredentials` offers
`security_context()` and `refreshed_security_context(&rejected)` over whichever binding of the contract the gear has.
It stores no token: a gear asks for a context every time it needs one, and reuse is left to the caches.

#### Bearer adapter

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-component-bearer-adapter`

ToolKit authenticates tenant requests through `DynBearerAuthenticator` and must not depend on this SDK.
`AuthNResolverBearerAuthenticator` adapts an `Arc<dyn AuthNResolverApi>` to that trait, and
`publish_bearer_authenticator` publishes it into the process-wide ClientHub unless an authenticator is already
configured. Only a `Rejected` outcome becomes "invalid token"; a workload rejection or an unknown outcome never does.

#### Resolver service

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-component-resolver-service`

One place that selects the plugin and guards the contract's invariants for both bindings. It selects the instance of
the configured `vendor` with the lowest priority value from the platform catalogue on first use (a failed selection
is not cached), validates requests, normalises backend errors and refuses a nil identity. `LocalClient` is its
in-process face. The service authenticates nothing itself, it delegates to the plugin, and it caches no results.

#### REST surface

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-component-rest-surface`

The remote AuthN role: two internal routes in front of the resolver service, mounted only with `rest.enabled: true`,
with a per-route body limit, `Cache-Control: no-store` on handler responses and directory advertisement of the
dedicated instance. The caller is identified by its workload credential, never by a user bearer. The routes are served
by a gear-owned `LocalClient` and never proxy to another resolver: a provider wiring that selects REST for the
resolver's own contract is refused at boot.

#### Plugins

- [ ] `p1` - **ID**: `cpt-cf-authn-resolver-component-plugins`

Token formats and IdPs are vendor-specific, so validation and credential exchange live in a plugin that implements
`AuthNResolverPluginBackend`. That trait is a versioned ToolKit backend contract; each plugin binds its backend in
ClientHub under its GTS instance ID, in the resolver's process. Declarative scoped registration is tracked in #6197 and
plugins in a separate process in #6198. A plugin also states the `CachePolicy` of each result and may keep caches of its own; it
needs no background work, because renewal ahead of expiry is driven by the SDK. Rules for plugin authors are in section
4.2. The [OIDC plugin design](../plugins/oidc-authn-plugin/docs/DESIGN.md) covers JWT validation, JWKS and the S2S
token cache; the static and Firebase plugins are described in their READMEs.

#### Test double

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-component-test-double`

Consumers used to carry their own fakes of the contract. `MockAuthNResolver` (feature `test-util`) implements
`AuthNResolverApi` with both operations configured independently, call inspection and redacted diagnostics; an
unconfigured call is an explicit error. `cache::CacheTime` gives tests a controlled clock. None of it ships in
production builds: the SDK builds without the feature.

### 3.3 API Contracts

**Interfaces**: `cpt-cf-authn-resolver-interface-consumer-api`, `cpt-cf-authn-resolver-interface-plugin-backend`,
`cpt-cf-authn-resolver-interface-rest`

- **Technology**: Rust contracts (`#[toolkit::contract]`, version `v1`) and their REST projection.
- **Location**: [authn-resolver-sdk/src/contract.rs](../authn-resolver-sdk/src/contract.rs),
  [authn-resolver-sdk/src/rest.rs](../authn-resolver-sdk/src/rest.rs). Usage is in the
  [SDK README](../authn-resolver-sdk/README.md).

Both operations take a `PlatformSecurityContext` as a plane marker. `authenticate` is a safe read;
`exchange_client_credentials` is a non-idempotent write.

**Endpoints Overview** (base path `/authn-resolver/v1`):

| Method | Path | Description | Stability |
|--------|------|-------------|-----------|
| `POST` | `/authenticate` | `200` with `authenticated` or `rejected` | unstable |
| `POST` | `/exchange-client-credentials` | `200` with `issued` or `rejected` | unstable |

Rules common to both routes:

- **Visibility**: internal; never exposed at the edge. The caller is authenticated by its workload credential
  (`X-ToolKit-Internal-Token`). The token being checked is data in the body; a request that also carries
  `Authorization` is refused with `401 MIXED_CREDENTIALS`.
- **Verb**: `POST` for both, so that no token or secret appears in a URL.
- **Body limit**: `rest.max_body_bytes`, default 64 KiB; above it `413`. With REST enabled it is at least
  32 801 bytes (`MAX_AUTHENTICATION_REQUEST_BYTES`: a 16 KiB token whose every byte escapes, plus the
  envelope), so every bearer the contract accepts fits as the SDK clients encode it. A client that escapes
  non-ASCII as `\uXXXX` spends up to three bytes per token byte (six on a two-byte character), at most
  49 185 bytes, which the default 64 KiB fits.
- **Bearer rule**: a presented token is at most 16 KiB (`MAX_PRESENTED_TOKEN_BYTES`) with no C0 control byte
  (`0x00`-`0x1F`). A token that breaks it is `rejected` (`invalid`) by the resolver before the plugin,
  and by the SDK's REST clients without an RPC (the resolving client before its cache), so consumers see a
  rejection, never a `413` turned into an infrastructure failure.
- **Responses**: JSON on success, RFC 9457 Problems on failure, `Cache-Control: no-store` on every handler response.
- **Retries**: none declared. The resolver never answers with a redirect.

**Error surface.** Canonical categories only; the gear defines no reason codes of its own:

| Status | Category | When |
|--------|----------|------|
| `400` | `InvalidArgument` | Malformed JSON; empty token, client id or secret; the plugin refused the request as invalid |
| `401` | from the workload-authentication middleware | Missing or invalid workload credential; a request that also carries `Authorization` (`MIXED_CREDENTIALS`) |
| `413` | `InvalidArgument` | Body above the limit |
| `415` | `InvalidArgument` | Wrong content type |
| `422` | `InvalidArgument` | Wrong JSON shape or types; empty scopes; malformed `replace_if_token_sha256` |
| `501` | `Unimplemented` | The plugin does not support the operation |
| `503` | `ServiceUnavailable` | No plugin; plugin or IdP unavailable or timed out; IdP `429` or `5xx` |
| `500` | `Internal` | Unusable IdP or plugin success; any other backend category, including `Unauthenticated` |

On the consumer side, a network failure, a missing endpoint or an open circuit breaker is `ServiceUnavailable`; the
consumer's own transport deadline is `DeadlineExceeded` (`504`); an undecodable success or an unknown `outcome` is
`Internal`. A Problem from the resolver is an answer for the client's circuit breaker, not a failure.

Errors are normalised at two boundaries. The resolver service passes `InvalidArgument`, `Unimplemented`,
`ServiceUnavailable` and `Internal` with a neutral message and their retry hint, turns a backend `DeadlineExceeded` into
`ServiceUnavailable`, and turns every other category into `Internal`. The SDK then rebuilds every remote error from its
category and retry hint, because a canonical `401` and a plain-text `401` from an intermediary arrive alike. A `401`
stays `Unauthenticated` for the consumer and means "this workload was not accepted", never "the token is invalid".

The bearer adapter maps `Rejected` to `InvalidToken`, `ServiceUnavailable` and `DeadlineExceeded` to `Unavailable`, and
everything else to `Other` with a fixed text.

### 3.4 Internal Dependencies

| Dependency Gear | Interface Used | Purpose |
|-------------------|----------------|----------|
| types-registry | `PlatformTypesRegistryApi`, GTS publication | Publish the plugin specification; list plugin instances for selection |
| ToolKit security | `SecurityContext`, `PlatformSecurityContext`, bearer authenticator traits | The identity type and the adapter target |
| ToolKit contract and runtime | Contract macros, directory-resolving client, `provides` / `consumes` wiring | Bindings and discovery |
| api-gateway and other consumers | `AuthNResolverApi` | Consume the contract; api-gateway forwards exactly one effective bearer taken from the `SecurityContext` |

Consumers declare `#[toolkit::consumes(contract = authn_resolver_sdk::AuthNResolverApi, from = "authn-resolver")]` and
obtain the client lazily on first use: remote proxies are wired after `init`, so a client taken in `init` works only
with a local provider. api-gateway and orders are deliberate exceptions: they declare `deps = [authn_resolver]`, which
links a local resolver into their binary, and take the client in `init` to fail fast (section 4.5).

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
    alt stored and within every bound
        C-->>G: Authenticated, MaxAge(remaining)
    else miss
        C->>R: POST /authenticate (workload credential)
        R->>P: authenticate
        opt the plugin cannot decide from what it holds
            P->>I: signing keys, introspection or exchange of the credential
            I-->>P: keys or verdict
        end
        P-->>R: outcome + CachePolicy
        R-->>C: 200 outcome
        C-->>G: outcome (stored only if Authenticated and reusable)
    end
```

**Description**: concurrent callers of one token share one call. `Rejected` and errors are never stored. Whether a
validation reaches the IdP is the plugin's matter: a plugin that verifies signed tokens fetches the signing keys and
keeps them, so most validations make no IdP call, while a plugin that introspects opaque tokens asks the IdP each time
unless it caches the verdict.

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
    Note over C: Entry replaced. ServiceUnavailable or DeadlineExceeded keeps<br/>the current entry. A rejection or any other error retires it.
```

**Description**: callers are never held back by a background refresh. Consumers of one resolver replica share the
plugin's replacement.

#### Recovery after a downstream rejection

**ID**: `cpt-cf-authn-resolver-seq-downstream-rejection-recovery`

**Use cases**: `cpt-cf-authn-resolver-usecase-s2s-rejected-downstream`

**Actors**: `cpt-cf-authn-resolver-actor-consumer-gear`, `cpt-cf-authn-resolver-actor-plugin`

```mermaid
sequenceDiagram
    participant G as Consumer gear
    participant S as ServiceCredentials
    participant C as SDK cache, then plugin
    G->>S: refreshed_security_context(rejected)
    S->>C: exchange.replacing(rejected bearer)
    alt a different live token is held
        C-->>S: that token
    else
        C-->>S: newly issued token, or an error
    end
    alt bearer differs from the rejected one
        S-->>G: context (replay the failed call once)
    else
        S-->>G: StillRejected (do not replay)
    end
```

**Description**: the caller replays once, only for a `401` attributable to the bearer of that hop, only the failed call
and within its original deadline. When the replacement carries a different subject or tenant, the caller decides whether
the call still applies before replaying. A different live token comes from the SDK cache when it already holds one
(without a call), otherwise from the plugin.

### 3.7 Database schemas & tables

Not applicable: the gear and its SDK keep no persistent state. Caches are in memory: one SDK cache per consuming gear,
and the plugin's caches per resolver replica.

### 3.8 Deployment Topology

- [ ] `p2` - **ID**: `cpt-cf-authn-resolver-topology-in-process-and-remote`

| Topology | How the consumer gets the client | Caches in the path |
|----------|----------------------------------|--------------------|
| In process | The host runs the resolver gear; ClientHub returns `LocalClient` | Plugin only |
| Remote | The host has no resolver; `consumes` resolves the dedicated resolver through the directory | SDK cache per consuming gear, then the plugin cache of the resolver replica |

- Only a resolver with `rest.enabled: true` serves the routes and is advertised under `authn-resolver`. An embedded
  resolver keeps the default `false`, mounts nothing and is not a directory candidate. The flag is a setting of this
  gear, not a ToolKit convention: ToolKit only lets a gear decide what it mounts (`register_rest`) and whether it is
  advertised (`advertised_in_directory`), and the resolver reads `rest.enabled` in both.
- The request body carries bearer tokens, client secrets and issued tokens. The hop needs TLS with server certificate
  verification or an explicitly trusted mesh. In production every consumer's hop is protected by one of the two:
  the consumer sets `require_tls: true` for `clients.consumes.authn-resolver` (the fixed-endpoint client takes the
  same setting in its `ClientConfig`), or a mesh authenticates both peers, encrypts the hop and blocks direct access
  to the resolver's port. The platform default stays permissive, so the deployment states which one applies.
- A process without a local resolver that serves tenant requests publishes the bearer adapter from the `post_init` of a
  small bridge gear that declares the `consumes`: the only hook after remote proxies are wired and before the auth
  middleware is attached. The bridge gear belongs to the binary's composition; `examples/toolkit/api-contracts` has
  one.

**Why run a dedicated resolver.** Both topologies give a consumer the same contract; the choice is an operator's.

| | In process | Remote (dedicated resolver) |
|---|------------|-----------------------------|
| Fixing or changing the vendor integration | Every host that bundles the plugin is rebuilt, tested and rolled out | A wire-compatible plugin change is rebuilt, tested and rolled out with the resolver alone; consumer binaries carry no plugin dependencies |
| IdP work | Each process keeps its own plugin caches and issues its own S2S tokens | Consumers of a resolver replica share the plugin's caches; with OIDC: discovery, signing keys and S2S issuance |
| Access to the IdP | Every host needs network access to the IdP and the plugin's configuration | Only the resolver does. A consumer still holds its own S2S client credentials |
| Shared cache and controls | None possible: there is no common point | The common point for caching and control, at two levels. The plugin keeps vendor-specific logic: how to cache, throttle or budget for its IdP, in memory or in an external store. The resolver may later add a general result cache of its own, whose store can be external and so shared by all resolver replicas, and an issuance rate limit. Either can be added without changing the contract or the deployment scheme. Today only the plugin's in-memory caches exist (section 4.6) |
| Revoked tokens | Every process would need its own revocation source or its own copy of a revocation list | One place for a revocation check (introspection or a revocation list in the plugin, or later in the resolver) with one view for all consumers. A consumer then lags by at most the `MaxAge` the plugin states, and `fresh` asks again. No shipped plugin checks revocation yet (section 4.2) |
| Cost | The plugin in every binary; a fix means a release of every host | A workload-authenticated hop over TLS on an SDK cache miss; the resolver becomes an availability dependency, and a tenant request fails closed with `503` when it cannot be reached; results are reused within the window the plugin allows |

In process fits one or a few hosts, plugins whose results cannot be reused (`NoStore`) and hosts that must keep
validating when the network to a resolver is down; a plugin may still need the IdP to fetch keys or issue tokens.
Remote fits many hosts behind the same vendor integration. The guarantees a dedicated resolver gives today are per
replica (section 4.3).

## 4. Additional context

### 4.1 SDK cache behaviour

`CachedAuthNResolver` is a decorator; the platform builds it only inside `AuthNResolverApiRestResolvingClient`, the client that
`consumes` builds. Each `consumes` builds its own client, so every gear in a remote process has its own cache. It holds
two independent caches, inbound (`authenticate`) and S2S (`exchange_client_credentials`), with these settings
(`AuthNClientOptions`; see also the [SDK README](../authn-resolver-sdk/README.md#options)):

| Setting | Default | Meaning |
|---------|---------|---------|
| `cache.inbound.max_ttl` | 300 s | Ceiling of the reuse window; `0` turns the inbound cache off |
| `cache.inbound.max_entries` / `max_in_flight` | 10 000 / 256 | Stored results / concurrent loads |
| `cache.s2s.max_ttl` | 1 h | Ceiling of the reuse window; `0` turns the S2S cache off |
| `cache.s2s.max_entries` | 1024 | One budget for stored tokens, running loads and backoff records |
| `cache.s2s.safety_margin` | 30 s | Subtracted from the token's `expires_at` |
| `cache.s2s.min_backoff` / `max_backoff` | 1 s / 60 s | Backoff window after an error or a rejection |
| `cache.s2s.acquisition_timeout` | 30 s | Bound of one load |

**Keys.** Inbound: SHA-256 of the token. S2S: client id, an HMAC of the client secret under a random key drawn when the
cache is built, and the scopes. A new secret is a new key. There is no public invalidation: an entry ends by its
lifetime, by a failure or by a replacement request.

**Reuse lifetime** (the PRD's reuse window).

- Inbound: the earliest of three bounds: the plugin's `MaxAge`; `max_ttl`; `expires_at`.
- S2S: the earliest of three bounds: the plugin's `MaxAge`; `max_ttl`; `expires_at − safety_margin`. The margin applies
  to the expiry only.
- `MaxAge` and `max_ttl` count from the start of the call, so the time a response spent in transit is never added.
  Deadlines are tracked on both the monotonic and the wall clock.
- `NoStore`, or an unknown expiry without `MaxAge`, is not stored. A hit returns `MaxAge(remaining)`.

**Delivery check.** A result past its `expires_at` is never delivered, whether it comes from the cache, from a shared
load or with `NoStore`. Inbound answers `Rejected(expired)` instead; for S2S it counts as a failed load. A live result
whose reuse lifetime ran out in transit is still delivered to the callers of that load.

**Shared loads.** One load per key; a cancelled caller does not cancel it for the others. Waiters that joined before the
policy was known share the result even when it is `NoStore`; the next call loads again. A late response from an older
load never resurrects an entry.

**Kinds of load.**

| Kind | Trigger | Sent to the plugin | Callers meanwhile |
|------|---------|--------------------|-------------------|
| Ordinary | Miss | plain request | wait |
| Background (S2S) | First call past a jittered 70–80% point of the reuse lifetime; no timers | digest of the current token | get the current entry |
| Forced | `fresh` | `fresh` | wait; the current entry is set aside |
| Conditional (S2S) | `.replacing(&token)` | digest of that token | wait, then compare the returned bearer; the current entry is set aside |

- An entry set aside is not served while the load runs: other callers wait for a load. It keeps its unit of the budget
  and gives it up to that load when the budget is full.
- A forced load joins only another forced load, so a `fresh` caller may share the result of a forced load that is
  already running.
- A conditional caller, outside a backoff window, first checks the stored entry: a live token whose digest differs
  from the one it sent is returned without a load. Otherwise it joins a running forced, ordinary or background load,
  or a conditional load with the same digest. If that load returns no bearer, the bearer it asked to replace, or a
  result that cannot be reused, it starts a conditional load of its own. A call that cannot settle in four such steps
  ends with `ServiceUnavailable`. An unconditional caller never takes the result of a conditional load: an ordinary
  miss behind one waits for it to settle and looks again, because a plain load started meanwhile could fetch the token
  being replaced and store it over the replacement; a `fresh` caller starts a forced load. The result of a conditional
  load is delivered as it is, even when the IdP returned the same bytes: the caller compares the bearer, which
  `ServiceCredentials` does, reporting `StillRejected`.
- **No progress.** A background load may return the same bearer, or a token whose reuse deadline is not later than the
  current one. The returned cache policy is applied first (`NoStore` retires the entry); then the next background
  attempt is made no earlier than `min_backoff` from now. This is not failure backoff: other calls are not held back.

**Limits.** Inbound: `max_entries` bounds stored entries and `max_in_flight` bounds loads; with the store full a new key
is still loaded and delivered without storing, and only an exhausted load limit answers `ServiceUnavailable`. S2S: one
budget covers entries, loads and backoff records; when it is exhausted a call that needs a new unit gets
`ServiceUnavailable`, while a live entry is still served. Two consequences of a full budget are accepted: a background
refresh waits (the entry serves until its reuse ends, then the key needs a unit like any miss), and a forced or
conditional load takes the unit of the entry it set aside, so an outage on that load leaves no entry to fall back to.

**Switches and timeouts.** `max_ttl = 0` turns that cache off entirely: inbound stores nothing and also neither shares
concurrent calls of one token nor applies `max_in_flight`; S2S passes every call through, and a conditional call keeps
its digest (sent with `fresh = true`, which the digest takes precedence over), so the plugin still applies
compare-and-refresh. Every S2S load is bounded by
`acquisition_timeout`; past it the answer is `ServiceUnavailable`. A consumer's shorter transport deadline surfaces as
`DeadlineExceeded`; the cache treats the two alike.

**Failures (S2S).** A rejection or an error is never stored as a reusable result. What happens to the stored token
depends on the failure:

- `ServiceUnavailable` or `DeadlineExceeded` keeps a live entry (one still within its reuse lifetime), and puts back
  the entry a forced or conditional load had set aside;
- a rejection, on any kind of load, and any other error retire it.

After either, the key enters a backoff window (the PRD's retry delay): an exponential delay from `min_backoff` to
`max_backoff`. Each window is drawn from `[upper / 2, upper]` with `upper = min(2 × delay, max_backoff)`, never below
`min_backoff`: `[delay, 2 × delay]` until the cap, then `[max_backoff / 2, max_backoff]` (with the defaults, 30–60 s),
and a fixed delay when the two settings are equal. Callers that failed together so retry apart from the first failure
on. The window is measured on the monotonic clock. Inside the window no call for that key reaches the
resolver:

- an ordinary caller is served the live entry, when one was kept;
- every other caller gets the last failure without a load: the same `Rejected`, or, for any error, `ServiceUnavailable`
  with `retry_after`. This includes forced and conditional callers even when a live entry exists: backoff has priority over
  `fresh`, and the conditional shortcut does not apply.

Repeating the last `Rejected` for the length of the window is the only negative caching in the SDK.

Inbound has no backoff: a rejected token is simply not stored.

**Short-lived tokens.** A consumer's reuse lifetime is empty whenever the token it receives has less than `safety_margin`
left. With a 60 s token and the 30 s default, a consumer that receives the token just issued reuses it for 30 s; one
that receives the plugin's cached copy later than that stores nothing, and each of its S2S calls reaches the resolver
with a plain request. A caching plugin answers with its current token until its entry ends (the token's expiry or the plugin's own cache TTL) or the background
refresh of another consumer replaces it. Tokens should live
several times longer than the margin. A floor for this case is deferred (section 4.6).

### 4.2 Rules for plugins

- A plugin that knows the credential's expiry (any JWT-based plugin) returns it as `expires_at`. A plugin that does not
  leaves it absent, never invents one, and then chooses `MaxAge` with particular care.
- A plugin may cache results and need not. `CachePolicy` is its permission for the SDK to reuse a result, independent of
  whether the plugin stores it.
- A plugin without a cache runs the operation on every call that reaches it. In-process consumers have no SDK cache
  today, so an expensive operation (introspection, a token endpoint) should be cached by the plugin. An SDK cache for
  the local binding may be added once the framework carries per-dependency options through `consumes` (issue #6106);
  a plugin cache stays useful then, because it is shared by all consumers of a resolver.
- A caching plugin returns the remaining lifetime on a hit and bypasses its cache for `fresh`.
- **Compare-and-refresh.** For `replace_if_token_sha256` a caching plugin looks up its entry by the full credential key
  (client id, secret, scopes) and compares digests atomically with that lookup: a live token whose digest differs is
  returned; otherwise one replacement is issued, one issuance per key at a time, shared by the requests waiting on it.
  The digest takes precedence over `fresh`.
- **Why a digest.** Both scheduled renewal and recovery after a downstream `401` can identify the token from its bearer
  bytes alone. A digest computed by the consumer avoids sending the live bearer again and works even when the caller
  kept no tag issued by the plugin. An unconditional refresh would make each consumer issue separately; comparing
  digests lets callers that hold the same token share one replacement on a resolver replica.
- A plugin without a cache issues for every request, with or without `fresh` or a digest.
- In the plugin's cache a failed issuance keeps the entry and returns the error; an issued token that fails validation
  or is already expired is such an error (`Internal`; in the OIDC plugin `ServiceUnavailable` when the expiry is found
  at storing or delivery, or the validation keys cannot be fetched). A `Rejected` removes exactly the entry it would have replaced.
  The SDK cache has its own rules for its entry (section 4.1).
- "The IdP said no" is `Rejected`; "the IdP did not answer or answered garbage" is an error. An unsupported operation is
  `Unimplemented`, not a rejection.
- A plugin stores and returns only tokens it has validated.

| Plugin | Inbound policy | Exchange |
|--------|----------------|----------|
| OIDC | `MaxAge` = the smaller of `jwt.authenticate_result_cache_ttl` (default 30 s, at most 300 s) and the time to `exp`. No result cache of its own: the JWT is checked locally on every call | Bounded token cache with compare-and-refresh; `MaxAge(remaining)` up to the earliest of `expires_in`, the JWT `exp` and `s2s_oauth.token_cache.ttl` (default 300 s; `0` stores nothing and answers `NoStore`) |
| Firebase | `NoStore`, `expires_at` from the verified token | `Unimplemented` |
| Static | `NoStore`, expiry unknown | `NoStore` |

**Caching window and revocation window.** `MaxAge` bounds how long a decision is reused; it does not make a plugin see
revocation it cannot see. `fresh` re-runs the check and bypasses result reuse in the SDK and the plugin; it is not an
online revocation check. For a stateless check (a locally validated JWT) a token revoked at the IdP keeps passing
until its `exp`, and the removal of a signing key becomes visible only after the plugin's key refresh plus the reuse
window. For a stateful check the staleness is the freshness of the plugin's source plus the remaining `MaxAge`. The
reuse window adds, for inbound results, at most the result's `MaxAge`; for S2S tokens, at most the plugin's token-cache
lifetime and the SDK ceiling, never past the token's expiry. The numbers per plugin are in the plugin designs.

### 4.3 Guarantees and their limits

With a caching plugin, the consumers of one resolver replica cause about one IdP issuance per key and refresh cycle.
This holds while the replica's replacement stays current and reusable. It is not a bound: an IdP that returns the same
bytes, an ambiguous IdP response, eviction or a restart can add issuances. There is no fleet-wide bound: each replica
has its own plugin cache, and a replica holding an older live token answers a conditional request with its own.

The wire carries no reason for a replacement: the SDK sends a scheduled renewal with `fresh = false` and a recovery
after a downstream `401` with `fresh = true`, and the plugin applies the same digest rule to both. While it issues the
replacement, it still answers plain requests (from other consumers) with the token being replaced. Within one SDK
cache, an ordinary miss waits for a running recovery (section 4.1); an ordinary hit during a background renewal is
served the live entry at once.

### 4.4 Testing approach

- Cache behaviour is tested on controlled time (`CacheTime`), never with sleeps or wall-clock polling. Remote
  acceptance tests wait on declared arrivals at the resolver and the mock IdP and count resolver calls and IdP requests
  separately.
- The same scenarios run through the local and the REST binding and compare the resulting contexts.
- The HTTP status, the Problem and the OpenAPI entry are checked separately for every documented error.
- The e2e suite `testing/e2e/suites/authn_resolver` runs the remote topology with the resolver in its own process.

### 4.5 Known limitations

- **In-process SDK cache.** None; an in-process consumer depends on the plugin's cache. `fresh` and a replacement
  request go straight to the plugin, and nothing renews a token ahead of its expiry: the plugin's token is served
  until its entry in the plugin's cache ends.
- **Per-replica guarantee.** Issuance is shared within one resolver replica only, and there is no issuance rate limit
  (section 4.3).
- **Short-lived tokens.** A token that lives little longer than `safety_margin` is served in a degraded mode
  (section 4.1).
- **Expiry across the binary hop.** A context forwarded through `x-secctx-bin` arrives without `expires_at`, so a
  downstream gear cannot see when the credential expires.
- **Embedded resolver and REST host.** In the standard in-process host runtime, registering an embedded resolver
  requires a REST host even with `rest.enabled: false`. A composition whose only REST-capable gear is the embedded
  resolver does not start without one. The fix belongs to the framework: a per-instance "needs a REST host" method with
  a default.
- **Linked consumers.** The host runtime replays every linked `consumes` registration, registered gear or not. A binary
  that only links a consumer crate gets a readiness dependency on AuthN. The fix belongs to the framework.
- **Gears bound to a local resolver.** api-gateway, orders and mini-chat declare `deps = [authn_resolver]` and so
  always run with a resolver in their own process; they cannot use a remote one until gear ordering is derived from
  `consumes` (section 4.6).
- **Adoption.** No production code uses the replay after a downstream `401` or the bridge gear yet.
- **Callers are authenticated, not authorized.** Any workload that passes workload authentication may call both remote
  routes, for any token and any client id. It can use `authenticate` to check tokens it holds and
  `exchange-client-credentials` to test client credentials against the IdP: the plugin answers `invalid_client`
  precisely, and neither the resolver nor the plugin slows down repeated attempts (the SDK backoff protects only
  callers that use the SDK). The remote role is off by default and its routes are internal; authorization and limits
  per caller are deferred (section 4.6; #6440, #6441).
- **First-party scopes.** The OIDC plugin maps a first-party client to unrestricted scopes on every hop, whatever
  scopes the exchange requested. Its S2S claim mapping may also differ from the inbound one, so the identity returned
  by an exchange equals what the next hop derives from the same token only when the two mappings agree.

### 4.6 Deferred

| Topic | Note |
|-------|------|
| Client options through `consumes`; SDK cache for the local binding; gear ordering derived from `consumes` instead of `deps = [authn_resolver]` | After issue #6106 |
| General result cache in the resolver, shared by all gears | A third cache level, so that plugin authors need not implement caching; the store may be in process or external (for example Redis), and an external one also shares results and S2S tokens between resolver replicas; deliberately not done now because of its implementation complexity (`cpt-cf-authn-resolver-adr-cache-levels`); no contract change needed |
| Issuance rate limit at the resolver | The fleet-wide bound |
| Cold-pod floor for short-lived tokens | SDK only |
| Multi-plugin composition (#6005), trusted client address (#6006), `VerifiedPrincipal` (ADR-0005) | New optional fields; a new outcome needs a client-first rollout |
| Token exchange (RFC 8693): impersonation and delegation, so that a service can call another gear on behalf of its client (#5643, #5972) | Planned as a follow-up; a new contract method, which needs default method bodies in the contract macro |
| Audience zones (epic #6433) | Each token names its recipient zone; inside a zone the bearer is forwarded as today, and a call into another zone first obtains a token for it. Covers a required audience on inbound tokens, the audience of client-credentials tokens, target-specific S2S tokens and token exchange across zones. In v1 neither operation takes a target: `authenticate` validates against the plugin's own settings, and `exchange_client_credentials` returns the token the plugin requests for the gear itself, never a token for another subject or recipient. A target is added through a separately versioned interface that fails before a token is delivered when the resolver or plugin cannot honour it |
| Multi-factor authentication (#2600) | Not designed yet |
| Two-phase migration of `x-secctx-bin` to v2 | Carries `expires_at` across the binary hop |
| RFC 7662 introspection endpoint for external resource servers | A separate exposed adapter over the same contract. `authenticate` is not that endpoint: it returns a mapped platform identity, not token claims |
| Cache metrics (#5523) | Names to be agreed with the observability catalogue |
| Authorization and limits per calling workload (#6440, #6441) | Which workloads may call each remote route and which client ids a workload may exchange, checked before the plugin is called and answered with a workload-level `403` (#6440); a limit on failed exchanges per caller and a bound on concurrent work per resolver replica (#6441). The caller's identity is recorded with each decision (#6430). The same caller identity is the actor of a future token exchange (#6433) |

## 5. Traceability

- **PRD**: [PRD.md](./PRD.md)
- **ADRs**: [ADR/](./ADR/)
- **Platform design**: [docs/arch/authorization/DESIGN.md](../../../../docs/arch/authorization/DESIGN.md)
