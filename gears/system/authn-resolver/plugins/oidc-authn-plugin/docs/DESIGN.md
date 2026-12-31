Created:  2026-04-09 by Virtuozzo International GmbH
Updated:  2026-07-24 by Virtuozzo International GmbH

# Technical Design — OIDC AuthN Resolver Plugin

- [ ] `p3` - **ID**: `cpt-cf-authn-plugin-design-oidc`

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
  - [3.7 Database Schemas & Tables](#37-database-schemas--tables)
  - [3.8 Error Codes Reference](#38-error-codes-reference)
- [4. Additional Context](#4-additional-context)
  - [Non-Applicable Design Domains](#non-applicable-design-domains)
  - [Security Architecture](#security-architecture)
  - [Threat Modeling](#threat-modeling)
  - [Reliability Architecture](#reliability-architecture)
  - [Observability](#observability)
  - [Production Scale](#production-scale)
  - [Testing Architecture](#testing-architecture)
  - [Known Limitations & Technical Debt](#known-limitations--technical-debt)
- [5. Traceability](#5-traceability)

<!-- /toc -->

> **Abbreviation**: AuthN = **Authentication**. Used throughout this document.

## 1. Architecture Overview

### 1.1 Architectural Vision

The OIDC AuthN Resolver Plugin is a vendor-specific implementation of the AuthN Resolver plugin interface that integrates with any OpenID Connect-compliant Identity Provider (IdP) for authentication. It follows the Gears gateway + plugin pattern: the AuthN Resolver gateway gear exposes a minimalist `authenticate()` interface to platform consumers, and the OIDC plugin provides the concrete validation logic behind that interface.

The plugin handles three core responsibilities: (1) **JWT local validation** — verify JWT access tokens using cached JWKS fetched from the IdP's standard OIDC endpoints; (2) **SecurityContext production** — extract claims from validated tokens using vendor-configurable claim mapping (`jwt.claim_mapping`) and map them to the platform's `SecurityContext` structure; (3) **S2S client credentials exchange** — obtain access tokens via the OAuth2 `client_credentials` grant for gear-to-gear communication when no incoming HTTP request exists.

The architecture separates authentication concerns from authorization. The plugin produces a `SecurityContext` containing the authenticated subject identity, tenant binding, and token scopes. Authorization decisions — policy evaluation, tenant-scoped access filtering, barrier enforcement — are handled by downstream AuthZ Resolver and Tenant Resolver gears. The plugin is AuthN-only.

Multi-tenancy is claim-based: each tenant is served by exactly one OIDC issuer, while a single issuer may serve many tenants. Multiple trusted issuers can coexist for deployments that partition tenants across IdP instances. Tenant isolation is achieved via a configurable custom claim (default: `tenant_id`) injected into tokens by the IdP. The plugin extracts this claim and populates `SecurityContext.subject_tenant_id`. This approach scales to 10,000+ tenants per issuer without requiring per-tenant IdP configuration.

#### System Context

```mermaid
C4Context
    title OIDC AuthN Resolver Plugin — System Context

    Person(user, "User", "Platform user")
    Person(dev, "Developer", "API consumer")

    Enterprise_Boundary(platform, "Gears Middleware") {
        System(gateway, "API Gateway", "HTTP entrypoint")
        System(authn, "AuthN Resolver", "Authentication gateway with OIDC plugin")
        System(gears, "Domain Gears", "PEP-protected services")
    }

    System_Ext(idp, "OIDC Identity Provider", "One or more issuers with tenant_id claims")

    Rel(user, gateway, "API requests", "HTTPS + Bearer token")
    Rel(dev, gateway, "API requests", "HTTPS + Bearer token")
    Rel(gateway, authn, "Token validation", "in-process / gRPC")
    Rel(authn, idp, "JWKS, discovery, token endpoint", "HTTPS")
    Rel(gears, authn, "Token validation, S2S exchange", "in-process")
```

### 1.2 Architecture Drivers

#### Functional Drivers

| Requirement | PRD Reference | Design Response |
|-------------|---------------|-----------------|
| JWT token validation | `cpt-cf-authn-plugin-fr-jwt-validation`, `cpt-cf-authn-plugin-fr-non-jwt-rejection`, `cpt-cf-authn-plugin-fr-trusted-issuers`, `cpt-cf-authn-plugin-fr-key-rotation`, `cpt-cf-authn-plugin-fr-audience-validation` | Token Validator component performs JWT-only local validation using cached JWKS from the IdP's standard `jwks_uri` endpoint. It rejects non-JWT token formats, enforces trusted issuer and optional audience policy, supports RS256 and ES256 algorithms, and force-refreshes JWKS when a presented `kid` is not cached. |
| Claim extraction and tenant isolation | `cpt-cf-authn-plugin-fr-claim-mapping`, `cpt-cf-authn-plugin-fr-tenant-claim` | Claim Mapper component extracts `sub`, configurable `tenant_id`, and optional `subject_type` claims from validated tokens. `tenant_id` is required — tokens without it are rejected. |
| OIDC auto-configuration | `cpt-cf-authn-plugin-fr-oidc-discovery`, `cpt-cf-authn-plugin-fr-jwks-caching` | OIDC Discovery component fetches and caches the IdP's `.well-known/openid-configuration` to resolve `jwks_uri` and `token_endpoint` dynamically. |
| First-party vs third-party app detection | `cpt-cf-authn-plugin-fr-first-party-detection` | Claim Mapper checks `client_id`/`azp` against a configured first-party clients list. First-party apps receive unrestricted scopes (`["*"]`); third-party apps receive only their granted scopes. |
| S2S client credentials exchange | `cpt-cf-authn-plugin-fr-s2s-exchange`, `cpt-cf-authn-plugin-fr-s2s-caching`, `cpt-cf-authn-plugin-fr-s2s-default-subject-type` | Token Client component implements OAuth2 `client_credentials` grant (RFC 6749 §4.4) for service-to-service authentication, with token caching, IdP endpoint resolution, and configured default `subject_type` fallback when the token omits that claim. |
| Plugin discovery and registration | `cpt-cf-authn-plugin-fr-clienthub-registration` | Plugin registers with Gears ClientHub using GTS schema identity for vendor-based selection and priority-based fallback. |
| Resilience & timeouts | `cpt-cf-authn-plugin-fr-request-timeout`, `cpt-cf-authn-plugin-fr-retry-policy`, `cpt-cf-authn-plugin-fr-circuit-breaker` | HTTP Client component applies `http_client.request_timeout` per attempt and retries transient failures (connection errors, 5xx, 429) with exponential backoff + jitter per `retry_policy`. Circuit Breaker component keys state by outbound HTTP host and honors the global `circuit_breaker.enabled` toggle. Retries run **inside** the breaker call so one logical operation equals one breaker attempt; the HTTP client's own retry is disabled, so the plugin's retry loop is the only one. The request timeout covers the response body as well as the headers. Redirects are followed only within the same origin. TLS trusts the OS store plus `custom_ca_certificate_paths`; outbound connections honour `HTTPS_PROXY` / `NO_PROXY`. |

#### NFR Allocation

| NFR ID | NFR Summary | Allocated To | Design Response | Verification Approach |
|--------|-------------|--------------|-----------------|----------------------|
| `cpt-cf-authn-plugin-nfr-jwt-latency` | JWT local validation p95 ≤ 5ms | Token Validator + JWKS Cache | Local cryptographic verification with in-memory JWKS cache; no network call on cache hit. | Load test: p95 latency with warm cache at 10K rps |
| `cpt-cf-authn-plugin-nfr-availability` | Plugin availability ≥ 99.99% | HTTP Client + Circuit Breaker + JWKS Cache (satisfies `cpt-cf-authn-plugin-fr-request-timeout`, `cpt-cf-authn-plugin-fr-retry-policy`, `cpt-cf-authn-plugin-fr-circuit-breaker`) | Stale-while-revalidate JWKS caching; bounded retry for transient failures (network, 5xx, 429); per-host circuit breaker (globally toggleable) prevents cascade failure when one IdP host is degraded while other hosts remain reachable. | Chaos test: IdP unavailability with cached JWKS + per-host breaker trip isolation + retry-exhaustion behavior |
| `cpt-cf-authn-plugin-nfr-fail-closed` | No authentication bypass on failure | All components | Every failure path answers `Rejected` or a `CanonicalError` (`ServiceUnavailable`, `Internal`) — never a default-allow. | Unit tests: every failure produces a rejection or an error |
| `cpt-cf-authn-plugin-nfr-tenant-isolation` | Zero cross-tenant data leaks via AuthN | Claim Mapper | `tenant_id` claim is required; tokens without it are rejected with `Rejected(invalid)` (missing tenant_id). | Unit + integration tests: missing claim → 401 |
| `cpt-cf-authn-plugin-nfr-s2s-latency` | S2S exchange p95 ≤ 500ms | Token Client + Token Cache | Token cache keyed by `client_id + normalized_scopes + credential_fingerprint` avoids repeated IdP round-trips without reusing the wrong token variant; cache hit is sub-millisecond. | Load test: S2S exchange latency with warm and cold cache |
| `cpt-cf-authn-plugin-nfr-security` | Tokens never logged or persisted | All components | Bearer tokens wrapped in `SecretString`; excluded from `Debug`/logs. No raw tokens or raw secrets are used as cache keys (JWKS cached by issuer URL, S2S results cached by `client_id + normalized_scopes + credential_fingerprint`). | Code review + audit: grep for token logging |

#### Key ADRs

| Decision Area | Adopted Approach | ADR |
|---------------|-----------------|-----|
| AuthN/AuthZ separation | Separate AuthN Resolver (token validation, identity extraction) from AuthZ Resolver (policy evaluation, access decisions). AuthN produces `SecurityContext`; AuthZ consumes it. | [ADR 0002 — Split AuthN and AuthZ Resolvers](../../../../../../docs/arch/authorization/ADR/0002-split-authn-authz-resolvers.md) |
| Minimalist gateway interface | Single `authenticate(bearer_token)` method. Plugin decides validation strategy internally. Keeps the contract simple, testable, and IdP-agnostic. | [ADR 0003 — AuthN Resolver Minimalist Interface](../../../../../../docs/arch/authorization/ADR/0003-authn-resolver-minimalist-interface.md) |

### 1.3 Architecture Layers

- [ ] `p3` - **ID**: `cpt-cf-authn-plugin-tech-stack`

| Layer | Responsibility | Technology |
|-------|---------------|------------|
| SDK | Public contract (`AuthNResolverApi`), plugin contract (`AuthNResolverPluginBackend`), transport-agnostic models, rejections | Rust traits + ClientHub registration (provided by `authn-resolver-sdk`) |
| Gateway | Plugin resolution, vendor selection, request delegation | Rust gear (provided by `authn-resolver`) |
| Plugin (OIDC) | JWT validation, OIDC discovery, claim mapping, S2S exchange, caching | Rust + `jsonwebtoken` + HTTP client (this gear) |

**Technology Risks**:

| Risk | Impact | Mitigation |
|------|--------|-----------|
| CVE in `jsonwebtoken` crate | Signature verification bypass — full authentication compromise | `cargo-audit` in CI; pin to reviewed crate versions; monitor RustSec advisories |
| Algorithm support drift between crate and IdP | Tokens signed with unsupported algorithm are rejected | Restrict `jwt.supported_algorithms` config to intersection of crate-supported and IdP-configured algorithms; test on IdP upgrades |

## 2. Principles & Constraints

### 2.1 Design Principles

#### IdP-Agnostic via OIDC Standards

- [x] `p2` - **ID**: `cpt-cf-authn-plugin-principle-idp-agnostic`

The plugin relies exclusively on OIDC/OAuth2 standard protocols for all IdP interactions: OIDC Discovery (`.well-known/openid-configuration`), JWKS endpoint for signing keys, and the OAuth2 `token_endpoint` for S2S credential exchange. No IdP vendor-specific APIs, admin endpoints, or proprietary extensions are used. Any OIDC-compliant IdP can serve as the platform identity provider without plugin code changes — only configuration changes (issuer URL, audience, claim mappings).

**ADRs**: Follows OIDC/OAuth2 standards (RFC 7519, RFC 7517, RFC 6749, OpenID Connect Discovery 1.0) — no standalone ADR required.

#### Fail-Closed Authentication

- [x] `p2` - **ID**: `cpt-cf-authn-plugin-principle-fail-closed`

Every failure path produces a rejection (`Rejected`) or an error (`ServiceUnavailable`, `Internal`). The plugin never returns a default-allow, never falls back to anonymous access, and never degrades to a weaker authentication mode. If the IdP is unreachable and no cached JWKS exists, authenticate requests are rejected with `ServiceUnavailable`; S2S exchanges whose required IdP call cannot complete also fail with `ServiceUnavailable`. Invalid tokens are `Rejected(invalid | expired)`; invalid S2S credentials are `Rejected(invalid_client | invalid_scope | unauthorized_client)`, and non-transient token acquisition contract errors fail with `Internal`.

**ADRs**: Security-first principle — no standalone ADR required; enforced via NFR `cpt-cf-authn-plugin-nfr-fail-closed`.

#### JWT-First Validation

- [x] `p2` - **ID**: `cpt-cf-authn-plugin-principle-jwt-first`

JWT local validation is the primary and default authentication path. JWTs are validated locally using cached JWKS — no IdP network call is required for the common case. This provides sub-millisecond validation latency and eliminates the IdP as a per-request bottleneck. Opaque token introspection is explicitly out of scope for this plugin; tokens that are not valid JWTs are rejected.

**Reference**: This DESIGN is the authoritative OIDC AuthN plugin design and defines JWT-first validation as the default mode.

#### Claim-Based Tenant Isolation

- [x] `p2` - **ID**: `cpt-cf-authn-plugin-principle-claim-tenant-isolation`

Tenant identity is carried as a custom claim in every access token. The claim name is vendor-configurable via `jwt.claim_mapping.subject_tenant_id` (e.g., `"tenant_id"`, `"org_id"`, `"account_id"`). The plugin extracts this claim and populates `SecurityContext.subject_tenant_id`. Since the `SecurityContext` builder requires `subject_tenant_id`, tokens without this claim are `Rejected(invalid)`. The plugin does not enforce tenant access boundaries — it provides the tenant identity; downstream AuthZ Resolver and Tenant Resolver enforce isolation. This design supports claim-based multi-tenancy scaling to 10,000+ tenants per issuer.

**ADRs**: Design principle — no standalone ADR; rationale documented in PRD §1.2 and this section.

#### Minimalist Gateway Interface

- [x] `p2` - **ID**: `cpt-cf-authn-plugin-principle-minimalist-interface`

The gateway exposes a single `authenticate(bearer_token)` method and a single `exchange_client_credentials(request)` method. Plugin-internal complexity (JWKS caching, key rotation, discovery, claim mapping) is hidden from consumers. This keeps the contract simple, easy to mock in tests, and decoupled from IdP-specific details.

**ADRs**: Gears ADR 0003 — AuthN Resolver Minimalist Interface

**Principle conflict resolution**: No conflicts exist among the current five principles. JWT-First and Fail-Closed are complementary — JWT-First defines the happy path optimization, Fail-Closed defines the error behavior. If future design decisions create tension, Fail-Closed takes precedence as the foundational security commitment.

### 2.2 Constraints

#### OIDC/OAuth2 Standards Compliance

- [x] `p2` - **ID**: `cpt-cf-authn-plugin-constraint-oidc-standards`

The plugin implements: JWT validation per RFC 7519, OIDC Discovery per OpenID Connect Discovery 1.0, JWKS per RFC 7517, and OAuth2 `client_credentials` grant per RFC 6749 §4.4. All IdP interactions use standard OIDC endpoints discovered from `.well-known/openid-configuration`. No vendor-specific extensions are required.

**ADRs**: Constrained by OIDC/OAuth2 RFCs — no standalone ADR required.

#### SecurityContext Contract

- [x] `p2` - **ID**: `cpt-cf-authn-plugin-constraint-security-context`

The plugin produces a `SecurityContext` (defined in `toolkit-security`) with fields: `subject_id` (Uuid, from `sub` claim), `subject_tenant_id` (Uuid, from configurable tenant claim), `subject_type` (optional String, from configurable claim), `token_scopes` (Vec<String>), and `bearer_token` (optional SecretString). All fields must conform to the platform `SecurityContext` builder contract. `subject_id` and `subject_tenant_id` are required — build fails without them.

**ADRs**: Platform contract — defined in `toolkit-security`; no standalone ADR required.

#### GTS Plugin Identity

- [x] `p2` - **ID**: `cpt-cf-authn-plugin-constraint-gts-identity`

The plugin is identified by a chained GTS schema ID: `gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~`. The OIDC plugin instance is registered with vendor key `"constructorfabric"` via `AuthNResolverPluginSpecV1::gts_make_instance_id(...)`. This identity is used for ClientHub registration and vendor-based plugin selection.

**ADRs**: Platform convention — GTS schema identity defined by ToolKit plugin framework.

#### ClientHub Registration

- [x] `p2` - **ID**: `cpt-cf-authn-plugin-constraint-clienthub`

The plugin registers `dyn AuthNResolverPluginBackend` with Gears ClientHub under `ClientScope::gts_id(<instance id>)`, the full GTS instance ID of its plugin instance (`AuthNResolverPluginSpecV1::gts_make_instance_id(..)`). The schema ID only lists candidate instances; registering under it would make the backend undiscoverable and collide with other instances. The gateway resolves the active plugin at runtime via ClientHub lookup, supporting vendor-based explicit selection and priority-based fallback when multiple plugins are registered.

**ADRs**: Platform convention — ClientHub registration defined by ToolKit plugin framework.

#### No Opaque Token Support

- [x] `p2` - **ID**: `cpt-cf-authn-plugin-constraint-no-opaque-tokens`

This plugin validates only JWT access tokens. Opaque tokens (non-JWT bearer tokens) are rejected with `Rejected(invalid)` (unsupported token format). Token introspection (RFC 7662) is not implemented. If opaque token support is needed in the future, it should be added as a separate plugin or as a configurable extension to this plugin.

**Reference**: JWT-only validation scope is defined in this DESIGN; opaque token introspection is intentionally excluded.

#### No AuthZ Evaluation

- [x] `p2` - **ID**: `cpt-cf-authn-plugin-constraint-no-authz`

The plugin does not evaluate allow/deny decisions, interpret authorization policies, or generate SQL predicates for tenant scoping. These responsibilities belong to AuthZ Resolver, Tenant Resolver, and the Gears middleware respectively. The plugin's output (`SecurityContext`) is input to the AuthZ pipeline.

**ADRs**: [ADR 0002: Split AuthN and AuthZ Resolvers](../../../../../../docs/arch/authorization/ADR/0002-split-authn-authz-resolvers.md).

#### Platform Versioning Policy

- [x] `p2` - **ID**: `cpt-cf-authn-plugin-constraint-versioning`

The SDK contracts (`AuthNResolverApi`, `AuthNResolverPluginBackend`) are stable interfaces — breaking changes require a new major version with a documented migration path. Within a version, only additive changes are permitted (new optional fields; the models are `#[non_exhaustive]`). Adding a method breaks every implementation: `#[toolkit::contract]` emits no default bodies.

**ADRs**: Platform convention — SDK stability policy defined at project level.

#### Vendor and Licensing

- [x] `p2` - **ID**: `cpt-cf-authn-plugin-constraint-vendor-licensing`

The plugin uses only platform-approved open-source dependencies. No proprietary or copyleft-licensed dependencies are introduced. The `jsonwebtoken` crate (MIT) is the primary JWT validation library; outbound HTTP uses the platform `toolkit-http` client and the circuit breaker uses `toolkit-resilience` (both Apache-2.0, in this repository).

**ADRs**: Platform convention — dependency licensing policy defined at project level.

#### Resource Constraints

Resource constraints (team size, timeline) are not applicable at gear level — tracked at project level. Regulatory constraints (token handling, PII in claims) are addressed in the Security Architecture section.

#### Legacy System Integration

- [x] `p2` - **ID**: `cpt-cf-authn-plugin-constraint-legacy-integration`

Legacy system integration is handled through the pluggable AuthN Resolver plugin interface. Organizations with non-OIDC identity systems can implement their own `AuthNResolverPluginBackend` without changes to the gateway or consuming gears.

**ADRs**: [ADR 0003: AuthN Resolver Minimalist Interface](../../../../../../docs/arch/authorization/ADR/0003-authn-resolver-minimalist-interface.md) — plugin interface enables custom implementations.

## 3. Technical Architecture

### 3.1 Domain Model

**Technology**: Rust structs (`toolkit-security` for `SecurityContext`, `authn-resolver-sdk` for SDK models)

**Location**: [`authn-resolver-sdk/src/models.rs`](../../../authn-resolver-sdk/src/models.rs) (SDK models), [`toolkit-security/src/context.rs`](../../../../../../libs/toolkit-security/src/context.rs) (SecurityContext)

**Core Entities**:

| Entity | Description | Schema |
|--------|-------------|--------|
| `AuthenticationResult` | A successful authentication: the validated identity (`WireSecurityContext`), an optional `access_token`, and the `CachePolicy` saying how long it may be reused. `AuthenticationOutcome` is `Authenticated(AuthenticationResult)` or `Rejected(Rejection)`. | `authn-resolver-sdk` models |
| `SecurityContext` | Platform-wide identity context: `subject_id`, `subject_type`, `subject_tenant_id`, `token_scopes`, `bearer_token`. Built by the AuthN plugin, consumed by all downstream gears. | `toolkit-security` |
| `ClientCredentialsRequest` | Request to exchange OAuth2 client credentials for an access token and its `SecurityContext`. Contains `client_id`, `client_secret` (secret), optional `scopes` (`ScopeSet`), `fresh`, and an optional `replace_if_token_sha256` (the SHA-256 digest of a token to replace: compare-and-refresh). `ClientCredentialsOutcome` is `Issued(ClientCredentialsResult)` or `Rejected(Rejection)`. | `authn-resolver-sdk` models |
| `Rejection` | A refused credential: `RejectionReason` `invalid`, `expired`, `invalid_client`, `invalid_scope`, `unauthorized_client` (`unknown` for a reason added later). An answer, not an error. | `authn-resolver-sdk` error |

**Relationships**:
- `AuthenticationResult` → `SecurityContext`: One-to-one. Every successful authentication produces exactly one `SecurityContext`, whose bearer is the `access_token` when present, otherwise the presented token.
- `AuthNResolverApi` → `AuthNResolverPluginBackend`: The gateway delegates to the active plugin. One gateway, one or more registered plugins, one active plugin selected at runtime.
- `ClientCredentialsRequest` → `ClientCredentialsResult`: S2S exchange consumes a request and produces the issued token and its `SecurityContext`, validated through the same pipeline as bearer token authentication.

#### Entity: SecurityContext (Fields)

| Field | Type | Required | Source Claim (configurable) | Description |
|-------|------|----------|---------------------------|-------------|
| `subject_id` | `Uuid` | Yes | `jwt.claim_mapping.subject_id` (default: `"sub"`) | Subject identifier — parsed from claim as `Uuid` (RFC 4122); authentication fails with `Rejected(invalid)` (invalid subject id) if missing or not a valid UUID. |
| `subject_type` | `Option<String>` | No | `jwt.claim_mapping.subject_type` (no default) | Subject type (e.g., `"user"`, `"service_account"`, GTS type ID). `None` when claim is absent or mapping not configured. |
| `subject_tenant_id` | `Uuid` | Yes (builder requires it) | `jwt.claim_mapping.subject_tenant_id` (no default; vendor-specific) | Subject's home tenant. The `SecurityContext` builder requires this field; if the claim is absent the plugin answers `Rejected(invalid)`. Vendors configure the claim name (e.g., `"tenant_id"`, `"org_id"`, `"account_id"`). |
| `token_scopes` | `Vec<String>` | Yes | `jwt.claim_mapping.token_scopes` (default: `"scope"`) | Capability restrictions. Extracted from space-separated claim value. First-party override: `["*"]` when `client_id`/`azp` matches `jwt.first_party_clients`. Empty when claim is absent. |
| `bearer_token` | `Option<SecretString>` | No | N/A (original from `Authorization` header) | Original bearer token for PDP forwarding. Wrapped in `SecretString`; never logged or persisted. |

#### Failures (`CanonicalError`)

A rejected credential is an answer (`Rejected`), never an error. A `CanonicalError` means the call failed:

| Category | When |
|----------|------|
| `ServiceUnavailable` | The IdP or a dependency is temporarily unavailable (circuit breaker open, JWKS/discovery/token endpoint outage, token endpoint `429`/`5xx`), or no plugin is available |
| `Unimplemented` | The plugin does not support the operation |
| `InvalidArgument` | An empty token, client id or secret (refused by the resolver before the plugin) |
| `Internal` | Configuration error, unexpected state, a token-endpoint error that is not a rejection, an unusable issued token |

The resolver passes only these categories from a plugin, with a neutral message; a plugin `DeadlineExceeded` becomes `ServiceUnavailable`, anything else `Internal`.

### 3.2 Component Model

```mermaid
C4Container
    title OIDC AuthN Plugin — Container View

    System_Boundary(authn_resolver, "AuthN Resolver") {
        Container(gateway_api, "Gateway API", "Rust", "Unified AuthN interface (AuthNResolverApi)")
        Container(plugin, "OIDC Plugin", "Rust", "OIDC-specific implementation (AuthNResolverPluginBackend)")

        Container(jwks_cache, "JWKS Cache", "In-memory", "Cached signing keys per issuer")
        Container(discovery_cache, "Discovery Cache", "In-memory", "Cached OIDC configurations")
        Container(token_cache, "Token Cache", "In-memory", "Cached S2S access tokens")
    }

    System_Ext(idp, "OIDC IdP", "Identity Provider")

    Rel(gateway_api, plugin, "delegates", "function call")
    Rel(plugin, jwks_cache, "lookup/store")
    Rel(plugin, discovery_cache, "lookup/store")
    Rel(plugin, token_cache, "lookup/store")
    Rel(plugin, idp, "JWKS fetch", "GET {jwks_uri}")
    Rel(plugin, idp, "Discovery", "GET {issuer}/.well-known/openid-configuration")
    Rel(plugin, idp, "Token exchange", "POST {token_endpoint}")
```

```mermaid
C4Component
    title OIDC Plugin — Internal Components

    Container_Boundary(plugin, "OIDC Plugin") {
        Component(validator, "Token Validator", "Validates JWT signatures and claims")
        Component(mapper, "Claim Mapper", "Maps OIDC claims to SecurityContext")
        Component(discovery, "OIDC Discovery", "Fetches and caches OIDC configuration")
        Component(token_client, "Token Client (S2S)", "OAuth2 client_credentials exchange")
        Component(http_client, "HTTP Client", "request_timeout + retry (exp backoff + jitter)")
        Component(circuit_breaker, "Circuit Breaker", "Per-host; prevents cascade failure on IdP degradation")
        Component(config, "Configuration", "Plugin settings, trusted issuers, claim mappings")
    }

    Rel(validator, discovery, "get JWKS URI / JWKS")
    Rel(validator, mapper, "extract claims")
    Rel(token_client, discovery, "get token endpoint")
    Rel(token_client, validator, "validate obtained JWT")
    Rel(token_client, mapper, "map claims")
    Rel(discovery, http_client, "outbound IdP calls")
    Rel(token_client, http_client, "outbound IdP calls")
    Rel(http_client, circuit_breaker, "wrapped by (per-host)")
```

#### Token Validator

- [x] `p2` - **ID**: `cpt-cf-authn-plugin-component-token-validator`

##### Why this component exists

Provides local JWT validation without per-request IdP network calls. This is the performance-critical path — every authenticated API request flows through this component.

##### Responsibility scope

- Detect token format (JWT vs non-JWT)
- Decode JWT header (unverified) to extract `iss` and `kid`
- Verify issuer against configured trusted issuers allowlist
- Lookup JWKS from cache (fetch from IdP via OIDC Discovery on miss)
- Enforce the issuer's JOSE `typ`, when the matched entry pins one
- Find signing key by `kid` and algorithm (refresh JWKS on unknown `kid` for key rotation)
- Verify JWT signature (RS256/ES256)
- Validate `iss`, `exp`, `nbf`, `iat` and `aud` claims
- Validate required custom claims are present (e.g., `tenant_id`)
- Delegate claim extraction to Claim Mapper

##### Responsibility boundaries

Does not perform opaque token introspection. Does not evaluate authorization policies. Does not cache validated tokens itself (stateless per request): each success states how long it may be reused (`CachePolicy::MaxAge` = `min(jwt.authenticate_result_cache_ttl, exp − now)` from the start of validation, `no-store` for `0s`), which the SDK cache honours for out-of-process consumers. Does not manage token lifecycle (issuance, refresh, revocation).

##### Related components (by ID)

- `cpt-cf-authn-plugin-component-oidc-discovery` — depends on: JWKS URI resolution, JWKS fetching
- `cpt-cf-authn-plugin-component-claim-mapper` — calls: claim extraction after signature verification

**Configuration**:

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `jwt.supported_algorithms` | string[] | `["RS256", "ES256"]` | Supported JWT signing algorithms. `none` is never accepted — configuration validation rejects it even if explicitly listed. |
| `jwt.authenticate_result_cache_ttl` | duration | `30s` | Maximum reuse from validation start for successful checks (bounded by `exp`) and rejections of expired JWTs or unsupported token formats. All other rejections use `NoStore` because keys or validity can change. At most `300s`; `0s` reports `no-store`. Reuse does not extend a token's validity: revocation before `exp` is up to the IdP. |
| `jwt.clock_skew_leeway` | duration | `60s` | Tolerated clock drift between the IdP and the platform. A token whose `nbf` or `iat` lies up to this far in the future is accepted. A token past its `exp` is `Rejected(expired)` even inside the leeway: the leeway only keeps the signature check from failing first. At most `300s`; a trusted issuer entry may override it. |
| `jwt.require_audience` | boolean | `false` | Whether `aud` claim is required. When `false`, missing `aud` passes; when `true`, missing `aud` → `Rejected(invalid)`. A trusted issuer entry with its own `expected_audience` requires `aud` for that issuer regardless. The plugin logs a warning at startup when neither `require_audience` nor `expected_audience` is set. Production deployments should require an audience (epic #6433). |
| `jwt.expected_audience` | string[] | — | Accepted audience values. Supports `*` as a substring wildcard (e.g., `https://*.example.com`). No other wildcards (`?`, `**`) are supported. If present and JWT has `aud`, at least one `aud` value must match at least one pattern; non-string entries of an `aud` array are ignored. A trusted issuer entry may override the list. |
| `jwt.trusted_issuers` | array | — | Ordered trusted issuer entries. Entries are evaluated top-to-bottom, and the first match wins. Each entry must define exactly one of `issuer` or `issuer_pattern`, and optional `discovery_url`. If `discovery_url` is omitted, the matched token `iss` value is used as the discovery base URL. If `discovery_url` contains `{issuer}`, the placeholder is replaced with the actual `iss` value from the token after the entry is matched. |

**Trusted issuer entry format**:

```yaml
trusted_issuers:
  - issuer_pattern: '^https://keycloak\.base\.url/realms/[^/]+$'
    discovery_url: "{issuer}"

  - issuer: "https://idp.corp.example.com"
```

An entry may also override, for the issuers it matches, `expected_audience` (then `aud` is required for them), `jose_typ` (the required JOSE `typ` header, compared case-insensitively; `typ` is not checked when absent) and `clock_skew_leeway_secs` (at most 300).

> **Tenant ownership is not checked.** The plugin takes `subject_tenant_id` from a claim and does not verify that the issuer owns that tenant. With an `issuer_pattern` that matches one Keycloak realm per customer, an administrator of any matching realm can issue a token for another customer's tenant, and it passes. Use a pattern, or several exact issuers with separate administrators, only when the tenant claim is set by a mapper the platform controls and realm administrators cannot change, or when the platform administers every matching realm. Binding tenants to issuers is tracked in #6439.

**Operations**:

| Operation | Input | Output | Key Behavior |
|-----------|-------|--------|-------------|
| `validate_jwt` | `bearer_token: string` | `AuthenticationResult` | 1. Reject non-JWT tokens (not three base64url segments). 2. Decode the header (unverified): `alg`, `kid`, `typ`. Reject an `alg` outside `jwt.supported_algorithms` (`none` is never accepted). 3. Read `iss` from the payload (unverified). 4. Match `iss` against `jwt.trusted_issuers` in declaration order (`issuer` = exact match, `issuer_pattern` = regex match); the first matching entry wins and supplies the effective audience, `typ` and leeway. 5. If the entry pins `jose_typ`, require the header `typ` to match. 6. Resolve the discovery base URL from the matched entry (`discovery_url` with `{issuer}` placeholder resolved if present, otherwise the actual token `iss`). Discovery requires the document's `issuer` to equal the token `iss`; the discovery, `jwks_uri` and `token_endpoint` URLs must be `https`. 7. Find the key by `kid` whose JWK `alg`, when present, agrees with the header `alg` (refresh JWKS on unknown `kid` for key rotation). 8. Verify the signature, `iss` again, `exp` and `nbf` with the leeway, and the presence of `aud` when required. 9. Reject an `iat` further in the future than the leeway. 10. If `aud` is present and an expected audience is configured, require a match. 11. Reject a token past its `exp` as `Rejected(expired)`, even inside the leeway. 12. Validate `jwt.required_claims` present. 13. Delegate to Claim Mapper with `jwt.claim_mapping` → `SecurityContext`. |

#### Claim Mapper

- [x] `p2` - **ID**: `cpt-cf-authn-plugin-component-claim-mapper`

##### Why this component exists

Translates IdP-specific JWT claims into the platform's `SecurityContext` structure. Isolates claim mapping logic from validation logic, making it easy to adapt to different IdP claim formats via configuration.

##### Responsibility scope

- Extract claim at `jwt.claim_mapping.subject_id` (default: `"sub"`) → parse as `Uuid` → `subject_id`
- Extract claim at `jwt.claim_mapping.subject_tenant_id` (vendor-configured) → `subject_tenant_id`
- Extract claim at `jwt.claim_mapping.subject_type` (vendor-configured, optional) → `subject_type`
- Extract claim at `jwt.claim_mapping.token_scopes` (default: `"scope"`) → split on spaces → `token_scopes`
- Detect first-party vs third-party app via `client_id`/`azp` against `jwt.first_party_clients` list
- Override `token_scopes` to `["*"]` for first-party apps

##### Responsibility boundaries

Does not validate JWT signatures. Does not fetch JWKS or interact with the IdP. Does not enforce authorization policies.

##### Related components (by ID)

- `cpt-cf-authn-plugin-component-token-validator` — called by: after JWT validation
- `cpt-cf-authn-plugin-component-token-client-s2s` — called by: after S2S token validation

**Configuration** (authoritative in this DESIGN):

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `jwt.claim_mapping.subject_id` | string | `"sub"` | Claim name for subject identifier |
| `jwt.claim_mapping.subject_type` | string | — (vendor-specific, no default) | Claim name for subject type (e.g., `"user_type"`, `"sub_type"`) |
| `jwt.claim_mapping.subject_tenant_id` | string | — (vendor-specific, e.g., `"tenant_id"`, `"org_id"`, `"account_id"`) | Claim name for subject's tenant ID |
| `jwt.claim_mapping.token_scopes` | string | `"scope"` | Claim name for token scopes (can be `"permissions"`, `"scp"`) |
| `jwt.first_party_clients` | string[] | — | Client IDs considered first-party (platform extension — not in Gears reference) |
| `jwt.required_claims` | string[] | — | Additional claims that must be present beyond the always-required `subject_id` and `subject_tenant_id`. Tokens missing any listed claim are rejected with `Rejected(invalid)` (missing {claim}). |

**Operations**:

| Operation | Input | Output | Key Behavior |
|-----------|-------|--------|-------------|
| `map_claims` | token claims (map) | `SecurityContext` | 1. Extract claim at `jwt.claim_mapping.subject_id` → parse as `Uuid` → `subject_id`. Reject if missing or not valid UUID. 2. Extract claim at `jwt.claim_mapping.subject_tenant_id` → `subject_tenant_id`. Reject with `Rejected(invalid)` (missing tenant_id) if absent — this is unconditional regardless of `jwt.required_claims`. 3. Validate any additional claims listed in `jwt.required_claims` are present; reject with `Rejected(invalid)` (missing {claim}) if absent. 4. Extract claim at `jwt.claim_mapping.subject_type` if present → `subject_type` (`None` when absent). 5. Extract claim at `jwt.claim_mapping.token_scopes` → split on spaces → `token_scopes`. 6. If `jwt.first_party_clients` configured: detect first-party via `client_id`/`azp` → override `token_scopes` to `["*"]` for first-party apps. |

#### OIDC Discovery

- [x] `p2` - **ID**: `cpt-cf-authn-plugin-component-oidc-discovery`

##### Why this component exists

Auto-configures IdP endpoints by fetching the standard `.well-known/openid-configuration` document. Eliminates the need to manually configure `jwks_uri` and `token_endpoint` — only the issuer URL is required.

##### Responsibility scope

- Fetch and cache OIDC configuration from `{issuer}/.well-known/openid-configuration`
- Resolve `jwks_uri` from cached OIDC configuration
- Fetch and cache JWKS key sets
- Forced JWKS refresh on unknown `kid` (key rotation handling)

##### Responsibility boundaries

Does not validate tokens. Does not manage token lifecycle. Does not perform introspection.

##### Related components (by ID)

- `cpt-cf-authn-plugin-component-token-validator` — depended on by: JWKS resolution
- `cpt-cf-authn-plugin-component-token-client-s2s` — depended on by: token endpoint resolution

**Configuration**:

> HTTP timeouts and retries for discovery and JWKS fetches are governed by the top-level `http_client.*` and `retry_policy.*` sections — see §3.2 **HTTP Client** and §3.6 **Reliability Architecture**. Outbound calls are also wrapped by the per-host circuit breaker (§3.2 **Circuit Breaker**).

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `discovery_cache.ttl` | duration | `1h` | Discovery configuration cache TTL |
| `discovery_cache.max_entries` | integer | `10` | Max cached discovery configurations, keyed by resolved discovery base URL. On capacity overflow, evict the least-recently-used (`LRU`) entry. |
| `jwks_cache.ttl` | duration | `1h` | JWKS cache TTL for fresh entries |
| `jwks_cache.stale_ttl` | duration | `24h` | Maximum age since fetch for a fallback key set if refresh fails. Older keys cannot serve requests, even if they remain in the cache. Set to `0` to disable fallback to stale keys. Known defect: the fallback is also taken after a failed trust check, such as a discovery `issuer` that differs from the token `iss` (#6438). |
| `jwks_cache.max_entries` | integer | `10` | Max cached JWKS entries. On capacity overflow, evict the least-recently-used (`LRU`) entry. |
| `jwks_cache.refresh_on_unknown_kid` | boolean | `true` | Refresh JWKS when `kid` not found |
| `jwks_cache.refresh_min_interval` | duration | `30s` | Minimum interval between forced JWKS refreshes per issuer. Prevents DoS via unknown `kid` flood. Single in-flight refresh per issuer; concurrent requests wait for the in-flight result. |

**Operations**:

| Operation | Input | Output | Key Behavior |
|-----------|-------|--------|-------------|
| `get_oidc_config` | `discovery_base_url: URL` | OIDC Configuration | Fetch `{discovery_base_url}/.well-known/openid-configuration`, validate returned endpoint URLs, and cache the result under the resolved discovery base URL. |
| `get_jwks` | `issuer: string` | JWKS | Lookup JWKS Cache. On miss/expiry: resolve `jwks_uri` from OIDC config, fetch JWKS, cache with TTL. |
| `refresh_jwks` | `issuer: string` | JWKS | Force-refresh JWKS (triggered on unknown `kid`). Fetch from `jwks_uri`, update cache. |

#### Token Client (S2S)

- [x] `p2` - **ID**: `cpt-cf-authn-plugin-component-token-client-s2s`

##### Why this component exists

Gears performing background work (scheduled jobs, event handlers, async processing) need an authenticated `SecurityContext` without an incoming HTTP request. The Token Client exchanges OAuth2 client credentials for an access token, validates it through the same JWT pipeline, and returns a `SecurityContext`.

##### Responsibility scope

- Resolve token endpoint from configuration or OIDC discovery
- Perform OAuth2 `client_credentials` grant (RFC 6749 §4.4)
- Validate obtained JWT via Token Validator
- Map claims to `SecurityContext` via Claim Mapper
- Cache the validated `ClientCredentialsResult` keyed by `(client_id, scopes, credential_fingerprint)`, reused until the earliest of the OAuth `expires_in`, the JWT `exp` and `token_cache.ttl` (a hit needs no re-validation; scope and credential variants stay isolated)
- Answer `fresh` (never from the entry) and compare-and-refresh (`replace_if_token_sha256`: a live token whose digest differs, otherwise one shared issuance)

##### Responsibility boundaries

Does not manage client credentials (rotation, provisioning). Does not perform user-facing authentication. Does not handle refresh tokens.

##### Related components (by ID)

- `cpt-cf-authn-plugin-component-oidc-discovery` — depends on: token endpoint resolution
- `cpt-cf-authn-plugin-component-token-validator` — calls: JWT validation of obtained token
- `cpt-cf-authn-plugin-component-claim-mapper` — calls: claim mapping of validated token

**Configuration**:

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `s2s_oauth.discovery_url` | string | — | OIDC discovery URL for the S2S IdP. Plugin fetches `{discovery_url}/.well-known/openid-configuration` (or uses `discovery_url` as-is if it already points at the discovery document) to resolve `token_endpoint`. The `issuer` returned by that discovery document MUST also appear in `jwt.trusted_issuers` — otherwise token endpoint resolution fails before client credentials are posted. |
| `s2s_oauth.claim_mapping` | map | — | Claim mapping for obtained tokens. Falls back to `jwt.claim_mapping` if not specified. Useful when S2S tokens use different claim names. |
| `s2s_oauth.default_subject_type` | string | — | Fallback `subject_type` value when the S2S token does not contain a `subject_type` claim (e.g., `"gts.cf.core.security.subject_user.v1~"`). Many IdPs omit type claims from `client_credentials` tokens; this parameter ensures `SecurityContext.subject_type` is always populated for S2S flows. Not applied when the claim is present in the token. |
| `s2s_oauth.token_cache.ttl` | duration | `300s` | Max TTL for cached access tokens |
| `s2s_oauth.token_cache.max_entries` | integer | `100` | Max stored S2S tokens. Storing a validated token evicts the least-recently-used (`LRU`) other entry; an issuance in flight takes no space. |

**Call kinds** (read from the request; [resolver DESIGN §4.2](../../../docs/DESIGN.md#42-rules-for-plugins)):

- **plain** (`fresh = false`, no `replace_if_token_sha256`): served from any live stored entry. There is no refresh point: renewal ahead of expiry is the SDK's background refresh, which sends the digest of the token it holds. A miss starts (or joins) one shared issuance.
- **conditional** (`replace_if_token_sha256` set: an SDK background refresh, or compare-and-refresh after a downstream `401`): under the S2S cache lock, after lookup by the full credential key, a live entry whose token digest differs is returned (its own deadline and policy); an equal digest or no live entry issues one replacement, shared by concurrent requests for the key. The digest takes precedence over `fresh`.
- **forced** (`fresh = true`): never served from the entry; concurrent forced callers share one issuance and its outcome, including a failure.

A failed issuance never substitutes the old token: an error (the IdP did not answer, or answered with something unusable) is returned to every caller of that issuance and the entry stays; a `Rejected` removes exactly the entry the issuance would have replaced, never a newer one. The plugin does not hold back repeated attempts: the token-endpoint circuit breaker counts only an unreachable IdP (a transport failure, a dropped response body, `429` or `5xx`), so an HTTP success carrying an unusable token, or a `4xx` refusal, does not trip it (the plugin returns the error); repeated calls are spaced by the caller, such as the SDK's backoff in an out-of-process consumer.

A caller cancelled mid-flight does not cancel the issuance for the others.

**Operations**:

| Operation | Input | Output | Key Behavior |
|-----------|-------|--------|-------------|
| `exchange_client_credentials` | `ClientCredentialsRequest` | `ClientCredentialsOutcome` | 1. Build the cache key `(client_id, normalized_scopes, credential_fingerprint)` (HMAC-SHA-256 of the secret under a per-cache key, never printed). 2. Serve from the stored entry according to the call kind (below). 3. Otherwise join or start the key's single issuance, run as its own task: resolve the token endpoint (discovery from `s2s_oauth.discovery_url`, its `issuer` in `jwt.trusted_issuers`); POST `grant_type=client_credentials` with `client_id`, `client_secret` and `scope` in the form body (`client_secret_post`), redirects not followed, retried only when the request was certainly not sent (never after `429`/`5xx` or an ambiguous send); classify the response (RFC 6749 §5.2: `invalid_client`, `invalid_scope`, `unauthorized_client` → `Rejected`; `429`/`5xx` → `ServiceUnavailable`; other errors and a success without a non-empty `Bearer` `access_token` → `Internal`; `error_description` never forwarded); validate the JWT via Token Validator (a token inside the clock-skew leeway is not issued); map claims with `s2s_oauth.claim_mapping` (falls back to `jwt.claim_mapping`; `default_subject_type` as fallback; the response `scope` does not override them); store only the validated token, until the earliest of `expires_in`, JWT `exp` and `s2s_oauth.token_cache.ttl`. 4. Answer `Issued` with the access token, `expires_at = min(JWT exp, expires_in)` and `MaxAge` = the stored remainder. |
| `resolve_token_endpoint` | — | `string` | If `s2s_oauth.discovery_url` configured → fetch `{discovery_url}/.well-known/openid-configuration` (cached), require its `issuer` to be trusted, and return its `token_endpoint`. Else → `Internal` (the S2S discovery URL is not configured). |

#### HTTP Client

- [x] `p2` - **ID**: `cpt-cf-authn-plugin-component-http-client`

##### Why this component exists

Centralizes outbound HTTP behavior (request timeout and transient-failure retry) for every IdP call: OIDC discovery, JWKS fetch, and the S2S token endpoint. A single HTTP client ensures uniform transient-fault handling and makes the resilience knobs discoverable in one place rather than duplicated per call site.

##### Responsibility scope

- Apply `http_client.request_timeout` to each outbound HTTP attempt (per-attempt, not per logical operation)
- Retry transient failures per `retry_policy` with exponential backoff + jitter
- Classify responses as retryable vs permanent and surface the final outcome to callers
- Honor `Retry-After` on HTTP 429 responses: `retry_policy.max_retries` limits the number of additional requests, while `retry_policy.max_backoff_ms` independently caps the duration of each individual wait — including waits derived from a 429 `Retry-After` header

##### Responsibility boundaries

Does not decide which issuer/host to call (that is the caller's responsibility). Does not maintain circuit-breaker state (that is `cpt-cf-authn-plugin-component-circuit-breaker`). Does not cache response bodies (discovery/JWKS/S2S caches are their owning components' responsibility).

##### Related components (by ID)

- `cpt-cf-authn-plugin-component-oidc-discovery` — depended on by: discovery and JWKS fetches
- `cpt-cf-authn-plugin-component-token-client-s2s` — depended on by: token-endpoint calls
- `cpt-cf-authn-plugin-component-circuit-breaker` — wraps this component; retries occur **inside** each breaker call so one logical operation equals one breaker attempt

**Configuration**:

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `http_client.request_timeout` | duration | `5s` | HTTP timeout for every outbound IdP call (discovery, JWKS, S2S token endpoint). Replaces the former `discovery_timeout`. Applies per attempt — a retried call gets a fresh `request_timeout` on each attempt. |
| `retry_policy.max_retries` | integer | `3` | Number of retry attempts performed **after** the initial call. `0` disables retries. Default `3` means worst case = 1 initial call + 3 retries = 4 total requests. Must be ≥ 0. |
| `retry_policy.backoff_base_ms` | integer | `2` | Exponential-backoff base (growth ratio between delays). Computed delay for retry `n` is `backoff_base_ms^n × backoff_factor` ms, capped at `max_backoff_ms`. Must be > 0. |
| `retry_policy.backoff_factor` | integer | `50` | Multiplier applied to every backoff delay. With `backoff_base_ms: 2`, `backoff_factor: 50` the schedule is 100ms, 200ms, 400ms, …. Must be > 0. |
| `retry_policy.max_backoff_ms` | integer | `2000` | Upper bound (ms) on any single retry delay. Must be > 0. |
| `retry_policy.jitter` | boolean | `true` | When `true`, the actual wait is randomized uniformly in `[0, computed_backoff]` (full jitter) to avoid thundering herd. When `false`, the retry waits exactly `computed_backoff`. |

> **Breaking change — `retry_policy` field rename.** The keys were renamed to the fields above: `max_attempts` → `max_retries`; `initial_backoff` (duration string) → `backoff_base_ms` + `backoff_factor` (integers); `max_backoff` (duration string) → `max_backoff_ms` (integer). Because `retry_policy` uses `deny_unknown_fields`, a config still using the old names **fails to load at startup** — it does *not* silently fall back to defaults — so update such configs to the new keys. Configs that omit `retry_policy` entirely are unaffected.

A full operator-facing configuration example covering every knob documented in this DESIGN is maintained alongside these docs at [`config-example.yaml`](config-example.yaml).

**Retryable-failure classification** (discovery and JWKS GETs; the S2S token POST retries only the first row — any response, `429` and `5xx` included, is classified at once, so one call issues at most one token):

| Failure | Retried? | Notes |
|---------|----------|-------|
| Failure to connect (DNS, refused, unreachable, TLS handshake) or a proxy refusing `CONNECT` | Yes | Transient infra failure. The request was not sent. |
| Connection lost after the request was sent (reset, invalid response) | No | The `IdP` may have processed it; repeating the token POST could mint a second token. Counts as an `IdP` failure. |
| Request never sent (local client overloaded or stopped, bad URL or header, proxy `407`) | No | Returned as `ServiceUnavailable`. Not an `IdP` failure: does not count against the circuit breaker. An invalid proxy URL in `HTTPS_PROXY` is not a request-time failure: the HTTP client fails to build and the gear does not start. |
| Request timeout (`request_timeout` elapsed) | **No** | Not retried. A timeout is a slow failure — retrying multiplies user-facing latency (worst case `(max_retries + 1) × request_timeout`) and adds load to an already-struggling IdP. Repeated timeouts for a host are instead absorbed by the circuit breaker: each timed-out logical operation counts as one failure, and the host's breaker opens at `failure_threshold`. |
| HTTP 5xx | Yes (GETs); no (token POST → `ServiceUnavailable`) | Server-side transient. |
| HTTP 429 | Yes (GETs); no (token POST → `ServiceUnavailable`) | For GETs, honors `Retry-After` header when present; otherwise uses computed backoff. Bounded by `retry_policy.max_retries` and `retry_policy.max_backoff_ms`. |
| HTTP 4xx (not 429) | No | Treated as permanent — retrying will not succeed (e.g., bad credentials, bad request). |
| 2xx with unparseable body | No | Permanent — returned as parse error. |
| 2xx whose body stalls or breaks off | No | Counts as an `IdP` failure, like a missing response. |

**Operations**:

| Operation | Input | Output | Key Behavior |
|-----------|-------|--------|-------------|
| `send` (GET) | URL, headers | HTTP response | 1. Apply `request_timeout` to the attempt. 2. On retryable failure, wait `jitter(min(backoff_base_ms^n × backoff_factor, max_backoff_ms))` for retry `n`, honoring `Retry-After` for 429 when present. 3. Stop after `max_retries` retries and surface the last error. 4. On success, return the response. |
| `send_retrying_unsent` (token POST) | URL, form body | HTTP response | Retries only a failure to connect, with the same backoff and `max_retries`; returns any response, `429`/`5xx` included, without retrying, and never retries once the request may have been sent. |

#### Circuit Breaker

- [x] `p2` - **ID**: `cpt-cf-authn-plugin-component-circuit-breaker`

##### Why this component exists

Prevents cascade failures when an IdP host is degraded. Without a circuit breaker, sustained IdP timeouts would exhaust connection pools and increase latency for every authenticated request. Because the plugin can trust multiple issuers — potentially across different IdP instances with independent availability — breaker state is maintained **per outbound HTTP host** so degradation of one host does not block calls to another healthy host.

##### Responsibility scope

- Maintain **per-host** breaker state keyed by the outbound HTTP host of the call (discovery URL host, JWKS URI host, S2S token endpoint host). Endpoints sharing a host share a breaker; different hosts fail independently.
- Track consecutive failure counts per host for outbound IdP HTTP calls
- Trip (open) a host's breaker after `failure_threshold` consecutive failures — subsequent calls **to that host** are blocked; callers receive `ServiceUnavailable` when no usable cached result exists
- Probe (half-open) a host's breaker after `reset_timeout` — allow a single request to test recovery
- Close a host's breaker on successful probe — resume normal operation
- Honor the global `circuit_breaker.enabled` toggle — when `false`, behave as a pass-through for every host (no tripping, no half-open probes)

##### Responsibility boundaries

Does not affect in-memory cache lookups. Does not make authentication decisions — only controls whether outbound IdP calls are attempted. JWT validation with cached JWKS continues normally while a host's breaker is open. Does not execute retries or apply HTTP timeouts (that is `cpt-cf-authn-plugin-component-http-client`).

##### Related components (by ID)

- `cpt-cf-authn-plugin-component-http-client` — wraps: retries run **inside** each breaker call so one logical operation equals one breaker attempt
- `cpt-cf-authn-plugin-component-oidc-discovery` — wraps (via HTTP Client): all outbound JWKS and discovery fetches
- `cpt-cf-authn-plugin-component-token-client-s2s` — wraps (via HTTP Client): outbound token endpoint calls

**Configuration**:

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `circuit_breaker.enabled` | boolean | `true` | When `false`, the breaker layer is a pass-through for all hosts (no tripping, no half-open probes). `retry_policy` and `http_client.request_timeout` still apply. Intended for test/dev environments and for operators who prefer to rely solely on caching + retry. |
| `circuit_breaker.failure_threshold` | integer | `5` | Consecutive failures **per host** before that host's breaker opens |
| `circuit_breaker.reset_timeout` | duration | `30s` | Duration before a host's breaker transitions from Open to Half-Open |

**Interaction with retries**: Retries run **inside** each breaker call — one logical operation equals one breaker attempt, so exhausted retries count as a single failure toward `failure_threshold`. This prevents retry amplification from tripping the breaker prematurely under transient blips.

**States** (tracked **per host**):

| State | Behavior |
|-------|----------|
| Closed | All IdP calls to this host proceed normally; failures increment the host's counter |
| Open | Calls to this host are blocked; cached JWKS and cached S2S results remain usable. Requests that require a fresh IdP call to this host fail with `ServiceUnavailable`. Other hosts are unaffected. |
| Half-Open | Single probe request to this host allowed; success → Closed, failure → Open |
| Disabled (global) | When `circuit_breaker.enabled: false`, every host behaves as if permanently Closed — the breaker layer is a pass-through |

#### Configuration Validation

- [x] `p2` - **ID**: `cpt-cf-authn-plugin-component-config-validation`

##### Why this component exists

Validates plugin configuration at startup and fails fast on misconfiguration, preventing runtime errors from invalid settings.

##### Startup Validation Rules

The plugin validates all configuration parameters during initialization. Invalid configuration prevents the plugin from starting and produces a structured error identifying the misconfigured field and the reason.

| Rule | Error | Severity |
|------|-------|----------|
| `jwt.trusted_issuers` must be non-empty | `Internal("no trusted issuers configured")` | Fatal — plugin cannot validate any token |
| Each `jwt.trusted_issuers` entry must define exactly one of `issuer` or `issuer_pattern` | `Internal("trusted issuer entry at index {index} must define exactly one of issuer or issuer_pattern")` | Fatal — matching semantics must be unambiguous per entry |
| Each `jwt.trusted_issuers[*].issuer_pattern` must be a valid regular expression | `Internal("invalid issuer_pattern in trusted_issuers entry at index {index}")` | Fatal — regex compilation failure prevents issuer matching |
| `jwt.supported_algorithms` must be non-empty | `Internal("no algorithms configured")` | Fatal — plugin cannot verify signatures |
| `jwt.supported_algorithms` must not contain `none` | `Internal("algorithm 'none' is prohibited")` | Fatal — security violation |
| `jwt.claim_mapping.subject_tenant_id` must be set | `Internal("subject_tenant_id claim mapping is required")` | Fatal — tenant isolation depends on it |
| `s2s_oauth.discovery_url` must be a valid absolute URL | `Internal("s2s_oauth.discovery_url must be an absolute URL")` | Fatal — token endpoint cannot be resolved |
| `jwt.clock_skew_leeway` must be ≤ 300s | `Internal("clock_skew_leeway exceeds 5 minute maximum")` | Fatal — excessive leeway weakens expiry enforcement |
| `jwks_cache.stale_ttl` must be ≥ `jwks_cache.ttl` | `Internal("stale_ttl must be >= ttl")` | Fatal — stale window shorter than fresh window is contradictory |
| `http_client.request_timeout` must be > 0 | `Internal("http_client.request_timeout must be positive")` | Fatal — unbounded requests would exhaust connection pools |
| `retry_policy.max_retries` must be ≥ 0 | `Internal("retry_policy.max_retries must be >= 0")` | Fatal — negative retry counts are meaningless (`0` is valid and disables retries) |
| `retry_policy.backoff_base_ms`, `backoff_factor` and `max_backoff_ms` must be > 0 | `Internal("retry_policy.backoff_base_ms, backoff_factor and max_backoff_ms must all be > 0")` | Fatal — a zero base, factor, or cap yields a degenerate backoff schedule |
| `retry_policy.jitter` must be a boolean | `Internal("retry_policy.jitter must be a boolean")` | Fatal — non-boolean value prevents scheduler initialization |

Issuer selection is deterministic by configuration order: entries are evaluated top-to-bottom and the first match wins. Operators should place specific exact or regex entries before broader regex patterns.

##### Related components (by ID)

- All components depend on validated configuration at startup.

### 3.3 API Contracts

#### Gateway Interface (AuthNResolverApi)

- **Interface**: `cpt-cf-authn-plugin-interface-gateway` (defined in PRD)
- **Technology**: ToolKit contract (`#[toolkit::contract]`) + ClientHub
- **Location**: [`authn-resolver-sdk/src/contract.rs`](../../../authn-resolver-sdk/src/contract.rs)

The public API for gears. The resolver validates the request and delegates to the configured plugin. A rejection is an answer (`Ok(…::Rejected)`); `CanonicalError` means the call failed (`ServiceUnavailable` when no plugin is available).

| Operation | Input | Output | Key Behavior |
|-----------|-------|--------|-------------|
| `authenticate` | `PlatformSecurityContext`, `AuthenticationRequest` | `Result<AuthenticationOutcome, CanonicalError>` | Delegates to the configured plugin; normalises its errors. |
| `exchange_client_credentials` | `PlatformSecurityContext`, `ClientCredentialsRequest` | `Result<ClientCredentialsOutcome, CanonicalError>` | Delegates to the configured plugin; normalises its errors. |

#### Plugin Interface (AuthNResolverPluginBackend)

- **Interface**: `cpt-cf-authn-plugin-interface-plugin` (defined in PRD)
- **Technology**: ToolKit contract, registered in ClientHub under the plugin's GTS instance
- **Location**: [`authn-resolver-sdk/src/contract.rs`](../../../authn-resolver-sdk/src/contract.rs)

Implemented by each vendor-specific plugin (this OIDC plugin, the static dev plugin, etc.).

| Operation | Input | Output | Key Behavior |
|-----------|-------|--------|-------------|
| `authenticate` | `PlatformSecurityContext`, `AuthenticationRequest` | `Result<AuthenticationOutcome, CanonicalError>` | JWT local validation and claim mapping; an invalid token is `Rejected(invalid)`, an expired one (also inside the clock-skew leeway) `Rejected(expired)`; a success carries `CachePolicy::MaxAge` (see Token Validator). |
| `exchange_client_credentials` | `PlatformSecurityContext`, `ClientCredentialsRequest` | `Result<ClientCredentialsOutcome, CanonicalError>` | OAuth2 `client_credentials` grant with the S2S token cache (see the S2S component). |

#### Plugin Registration & Discovery

The OIDC plugin integrates with Gears' plugin framework using GTS identifiers, ClientHub registration, and vendor-based selection.

**GTS Identity**:

| Aspect | Value |
|--------|-------|
| Base schema | `gts.cf.toolkit.plugins.plugin.v1~` |
| Plugin schema | `gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~` |
| OIDC instance ID | Generated via `AuthNResolverPluginSpecV1::gts_make_instance_id(...)` |

**ClientHub Registration** (at startup):

| Step | Action | Detail |
|------|--------|--------|
| 1 | Declare client scope | `ClientScope::gts_id(<instance id>)`: the plugin instance's full GTS ID, not the schema ID (which only lists candidates) |
| 2 | Register client | Register `dyn AuthNResolverPluginBackend` implementation with the scoped ClientHub |
| 3 | Declare priority | Lower value = preferred; used when multiple plugins are registered |

**Vendor Selection** (at runtime):

```mermaid
flowchart TD
    A[AuthN Resolver Gateway] --> B[Read vendor config]
    B --> C{vendor key configured?}
    C -->|Yes| D[Query ClientHub for<br/>AuthNResolverPluginBackend<br/>with vendor key]
    C -->|No| E[Query ClientHub for<br/>all registered plugins]
    D --> F{Plugin found?}
    E --> G[Select by priority<br/>lowest = preferred]
    F -->|Yes| H[Delegate authenticate]
    F -->|No| I[ServiceUnavailable: no plugin]
    G --> H
```

**Plugin Metadata**:

| Field | Value | Description |
|-------|-------|-------------|
| `gts_schema_id` | `gts.cf.toolkit.plugins.plugin.v1~cf.core.authn_resolver.plugin.v1~` | Plugin type identity |
| `vendor_key` | `"constructorfabric"` | Unique vendor identifier for selection |
| `priority` | `100` | Default priority (lower = preferred); configurable |
| `display_name` | `"OIDC AuthN Resolver"` | Human-readable name for diagnostics |

**Co-registration note**: The `static-authn-plugin` (development/testing) also registers with vendor key `"constructorfabric"`. When both plugins are registered, the gateway selects by priority (lower value wins). In production the static plugin should not be registered; in development the static plugin should use a lower priority value (e.g., `50`) to take precedence over the OIDC plugin, or use a distinct vendor key.

#### Token Scopes

Token scopes provide capability narrowing for third-party applications:

| App Type | Example | token_scopes | Behavior |
|----------|---------|-------------|----------|
| First-party | Platform Portal, CLI | `["*"]` | No restrictions, full user permissions |
| Third-party | Partner integrations | `["read:events"]` | Limited to granted scopes |

**Key principle**: `effective_access = min(token_scopes, user_permissions)`

The plugin determines app type during authentication and sets `token_scopes` accordingly based on `client_id`/`azp` in the token.

### 3.4 Internal Dependencies

| Dependency Gear    | Interface Used | Purpose |
|-------------------|----------------|---------|
| `toolkit-security` | `SecurityContext`, `SecurityContextBuilder` | Platform security context type produced by the plugin |
| `authn-resolver-sdk` | `AuthNResolverPluginBackend`, `AuthNResolverApi`, requests, outcomes and results, `Rejection`, `CachePolicy`, `AuthNResolverPluginSpecV1` | SDK contracts, models, and GTS schema definition |
| `toolkit` | `gts::PluginV1`, ClientHub, gear lifecycle | Plugin framework, GTS integration, registration infrastructure |

**Dependency Rules** (per project conventions):
- No circular dependencies
- Always use SDK modules for inter-gear communication
- No cross-category sideways deps except through contracts
- `SecurityContext` must be propagated across all in-process calls

### 3.5 External Dependencies

#### OIDC Identity Provider

- **Contract**: `cpt-cf-authn-plugin-contract-oidc-idp`

| Endpoint | Protocol | Purpose |
|----------|----------|---------|
| `{issuer}/.well-known/openid-configuration` | HTTPS GET | OIDC Discovery — resolve `jwks_uri`, `token_endpoint`, `issuer` |
| `{jwks_uri}` (from discovery) | HTTPS GET | Fetch JSON Web Key Set for JWT signature verification |
| `{token_endpoint}` (from discovery) | HTTPS POST | OAuth2 `client_credentials` grant for S2S token exchange |

**IdP Requirements** (for platform compatibility):

The OIDC IdP must be configured to include the following in access tokens. Claim names are configurable via `jwt.claim_mapping` — the table shows defaults.

| SecurityContext Field | Default Claim Name | Configurable Via | Type | Required | IdP Configuration |
|-----------------------|-------------------|------------------|------|----------|-------------------|
| `subject_id` | `sub` | `jwt.claim_mapping.subject_id` | String (UUID format) | Yes | Standard OIDC claim; IdP must use UUID-format subject identifiers. **Deployment constraint**: IdPs that use non-UUID `sub` values (Auth0, Azure AD, Okta) require a protocol mapper / claim transformation to produce UUID-format values. |
| `subject_tenant_id` | *(vendor-defined)* | `jwt.claim_mapping.subject_tenant_id` | String (UUID format) | Yes | Custom claim — IdP must inject the user's tenant identifier via a protocol mapper / claim transformation (e.g., `"tenant_id"`, `"org_id"`, `"account_id"`). Unconditionally required regardless of `jwt.required_claims` — tokens without this claim are rejected. |
| `subject_type` | *(vendor-defined)* | `jwt.claim_mapping.subject_type` | String | No | Custom claim — optional subject type classification (e.g., `"user_type"`, `"sub_type"`) |
| `token_scopes` | `scope` | `jwt.claim_mapping.token_scopes` | String (space-separated) | No | Standard OAuth2 `scope` claim; or vendor-specific (e.g., `"permissions"`, `"scp"`) |
| *(audience)* | `aud` | N/A | String or String[] | When `require_audience = true` | Standard OIDC |
| *(client identity)* | `azp` / `client_id` | N/A | String | No | Standard OIDC; used for first-party vs third-party detection when `jwt.first_party_clients` configured |

**Token claim example** (access token payload):

| Claim | Example Value |
|-------|---------------|
| `sub` | `550e8400-e29b-41d4-a716-446655440000` |
| `iss` | `https://idp.example.com` |
| `aud` | `https://api.example.com` |
| `exp` | `1740000000` |
| `azp` | `platform-portal` |
| `scope` | `openid profile email` |
| `tenant_id` | `7c9e6679-7425-40de-944b-e07fc1f90ae7` |
| `user_type` | `gts.cf.core.security.subject_user.v1~` |

### 3.6 Interactions & Sequences

#### Request Flow with AuthN Middleware

**ID**: `cpt-cf-authn-plugin-seq-middleware-flow`

```mermaid
sequenceDiagram
    participant Client
    participant Middleware as AuthN Middleware
    participant Gateway as AuthN Resolver<br/>(Gateway)
    participant Plugin as OIDC Plugin
    participant IdP as OIDC IdP
    participant Handler as Gear Handler (PEP)

    Client->>Middleware: Request + Bearer Token
    Middleware->>Middleware: Extract bearer_token from Authorization header
    Middleware->>Gateway: authenticate(bearer_token)
    Gateway->>Plugin: authenticate(bearer_token)
    Plugin->>Plugin: Validate JWT (local, cached JWKS)
    Plugin->>Plugin: Map claims → SecurityContext
    Plugin-->>Gateway: AuthenticationResult
    Gateway-->>Middleware: AuthenticationResult
    Middleware->>Handler: Request + SecurityContext
    Handler-->>Middleware: Response
    Middleware-->>Client: Response
```

**Description**: Standard request authentication flow. The AuthN Middleware extracts the bearer token, delegates validation to the gateway (which delegates to the OIDC plugin), and attaches the resulting `SecurityContext` to the request for downstream PEP consumption.

#### JWT Local Validation Flow (Plugin Internal)

**ID**: `cpt-cf-authn-plugin-seq-jwt-validation`

```mermaid
sequenceDiagram
    participant Gateway as AuthN Gateway
    participant Plugin as OIDC Plugin
    participant Cache as JWKS Cache
    participant IdP as OIDC IdP

    Gateway->>Plugin: authenticate(bearer_token)
    Plugin->>Plugin: Detect token type

    alt Not a JWT (no three base64url segments)
        Plugin-->>Gateway: Rejected(invalid), unsupported token format
    end

    Plugin->>Plugin: Decode header + payload (unverified)
    Plugin->>Plugin: Extract alg, kid from header, iss from payload

    alt alg is "none"
        Plugin-->>Gateway: Rejected(invalid), alg none not permitted
    end

    Plugin->>Plugin: Match iss against trusted_issuers (top-to-bottom)

    alt iss not trusted
        Plugin-->>Gateway: Rejected(invalid), untrusted issuer
    end

    Plugin->>Cache: get_jwks(iss)

    alt JWKS not cached or expired
        Note over Plugin,IdP: Outbound calls wrapped by HTTP Client<br/>(request_timeout + retry policy)<br/>and by Circuit Breaker keyed on host.
        Plugin->>IdP: GET {issuer}/.well-known/openid-configuration
        IdP-->>Plugin: { jwks_uri, ... }
        Plugin->>IdP: GET {jwks_uri}
        IdP-->>Plugin: JWKS
        Plugin->>Cache: store(iss, jwks, ttl=1h)
    end

    Cache-->>Plugin: JWKS
    Plugin->>Plugin: Find key by kid

    alt kid not found
        Note over Plugin: Refresh JWKS (key rotation)
        Plugin->>IdP: GET {jwks_uri}
        Note over Plugin,IdP: Wrapped by HTTP Client + Circuit Breaker (per-host)
        IdP-->>Plugin: JWKS (refreshed)
        Plugin->>Cache: store(iss, jwks, ttl=1h)
        Plugin->>Plugin: Find key by kid (retry)
        alt still not found
            Plugin-->>Gateway: Rejected(invalid), signing key not found
        end
    end

    Plugin->>Plugin: Verify signature (RS256/ES256)

    alt signature invalid
        Plugin-->>Gateway: Rejected(invalid), invalid signature
    end

    Plugin->>Plugin: Validate exp claim (with clock_skew_leeway)

    alt token expired
        Plugin-->>Gateway: Rejected(expired)
    end

    Plugin->>Plugin: Validate aud claim (if configured)
    Plugin->>Plugin: Validate tenant_id claim present

    alt tenant_id missing
        Plugin-->>Gateway: Rejected(invalid), missing tenant_id
    end

    Plugin->>Plugin: Parse sub claim as Uuid

    alt sub not a valid UUID
        Plugin-->>Gateway: Rejected(invalid), invalid subject id
    end

    Plugin->>Plugin: Extract claims → SecurityContext
    Plugin->>Plugin: Detect first-party vs third-party app
    Plugin->>Plugin: Set token_scopes accordingly

    Plugin-->>Gateway: AuthenticationResult { security_context }
```

**Description**: Full JWT validation pipeline. Non-JWT tokens are rejected immediately. JWT tokens are validated locally using cached JWKS — the IdP is contacted only when the cache is cold or when a `kid` is not found (key rotation).

#### S2S Client Credentials Exchange Flow (Plugin Internal)

**ID**: `cpt-cf-authn-plugin-seq-s2s-exchange`

```mermaid
sequenceDiagram
    participant Gear as Domain Gear<br/>(background task)
    participant Resolver as AuthN Resolver<br/>Gateway
    participant Plugin as OIDC Plugin
    participant Cache as Token Cache
    participant IdP as OIDC IdP<br/>Token Endpoint
    participant Validator as JWT Validator
    participant Mapper as Claim Mapper

    Gear->>Resolver: exchange_client_credentials(client_id, secret, scopes)
    Resolver->>Plugin: exchange_client_credentials(request)
    Plugin->>Cache: get(cache_key, call kind)

    alt Served from the entry (plain with a live entry, or conditional with a different live token)
        Cache-->>Plugin: stored token (remainder as MaxAge)
        Plugin-->>Resolver: Issued(result)
    else Issue (miss, forced, or conditional with the same token digest) — one shared issuance per key
        Plugin->>Plugin: resolve_token_endpoint()
        Note over Plugin,IdP: Outbound POST wrapped by HTTP Client<br/>(request_timeout + retry policy)<br/>and by Circuit Breaker keyed on host.
        Plugin->>IdP: POST {token_endpoint}<br/>grant_type=client_credentials<br/>&client_id=...&client_secret=...&scope=...
        IdP-->>Plugin: { access_token, expires_in }

        Plugin->>Validator: validate_jwt(access_token)
        Validator-->>Plugin: JWT claims

        Plugin->>Mapper: map_claims(claims, bearer_token=access_token)
        Mapper-->>Plugin: SecurityContext

        opt subject_type is None AND s2s.default_subject_type configured
            Plugin->>Plugin: set subject_type = s2s.default_subject_type
        end

        Plugin->>Cache: store the validated token (deadline = min(expires_in, exp, token_cache.ttl))
        Plugin-->>Resolver: Issued(result)
    end

    Resolver-->>Gear: Issued(result) or Rejected
```

**Description**: S2S credential exchange for gears performing background work. Only a token the plugin validated (same pipeline as `authenticate()`, then the S2S claim mapping) is stored; a stored token is served without re-validation, so the warm path is a map lookup. Cache identity is `(client_id, normalized_scopes, credential_fingerprint)`, where `credential_fingerprint` is the HMAC-SHA-256 of `client_secret` under the cache’s own random key. Neither the secret nor the fingerprint is logged. A token is stored until the earliest of `expires_in`, JWT `exp` and `s2s_oauth.token_cache.ttl`; plain calls are served from any live entry, and conditional/forced calls follow the call kinds of the S2S component. When the IdP does not include a `subject_type` claim in the `client_credentials` token (common for many IdPs), the `s2s_oauth.default_subject_type` configuration provides a fallback value so that `SecurityContext.subject_type` is always populated for S2S flows.

#### First-Party vs Third-Party App Detection

**ID**: `cpt-cf-authn-plugin-seq-app-detection`

```mermaid
flowchart TD
    A[Token Validated] --> B{Check client_id/azp<br/>in token}
    B -->|In first_party_clients list| C["token_scopes = [*]"]
    B -->|Not in list| D[token_scopes = scope claim values]
    C --> E[SecurityContext]
    D --> E
```

**Description**: The plugin determines whether the requesting application is first-party (platform-owned) or third-party (partner integration) by checking the token's `client_id`/`azp` against a configured allowlist. First-party apps receive unrestricted scopes; third-party apps receive only their granted OAuth2 scopes.

### 3.7 Database Schemas & Tables

- [ ] `p3` - **ID**: `cpt-cf-authn-plugin-db-none`

Not applicable — this plugin uses **in-memory caches only**. No persistent database storage is required.

#### In-Memory Caches

| Cache | Key | Value | TTL | Max Entries | Purpose |
|-------|-----|-------|-----|-------------|---------|
| JWKS Cache | issuer URL | JWKS key set | fresh: 1h, stale: 24h | 10 | Cached signing keys for JWT validation. Fallback after a failed refresh is limited to `stale_ttl` since fetch. Capacity overflow uses `LRU`. |
| Discovery Cache | resolved discovery base URL | OIDC configuration | 1h | 10 | Cached OIDC discovery endpoints. Capacity overflow uses `LRU`. |
| S2S Token Cache | `client_id + scopes + credential_fingerprint` | validated `ClientCredentialsResult` | min(`token_cache.ttl` (default 300s), OAuth `expires_in`, JWT `exp`); no refresh point, a plain call gets any live entry | 100 | Issued and validated S2S results (service identity + access token), shared by every consumer of this resolver. A hit returns the result without re-validation. Storing a token evicts the least recently used other entry; an issuance in flight takes no space. |

**Cache invariants**:
- All caches support concurrent access (thread-safe)
- JWKS Cache supports forced refresh on unknown `kid` (key rotation handling)
- The JWKS cache keeps stale entries for fallback. Entries older than `stale_ttl` stay in memory until replaced or evicted, but a lookup cannot return them or promote them in the LRU.
- The S2S Token Cache stores the validated `ClientCredentialsResult`; a hit is a direct return with no re-validation. An issued token that is unusable or already expired counts as a failed issuance and is never stored
- Reuse is bounded by the JWT `exp` even when the OAuth `expires_in` is longer, so no expired token is served
- The cache uses `(client_id, scopes, credential_fingerprint)` with a normalized `ScopeSet`. It computes the fingerprint as `HMAC-SHA-256(k, client_secret)` with a random 32-byte key shared by clones of this cache only. If a fingerprint accidentally reaches a log, it alone cannot confirm guesses about a weak secret. Never log the key, secret or fingerprint.
- Concurrent exchanges use the same fingerprint even with zero TTL. If key generation or fingerprinting fails, the exchange returns `Internal` before lookup or issuance.
- A plain call is served from any live entry; `fresh` is never served from the entry; a conditional call compares token digests while holding the S2S cache lock. A failed issuance never hands out the old token: an error keeps the entry and is returned, a rejection removes exactly the entry it would replace
- The plugin's cache answers every consumer of the resolver; each out-of-process consumer also keeps its own SDK cache (see the SDK README), so a token travels consumer → resolver → token endpoint only when neither cache can answer
- No raw tokens or raw secrets are used as cache keys
- All three caches use `lru::LruCache`. At capacity, inserting a new key evicts the least recently used entry. Only successful reads and writes update recency. Each cache holds its own lock for lookup and update, releasing it before network calls.
- Single-flight pattern: concurrent cache misses for the same full cache key coalesce into a single IdP token request to prevent thundering herd

**Runtime issuer configuration changes**:

`jwt.trusted_issuers` is read only during gear startup. Runtime config reload is not supported for this plugin. Changing, adding, or removing a trusted issuer requires restarting the host so the plugin is rebuilt with fresh discovery, JWKS, and S2S token caches.

### 3.8 Error Codes Reference

#### Error Response Mapping

A refused credential is an answer, mapped by the consumer (the API gateway answers `401`):

| Outcome | Description | Internal Causes |
|---------|-------------|-----------------|
| `Rejected(invalid)` | Token validation failed | Malformed token, non-JWT token, invalid signature, missing `tenant_id`, invalid `sub` (not UUID), untrusted issuer, audience mismatch, signing key not found after successful refresh |
| `Rejected(expired)` | The token is past its `exp` | Including a token accepted only by the clock-skew leeway |
| `Rejected(invalid_client \| invalid_scope \| unauthorized_client)` | S2S credentials refused by the IdP | RFC 6749 §5.2 error of the token endpoint |

A failed call is a `CanonicalError`:

| Category | Gateway Status | Internal Causes |
|----------|----------------|-----------------|
| `ServiceUnavailable` | 503 | IdP unreachable, JWKS fetch failed with no usable cached keys, discovery endpoint unreachable, token endpoint unreachable or `429`/`5xx`, circuit breaker open |
| `Internal` | 500 | Configuration error, unexpected state, a token-endpoint error that is not a rejection, an unusable issued token |

#### Fail-Closed Behavior

1. **IdP unreachable (authenticate)** → Attempt from JWKS cache; if no usable cache exists → `ServiceUnavailable` → 503
2. **JWKS/discovery fetch fails** → Attempt from cache; if no usable cache exists → `ServiceUnavailable` → 503
3. **IdP unreachable (S2S)** → a plain call with a live stored token gets it; an issuance (miss, forced, or conditional with the same digest) returns `ServiceUnavailable` → 503 and the stored token stays
4. **Any validation failure** → `Rejected(invalid | expired)` → 401
5. **Missing `tenant_id` claim** → `Rejected(invalid)` → 401
6. **Invalid `sub` claim** → `Rejected(invalid)` (invalid subject id) → 401
7. **Non-JWT token** → `Rejected(invalid)` (unsupported token format) → 401

Retry hints, by boundary:

- **Plugin → resolver.** The OIDC plugin's `ServiceUnavailable` carries no `retry_after`. The resolver keeps a backend's `retry_after` when one is present (it rebuilds the error with a neutral message and only that hint); out of process, the resolver's `503` Problem carries it as `Retry-After`.
- **API gateway → client.** The gateway does not forward the resolver's hint: for any resolver `ServiceUnavailable` or `DeadlineExceeded` it answers its own `503` with `Retry-After: 5`. A client receiving that `503` sees the gateway's fixed hint, not one from the IdP.

## 4. Additional Context

### Non-Applicable Design Domains

| Domain | Why Not Applicable |
|--------|-------------------|
| **Frontend / UX** | Plugin is a backend authentication component with no user-facing interface. |
| **Compliance Architecture** | Token handling compliance (GDPR, PII in claims) is enforced at the platform level. The plugin does not store PII — tokens are transient, never persisted, and wrapped in `SecretString`. |
| **Privacy Architecture** | No PII is stored. Bearer tokens are never logged or persisted. Claim data flows through `SecurityContext` which is transient per-request. |
| **Data Governance** | No persistent data store; in-memory caches only. Cache entries are ephemeral and bounded by TTL and `LRU` capacity limits. |
| **API Versioning & Evolution** | Covered by the `cpt-cf-authn-plugin-constraint-versioning` constraint. SDK trait stability is a versioning policy, not a separate design domain for this plugin. |
| **Capacity and Cost Budgets** | The plugin is stateless with bounded in-memory caches. Infrastructure cost is negligible — no dedicated compute, storage, or database. The primary external cost driver (IdP API calls) is bounded by S2S exchange volume. |
| **Event Architecture** | Plugin is synchronous request-response; no domain events are produced or consumed. Authentication outcomes are captured via metrics today; structured audit logs are planned (see Audit Logging). |
| **Deployment Architecture** | Plugin deploys as an in-process library loaded by the host gear. Deployment topology is determined by the host gear's deployment model. No standalone deployment artifacts, containers, or orchestration are required. |

### Security Architecture

#### Security Considerations

| Aspect | Implementation |
|--------|---------------|
| **Token Storage** | Bearer tokens wrapped in `SecretString`; excluded from `Debug`/logs/serialization |
| **Secrets Management** | Client credentials (S2S `client_secret`, IdP confidential client secrets) from Vault/env vars; not in config files |
| **TLS** | All IdP communication over HTTPS; certificate validation enabled |
| **JWKS Key Trust** | Keys fetched only from trusted issuers in the configured allowlist; no dynamic issuer discovery |
| **Cache Security** | S2S token cache keyed by `client_id + normalized_scopes + credential_fingerprint` (not by raw token or raw secret). |
| **Timing Attacks** | Constant-time signature comparison via `jsonwebtoken` crate internals |

#### Authentication Entry Points

| Entry Point | Mechanism | SecurityContext Produced |
|-------------|-----------|------------------------|
| `authenticate(bearer_token)` | JWT local validation via JWKS | Yes — subject_id, subject_tenant_id, token_scopes, bearer_token |
| `exchange_client_credentials(request)` | OAuth2 `client_credentials` grant + JWT validation | Yes — same fields; bearer_token is the obtained access token |

#### Audit Logging

**Status: planned, not implemented.** Today the plugin records authentication and S2S outcomes as metrics (see Observability) and logs IdP and JWKS failures at `WARN`, without tokens or secrets. It does not emit a structured event per authentication decision yet. The event set below is the target; its design, including which events the resolver, the plugin and the consuming host emit (a result reused from the SDK cache never reaches the plugin), is tracked in #6430.

Target events, emitted as structured log entries for compliance and incident investigation. Bearer tokens are never included in audit logs.

| Event | Fields | When Emitted |
|-------|--------|-------------|
| `authn.success` | `timestamp`, `subject_id`, `subject_tenant_id`, `client_id`, `issuer` | JWT validation succeeds |
| `authn.failure` | `timestamp`, `reason`, `issuer` (if extractable), `client_id` (if extractable) | JWT validation fails (any cause) |
| `authn.s2s.success` | `timestamp`, `subject_id`, `subject_tenant_id`, `client_id` | S2S credential exchange succeeds |
| `authn.s2s.failure` | `timestamp`, `reason`, `client_id` | S2S credential exchange fails |
| `authn.untrusted_issuer` | `timestamp`, `issuer` | Token presents an issuer not in the trusted allowlist |
| `authn.issuer_pattern` | `timestamp`, `issuer`, `issuer_pattern` | First successful use of a trusted issuer entry matched by `issuer_pattern` |

**Sensitive data exclusions**: Bearer tokens, client secrets, and JWKS key material are never logged. Only identifiers (UUIDs) and outcome metadata are included. Log entries use the platform's structured logging framework with configurable log level (default: `INFO` for success, `WARN` for failure and first `issuer_pattern` use, `ERROR` for untrusted issuer).

**Log retention**: Governed by platform-level log retention policy. The plugin does not manage its own log storage.

### Threat Modeling

| Threat | Mitigation |
|--------|-----------|
| **Token replay** | Short-lived tokens (5–15 min lifetime configured at the IdP; the plugin does not enforce a maximum lifetime); `exp` claim validation |
| **Key confusion / algorithm substitution** | Validate `alg` header matches expected algorithms; `none` is rejected unconditionally (step 2 of `validate_jwt`, before any further processing); algorithms restricted to configured allowlist; a JWK whose `alg` disagrees with the header `alg` is not used; configuration validation rejects `none` even if explicitly listed in `jwt.supported_algorithms` |
| **Token substitution (ID token or a token for another API)** | Only partly mitigated: `aud` is optional by default and `typ` is checked only for issuers that pin `jose_typ`. A JWT of a trusted issuer that carries the mapped claims is accepted unless an audience or `typ` is configured. Required audience and access-token purpose are planned in epic #6433 |
| **Tenant spoofing by a trusted issuer** | Not mitigated by the plugin: the tenant comes from a claim and issuer ownership of tenants is not checked. See the note under the trusted issuer entry format; tracked in #6439 |
| **Issuer spoofing** | Strict `jwt.trusted_issuers` allowlist; no dynamic discovery of new issuers. Ordered evaluation makes precedence explicit; operators must place specific entries before broad regex patterns and review patterns carefully. The first successful use of an `issuer_pattern` entry is logged at `WARN` to aid auditing. |
| **JWKS cache poisoning** | JWKS fetched only from `jwks_uri` resolved from trusted issuer's `.well-known/openid-configuration`; HTTPS with certificate validation |
| **Credential leakage** | `SecretString` types for all tokens and secrets; no logging; env var injection for credentials |
| **S2S credential compromise** | Tokens cached with bounded TTL; credential rotation handled at IdP level; circuit breaker prevents abuse amplification |
| **Denial of service via JWKS refresh** | Rate-limited JWKS refresh; stale-while-revalidate pattern; single in-flight refresh per issuer; retries bounded by `retry_policy.max_retries` and `retry_policy.max_backoff_ms` so a failing IdP cannot be retried indefinitely per request; per-host circuit breaker stops repeated outbound attempts against a degraded host |

### Reliability Architecture

#### Circuit Breaker

To prevent cascade failures when an IdP is degraded, the plugin wraps all outbound IdP HTTP calls (OIDC discovery, JWKS fetch, S2S token endpoint) with a circuit breaker. The breaker is **per outbound HTTP host** — one trip affects only calls to that host; other hosts (e.g. a healthy alternate IdP) remain unaffected. The breaker can be globally disabled via `circuit_breaker.enabled: false`, in which case every host behaves as permanently Closed.

```mermaid
stateDiagram-v2
    [*] --> Closed
    Closed --> Open : failure_count >= threshold
    Open --> HalfOpen : after reset_timeout
    HalfOpen --> Closed : success
    HalfOpen --> Open : failure

    note right of Open
        Calls to this host blocked.
        Other hosts unaffected.
        Cached JWKS remain usable.
        Uncached/fresh IdP call:
        ServiceUnavailable.
    end note

    note right of HalfOpen
        Allow single request
        to test recovery.
    end note
```

**Configuration**:

| Parameter | Default | Description |
|-----------|---------|-------------|
| `circuit_breaker.enabled` | `true` | Global toggle. When `false`, the breaker layer is a pass-through for every host. |
| `circuit_breaker.failure_threshold` | `5` | Consecutive failures **per host** before that host's breaker opens |
| `circuit_breaker.reset_timeout` | `30s` | Duration before a host's breaker transitions from Open to Half-Open |

**Retry Policy** (applied inside each breaker call by the HTTP Client component):

| Parameter | Default | Description |
|-----------|---------|-------------|
| `retry_policy.max_retries` | `3` | Number of retry attempts after the initial call. `0` disables retries. |
| `retry_policy.backoff_base_ms` | `2` | Exponential-backoff base (growth ratio); delay for retry `n` is `backoff_base_ms^n × backoff_factor` ms. |
| `retry_policy.backoff_factor` | `50` | Backoff multiplier; base `2` × factor `50` → 100ms, 200ms, 400ms, …. |
| `retry_policy.max_backoff_ms` | `2000` | Upper bound (ms) on any single retry delay. |
| `retry_policy.jitter` | `true` | When `true`, the wait is randomized uniformly in `[0, computed_backoff]` (full jitter); when `false`, wait exactly `computed_backoff`. |

Retryable failures (discovery and JWKS GETs): failures to connect (DNS, refused, TLS handshake), HTTP 5xx, HTTP 429 (`Retry-After` honored). The token POST retries only a failure to connect. Request timeout is **not** retried — it is a slow failure that would multiply user-facing latency and add load to a struggling IdP; repeated timeouts for a host are absorbed by the circuit breaker. HTTP 4xx other than 429 is treated as permanent and not retried. Retries run **inside** each breaker call, so exhausted retries count as a single failure toward `failure_threshold`.

**Timeout**: `http_client.request_timeout` (default `5s`) is applied per attempt to every outbound IdP HTTP call. A retried call receives a fresh `request_timeout` on each attempt.

**Interaction with caches**: When a host's breaker is open, JWT validation continues to work using cached JWKS (served as stale entries up to `jwks_cache.stale_ttl`, default 24h) for issuers served by that host. S2S exchange with cached results also continues. Only operations requiring a fresh IdP call to that host (JWKS refresh, new S2S token acquisition) are affected. Once the keys exceed `stale_ttl`, authentication requests that require the unavailable endpoint fail with `ServiceUnavailable`. S2S exchanges that need a new token also fail with `ServiceUnavailable` until the IdP recovers. Calls to other hosts (e.g. another trusted issuer on a different host) continue unaffected.

#### S2S Error Handling

| Failure | Answer | Circuit Breaker |
|---------|--------|-----------------|
| Network failure / IdP unreachable | `ServiceUnavailable` | Trips |
| HTTP `429` / `5xx` from the token endpoint | `ServiceUnavailable` | Trips |
| `invalid_client` (400/401), `invalid_scope` (400), `unauthorized_client` (400) | `Rejected(<reason>)` | Does NOT trip |
| `invalid_request`, `unsupported_grant_type`, unknown error, unparseable or oversized body | `Internal` | Does NOT trip |
| Success without a non-empty `Bearer` `access_token`, or a `3xx` (redirects are not followed) | `Internal` | Does NOT trip |
| Token endpoint not configured | `Internal` | N/A |
| Obtained JWT fails validation (incl. expired inside the clock-skew leeway, unrepresentable `exp`) | `Internal` | Depends on cause |

> The token POST issues a token, so it is retried only when the request was certainly not sent (connection refused before sending); never after `429`/`5xx` or an ambiguous send. Discovery and JWKS GETs keep the `retry_policy` retries. The Circuit Breaker column applies to the final outcome; a single logical operation counts as one breaker attempt regardless of retry count, keyed by the outbound HTTP host. `error_description` from the IdP is never forwarded or logged.

#### Data Consistency

Not applicable — the plugin has no persistent state. All caches are ephemeral and bounded by TTL plus `LRU` capacity limits. Cache staleness is bounded: JWKS fresh TTL = 1h (with forced refresh on unknown `kid`), JWKS stale TTL = 24h (served only when IdP is unreachable), discovery TTL = 1h, S2S stored token ≤ token expiry (served to plain calls while live; replaced on a conditional call carrying its digest).

#### Recovery Architecture

The plugin is stateless. Recovery after restart consists of: (1) re-fetching OIDC discovery on first request per issuer; (2) re-fetching JWKS on first JWT validation per issuer. Both are automatic and transparent. S2S token cache is cold after restart — tokens are re-acquired on next exchange. No manual intervention is required.

### Observability

Each outbound IdP call (discovery, JWKS, token) runs in a client span `outgoing_http`. When the host enables `toolkit-http`'s `otel` feature, the call also carries a `traceparent` header, so the trace id is visible to the IdP.

#### Performance Metrics

| Metric | Type | Labels | Target |
|--------|------|--------|--------|
| `authn.jwt.validation.duration` | Histogram | — | p95 ≤ 5ms |
| `authn.jwks.fetch.duration` | Histogram | `issuer` | p95 ≤ 500ms |
| `authn.s2s.exchange.duration` | Histogram | — | p95 ≤ 500ms |
| `authn.request.success.duration` | Histogram | — | — |

#### Efficiency Metrics

| Metric | Type | Labels | Target |
|--------|------|--------|--------|
| `authn.jwks.cache.hit.count` | Counter | — | — |
| `authn.jwks.cache.miss.count` | Counter | — | — |
| `authn.jwks.cache.entry.count` | Gauge | — | ≤ 10 |
| `authn.s2s.token.cache.hit_ratio` | Gauge | — | — |
| `authn.s2s.token.cache.entry.count` | Gauge | — | ≤ 100 |

#### Reliability Metrics

| Metric | Type | Labels | Target |
|--------|------|--------|--------|
| `authn.request.failure.count` | Counter | `reason` (unauthorized, service_unavailable, token_acquisition_failed, internal) | — |
| `authn.error.count` | Counter | `type` (unauthorized, unavailable, internal) | — |
| `authn.circuit_breaker.state` | Gauge | `host` | 0 (closed) — label changed from `—` to `host` to reflect per-host keying |
| `authn.circuit_breaker.closed.count` | Counter | `host` | — |
| `authn.http.retry.attempt.count` | Counter | `host`, `outcome` (`success_after_retry`, `exhausted`) | — |
| `authn.http.request.duration` | Histogram | `host`, `endpoint_kind` (`discovery`, `jwks`, `token`) | — |
| `authn.idp.availability` | Gauge | `issuer` | 1 |
| `authn.jwks.refresh.failure.count` | Counter | `issuer` | 0 |

> `authn.circuit_breaker.state` gained a `host` label in this revision — dashboards and alerts that previously aggregated the unlabeled gauge must be updated to aggregate/filter by `host`.

#### Security Metrics

| Metric | Type | Labels | Target |
|--------|------|--------|--------|
| `authn.token.rejection.count` | Counter | `reason` (expired, invalid_sig, missing_tenant, untrusted_issuer, non_jwt) | — |

#### S2S Metrics

| Metric | Type | Labels | Target |
|--------|------|--------|--------|
| `authn.s2s.exchange.count` | Counter | — | — |
| `authn.s2s.exchange.error.count` | Counter | `type` (token_acquisition_failed, service_unavailable) | 0 |

#### SLO Summary

| SLO Target | SLI Metric | Alert Threshold |
|------------|-----------|-----------------|
| JWT validation p95 ≤ 5ms | `authn.jwt.validation.duration` p95 | > 5ms sustained over 5m |
| JWKS cache hit ≥ 99% | `authn.jwks.cache.hit.count / (authn.jwks.cache.hit.count + authn.jwks.cache.miss.count)` | < 99% over 5m window |
| IdP reachability | `authn.idp.availability` | 0 for > 30s |
| Zero untrusted issuer attempts | `authn.token.rejection.count{reason="untrusted_issuer"}` rate | > 0 per 5m (security alert) |
| S2S exchange health | `authn.s2s.exchange.error.count` rate | Error rate > 5% over 5m |

**Distributed tracing**: The plugin propagates OpenTelemetry trace context to all outbound IdP HTTP calls (JWKS fetch, discovery, S2S token exchange). JWT validation is captured as a span under the parent request span, enabling end-to-end latency analysis.

### Production Scale

#### Latency Targets

| Operation | Target (p95) | Target (p99) | Notes |
|-----------|-------------|-------------|-------|
| JWT local validation | ≤ 5ms | ≤ 10ms | Cached JWKS, local crypto |
| JWKS fetch | ≤ 500ms | ≤ 1s | Async refresh; stale-while-revalidate |
| OIDC discovery | ≤ 500ms | ≤ 1s | Cached 1h; startup only |
| S2S exchange (cold) | ≤ 500ms | ≤ 1s | Includes IdP round-trip + JWT validation |
| S2S exchange (warm) | ≤ 1ms | ≤ 5ms | Cached result returned directly (no re-validation) |

#### Capacity

| Metric | Expected |
|--------|----------|
| JWT validations/sec | 10,000+ (local crypto, cached JWKS) |
| JWKS cache entries | 10 (bounded per issuer, few key rotations) |
| S2S token cache entries | ≤ 100 (bounded by configured max) |
| Memory footprint | < 10 MB (JWKS + discovery + token caches) |

#### Tenant Scalability

| Metric | Launch | Growth | Scale |
|--------|--------|--------|-------|
| Tenants (claim-based) | 100 | 500 | 10,000+ |
| OIDC Issuers | 1 | 1–5 | 10+ |
| Active Users | 10,000 | 50,000 | 250,000+ |

### Testing Architecture

#### Testing Levels

| Level | Database | Network | What is real | What is mocked |
|-------|----------|---------|-------------|---------------|
| **Unit** | No DB | No network | Token Validator logic, Claim Mapper logic, error mapping, configuration parsing | JWKS fetch (in-memory keys), OIDC discovery (static config), HTTP client |
| **Integration** | No DB | Mock HTTP server | Full validation pipeline, JWKS refresh, discovery fetch, S2S exchange, circuit breaker | IdP (mock HTTP server returning real JWKS/tokens) |
| **E2E** | No DB | Real HTTP to running IdP | Everything: JWT validation, OIDC discovery, S2S exchange, ClientHub registration | Nothing — full stack with real OIDC IdP |

#### Unit Tests

| What to test | What is mocked | Verification target |
|---|---|---|
| JWT validation — valid token, cached JWKS | In-memory JWKS | `AuthenticationResult` with correct `SecurityContext` fields |
| JWT validation — expired token (also inside the clock-skew leeway) | In-memory JWKS | `Rejected(expired)` |
| JWT validation — invalid signature | Wrong JWKS key | `Rejected(invalid)` (invalid signature) |
| JWT validation — untrusted issuer | Trusted issuers list | `Rejected(invalid)` (untrusted issuer) |
| JWT validation — overlapping issuer patterns | Trusted issuers list with broad + specific patterns | First matching entry is used deterministically |
| JWT validation — non-JWT token | — | `Rejected(invalid)` (unsupported token format) |
| JWT validation — missing `tenant_id` | In-memory JWKS | `Rejected(invalid)` (missing tenant_id) |
| JWT validation — invalid `sub` (not UUID) | In-memory JWKS | `Rejected(invalid)` (invalid subject id) |
| JWT validation — unknown `kid`, JWKS refresh succeeds | Mock JWKS fetch | Validation succeeds after refresh |
| JWT validation — unknown `kid`, JWKS refresh finds no matching key | Mock JWKS fetch (successful response without matching key) | `Rejected(invalid)` (signing key not found) |
| JWT validation — unknown `kid`, JWKS refresh unavailable | Mock JWKS fetch (network/error response) | `ServiceUnavailable` |
| JWT validation — audience mismatch | In-memory JWKS | `Rejected(invalid)` (audience mismatch) |
| Claim mapping — first-party client | Configured first_party_clients | `token_scopes = ["*"]` |
| Claim mapping — third-party client | Configured first_party_clients | `token_scopes = [extracted scopes]` |
| Claim mapping — optional `subject_type` absent | — | `subject_type = None` |
| S2S exchange — cached result | Live stored token | Stored token returned (remainder as `MaxAge`), no HTTP call, no re-validation |
| S2S exchange — same `client_id`, different scopes | Pre-populated result cache for one scope set | Cache miss; token for the new scope set is acquired separately |
| S2S exchange — same `client_id`, same scopes different order | Pre-populated result cache | Cache hit after scope normalization |
| S2S exchange — same `client_id`, different `client_secret` | Pre-populated result cache for old credentials | Cache miss; stale entry is not reused across credential changes |
| S2S exchange — cache miss | Mock HTTP response | Token acquired, validated, result cached |
| S2S exchange — invalid credentials | Mock HTTP 401 `invalid_client` | `Rejected(invalid_client)`, nothing stored |
| S2S exchange — token endpoint not configured | Empty config | `Internal` |
| Error mapping — all categories | — | Each token-endpoint status/error pair maps to exactly its rejection or error category |

#### Integration Tests

| What to test | Setup | Verification target |
|---|---|---|
| Full JWT pipeline with real JWKS fetch | Mock HTTP server serving JWKS | End-to-end: token → `SecurityContext` |
| OIDC discovery → JWKS fetch chain | Mock HTTP server serving `.well-known` + JWKS | Discovery resolves `jwks_uri`, JWKS fetched and cached |
| JWKS key rotation — unknown `kid` triggers refresh | Mock HTTP server with rotating JWKS | New key found after refresh |
| Circuit breaker — trips after N failures | Mock HTTP server returning errors | `ServiceUnavailable` after threshold when no cache can satisfy the request |
| Circuit breaker — recovers in half-open | Mock HTTP server: errors → success | Transitions closed → open → half-open → closed |
| S2S full flow with mock IdP | Mock HTTP server serving token endpoint | `ClientCredentialsRequest` → `Issued(ClientCredentialsResult)` |
| S2S result caching — TTL respected | Mock HTTP server | Second exchange uses the cached `ClientCredentialsResult`; no HTTP call, no re-validation |

### Known Limitations & Technical Debt

| Item | Category | Status |
|------|----------|--------|
| No opaque token introspection | Scope | Intentionally excluded. If needed, implement as a separate plugin or configurable extension. |
| No token revocation checking | Scope | JWT local validation cannot detect revoked tokens before expiry. Short token lifetimes (5–15 min) mitigate this. For real-time revocation, implement token introspection or a separate revocation-check plugin. |
| No multi-issuer federation per tenant | Scope | Each tenant is served by exactly one issuer. Multiple issuers serving the same tenant (cross-issuer federation) is not supported. If needed, consolidate at the IdP level or partition tenants so each has a single issuer. |
| No JWKS pinning | Security | Optional JWKS key ID pinning for production environments is documented as a security consideration but not implemented in v1. |
| No shared cache for out-of-process mode | Reliability | In out-of-process (sidecar) deployment, each instance maintains its own in-memory caches. Shared caching (e.g., Redis) for JWKS across instances is deferred. |
| Signing-key removal is not immediate | Security | A removed key keeps validating until the JWKS cache drops it (fresh 1h; stale up to 24h while the IdP is unreachable), and a result obtained just before that can be reused for its `MaxAge` (30s default, 300s maximum) by remote consumers. |
| `client_secret_basic` not supported | Scope | The token endpoint is called with `client_secret_post` only. |
| No background S2S refresh in the plugin | Design | The plugin has no refresh point and no background work. Renewal ahead of expiry is done by the out-of-process SDK cache in each consumer (`authn-resolver-sdk`, [resolver DESIGN §4.1](../../../docs/DESIGN.md#41-sdk-cache-behaviour)), which calls the resolver with the digest of the token it holds; the plugin then returns a newer live token or issues one shared replacement. In-process callers have no SDK cache: they get the stored token until it expires, then a miss issues. |

## 5. Traceability

- **PRD**: [`PRD.md`](PRD.md)
- **ADRs**: No standalone ADRs for this plugin — key decisions documented in Principles/Constraints sections above.
- **Plugin Design Authority**: This document is the authoritative OIDC AuthN plugin design: configuration schema, JWT validation flow, claim mapping, caching strategy, S2S flow, and error handling.
- **Gears Architecture References**:
  - [Gears Auth Design](../../../../../../docs/arch/authorization/DESIGN.md) — Gateway + Plugin architecture, AuthN/AuthZ separation, SecurityContext structure, Token Scopes
  - [ADR 0002: Split AuthN and AuthZ Resolvers](../../../../../../docs/arch/authorization/ADR/0002-split-authn-authz-resolvers.md)
  - [ADR 0003: AuthN Resolver Minimalist Interface](../../../../../../docs/arch/authorization/ADR/0003-authn-resolver-minimalist-interface.md)
- **Standards**:
  - [RFC 7519 — JSON Web Token (JWT)](https://datatracker.ietf.org/doc/html/rfc7519)
  - [RFC 7517 — JSON Web Key (JWK)](https://datatracker.ietf.org/doc/html/rfc7517)
  - [RFC 6749 — OAuth 2.0 Authorization Framework](https://datatracker.ietf.org/doc/html/rfc6749)
  - [OpenID Connect Core 1.0](https://openid.net/specs/openid-connect-core-1_0.html)
  - [OpenID Connect Discovery 1.0](https://openid.net/specs/openid-connect-discovery-1_0.html)
- **Existing Code**:
  - [`authn-resolver-sdk/src/contract.rs`](../../../authn-resolver-sdk/src/contract.rs) — Consumer and plugin contracts (`AuthNResolverApi`, `AuthNResolverPluginBackend`)
  - [`authn-resolver-sdk/src/models.rs`](../../../authn-resolver-sdk/src/models.rs) — Wire models and outcomes
  - [`authn-resolver-sdk/src/error.rs`](../../../authn-resolver-sdk/src/error.rs) — Rejection reasons
  - [`authn-resolver-sdk/src/gts.rs`](../../../authn-resolver-sdk/src/gts.rs) — GTS schema definition
  - [`toolkit-security/src/context.rs`](../../../../../../libs/toolkit-security/src/context.rs) — SecurityContext
