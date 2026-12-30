---
description: "Tenant Resolver and its SDK define how gears read the tenant hierarchy in process and over REST, with shared traversal rules, error handling and deployment options."
---

# Technical Design — Tenant Resolver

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
  - [4.1 Paging and draining](#41-paging-and-draining)
  - [4.2 Rules for plugins](#42-rules-for-plugins)
  - [4.3 Platform plane and request observability](#43-platform-plane-and-request-observability)
  - [4.4 Design rationale](#44-design-rationale)
  - [4.5 Verification strategy](#45-verification-strategy)
  - [4.6 Known limitations](#46-known-limitations)
  - [4.7 Scope boundaries](#47-scope-boundaries)
- [5. Traceability](#5-traceability)

<!-- /toc -->

- [ ] `p3` - **ID**: `cpt-cf-tenant-resolver-design-v1`

## 1. Architecture Overview

### 1.1 Architectural Vision

Tenant Resolver gives gears a single API for reading the tenant hierarchy, regardless of where tenants are stored.
Gears call `PlatformTenantResolverApi`. The resolver selects a plugin through the Types Registry and delegates
reads to its `TenantResolverPluginBackend`. The resolver handles request validation, error normalisation and tracing.
The [tenant model](../../../../docs/arch/authorization/TENANT_MODEL.md) defines the hierarchy, its single root
and its barriers.

ToolKit binds the contract to a local client when the resolver runs in the same process, or to a REST client
otherwise. Both bindings return the same data and error categories, so the resolver's placement is a deployment
decision.

Both contracts operate on the platform plane. Local calls carry no identity. Remote calls require a workload
credential, used only for authentication and diagnostics. Results are independent of the caller.

`get_descendants` uses cursor-based pagination. The SDK provides `get_all_descendants` to retrieve the
entire subtree or fail. The resolver caches only the selected plugin instance id.

### 1.2 Architecture Drivers

#### Functional Drivers

| Requirement | Design Response |
|-------------|------------------|
| `cpt-cf-tenant-resolver-fr-get-tenant` | `get_tenant` looks up a tenant by id. `get_root_tenant` requires exactly one root (§3.3). |
| `cpt-cf-tenant-resolver-fr-get-tenants` | `get_tenants` accepts up to 1000 ids with an optional status filter (§3.3). |
| `cpt-cf-tenant-resolver-fr-ancestors` | `get_ancestors` returns the ancestor chain according to `BarrierMode` (§4.2). |
| `cpt-cf-tenant-resolver-fr-descendants` | `get_descendants` returns an ordered page with barrier, status and depth controls (§4.1). |
| `cpt-cf-tenant-resolver-fr-whole-subtree` | `get_all_descendants` reads the entire subtree or fails, with an optional count limit and deadline (§4.1). |
| `cpt-cf-tenant-resolver-fr-is-ancestor` | `is_ancestor` checks ancestry according to `BarrierMode` (§4.2). |
| `cpt-cf-tenant-resolver-fr-caller-independent` | Both contracts use the platform plane. Results are independent of caller identity (§4.3). |
| `cpt-cf-tenant-resolver-fr-local-and-remote` | `#[toolkit::consumes]` provides either a local or REST client (§3.8). |
| `cpt-cf-tenant-resolver-fr-remote-role` | `rest.enabled` controls REST access and directory registration. The first read triggers plugin selection (§3.6). |
| `cpt-cf-tenant-resolver-fr-plugin-delegation` | The resolver selects a locally registered plugin by vendor and lowest priority value (§3.2). |
| `cpt-cf-tenant-resolver-fr-uniform-plugins` | The SDK provides shared paging, cursor handling and conformance tests (§4.2). |
| `cpt-cf-tenant-resolver-fr-test-support` | The SDK's `test-util` feature provides `MockTenantResolver` and the conformance suite (§3.2). |

#### NFR Allocation

| NFR ID | NFR Summary | Allocated To | Design Response | Verification Approach |
|--------|-------------|--------------|-----------------|----------------------|
| `cpt-cf-tenant-resolver-nfr-fail-closed` | Distinguish absence from failure | Resolver, SDK | Validate tenant ids, normalise errors and reject incomplete results (§3.3) | Error mapping, invalid responses and outage tests |
| `cpt-cf-tenant-resolver-nfr-request-observability` | Trace hierarchy reads | Resolver | Record request parameters for both bindings (§4.3) | Verify captured spans |
| `cpt-cf-tenant-resolver-nfr-diagnostic-hygiene` | Keep external diagnostics private | Resolver, SDK, ToolKit | Use fixed error messages and structured reason codes | Verify injected diagnostic text never reaches errors or logs |
| `cpt-cf-tenant-resolver-nfr-bounded-requests` | Bound requests and results | Resolver, SDK | Enforce batch, page, cursor, body and drain limits (§4.1) | Boundary and overflow tests |
| `cpt-cf-tenant-resolver-nfr-drain-cost` | Minimise backend calls | SDK | Request the largest useful page (§4.1) | Verify one call for 5000 descendants and two for 5001 |
| `cpt-cf-tenant-resolver-nfr-compatibility` | Support additive changes | SDK models | Use extensible structs and ignore unknown fields | Wire-format tests and `cargo semver-checks` |
| `cpt-cf-tenant-resolver-nfr-remote-authentication` | Authenticate remote workloads | REST host, deployment | Require workload credentials and encrypted transport | REST and e2e authentication tests |

#### Key ADRs

These platform decisions constrain the resolver design. [Section 4.4](#44-design-rationale)
explains the choices specific to Tenant Resolver.

| Decision | ADR |
|----------|-----|
| Single root tenant | [ADR-0004](../../../../docs/arch/authorization/ADR/0004-single-root-tenant-model-topology.md) |
| REST first for out-of-process gears | [ADR-0002 (toolkit-oop)](../../../../docs/arch/toolkit-oop/ADR/0002-cpt-cf-adr-rest-first-oop.md) |
| Workload credentials on the platform plane | [ADR-0008 (toolkit-oop)](../../../../docs/arch/toolkit-oop/ADR/0008-cpt-cf-adr-two-plane-auth.md) |

### 1.3 Architecture Layers

- [ ] `p3` - **ID**: `cpt-cf-tenant-resolver-tech-stack`

```mermaid
graph TD
    C[Consumer gear] -->|PlatformTenantResolverApi| B{binding}
    B -->|local| L[LocalClient]
    B -->|remote| R[Sanitized REST client] -->|/tenant-resolver/v1/platform| H[REST surface]
    H --> L
    L --> S[Resolver service] -->|TenantResolverPluginBackend| P[Plugin] --> T[(Tenant source)]
    S -.->|plugin instances| TR[Types Registry]
    R -.->|endpoint| D[Service directory]
```

| Layer | Responsibility | Technology |
|-------|---------------|------------|
| SDK (`cf-gears-tenant-resolver-sdk`) | Contracts, models, paging, errors, REST bindings and test support | Rust, ToolKit contract macros, Tokio |
| Resolver (`cf-gears-tenant-resolver`) | Plugin selection, validation, delegation, tracing and REST serving | Rust gear, ClientHub, Types Registry |
| Plugin interface | Tenant source access and hierarchy traversal | `TenantResolverPluginBackend`, GTS-scoped registration |

## 2. Principles & Constraints

### 2.1 Design Principles

#### Caller-independent reads

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-principle-caller-independent`

Both contracts take a `PlatformSecurityContext`. Caller identity is used only for diagnostics.
Authorization determines tenant visibility for end users.

#### Fail closed

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-principle-fail-closed`

Only a tenant `NotFound` naming an id the operation can report missing establishes absence (§3.3). Unavailable services,
invalid responses and incomplete reads return errors.

#### Safe diagnostics

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-principle-no-foreign-text`

The resolver and REST clients rebuild errors using fixed messages. Logs contain operation names,
categories and reason codes without plugin or peer messages.

#### Shared semantics

- [ ] `p2` - **ID**: `cpt-cf-tenant-resolver-principle-shared-semantics`

The SDK defines request validation, paging and cursor handling. The conformance suite verifies
consistent hierarchy behaviour across plugins.

### 2.2 Constraints

#### Plugins run in the resolver's process

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-constraint-plugins-in-process`

The plugin contract has no remote projection. The resolver host must include the plugin and its local dependencies.

#### Contract compatibility

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-constraint-new-method-breaks`

`#[toolkit::contract]` generates no default method bodies, so adding a method breaks every implementation.
Optional fields allow requests and responses to evolve without changing method signatures. Peers ignore
unknown fields, so callers can rely on an option only if the resolver supports it. Extending `TenantStatus`
requires coordination because clients reject unknown values.

#### Directory visibility

- [ ] `p2` - **ID**: `cpt-cf-tenant-resolver-constraint-server-host`

An out-of-process host advertises only its root gear and co-hosted system providers. Tenant Resolver must
run as the root gear (`tenant-resolver-oop`) or on a server host to be discoverable.

#### REST host requirement

- [ ] `p2` - **ID**: `cpt-cf-tenant-resolver-constraint-rest-host`

The resolver declares the `rest` capability and requires a REST host even when `rest.enabled` is false.

## 3. Technical Architecture

### 3.1 Domain Model

The SDK defines tenant data, query options and cursors as Rust types with Serde and OpenAPI schemas.

- [ ] `p2` - **ID**: `cpt-cf-tenant-resolver-entity-tenant`

| Entity | Description |
|--------|-------------|
| `TenantId` | UUID newtype identifying a tenant. |
| `TenantInfo` | `id`, `name`, `status`, `self_managed`, optional `tenant_type` (wire `type`) and `parent_id`. |
| `TenantRef` | `TenantInfo` without `name`, used for hierarchy reads. |
| `TenantStatus` | `active`, `suspended`, `deleted` (SMALLINT 1, 2, 3 respectively). Unknown values are rejected. |
| `BarrierMode` | Serialises as `respect` (default) or `ignore`. |
| `DescendantsCursor` | Opaque cursor bound to a descendants query (§4.1). |

**Relationships**

The hierarchy has exactly one root. Every other tenant has one parent identified by `parent_id`.
A `self_managed` tenant forms a barrier between its ancestors and its subtree.

**Request options and defaults**

The six [contract operations](#sdk-interfaces) use `#[non_exhaustive]` request, options and response
structs with `new` and `with_*` constructors. `GetTenantOptions` and `GetRootTenantOptions` have no fields.
They keep the same extensible signature as the other reads.

| Field | Type | Applies to | Defaults and limits |
|-------|------|------------|----------------------|
| `ancestor_id`, `descendant_id` | `TenantId` | Ancestry check | Both required. |
| `ids` | `Vec<TenantId>` | Batch lookup | Required. Up to 1000 entries, including repeats. |
| `status` | `Vec<TenantStatus>` | Batch and descendant reads | All statuses. An empty list has the same effect. |
| `barrier_mode` | `BarrierMode` | Ancestors, descendants and ancestry checks | `respect` stops at [self-managed boundaries](#42-rules-for-plugins). |
| `max_depth` | `u32` | Descendant reads | Unlimited. Depth 0 is the starting tenant, depth 1 its children. |
| `limit` | `u32` | One descendant page | 500 items. Valid range is 1–5000. |
| `cursor` | `DescendantsCursor` | One descendant page | Start at the first eligible descendant. |

Lookups return `TenantInfo`. Hierarchy reads use `TenantRef` to avoid repeating names along a chain or
across a subtree. Both `GetAncestorsResponse` and `GetDescendantsPage` carry the starting `tenant`
separately, so even an empty list identifies the tenant that was read.

### 3.2 Component Model

```mermaid
graph LR
    subgraph SDK
      M[Contracts and models]
      PG[Paging]
      X[Drain helper]
      RC[REST clients]
      T[Test support]
    end
    subgraph Resolver
      S[Resolver service]
      RS[REST surface]
      O[Out-of-process binary]
    end
    P[Plugins]
    RC --> RS --> S --> P
    P --> PG
    X --> M
    T --> PG
    O --> S
```

#### Contracts and models

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-component-contracts`

The SDK defines `PlatformTenantResolverApi` for consumers and `TenantResolverPluginBackend` for plugins.
Both share the same operations, models and canonical errors.

The SDK also provides request validation, response identity checks (§3.3), tenant absence helpers and
the `TenantResolverPluginSpecV1` schema.

The generated lazy client resolves the planned local provider or the consumer's own remote proxy.
A call before that target registers returns `ServiceUnavailable` by default.

#### Paging

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-component-paging`

The SDK defines the cursor format, query binding, traversal order and page limits. `paginate` builds
pages from a loaded subtree. Sources with native paging can use `resume_path` and `cursor_after` (§4.1).

#### Drain helper

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-component-drain`

`PlatformTenantResolverApiExt::get_all_descendants` retrieves all matching descendants over either binding.
It validates page continuity and enforces the caller's count limit and deadline (§4.1).

#### REST clients

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-component-rest-clients`

The `rest-client` feature provides two implementations of the consumer contract.

- `PlatformTenantResolverApiRestResolvingClient` discovers the resolver through the service directory.
- `PlatformTenantResolverApiRestClient` uses a fixed endpoint.

Both validate requests before sending, attach workload credentials and normalise errors (§3.3).
The generated client handles retries.

#### Resolver service

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-component-service`

The resolver provides `PlatformTenantResolverApi` through `TenantResolverLocalClient` and selects a plugin
in three steps.

1. List `TenantResolverPluginSpecV1` instances through `PlatformTypesRegistryApi`, with a 30-second budget per attempt.
2. Keep locally registered instances matching the configured vendor (default `constructorfabric`).
3. Select the lowest priority value. Ties follow registry order (ascending `gts_id`).

The resolver caches the selected instance id and looks up its scoped client in ClientHub on every call.
Local and REST calls share the same selection. Failed selections are never cached (§3.6).

For each read, the resolver validates the request, forwards hierarchy options unchanged, checks the response,
normalises errors (§3.3) and records request parameters (§4.3).

The resolver imposes no timeout on plugin calls. It neither filters results nor caches tenant data.

#### REST surface

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-component-rest-surface`

When `rest.enabled` is true, the resolver mounts the SDK's REST routes on its own local client and
allows the host to advertise it in the service directory. The host authenticates workloads.
`rest.max_body_bytes` limits the request body of each POST operation.

#### Plugin interface

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-component-plugins`

Plugins implement `TenantResolverPluginBackend` and register their clients under a GTS instance id.
They provide tenant data and enforce the hierarchy rules defined in §4.2, using the SDK's validation
and paging helpers.

#### Test support

- [ ] `p2` - **ID**: `cpt-cf-tenant-resolver-component-test-support`

The SDK's `test-util` feature provides `MockTenantResolver` and a shared conformance suite.

The mock supports tenant trees, isolated tenants, real backends, call inspection, delays, failures and
malformed responses. The conformance suite verifies common behaviour across all plugins and hierarchy
semantics for multi-node implementations.

### 3.3 API Contracts

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-interface-contracts`

The SDK defines two [Rust contracts](#sdk-interfaces) (`#[toolkit::contract]`, `v1`) and a
[REST projection](#endpoints-overview) of the consumer contract (`#[toolkit::rest_contract]`).

`TenantResolverPluginSpecV1` defines the GTS plugin schema
`gts.cf.toolkit.plugins.plugin.v1~cf.core.tenant_resolver.plugin.v1~` (`cpt-cf-tenant-resolver-contract-plugin-spec`).
Plugins publish instances with vendor and priority and register their backends in ClientHub under the
corresponding instance id.

The PRD defines `cpt-cf-tenant-resolver-interface-consumer-api`,
`cpt-cf-tenant-resolver-interface-plugin-backend` and `cpt-cf-tenant-resolver-interface-rest`.

#### SDK interfaces

Consumers call `PlatformTenantResolverApi`. The resolver calls `TenantResolverPluginBackend` in process.
Both traits expose the same six asynchronous reads. Each takes a `PlatformSecurityContext` first and
returns `Result<Response, CanonicalError>`. Only the consumer API has a REST projection.

| Operation | Arguments after context | Response | Result fields |
|-----------|-------------------------|----------|---------------|
| `get_tenant` | `TenantId`, `GetTenantOptions` | `GetTenantResponse` | `tenant: TenantInfo` in any status |
| `get_root_tenant` | `GetRootTenantOptions` | `GetRootTenantResponse` | `tenant: TenantInfo` with no parent |
| `get_tenants` | `GetTenantsRequest` | `GetTenantsResponse` | `tenants: Vec<TenantInfo>` |
| `get_ancestors` | `TenantId`, `GetAncestorsOptions` | `GetAncestorsResponse` | `tenant` and `ancestors: Vec<TenantRef>`, parent first |
| `get_descendants` | `TenantId`, `GetDescendantsOptions` | `GetDescendantsPage` | `tenant`, `items: Vec<TenantRef>` and `page_info` |
| `is_ancestor` | `IsAncestorRequest` | `IsAncestorResponse` | `is_ancestor: bool` |

The SDK extension `PlatformTenantResolverApiExt` adds two helpers to every consumer binding.
Both use the existing backend methods and REST routes.

- `get_many_tenants(ctx, request)` streams batches of `TenantInfo`. It calls `get_tenants` with up to
  1000 distinct ids at a time, keeping the status filter. Each id is requested once. An empty input
  makes no calls. The stream stops on the first error, including a repeated or unrequested id in a reply.
- `get_all_descendants(ctx, id, options)` calls `get_descendants` once per page. It takes
  `GetAllDescendantsOptions` and returns `AllDescendants` with the starting `tenant` and a `descendants`
  vector, or a `CanonicalError`. See [§4.1](#41-paging-and-draining) for count limits, deadlines and
  consistency guarantees.

#### Endpoints Overview

All six endpoints are internal, unstable and retryable. The base path is `/tenant-resolver/v1/platform`.
Both POST operations are safe reads. A batch of 1000 ids can exceed URL limits.
An ancestry check takes a named pair of ids and a barrier mode in one JSON request.
The backend can check the relationship directly without loading the entire ancestor chain.

| SDK operation | Method | Path | Description |
|---------------|--------|------|-------------|
| `get_tenant` | `GET` | `/tenants/{id}` | A single tenant |
| `get_root_tenant` | `GET` | `/root-tenant` | The unique root tenant |
| `get_tenants` | `POST` | `/tenants:batchGet` | Batch lookup of up to 1000 ids |
| `get_ancestors` | `GET` | `/tenants/{id}/ancestors` | Unpaged ancestor chain, parent first |
| `get_descendants` | `GET` | `/tenants/{id}/descendants` | One page of descendants |
| `is_ancestor` | `POST` | `/tenants:checkAncestry` | Strict ancestry check |

#### Common rules

- **Authentication.** The host validates `X-ToolKit-Internal-Token` before dispatch. Missing or invalid
  credentials return `401`. An accompanying `Authorization` header returns `401 MIXED_CREDENTIALS`.
- **Parameters.** Path ids are UUIDs. GET requests use the [option names and defaults](#31-domain-model)
  as query parameters. Repeat `status` for multiple values, as in `?status=active&status=suspended`.
  Unknown keys are ignored. Unknown status and barrier values are rejected.
- **Batch lookup.** `get_tenants` accepts up to 1000 ids and an optional list of distinct statuses.
  Missing ids are omitted, duplicate ids are returned once, and result order is unspecified.
  An empty status filter includes all statuses. Types Registry returns an outcome per key in
  its `batchGet` response. Tenant Resolver returns only matching tenants.
- **Ancestry check.** `checkAncestry` requires `ancestor_id` and `descendant_id`. Omit `barrier_mode`
  to use `respect`. A tenant is never its own ancestor.
- **Body limit.** `rest.max_body_bytes` must be positive and defaults to 64 KiB. Enabling REST
  requires at least 39 051 bytes for 1000 UUIDs and all three statuses in compact SDK JSON.
  Larger encodings that exceed the configured limit receive `413`.
- **Registration.** The SDK's `rest-server` feature
  registers generated `OperationBuilder` routes with `platform_authenticated` and extends OpenAPI
  with the applicable error responses.
- **Responses.** HTTP 200 carries `application/json`. Failures use RFC 9457 `application/problem+json`.
  All handler responses carry `Cache-Control: no-store`.

#### Wire examples

In these examples, the root tenant has two active children. The paths are relative to
`/tenant-resolver/v1/platform`. The host builds the security context from the workload token in
the request header. The JSON body contains only operation data.

**Batch lookup.** `POST /tenants:batchGet` with `Content-Type: application/json` requests two ids.
Only the first exists.

```json
{
  "ids": ["00000000-0000-4000-8000-00000000c002", "00000000-0000-4000-8000-00000000c0ff"],
  "status": ["active"]
}
```

The HTTP 200 response contains one tenant. A single lookup for the missing id would return 404.

```json
{
  "tenants": [{
    "id": "00000000-0000-4000-8000-00000000c002",
    "name": "managed-a",
    "status": "active",
    "parent_id": "00000000-0000-4000-8000-00000000c001",
    "self_managed": false
  }]
}
```

**Ancestry check.** `POST /tenants:checkAncestry` with `Content-Type: application/json` checks
whether the root is an ancestor of its first child.

```json
{
  "ancestor_id": "00000000-0000-4000-8000-00000000c001",
  "descendant_id": "00000000-0000-4000-8000-00000000c002",
  "barrier_mode": "respect"
}
```

The HTTP 200 response is `{"is_ancestor": true}`.

**First page.** `GET /tenants/00000000-0000-4000-8000-00000000c001/descendants?limit=1` returns
the starting tenant and one descendant.

```json
{
  "tenant": {
    "id": "00000000-0000-4000-8000-00000000c001",
    "status": "active",
    "self_managed": false
  },
  "items": [{
    "id": "00000000-0000-4000-8000-00000000c002",
    "status": "active",
    "parent_id": "00000000-0000-4000-8000-00000000c001",
    "self_managed": false
  }],
  "page_info": {"limit": 1, "next_cursor": "AYJ08ct-cCfqHEgLDOCCnCMAAAAAAABAAIAAAAAAAMAC"}
}
```

Pass `page_info.next_cursor` back as `cursor` on the same query. The final page omits `next_cursor`.

**Missing tenant.** `GET /tenants/00000000-0000-4000-8000-00000000c0ff` returns HTTP 404.

```json
{
  "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.not_found.v1~",
  "title": "Not Found",
  "status": 404,
  "detail": "tenant not found",
  "instance": "/tenant-resolver/v1/platform/tenants/00000000-0000-4000-8000-00000000c0ff",
  "context": {
    "resource_type": "gts.cf.core.am.tenant.v1~",
    "resource_name": "00000000-0000-4000-8000-00000000c0ff"
  }
}
```

A gateway can also return 404 for a missing route. The SDK recognises tenant absence only from the
typed Problem and matching resource id. A generic 404 becomes `ServiceUnavailable`.

#### Error surface

Both contracts return `CanonicalError` on failure.

| Status | Category | When |
|--------|----------|------|
| `400` | `InvalidArgument` | Invalid limit, cursor, batch, path UUID or malformed JSON |
| `401` | `Unauthenticated` | Missing, invalid or mixed credentials |
| `403` | `PermissionDenied` | Reserved for backend refusal |
| `404` | `NotFound` | A requested tenant is missing |
| `413` | `InvalidArgument` | Either POST body exceeds the configured limit |
| `415` | `InvalidArgument` | Missing or incorrect JSON content type |
| `422` | `InvalidArgument` | Valid JSON with the wrong shape or field types |
| `500` | `Internal` | Invalid backend data, inconsistent tenant ids, root count violations, cursor encoding failure or unexpected errors |
| `503` | `ServiceUnavailable` | Registry outage, missing or unavailable plugin |
| `504` | `DeadlineExceeded` | Host response deadline exceeded (default 30 seconds) |

A malformed path UUID produces a 400 `about:blank` Problem before dispatch.
In a `checkAncestry` body, a missing id, a malformed UUID string or an unknown barrier mode string
returns 422. The JSON extractor rejects an explicit `null` barrier mode with 400.
Invalid page limits and
cursors carry the field violation reasons `INVALID_LIMIT` and `INVALID_CURSOR` respectively.
The host deadline is configurable through `oop_http.request_limits.request_timeout` or the API gateway's
`defaults.request_timeout`.

#### Response validation

The SDK defines the same checks for both boundaries. The resolver validates plugin responses and
both REST clients validate remote responses. Violations return `Internal`.

| Operation | Success validation | Allowed tenant `NotFound` |
|-----------|--------------------|---------------------------|
| `get_tenant`, `get_ancestors`, `get_descendants` | Starting tenant matches the requested id | Requested id only |
| `get_tenants` | Every returned id belongs to the request | None |
| `get_root_tenant` | The backend guarantees exactly one root | None |
| `is_ancestor` | Boolean result | Either input id, ancestor first if both are missing |

A tenant `NotFound` carries resource type `gts.cf.core.am.tenant.v1~` and the tenant UUID as resource name.
Plugins use `tenant_not_found` to construct it. Consumers recognise it with `is_tenant_not_found`.
If both tenants exist and the first is outside the second's visible ancestor chain,
the result is HTTP 200 with `{"is_ancestor":false}`.

#### Error normalisation

**Plugin → Resolver.** The resolver preserves valid tenant `NotFound`, `InvalidArgument`, `PermissionDenied`
and `ServiceUnavailable` errors, including applicable retry hints. All other categories become `Internal`,
including a plugin's `DeadlineExceeded`.

**REST client → Consumer.** The SDK rebuilds errors with fixed messages and preserves applicable retry hints.

- Generic `404` responses, missing endpoints, network failures and open circuit breakers become `ServiceUnavailable`.
- Transport timeouts and HTTP `504` become `DeadlineExceeded`.
- Undecodable responses, including unknown tenant statuses, become `Internal`.
- Authentication and permission errors retain their categories with fixed reasons
  `TENANT_RESOLVER_CALL_UNAUTHENTICATED` and `TENANT_RESOLVER_CALL_DENIED`.
- `Unauthenticated` is about the consumer's own workload credential. The client logs the rejection as an error, without
  the credential or the resolver's text. Consumers report it to their callers as an unavailable dependency, never as a
  refusal of the caller.

A resolver Problem counts as a response for the client's circuit breaker.

### 3.4 Internal Dependencies

| Dependency | Interface | Purpose |
|------------|-----------|---------|
| Types Registry | `PlatformTypesRegistryApi`, GTS publication | Plugin discovery and registration |
| REST host | Route registration, workload middleware | Remote access and authentication |
| Service directory | Presence and resolution | Remote resolver discovery |
| ToolKit security | `PlatformSecurityContext` | Platform-plane context |
| ToolKit runtime | `provides`, `consumes`, ClientHub | Contract binding |

Consumers depend on the SDK with the `rest-client` feature and declare
`#[toolkit::consumes(contract = tenant_resolver_sdk::PlatformTenantResolverApi, from = "tenant-resolver")]`.
They require no `deps` edge to the resolver or Cargo dependency on its gear crate. ToolKit wires remote
clients after `init`. Consumers of a required contract keep the handle returned by
`ctx.client_hub().bind::<dyn PlatformTenantResolverApi>()?` during `init`. ToolKit checks the local
registration or remote proxy at startup. Optional lookups use `try_get::<dyn PlatformTenantResolverApi>()`
at call time. This choice does not change discovery readiness for a declared consumer.

### 3.5 External Dependencies

Tenant Resolver has no direct external dependencies. Plugins own access to their tenant sources.

### 3.6 Interactions & Sequences

#### Remote hierarchy read

**ID**: `cpt-cf-tenant-resolver-seq-remote-read`

**Use cases**: `cpt-cf-tenant-resolver-usecase-remote-consumer`

**Actors**: `cpt-cf-tenant-resolver-actor-consumer-gear`, `cpt-cf-tenant-resolver-actor-directory`

```mermaid
sequenceDiagram
    participant C as Consumer gear
    participant RC as REST client (consumes)
    participant D as Directory
    participant H as Resolver host middleware
    participant S as Resolver service
    participant P as Plugin
    C ->> RC: get_ancestors(marker, id, options)
    RC ->> D: resolve tenant-resolver
    D -->> RC: endpoint
    RC ->> H: GET /tenants/{id}/ancestors + workload token
    H ->> S: get_ancestors(workload identity, id, options)
    S ->> S: start the request span
    S ->> P: get_ancestors
    P -->> S: chain or error
    S ->> S: answer is about id, else Internal
    S -->> H: response or normalised error
    H -->> RC: 200 JSON or Problem
    RC ->> RC: answer is about id, else Internal
    RC -->> C: response or normalised error
```

A fixed endpoint skips directory lookup. On a local call, the client invokes the same resolver service
directly. The REST clients validate batch and descendant options before sending. The resolver validates
them again before delegation, so both paths enforce the same limits.

#### Whole-subtree read

**ID**: `cpt-cf-tenant-resolver-seq-drain`

**Use cases**: `cpt-cf-tenant-resolver-usecase-subtree-policy`

**Actors**: `cpt-cf-tenant-resolver-actor-consumer-gear`

```mermaid
sequenceDiagram
    participant C as Consumer gear
    participant X as get_all_descendants
    participant R as PlatformTenantResolverApi
    C ->> X: id, options (bounded or unbounded, deadline)
    loop until no next_cursor
        X ->> R: get_descendants(id, limit from the remaining budget (section 4.1), cursor)
        R -->> X: page (tenant, items, page_info.next_cursor)
        X ->> X: check deadline, page and cursor, then the bound
    end
    X -->> C: whole subtree, or the first error
```

The SDK keeps the cursor and accumulated results. Each page is an independent call over either binding.
The resolver holds no traversal state between requests.

#### Start-up of the remote role

**ID**: `cpt-cf-tenant-resolver-seq-remote-start`

**Use cases**: `cpt-cf-tenant-resolver-usecase-dedicated`

**Actors**: `cpt-cf-tenant-resolver-actor-operator`, `cpt-cf-tenant-resolver-actor-directory`,
`cpt-cf-tenant-resolver-actor-plugin`, `cpt-cf-tenant-resolver-actor-plugin-author`

```mermaid
sequenceDiagram
    participant G as Resolver gear
    participant TR as Types Registry
    participant D as Directory
    participant T as ToolKit host
    T ->> TR: publish resolver schema and plugin instance before init
    TR -->> T: admit both within the publication budget
    T ->> G: init: validate config
    T ->> G: mount routes
    T ->> D: register presence
    T ->> G: forward the first authenticated read
    G ->> TR: list plugin instances
    TR -->> G: instances
    G ->> G: select and cache the matching local instance id
    G -->> T: result of the read or an error
```

**Publication.** Before application `init`, ToolKit publishes the resolver schema and plugin instances
whether or not REST is enabled. Each publisher retries registry outages within its own
`gears.<publisher>.config.gts_publication.timeout` (default 120 seconds, maximum 10 minutes).
Rejection or timeout stops startup before selection.

**Selection.** Plugins bind their scoped clients in `init`. In either role the first call that needs
a plugin triggers selection. Each attempt has a [30-second budget](#resolver-service). If selection
fails, the resolver logs the vendor and reason code and retries selection on the next call.

| Selection result | Read behaviour |
|------------------|----------------|
| A locally registered plugin matches | Cache its instance id and delegate the read. |
| Registry outage, vendor mismatch or missing client | Return `ServiceUnavailable` (HTTP 503). |
| Invalid instance or other registry error | Return `Internal` (HTTP 500). |

### 3.7 Database schemas & tables

Tenant Resolver has no persistent state, tables or migrations. The tenant source owns storage and recovery.

### 3.8 Deployment Topology

- [ ] `p2` - **ID**: `cpt-cf-tenant-resolver-topology-variants`

#### Choosing a deployment

A consumer uses the local binding when its process runs Tenant Resolver. Otherwise, it calls
the same contract over REST using directory discovery or a configured endpoint. A resolver
can serve both kinds of callers at once. Enabling REST leaves local calls in process.

| Aspect | Local binding | Remote binding |
|--------|---------------|----------------|
| Deployment | The consumer, resolver and plugin run in one process. | Consumers share a resolver endpoint on an existing server or a dedicated service. |
| Latency | No network hop to the resolver. Source reads may still involve I/O. | Each read adds a round trip, including each page of a subtree. Neither the SDK nor the resolver caches tenant answers. |
| Availability | A resolver failure affects its host. The source must still be reachable. | Losing all replicas affects every remote consumer. Calls fail with `ServiceUnavailable` or `DeadlineExceeded`. |
| Source access | Every resolver host needs the backend, its configuration and source access. | Only provider hosts need them. Each consumer needs a workload credential and protected transport. |
| Updates | Roll out a backend change to every host that bundles it. | Roll out wire-compatible changes to resolver hosts independently of consumers. |
| Load | Capacity scales with the consumer hosts. Each host issues its own source reads. | Replicas share traffic across consumers. Each page still requires a backend call. |
| Consistency | Per-host configuration can drift. | Central configuration reduces drift, but replicas must still agree on the tree. |
| Diagnostics | Request spans identify the caller as `local`. | Spans carry the authenticated workload label. |

**Prefer local calls** for frequent hierarchy reads when the consumer host can access the source.
For example, reading 5001 matching descendants on a stable tree takes two page calls without retries.
A local binding avoids both network round trips to the resolver.

**Prefer remote calls** when many consumer hosts would otherwise need the same source credentials,
configuration and backend releases. All resolver instances must serve the same tree. A failed
local read never triggers automatic failover to a remote resolver.

#### Selecting the remote host

Enable `rest.enabled` only on instances that should accept remote calls. An existing server can
serve the remote role when it already runs the required gears and has capacity for the shared load.
For example, a server running Account Management can expose the resolver with AM's plugin.

Use a separate process for independent scaling, upgrades or failure isolation. The supplied
`tenant-resolver-oop` binary links only the static plugin. Check the
[packaging limits](#46-known-limitations) before choosing a host.

#### Configuration and discovery

- **Provider.** Resolver configuration accepts `vendor`, `rest.enabled`
  and `rest.max_body_bytes`. Unknown fields fail startup. Only `gears.tenant-resolver.config.rest.enabled: true`
  mounts the [internal routes](#endpoints-overview) and allows directory registration. The default is `false`.
- **Local binding.** The gear always binds its own contract locally.
  Configuring REST at `gears.tenant-resolver.clients.provides.platform_tenant_resolver_api` fails startup.
  A remote binding there could route the provider back to itself.
- **Discovery.** To advertise the resolver, connect the server host to a directory. On an out-of-process
  (OoP) host, set `oop_http.advertise_uri` and run the resolver as the root gear. The host cannot
  advertise a co-hosted application gear.
- **Registry.** Each GTS publisher needs a local registry, discovery or its own
  `clients.consumes.types-registry.endpoint`. A fixed resolver endpoint on a consumer does not configure
  the resolver's registry access.

#### Startup and readiness

The host owns readiness. The resolver has no separate health endpoint. A provider can appear in the
directory before [plugin selection](#start-up-of-the-remote-role). Consumer readiness depends on how
ToolKit binds the contract.

| Consumer binding | What readiness establishes | What can still fail |
|------------------|----------------------------|---------------------|
| Local | No remote resolver probe is needed. | Plugin selection can fail on first use. |
| Directory | The host can resolve `tenant-resolver` to an endpoint. | Credentials, connectivity, plugin selection and source reads can fail. |
| Fixed endpoint | Setting `gears.<consumer>.clients.consumes.tenant-resolver.endpoint` bypasses discovery and its readiness probe. | The host can report ready while the endpoint is unreachable. |

A linked consumer can introduce a readiness dependency even before its first read. To verify the
full path, issue a read such as `get_root_tenant` through the intended consumer binding.

#### Transport security

Configure workload credentials separately from `rest.enabled`. The provider validates the token using
the API gateway's `internal_auth` on a server host or `oop_http.internal_auth` out of process. Consumers
must present a credential the provider accepts. Protect every remote hop with TLS or a mesh that
authenticates both peers and encrypts traffic. Keep the resolver routes off the public edge.

## 4. Additional context

### 4.1 Paging and draining

Use `get_descendants` to process one page at a time. Use `get_all_descendants` when a decision requires
the entire result, such as a policy that must cover every matching tenant. Both follow the same order,
filters and [barrier rules](#42-rules-for-plugins).

#### Traversal order and filtering

The SDK walks the tree in pre-order, sorting siblings by UUID bytes. The starting tenant has depth 0
and appears in `tenant` on every page. Only descendants appear in `items`. For example, consider this
tree with abbreviated ids. Unmarked tenants are active.

```text
root
├── 50 (suspended)
│   ├── 10
│   └── 70
├── 60
└── 80 (self-managed)
    └── 90
```

| Query from root | Descendant ids in order | Why |
|-----------------|-------------------------|-----|
| Defaults | `50, 10, 70, 60` | Visit 50 before its children. The barrier hides 80 and 90. |
| `limit=2` | `[50, 10]`, then `[70, 60]` | Page boundaries preserve traversal order. |
| `status=active` | `10, 70, 60` | The filter omits 50 but still visits its children. |
| `max_depth=1` | `50, 60` | Only direct children are eligible. |
| `max_depth=0` | Empty | The response still identifies the starting tenant. |
| `barrier_mode=ignore` | `50, 10, 70, 60, 80, 90` | Traverse through the self-managed boundary. |

A status filter applies only to descendants. It never changes parent links or depth. In the active-only
example, 10 and 70 still have `parent_id=50`. A depth limit or a respected barrier stops traversal.

**Reconstructing a tree.** On a stable tree, starting at page one without a status filter, every parent
precedes its children. Keep a stack across pages, initially containing the starting id. For each item,
pop until the top equals its `parent_id`, then attach the item and push its id. If the stack empties,
the path cannot be reconstructed. A filter or a concurrent change can leave a parent out. Never attach
the item to a substitute parent.

#### Page and cursor contract

`items` and `page_info` follow the platform's `toolkit::Page` format. `page_info.limit` reports the
effective request limit. Every page with a `next_cursor` must contain exactly that many eligible items
and at least one more eligible item must exist. The last page may be empty. There is no `prev_cursor`.

Consumers treat the cursor as opaque. Resume with the same starting id, status set, barrier mode and
`max_depth`. The page size may change. The SDK encodes a version,
a digest of those query fields and the path to the last emitted tenant, excluding the starting tenant,
as unpadded base64url. Reordering the status set leaves the binding unchanged.

The next page starts at the first eligible path strictly after the cursor path, even if the previous
tenant has disappeared. Paths compare id by id, with prefixes first. In the example, `[50]` precedes
`[50, 10]`, which precedes `[50, 70]` and then `[60]`. Reapply the query on every page.

- An undecodable input cursor, a cursor longer than `MAX_CURSOR_BYTES` or one from a different query
  returns `InvalidArgument` with `INVALID_CURSOR`.
- If a page needs a continuation deeper than `MAX_CURSOR_DEPTH` (256 levels), the page fails with
  `Internal`. A last page needs no cursor and can end deeper.
- The resolver and the consumer SDK must agree on the cursor format and query binding.
  An optional parameter must leave the binding unchanged for queries that omit it.

#### Guarantees during concurrent changes

Each page reads the current hierarchy. The traversal provides no snapshot. A tenant that remains
eligible at the same path for the entire walk appears exactly once. A tenant created, removed, moved
or changing status during the walk may appear or be missed. A move past the cursor can repeat an
already returned tenant or put a child before its parent. The SDK preserves duplicates.

#### Choosing a whole-subtree limit

The SDK collects the result in memory. Callers must explicitly choose a `GetAllDescendantsOptions`
constructor. Both accept the same status, barrier and depth options as a single page.

| Choice | Use when | Page size |
|--------|----------|-----------|
| `bounded(n)` | The operation must fail if more than `n` descendants match. | Remaining capacity, at least 1 and at most 5000 |
| `unbounded()` | The operation needs every matching descendant regardless of count. | 5000 |

The bound counts items after filtering, including duplicates. It excludes the starting tenant.
Exceeding it returns `FailedPrecondition` with violation `MAX_DESCENDANTS_EXCEEDED`. The caller
receives no partial tree. For a preview of the first few items, request a single page instead.

- `bounded(0)` requests one item to distinguish an empty result from a non-empty one.
- If a page reaches the bound and supplies a next cursor, the SDK already knows the result is too large
  and fails without another call. Exactly `n` items with no continuation succeed.
- Either choice accepts `with_deadline`, an absolute Tokio deadline for the entire walk. Without it
  the SDK imposes no overall time limit. Per-call transport and host timeouts still apply.

#### How the SDK checks each page

The drain helper checks the deadline before each call and processes
the result in this order.

1. Return `DeadlineExceeded` if the deadline has passed, even if a page or error just arrived.
2. Propagate a page error.
3. Reject an oversized page or an empty page with a continuation. A next cursor must belong to the
   query, end at the last item's id and advance beyond the previous path. Violations return `Internal`.
4. Check the caller's count bound before appending the items.

The resolver and REST clients [check the starting id](#response-validation). Other fields may change
between pages, so the helper keeps the starting tenant from the first page. It accepts a short non-empty
page with a valid continuation, although the backend is required to fill it.

**Cost.** On a stable tree without retries, a successful drain takes one backend call for 0–5000
matching descendants, two for 5001 and ten for 50,000. A backend using `paginate` loads the subtree
for each page. Smaller pages limit response size but can multiply source reads. An unbounded drain
still incurs the memory cost of every returned item.

### 4.2 Rules for plugins

The SDK's `TenantResolverPluginBackend` contract defines what any tenant source must provide. Its
implementation may enforce the rules directly or delegate them to the source. The resolver forwards
the query unchanged and never filters the returned page.

#### Hierarchy semantics

The backend must give every caller the same answer for a given tree and query. It must expose one
root. A root read with zero or multiple roots returns `Internal`.

| Operation | `respect` (default) | `ignore` |
|-----------|---------------------|----------|
| `get_ancestors` | Include the first self-managed ancestor and stop. A self-managed starting tenant has no visible ancestors. | Return the full chain from parent to root. |
| `get_descendants` | Skip self-managed descendants and their subtrees. A self-managed starting tenant can still see below itself. | Cross all barriers, subject to depth and status options. |
| `is_ancestor` | Return false if the descendant is self-managed or a barrier separates the tenants. | Check strict ancestry across all barriers. |

A tenant is never its own ancestor. In the [example tree](#traversal-order-and-filtering), 80 is an
ancestor of 90 under both modes. The root is an ancestor of 90 only under `ignore`. Missing tenants
follow the [operation-specific rules](#response-validation) even when the answer would otherwise be false.

#### Implementing the read contract

- Validate batch and paging inputs with the SDK even when invoked directly. Use `tenant_not_found`
  for permitted absences, `ServiceUnavailable` for source outages and `Internal` for data that cannot
  be mapped. Keep error text neutral.
- **Loaded subtree.** Before calling `paginate`, backends may prune branches excluded by `max_depth`
  or the requested barrier mode. Pass the starting tenant and the remaining descendants linked by
  `parent_id` in any order. Keep parents that fail the status filter so matching descendants stay reachable.
- **Native paging.** Use `resume_path` to seek past the cursor path and `cursor_after` with the last
  emitted path to produce a continuation. Follow the [same ordering and page rules](#41-paging-and-draining).
  The consumer SDK needs this cursor format to check progress.
- Every backend must pass the common checks in the SDK's `testing::conformance` suite.
  Backends supporting multi-node trees must also pass the hierarchy checks.

### 4.3 Platform plane and request observability

Local callers pass `PlatformSecurityContext::outbound_marker()`. Over REST, the host converts the
validated workload token into a context before dispatch. Any authenticated workload can request
`ignore`. The identity affects diagnostics only.

The resolver service opens a span named after the operation
before validation and plugin selection. Each span includes `caller`, set to `local` for the in-process
marker or the authenticated workload label for REST. Workloads sharing credentials can share a label.

| Operation | Additional span fields |
|-----------|------------------------|
| `get_tenant` | `tenant.id` |
| `get_root_tenant` | None |
| `get_tenants` | `ids_count`, `status` |
| `get_ancestors` | `tenant.id`, `barrier_mode` |
| `get_descendants` | `tenant.id`, `barrier_mode`, `status`, `max_depth`, `limit`, `has_cursor` |
| `is_ancestor` | `ancestor_id`, `descendant_id`, `barrier_mode` |

Spans record the effective barrier mode and page limit, including defaults. `status` is `all` or the
distinct values in `active,suspended,deleted` order. An absent `max_depth` means unlimited depth.
`has_cursor` records presence only. Credentials, cursor contents, tenant names and batch id lists
stay out of spans. Each page or retry reaching the service gets its own span. The host controls export.

Selection warnings are throttled and use `registry_unavailable`, `plugin_not_found`,
`invalid_plugin_instance`, `plugin_unavailable` or `internal`. Unexpected backend errors use
`plugin_error` and mismatched success ids use `wrong_tenant`. ToolKit also omits peer text from
retry and directory lookup logs.

### 4.4 Design rationale

| Decision | Rationale | Consequence |
|----------|-----------|-------------|
| Platform-plane reads | Background jobs and policy checks often have no end-user credential. | Every workload sees the same tree. End-user visibility belongs to authorisation. |
| One root | The platform defines a single hierarchy (ADR-0004). | A missing or ambiguous root fails the read. |
| No tenant cache in the resolver or SDK | A second cache could extend a consumer's staleness window. | A remote read requires a reachable resolver. Only the selected backend id is cached. |
| Status filters select results | An active child can have a suspended parent. | Filtered results may omit parents while preserving their ids. |
| SDK-owned cursors | Consumers need a consistent resume rule across bindings and replicas. | Backends can page in memory or at the source using the same format. |
| Explicit count policy | Different operations can accept different subtree sizes. | Callers can distinguish an exceeded bound from a technical failure. |
| Opt-in remote role | Local use alone must never expose the resolver to remote callers. | Only enabled instances mount routes and qualify for discovery. |

### 4.5 Verification strategy

| Property | How to verify it |
|----------|------------------|
| Contract equivalence | Run the same queries against one tree through both bindings. Compare data, ordering and error categories. |
| Wire format | Round-trip JSON and query parameters. Check status codes, headers and Problem bodies against the REST contract and OpenAPI. |
| Hierarchy traversal | Use the [example tree](#traversal-order-and-filtering) to check both barrier modes, omitted parents, depth limits and ordering across pages. |
| Whole-subtree reads | Check empty results, exact and exceeded bounds, deadline expiry, invalid continuations and backend call counts (§4.1). |
| Failure isolation | Inject mismatched tenant ids, generic 404 responses and outages. Verify that callers cannot mistake failures for absence or partial results for a complete subtree. |
| Diagnostics | Capture spans for local and remote calls. Inject a marker into backend, directory and peer errors and verify that it never appears in logs or returned errors. |
| Deployment | E2E tests cover the dedicated resolver, a remote consumer and the Account Management plugin. [Rust integration tests](../tenant-resolver/tests/remote_role.rs) check that only the remote provider registers when a second resolver has REST disabled. |
| Authentication | Send requests with missing, invalid and mixed credentials. Verify rejection before any backend call, including with `barrier_mode=ignore`. |

### 4.6 Known limitations

- **Workload permissions.** Any authenticated platform workload can read any tenant and cross barriers.
  The resolver has no per-workload rate or concurrency limit.
- **Placement and packaging.** The dedicated `tenant-resolver-oop` binary (feature `oop_module`) must
  include the selected backend and its local dependencies. Configuration can select only a linked
  backend. For [directory discovery](#directory-visibility), an OoP host must run Tenant Resolver as
  its root gear. The resolver requires a REST host even with REST disabled.
- **Consistency.** Operators must keep all instances on the same tree. The resolver neither verifies
  this across replicas nor pins a hierarchy revision during paging.
- **Capacity.** The resolver sets no backend call timeout. An unbounded drain can consume substantial
  memory and source capacity. The 256-level cursor limit still applies (§4.1).
- **Readiness.** Discovery checks endpoint resolution only. A fixed endpoint skips that check.
  Neither guarantees a successful source read (§3.8).

### 4.7 Scope boundaries

Tenant Resolver provides read-only access to the hierarchy. The tenant source owns writes, data
classification and retention. The authorisation layer decides which tenants an end user may see.

The host owns health checks and telemetry. The platform and deployment own credentials, transport
protection, compliance and physical security. The contract bounds request sizes and backend call
counts for a stable tree without retries. It sets no latency or throughput targets.

## 5. Traceability

- [Tenant Resolver PRD](./PRD.md)
- [Platform ADRs](#key-adrs) and [design rationale](#44-design-rationale)
- [Platform authorisation design](../../../../docs/arch/authorization/DESIGN.md)
