---
description: "Technical design of the Tenant Resolver gear: contracts, models, paging, errors, the REST projection, the remote role and deployment variants, and the rules for plugins."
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
  - [4.3 Plane and audit](#43-plane-and-audit)
  - [4.4 Decisions of this version](#44-decisions-of-this-version)
  - [4.5 Testing approach](#45-testing-approach)
  - [4.6 Known limitations](#46-known-limitations)
  - [4.7 Deferred](#47-deferred)
  - [4.8 Not covered by this design](#48-not-covered-by-this-design)
  - [4.9 Replaced interfaces](#49-replaced-interfaces)
- [5. Traceability](#5-traceability)

<!-- /toc -->

- [ ] `p3` - **ID**: `cpt-cf-tenant-resolver-design-v1`
## 1. Architecture Overview

### 1.1 Architectural Vision

Tenant Resolver lets gears read the tenant hierarchy without knowing where tenants are stored. Gears call one
contract, `TenantResolverApi`; the resolver selects one vendor plugin through the Types Registry and delegates every
operation to its `TenantResolverPluginBackend`. The plugin reads the tenant source; the resolver keeps what is the
same for every source: request validation, error normalisation and the audit of barrier bypass. The hierarchy, its
single root and its barriers are defined by the [tenant model](../../../../docs/arch/authorization/TENANT_MODEL.md).

The contract has a local binding and a REST projection. A consumer declares that it consumes the contract; with a
resolver in its process it gets the in-process client, otherwise a directory-resolving REST client that reaches a
resolver in the remote role. The answers and error categories are the same on both paths, so where the resolver runs
is a deployment decision.

Both contracts are on the platform plane. The answer never depends on the caller: a consumer passes a plane marker
without identity, a remote call carries the process's workload credential, and that identity is used only to audit
reads that pass through barriers. Reads are bounded: `get_descendants` is paged with an opaque cursor, and a helper
joins the pages into the whole subtree or fails. No tenant answer is cached in this version; the resolver keeps only
the id of the plugin instance it selected.

### 1.2 Architecture Drivers

#### Functional Drivers

| Requirement | Design Response |
|-------------|------------------|
| `cpt-cf-tenant-resolver-fr-get-tenant` | `get_tenant` and `get_root_tenant` delegate to the plugin; absence is a `NotFound` of the tenant resource type (section 3.3). |
| `cpt-cf-tenant-resolver-fr-get-tenants` | `get_tenants` takes a request struct of at most 1000 ids, validated by the resolver and by the REST client before it is sent. |
| `cpt-cf-tenant-resolver-fr-ancestors` | `get_ancestors` with `BarrierMode`; the barrier rules are part of the plugin rules and the conformance suite (section 4.2). |
| `cpt-cf-tenant-resolver-fr-descendants` | The plugin returns one ordered page for `get_descendants` using the requested barrier mode, status filter and depth limit (sections 4.1 and 4.2). |
| `cpt-cf-tenant-resolver-fr-whole-subtree` | `TenantResolverApiExt::get_all_descendants` requests the largest pages and fails on any inconsistency (section 4.1). |
| `cpt-cf-tenant-resolver-fr-is-ancestor` | `is_ancestor` returns a response struct; a missing tenant is a tenant `NotFound`. |
| `cpt-cf-tenant-resolver-fr-caller-independent` | Platform-plane contracts; plugins take nothing from the context (section 4.3). |
| `cpt-cf-tenant-resolver-fr-ignore-audit` | The resolver service logs every `Ignore` read on `tenant_resolver.audit` with the caller's workload identity. |
| `cpt-cf-tenant-resolver-fr-local-and-remote` | One contract with `LocalClient` and a REST projection; `#[toolkit::consumes]` wires either (section 3.8). |
| `cpt-cf-tenant-resolver-fr-remote-role` | `rest.enabled` gates the routes and the directory listing; the remote role selects its plugin before serving. |
| `cpt-cf-tenant-resolver-fr-plugin-delegation` | The resolver lists plugin instances of `TenantResolverPluginSpecV1` and selects the configured vendor's lowest priority. |
| `cpt-cf-tenant-resolver-fr-uniform-plugins` | Paging and its cursor live in the SDK; `testing::conformance` holds the semantics every plugin must pass. |
| `cpt-cf-tenant-resolver-fr-test-support` | `testing::MockTenantResolver` and `testing::conformance` under the SDK feature `test-util`. |

#### NFR Allocation

| NFR ID | NFR Summary | Allocated To | Design Response | Verification Approach |
|--------|-------------|--------------|-----------------|----------------------|
| `cpt-cf-tenant-resolver-nfr-fail-closed` | A failure never becomes an answer | Resolver service, REST clients, SDK models, drain | Normalisation at two boundaries; only a tenant-typed `NotFound` is absence; a generic `404` is `ServiceUnavailable`; an unknown status is a decode error (`Internal`); a missing resolver is `ServiceUnavailable`; the drain fails instead of truncating | Boundary tests per category; remote tests with a stopped resolver and an untyped `404`; drain unit tests |
| `cpt-cf-tenant-resolver-nfr-diagnostic-hygiene` | No plugin or peer text in answers or logs | Resolver service, REST clients, toolkit retry and lookup logs | Errors rebuilt from the category with fixed text; selection failures logged by reason code; client logs carry the operation and category only | Diagnostics gate: a failing peer and a failing directory send a marker that must not appear in any error or log line |
| `cpt-cf-tenant-resolver-nfr-bounded-requests` | Every request and drain is bounded | SDK models and paging, resolver config | Limits on ids, page size, cursor size and depth; drain cap and deadline; REST body limit | Unit tests on every bound; REST tests at the body limit and one byte above |
| `cpt-cf-tenant-resolver-nfr-drain-cost` | One plugin call per 5000 descendants | Drain helper | The drain asks for pages of `MAX_DESCENDANTS_LIMIT` | A backend counting its calls answers 5000 tenants in one call and 5001 in two |
| `cpt-cf-tenant-resolver-nfr-compatibility` | Additive evolution | SDK models | `#[non_exhaustive]` structs and enums with constructors; options and responses are structs; unknown query parameters are ignored | Golden JSON and query-string round trips; `cargo semver-checks` |
| `cpt-cf-tenant-resolver-nfr-remote-authentication` | Remote calls only with a workload credential | REST surface, host middleware, deployment | Internal routes behind the workload-token middleware; a bearer as well is `MIXED_CREDENTIALS`; TLS or a mesh on the hop | REST tests: no token, a bearer only, both, `Ignore` without a token; e2e authentication cases |

#### Key ADRs

There are no ADRs for this gear. The decisions of this version are recorded in section 4.4.

Platform decisions this design builds on:

| Decision | ADR |
|----------|-----|
| Single root tenant | [ADR-0004](../../../../docs/arch/authorization/ADR/0004-single-root-tenant-model-topology.md) |
| REST first for out-of-process gears | [ADR-0002 (toolkit-oop)](../../../../docs/arch/toolkit-oop/ADR/0002-cpt-cf-adr-rest-first-oop.md) |
| Two planes; workload credentials on the platform plane | [ADR-0008 (toolkit-oop)](../../../../docs/arch/toolkit-oop/ADR/0008-cpt-cf-adr-two-plane-auth.md) |

### 1.3 Architecture Layers

- [ ] `p3` - **ID**: `cpt-cf-tenant-resolver-tech-stack`

```mermaid
graph TD
    C[Consumer gear] -->|TenantResolverApi| B{binding}
    B -->|local| L[LocalClient]
    B -->|remote| R[Sanitized REST client] -->|/tenant-resolver/v1| H[REST surface]
    H --> L
    L --> S[Resolver service] -->|TenantResolverPluginBackend| P[Plugin] --> T[(Tenant source)]
    S -.->|plugin instances| TR[Types Registry]
    R -.->|endpoint| D[Service directory]
```

| Layer | Responsibility | Technology |
|-------|---------------|------------|
| SDK (`cf-gears-tenant-resolver-sdk`) | Contracts, models, paging and cursor, drain helper, errors, REST projection and sanitized clients, test double, conformance suite | Rust, `#[toolkit::contract]`, `#[toolkit::rest_contract]`, Tokio |
| Resolver (`cf-gears-tenant-resolver`) | Plugin selection, validation, delegation, error normalisation, audit, REST routes, the out-of-process binary | Rust gear, ClientHub, Types Registry platform API |
| Plugins (`plugins/*`, Account Management's `tr_plugin`) | Implement the read contract over a tenant source and enforce hierarchy rules | Rust gears registered under a GTS instance scope |

## 2. Principles & Constraints

### 2.1 Design Principles

#### The answer does not depend on the caller

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-principle-caller-independent`

The contracts take a `PlatformSecurityContext`. In process it is a plane marker without identity; over REST it carries
the workload identity the middleware validated. Neither the resolver nor a plugin uses it to choose an answer; the
resolver uses it only for the audit. Tenant visibility for end users is decided by authorization, not here.

#### Fail closed

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-principle-fail-closed`

A failure is an error of a documented category, never an empty or default answer. Only a `NotFound` whose resource
type is the tenant type means absence; everything else that looks like absence (a proxy's `404`, a missing route) is
unavailability. Data the resolver or a client cannot interpret is `Internal`.

#### Foreign text stays out

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-principle-no-foreign-text`

Errors that cross a boundary (plugin to resolver, resolver to remote consumer) are rebuilt from their category with
fixed text. Logs name an operation, a category or a reason code, never a plugin's or a peer's message.

#### One place for shared semantics

- [ ] `p2` - **ID**: `cpt-cf-tenant-resolver-principle-shared-semantics`

What must be the same for every source is defined once: the cursor and paging in the SDK, request validation in the
SDK models, the hierarchy rules in the conformance suite. A plugin only produces the tenants of a subtree, a chain or
a batch.

### 2.2 Constraints

#### Plugins run in the resolver's process

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-constraint-plugins-in-process`

The plugin contract has no REST projection. A plugin that reads another gear's store needs that gear in the
resolver's process: rg-tr-plugin needs resource-group, and Account Management's plugin lives inside the
account-management gear.

#### Adding a contract method is a breaking change

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-constraint-new-method-breaks`

`#[toolkit::contract]` emits no default method bodies, so a new operation breaks every implementation. New inputs and
outputs are therefore added as fields of the options, request and response structs.

#### A hosted resolver needs a server host

- [ ] `p2` - **ID**: `cpt-cf-tenant-resolver-constraint-server-host`

An out-of-process host advertises its root gear and co-hosted system providers only. Tenant-resolver is an
application gear, so out of process it is discoverable only as the root of its own host (`tenant-resolver-oop`).

#### An embedded resolver needs a REST host

- [ ] `p2` - **ID**: `cpt-cf-tenant-resolver-constraint-rest-host`

The gear declares the `rest` capability, and the runtime requires a REST host in any process with a gear of that
capability, even when `rest.enabled` is false.

## 3. Technical Architecture

### 3.1 Domain Model

**Technology**: Rust structs and enums with serde and OpenAPI schemas.

**Location**: [tenant-resolver-sdk/src/models.rs](../tenant-resolver-sdk/src/models.rs),
[tenant-resolver-sdk/src/paging.rs](../tenant-resolver-sdk/src/paging.rs)

**Core Entities**:

- [ ] `p2` - **ID**: `cpt-cf-tenant-resolver-entity-tenant`

| Entity | Description | Schema |
|--------|-------------|--------|
| `TenantId` | The tenant's UUID; a public newtype | [models.rs](../tenant-resolver-sdk/src/models.rs) |
| `TenantInfo` | `id`, `name`, `status`, `tenant_type` (wire `type`), `parent_id`, `self_managed`; wire form unchanged from the previous SDK | [models.rs](../tenant-resolver-sdk/src/models.rs) |
| `TenantRef` | `TenantInfo` without `name`, returned by hierarchy reads; wire form unchanged | [models.rs](../tenant-resolver-sdk/src/models.rs) |
| `TenantStatus` | `active`, `suspended`, `deleted`; an unknown value is a decode error. Its SMALLINT encoding is `1`, `2`, `3` (Account Management's tables, authorization's PEP compiler); `0`, Account Management's internal provisioning state, is not a status of the contract and is refused | [models.rs](../tenant-resolver-sdk/src/models.rs) |
| `BarrierMode` | `respect` (default) or `ignore`; snake_case on the wire, where the previous SDK sent `Respect` / `Ignore` | [models.rs](../tenant-resolver-sdk/src/models.rs) |
| `DescendantsCursor` | Opaque resume point of a `get_descendants` query | [paging.rs](../tenant-resolver-sdk/src/paging.rs) |

**Relationships**:
- `TenantInfo.parent_id` → `TenantInfo.id`: every tenant but the root has one parent; the plugin holds one root.
- `TenantInfo.self_managed`: a barrier between the tenant's ancestors and its own subtree.
- `DescendantsCursor` → a `get_descendants` query: valid only with the same id, status filter, barrier mode and depth.

Every operation has an options or request struct and a response struct: `GetTenantOptions` / `GetTenantResponse`,
`GetRootTenantOptions` / `GetRootTenantResponse`, `GetTenantsRequest` / `GetTenantsResponse`, `GetAncestorsOptions` /
`GetAncestorsResponse`, `GetDescendantsOptions` / `GetDescendantsPage`, `IsAncestorOptions` / `IsAncestorResponse`.
All are `#[non_exhaustive]` and built with `new` and `with_*`. A `get_tenants` request holds at most 1000 ids and no
repeated status; its answer omits missing ids, answers a repeated id once, keeps only tenants in one of the requested
statuses (all when none is given), and has no guaranteed order. `get_ancestors` is not paged: its length is the depth
of the tree. Query-string options keep scalar fields optional on
the wire and apply defaults through accessors (`barrier_mode()` is `respect`, `limit()` is 500). The options of
`get_tenant` and `get_root_tenant` are empty in this version; they exist so that fields can be added.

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

**Why it exists.**

Consumers, the resolver and plugins share one vocabulary and one evolution policy.

**Scope.**

`TenantResolverApi` and `TenantResolverPluginBackend` (the same read operations), the models of section 3.1, the error
helpers (`tenant_not_found`, `is_tenant_not_found`), the request bounds and their validation, and the GTS plugin
specification `TenantResolverPluginSpecV1`. `HubTenantResolver` is the handle a consumer keeps: it takes the resolver
from ClientHub on every call (`ServiceUnavailable` while none is registered) and refuses with `Internal` a
`get_tenant`, `get_tenants`, ancestors or descendants answer about a tenant it did not ask for, because a consumer would otherwise mix it into the
asked tenant's chain, subtree or cache. The REST clients used directly have no such check.

**Boundaries.**

No behaviour beyond validation; no transport.

**Related components.**

- `cpt-cf-tenant-resolver-component-paging` — shares the options model with

#### Paging

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-component-paging`

**Why it exists.**

Every plugin must page alike; one implementation keeps the cursor format, the resume rule and the bounds identical.

**Scope.**

`DescendantsCursor` (encode, decode, query binding, size and depth bounds), `validate_descendants_options`, and
`paginate`, which plugins call to build a page from a subtree (section 4.1).

**Boundaries.**

The plugin supplies the tenant data. Only the plugin calls `paginate` on the production read path.

**Related components.**

- `cpt-cf-tenant-resolver-component-plugins` — called by

#### Drain helper

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-component-drain`

**Why it exists.**

Consumers that need a whole subtree must never act on part of it.

**Scope.**

`TenantResolverApiExt::get_all_descendants` on every `TenantResolverApi`: requests pages of the maximum size, joins
them, and fails on any inconsistency, past `MAX_DRAIN_TENANTS`, or past the caller's deadline.

**Boundaries.**

It is a client-side helper; the resolver and the REST surface know nothing of it.

**Related components.**

- `cpt-cf-tenant-resolver-component-contracts` — calls `get_descendants` of

#### REST clients

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-component-rest-clients`

**Why it exists.**

A consumer without a resolver in its process needs the same contract over the network, with the same error
categories and no peer text.

**Scope.**

`TenantResolverApiRestResolvingClient` (finds the resolver in the directory; built by `#[toolkit::consumes]`) and
`TenantResolverApiRestClient` (a fixed endpoint), both under the feature `rest-client`. They refuse out-of-bound
requests before sending them, attach the workload credential, and normalise every error (section 3.3).

**Boundaries.**

No cache and no retry policy of their own beyond the generated client's: the routes are reads and `#[retryable]`.

**Related components.**

- `cpt-cf-tenant-resolver-component-rest-surface` — calls

#### Resolver service

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-component-service`

**Why it exists.**

The rules that are the same for every tenant source live in one place, not in every plugin.

**Scope.**

- Selects the plugin in three steps:
  1. List the `TenantResolverPluginSpecV1` instances through `PlatformTypesRegistryApi`, within a 30 s budget.
  2. Keep the instances of the configured vendor whose plugin client is registered in this process (the registry
     also keeps instances published by earlier boots).
  3. Pick the lowest priority value.

  It keeps the selected instance id and looks up the instance's scoped client in ClientHub on every call; a client not
  registered yet is `ServiceUnavailable`. A failed selection is not kept. An embedded resolver selects on first use
  and tries again on the next call after a failure; a resolver in the remote role selects at start-up (section 3.6).
- Validates every request before the plugin sees it.
- Normalises plugin errors (section 3.3) and logs selection failures with a fixed reason code
  (`registry_unavailable`, `plugin_not_found`, `invalid_plugin_instance`, `plugin_unavailable`, `internal`),
  throttled.
- Puts no time limit on plugin calls; only selection has its 30 s budget. A hanging source holds a call until the
  consumer's deadline, the drain's deadline or the transport timeout ends it.
- Logs every `Ignore` read at INFO on `tenant_resolver.audit`: the operation, the tenant ids, and the caller's
  workload identity, or `local` for an in-process call.
- Provides `TenantResolverApi` in ClientHub through `#[toolkit::provides]`, as `TenantResolverLocalClient`.

**Boundaries.**

The resolver forwards hierarchy options to the plugin unchanged. Neither the resolver nor SDK clients filter the
plugin's response. The resolver keeps no tenant data or answer cache and does not decide who may read what.

**Related components.**

- `cpt-cf-tenant-resolver-component-plugins` — calls
- `cpt-cf-tenant-resolver-component-rest-surface` — serves

#### REST surface

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-component-rest-surface`

**Why it exists.**

Gears in other processes reach the resolver over REST.

**Scope.**

Mounts the routes of section 3.3 when `rest.enabled` is true, on a client owned by the gear (not the one in
ClientHub), with the body limit of `rest.max_body_bytes`; the gear is advertised in the directory only then.

**Boundaries.**

Authentication is the host's workload-token middleware; the routes contain no business logic.

**Related components.**

- `cpt-cf-tenant-resolver-component-service` — calls

#### Plugins

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-component-plugins`

**Why it exists.**

Each tenant source needs its own reader.

**Scope.**

| Plugin | Source | Default priority |
|--------|--------|------------------|
| static-tr-plugin | A tree in configuration | 100 |
| single-tenant-tr-plugin | One configured tenant | 1000 |
| rg-tr-plugin | Resource-group groups of the configured tenant types | 50 |
| Account Management `tr_plugin` (opt-in) | Account Management's tenant tables | 1000 |

Each implements `TenantResolverPluginBackend` and follows the rules of section 4.2.

**Boundaries.**

Plugins do not decide the request bounds or the paging format; they apply the SDK's validation too, because tests
and the conformance suite call them directly.

**Related components.**

- `cpt-cf-tenant-resolver-component-paging` — uses

#### Test support

- [ ] `p2` - **ID**: `cpt-cf-tenant-resolver-component-test-support`

**Why it exists.**

Consumers need a realistic double, and plugins need a shared definition of correct behaviour.

**Scope.**

`MockTenantResolver`: an in-memory tree with the real semantics, per-operation error injection, call counters with
`assert_not_called`, and an explicit error for an unconfigured operation. Consumer doubles that need what it cannot
express (timing, clock hooks, scripted transitions: oagw's late root, graph-storage's hanging resolver,
model-registry's chain-cache double) stay hand-written over the new contract; backend doubles that test a real plugin
may stay too. `conformance`: a common part every plugin passes and a hierarchy part
for multi-node plugins. Both under the feature `test-util`.

**Boundaries.**

Development dependency only.

**Related components.**

- `cpt-cf-tenant-resolver-component-paging` — uses

### 3.3 API Contracts

- [ ] `p1` - **ID**: `cpt-cf-tenant-resolver-interface-contracts`

- **Contracts**: `cpt-cf-tenant-resolver-contract-plugin-spec`. The GTS type
  `gts.cf.toolkit.plugins.plugin.v1~cf.core.tenant_resolver.plugin.v1~` (`TenantResolverPluginSpecV1`, a
  `PluginV1` specialisation with no properties, in [gts.rs](../tenant-resolver-sdk/src/gts.rs)) is defined by the SDK.
  Each plugin publishes an instance of it, the type id followed by the plugin's segment (static-tr-plugin:
  `gts.cf.toolkit.plugins.plugin.v1~cf.core.tenant_resolver.plugin.v1~cf.builtin.static_tenant_resolver.plugin.v1`),
  carrying its vendor and priority, and binds its backend in ClientHub under that instance id.
- **Technology**: Rust contracts (`#[toolkit::contract]`, version `v1`) and their REST projection
  (`#[toolkit::rest_contract]`).
- **Location**: [tenant-resolver-sdk/src/contract.rs](../tenant-resolver-sdk/src/contract.rs),
  [tenant-resolver-sdk/src/rest.rs](../tenant-resolver-sdk/src/rest.rs). Usage is in the
  [SDK README](../tenant-resolver-sdk/README.md).

Interfaces from the PRD: `cpt-cf-tenant-resolver-interface-consumer-api`,
`cpt-cf-tenant-resolver-interface-plugin-backend`, `cpt-cf-tenant-resolver-interface-rest`.

All operations are safe reads. Ids that are part of the path are arguments; everything else is in the options or
request struct.

**Endpoints Overview** (base path `/tenant-resolver/v1`):

| Method | Path | Description | Stability |
|--------|------|-------------|-----------|
| `GET` | `/tenants/{id}` | One tenant | unstable |
| `GET` | `/root-tenant` | The root tenant | unstable |
| `POST` | `/tenants/lookup` | The tenants of up to 1000 ids; a `POST` because the ids do not fit a URL | unstable |
| `GET` | `/tenants/{id}/ancestors` | The ancestor chain | unstable |
| `GET` | `/tenants/{id}/descendants` | One page of descendants | unstable |
| `GET` | `/tenants/{ancestor_id}/descendants/{descendant_id}` | Whether the first is an ancestor of the second | unstable |

Rules common to all routes:

- **Visibility**: internal, never exposed at the edge. Served only with `rest.enabled: true` (default `false`).
- **Caller authentication**: the internal workload token (`X-ToolKit-Internal-Token`), validated by the host's
  middleware into a `PlatformSecurityContext`. No token or an invalid one is `401`; a request that also carries
  `Authorization` is `401 MIXED_CREDENTIALS`. A `401` never reaches the resolver.
- **Options**: in the query string; an unknown parameter is ignored. A path id that is not a UUID is refused by the
  toolkit's path extractor with a `400` Problem of type `about:blank`, before the operation.
- **Body limit** (`POST /tenants/lookup`): `rest.max_body_bytes`, default 64 KiB, at most 1 MiB, and with
  `rest.enabled` at least `MAX_GET_TENANTS_BODY_BYTES` (39 051 bytes: the canonical JSON of 1000 ids and every status
  once). The minimum covers compact JSON only: whitespace is the caller's cost, so a pretty-printed request of 1000
  ids can exceed it. Above the limit `413`; malformed JSON `400`; well-formed JSON of the wrong shape `422`; no JSON
  content type `415`.
- **Registration**: the generated registration (`OperationBuilder`, each route `platform_authenticated`) is private to
  the SDK under its feature `rest-server`; the resolver calls the wrappers in
  [rest_server.rs](../tenant-resolver-sdk/src/rest_server.rs), which register the generated operations and add to their
  OpenAPI entries `503` on every operation and `415` and `422` on `POST /tenants/lookup`; `413` is documented by the
  body limit passed in the route options.
- **Responses**: JSON on success, RFC 9457 Problems (`application/problem+json`) on failure, `Cache-Control: no-store` on every handler response.
- **Retries**: every route is `#[retryable]`.

**Error surface.** Both contracts return `CanonicalError`:

| Status | Category | When |
|--------|----------|------|
| `404` | `NotFound`, resource type `gts.cf.core.am.tenant.v1~`, resource name the id | The tenant does not exist (for `is_ancestor` either one; when both, the ancestor) |
| `400` | `InvalidArgument` | `limit` 0 or above 5000 (`INVALID_LIMIT`); a cursor that is undecodable, too long or from another query (`INVALID_CURSOR`); in `get_tenants`, more than 1000 ids or a repeated status; malformed JSON; a path id that is not a UUID (`about:blank`) |
| `401` | from the workload-authentication middleware | No or an invalid workload token; a bearer as well (`MIXED_CREDENTIALS`) |
| `403` | `PermissionDenied` (`TENANT_RESOLVER_CALL_DENIED`) | Reserved for a plugin that refuses a caller; no plugin does in this version |
| `413`, `415`, `422` | `InvalidArgument` | Body limit, content type and shape of `POST /tenants/lookup` |
| `503` | `ServiceUnavailable` | No plugin for the vendor, plugin not registered yet, Types Registry or plugin unavailable |
| `500` | `Internal` | An invalid plugin instance, a plugin invariant violated (e.g. two roots), a next cursor whose path is too deep to encode, anything else |

`is_ancestor` answers `200` with `false` when both tenants exist and the first is not an ancestor of the second.

**Normalisation at two boundaries.** The resolver keeps a plugin's tenant `NotFound`, `InvalidArgument`,
`PermissionDenied` and `ServiceUnavailable` (with its retry hint), each with fixed text, and turns every other
category into `Internal`; a plugin's `DeadlineExceeded` is `Internal`, because `504` stays the consumer's own
deadline. The REST clients then rebuild every error from its category and retry hint:

- a tenant `NotFound` stays one only with the tenant resource type and a resource name that parses as a tenant id;
- any other `NotFound` (a proxy's `404`, a missing route, another resource) is `ServiceUnavailable`;
- `Unauthenticated` and `PermissionDenied` keep their category with the fixed reasons
  `TENANT_RESOLVER_CALL_UNAUTHENTICATED` and `TENANT_RESOLVER_CALL_DENIED`;
- an undecodable answer, including an unknown status, is `Internal`, logged with the operation and category only;
- a network failure, a missing endpoint or an open circuit breaker is `ServiceUnavailable`; a transport timeout is
  whatever the toolkit reports: `Internal` today, `DeadlineExceeded` once the toolkit change of [#6448](https://github.com/constructorfabric/gears-rust/pull/6448) lands.

A Problem from the resolver is an answer for the client's circuit breaker, not a transport failure.

### 3.4 Internal Dependencies

| Dependency Gear | Interface Used | Purpose |
|-------------------|----------------|----------|
| types-registry | `PlatformTypesRegistryApi`, GTS publication | List plugin instances for selection; plugins publish their instances |
| REST host (api-gateway or the out-of-process host) | Route registration, workload-token middleware | Required in every resolver's process, even with `rest.enabled: false`; serves the routes of the remote role |
| Service directory | Presence and resolution | Lists resolvers in the remote role; resolves `tenant-resolver` for consumers without a fixed endpoint |
| ToolKit security | `PlatformSecurityContext` | The plane marker and the workload identity for the audit |
| ToolKit contract and runtime | Contract macros, `provides` / `consumes`, directory-resolving client | Bindings and discovery |
| Consumer gears | `TenantResolverApi` | tr-authz-plugin, settings-service, policy-engine, license-enforcement, oagw, credstore v1 and v2, model-registry, construct, graph-storage, ledger, orders |

Consumers declare `#[toolkit::consumes(contract = tenant_resolver_sdk::TenantResolverApi, from = "tenant-resolver")]`,
have no `deps` edge to the resolver and no Cargo dependency on its gear crate, and obtain the client from ClientHub on
first use (`HubTenantResolver` looks it up on every call): remote proxies are wired after `init`, and a local
provider wins when one is registered. Account Management has no edge to the resolver either: it provides a plugin and
uses the resolver only in its tests.

### 3.5 External Dependencies

#### Tenant sources

The gear has no external dependency of its own. Plugins read their sources: the configuration (static,
single-tenant), resource-group's hierarchy API (rg-tr-plugin), Account Management's tables (its plugin). Their
designs describe those reads.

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
    S ->> S: validate; audit when ignore
    S ->> P: get_ancestors
    P -->> S: chain or error
    S -->> H: response or normalised error
    H -->> RC: 200 JSON or Problem
    RC -->> C: response or normalised error
    C ->> C: HubTenantResolver: answer is about id, else Internal
```

**Description**: The consumer calls the contract through `HubTenantResolver` as it would locally. The client finds the
resolver in the directory, presents the process's workload credential, and rebuilds any error from its category.
Operations with bounds (`get_tenants`, `get_descendants`) are refused before sending when out of bounds;
`get_ancestors` has none. A host whose consumer has no local resolver reports ready only once a `tenant-resolver`
endpoint resolves in the directory. A consumer configured with a fixed endpoint has no such readiness probe: it reports
ready without the resolver, and each call fails with the category of its failure (an unreachable endpoint is
`ServiceUnavailable`).

#### Whole-subtree read

**ID**: `cpt-cf-tenant-resolver-seq-drain`

**Use cases**: `cpt-cf-tenant-resolver-usecase-subtree-policy`

**Actors**: `cpt-cf-tenant-resolver-actor-consumer-gear`

```mermaid
sequenceDiagram
    participant C as Consumer gear
    participant X as get_all_descendants
    participant R as TenantResolverApi
    C ->> X: id, options, deadline
    loop until no next_cursor
        X ->> R: get_descendants(id, limit 5000, cursor)
        R -->> X: page (tenant, descendants, next_cursor)
        X ->> X: check tenant unchanged, cursor new, total within 100 000, deadline
    end
    X -->> C: whole subtree, or the first error
```

**Description**: The drain works over either binding. Every page is a separate call; the resolver and the plugin
keep no state between pages.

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
    G ->> G: init: validate config
    G ->> TR: post_init: list plugin instances (retry on outage)
    TR -->> G: instances
    G ->> G: select vendor, lowest priority; fail start-up if none or invalid
    G ->> G: mount routes
    G ->> D: register presence (host)
```

**Description**: With `rest.enabled: true` the plugin is selected in `post_init`, after plugins bind their clients in
`init` and before the routes are mounted and the host registers presence, so the directory never lists a resolver
without a plugin. Selection does not check the source: a listed resolver can still fail its first read, with the plugin's category
(for example `503` when resource-group is unavailable, `500` when Account Management's database read fails; static
and single-tenant serve from memory; section 4.2).

| Condition | Start-up |
|-----------|----------|
| A plugin is selected | Mount the routes; a host with a directory (a server host, or `oop_http.advertise_uri` out of process) registers presence |
| No plugin of the configured vendor, an invalid instance, a selected plugin without a client, or a registry failure that is not an outage (a refused credential, a malformed page) | Fail start-up; the log names the reason code and the vendor |
| The registry is unavailable | Retry with a capped backoff (1 s to 10 s), not listed |
| Shutdown during the wait | Fail start-up with an error |

Only a registry outage is waited for: plugins bind their clients in `init`, so by `post_init` only the registry can
still come. A successful selection does not keep the resolver available: a source that fails later is answered per
call (section 3.3).

### 3.7 Database schemas & tables

Not applicable: the gear keeps no persistent state. Plugins read their sources; Account Management's plugin reads
Account Management's tables, described in its design.

### 3.8 Deployment Topology

- [ ] `p2` - **ID**: `cpt-cf-tenant-resolver-topology-variants`

| Variant | Where the resolver runs | `rest.enabled` |
|---------|-------------------------|----------------|
| Embedded | In the process of its consumers (monolith, development, quickstart) | `false` |
| Hosted | In a server-hosted service that also serves other processes (for example the authorization service) | `true` |
| Dedicated | Its own process, `tenant-resolver-oop`; every consumer calls it remotely | `true` |
| Mixed | Embedded where some consumers want local calls, plus a hosted or dedicated instance for the others | `false` on the embedded ones, `true` on the remote one |

**Choosing a variant.** Every variant gives consumers the same contract and the same answers; the choice is the
operator's. "Remote" below means a hosted or dedicated resolver.

| Aspect | Embedded | Remote |
|--------|----------|--------|
| Operation | No separate service: each host runs the resolver and its plugin | A service to deploy, monitor and scale |
| Consumer binding | ClientHub returns the local client | `consumes` resolves the resolver in the directory, or calls a configured endpoint |
| Plugin updates | Rebuild, test and roll out every host that bundles the plugin | A wire-compatible plugin change rolls out with the resolver alone; a consumer need not link the plugin (one that links the source's gear for its own reasons, as ledger links account-management, still carries it) |
| Access to the source | Every host needs the source: Account Management's plugin needs account-management (and its database) in the host, rg-tr-plugin needs resource-group, static-tr-plugin needs the tree in every host's config | Only the resolver's host needs the source and its access |
| One tree | Each instance reads its own source or config; static trees configured per host can drift apart | Consumers of one resolver read one tree; several replicas must still serve the same one |
| Latency | No network call: the local client calls the resolver in process; the plugin still reads its source (for Account Management, its database) | Every call is also a network call to the resolver: neither the SDK nor the resolver caches answers in this version ([#6529](https://github.com/constructorfabric/gears-rust/issues/6529)); a whole-subtree read is one call per page of 5000 tenants, without retries |
| Availability | A resolver failure affects its own host; the source must still be reachable | If every replica is unreachable, remote reads fail (`ServiceUnavailable`; a transport timeout is `Internal` today). Neither the SDK nor the resolver serves a cached answer; only a gear's own cache (credstore v1, model-registry) can answer within its window |
| Load on the source | Each host loads the subtree for its own reads | Consumers share a replica; each replica loads the subtree per page |
| Audit | Each host logs its `ignore` reads as `local`, with no caller identity | Remote callers are logged with their workload identity; gears co-hosted with a hosted resolver call it in process and are logged as `local`. Each replica writes its own log, so one view needs log aggregation |
| Transport | In process | Workload token and TLS or a mesh on every hop |

Prefer an embedded resolver when:
- there are one or few hosts (development, quickstart, a monolith);
- hierarchy reads are on a latency-sensitive path, such as policy evaluation, and no SDK cache exists yet;
- hosts must keep reading tenants while the network to a resolver is down (an embedded resolver removes only that
  call; its plugin still needs the source);
- the source's gear runs in the host anyway.

Prefer a remote resolver when:
- many processes read the tree and should not carry the source's gears, configuration or database access;
- plugin changes should roll out without rebuilding consumers;
- every consumer should see one tree, and `ignore` reads should be audited with the calling workload's identity.

Choose hosted over dedicated when the plugin needs its source's gear beside it: today the dedicated binary links only
static-tr-plugin, so an Account Management or resource-group tree is served remotely from a host that runs that gear
(section 4.6). Mixed keeps local reads where the source already lives and serves everyone else remotely.

- **Remote role.** Only an instance with `rest.enabled: true` mounts the routes and returns true from
  `advertised_in_directory`; every embedded instance keeps `false`, so the directory lists only instances meant for
  remote callers. The listing also needs the host to register: a server host with a directory, or an out-of-process
  host with `oop_http.advertise_uri`.
- **Wiring and config.** The gear provides `TenantResolverApi` with `#[toolkit::provides(transports = [local, rest])]`
  and always binds its own contract locally: a `gears.tenant-resolver.clients.provides.tenant_resolver_api` entry that
  binds it over REST is refused at start-up, with that path, even with `rest.enabled: true`. The routes are served by a
  client the gear owns, not by what ClientHub holds. The config (`vendor`, `rest.enabled`, `rest.max_body_bytes`)
  refuses unknown fields and names the failing path. The gear declares the `rest` capability, which its GDL shows as
  projected; the GDL declares the internal base path and the extension point `TenantResolverPluginBackend`.
- **Credentials.** `rest.enabled` does not configure authentication. The resolver's host validates the workload token
  with its `internal_auth` (an `api-gateway` setting on a server host, `oop_http.internal_auth` out of process), and
  every consumer's host presents a token from its own; without matching credentials every remote call is `401`.
- **Consumer wiring.** A consumer's host without a local resolver resolves `tenant-resolver` in the directory, or
  calls the fixed endpoint of `gears.<consumer>.clients.consumes.tenant-resolver.endpoint` (no directory and no
  readiness probe then).
- **Transport.** Every remote hop needs TLS or a mesh that authenticates both peers and encrypts the hop: the workload
  token travels in a header.
- **Out-of-process binary.** `tenant-resolver-oop` (feature `oop_module`) links the resolver and static-tr-plugin
  only, embeds no Types Registry (it finds the platform's through the directory with its workload credential), and is
  configured by `config/oop-tenant-resolver.yaml`. rg-tr-plugin and Account Management's plugin are not linked: they
  need their gears in the same process. single-tenant-tr-plugin is not linked either: a linked plugin starts whether
  configured or not, so the binary links one plugin, and static-tr-plugin refuses an empty tree, so the binary always
  needs a configured tree.
- **One tree.** Every instance of a deployment must serve the same tree (the same plugin and source). Nothing checks
  this in this version.

## 4. Additional context

### 4.1 Paging and draining

- **Request.** `limit` defaults to 500, at most 5000; `0` or more than 5000 is `INVALID_LIMIT`. `cursor` is opaque.
- **Order.** Pre-order, siblings ordered by tenant id (UUID byte order).
- **Cursor.** A version byte, a binding digest of the query (`id`, `status`, `barrier_mode`, `max_depth`), and the
  path of tenant ids below the starting tenant down to the last emitted one, encoded as base64url without padding. A
  cursor of another query, one that does not decode, or one longer than `MAX_CURSOR_BYTES` is `INVALID_CURSOR`. When a
  page needs a next cursor and its last emitted tenant is more than `MAX_CURSOR_DEPTH` (256) levels below the starting
  tenant, the cursor cannot be encoded: that page fails with `Internal`, and the limit is named in the log. A last page
  needs no cursor and is not affected.
- **Resume.** The next page starts at the first node that follows the encoded path in that order, whether or not the
  last emitted node still exists. Barriers, the status filter and `max_depth` are applied again on every page.
- **Status filter.** It selects which tenants are emitted, not which subtrees are walked, and never applies to the
  starting tenant. Barriers under `respect` and `max_depth` prune.
- **Guarantees.** Pages are not a snapshot. A tenant that stays eligible (exists, passes the status filter, within
  `max_depth`, not behind a barrier under `respect`) and keeps its path for the whole walk is emitted exactly once.
  Any other tenant, for example one created, deleted, moved or changing status during the walk, may be missed or
  emitted.
- **Draining.** `get_all_descendants` requests pages of 5000 and fails on any page's error; with `Internal` on a page
  of another tenant, a starting tenant that changed between pages, an empty page with a cursor, a repeated cursor, or
  more than `MAX_DRAIN_TENANTS` (100 000) descendants; with `DeadlineExceeded` past its deadline, when the caller sets
  one. Callers that need a whole subtree use it: tr-authz-plugin (`resolve_subtree`), settings-service,
  policy-engine and oagw budget checks.
- **Cost.** Every plugin loads the subtree from its source for every page, so a drain costs about one subtree load per page:
  up to 5000 tenants is one load, 50 000 tenants are ten.
- **Unpaged reads.** `get_ancestors` is bounded by the depth of the tree; `get_tenants` by its 1000 ids.

### 4.2 Rules for plugins

Each plugin is responsible for honouring the requested barrier mode and descendant status filter. It can apply
these rules itself or delegate them to its tenant source. The current plugins use the SDK's `paginate` helper
inside `get_descendants` to build the filtered page before returning it to the resolver.

- Take nothing from the context: the answer is the same for every caller.
- Hold one root; more than one is `Internal` (ADR-0004).
- When using `paginate`, pass the starting tenant and its descendants in any order, linked by
  `parent_id`; `paginate` orders siblings by id, walks in pre-order, applies barriers, depth and the status filter,
  and resumes after the cursor. Pass every descendant, including those the status filter will not emit: a filtered
  parent still links its children.
- Barriers: under `respect`, `get_ancestors` of a self-managed tenant is empty, a self-managed ancestor is included
  and ends the chain, `get_descendants` leaves out a self-managed descendant and its subtree, and `is_ancestor` is
  `false` across a barrier. A tenant is never its own ancestor. Under `ignore` barriers do not apply.
- `is_ancestor` with a missing tenant is a tenant `NotFound`; when both are missing, the ancestor is reported.
- Return canonical errors: a missing tenant with `tenant_not_found`, a source outage as `ServiceUnavailable`, data that
  cannot be mapped (an unknown status) as `Internal`, with neutral text.
- Pass `testing::conformance`: the common part for every plugin, the hierarchy part for multi-node plugins.

Plugin specifics, where a plugin departs from or adds to the rules:

| Plugin | Notes |
|--------|-------|
| static-tr-plugin | Validates the configured tree at start-up (one root, unique ids, known parents, no cycles) |
| single-tenant-tr-plugin | Serves exactly one tenant, `tenant_id` and `name` from its [config](../plugins/single-tenant-tr-plugin/src/config.rs) (defaults: the platform's `DEFAULT_TENANT_ID`, `"Default"`); any other id does not exist |
| rg-tr-plugin | Finds the root as the only tenant-typed group without a parent and names the count when there are more; maps `status` metadata (absent is active, unknown is `Internal`); reads resource-group with an anonymous context until resource-group's hierarchy reads take a platform context ([#6416](https://github.com/constructorfabric/gears-rust/issues/6416)) |
| Account Management `tr_plugin` | Opt-in (`tr_plugin.enabled`); its vendor must equal the resolver's; hides tenants still being provisioned; reads at most two roots to detect a second one; answers a storage failure with `Internal`, not `ServiceUnavailable`; hydrates large subtrees in chunks below the database's bind-parameter limit |

### 4.3 Plane and audit

The caller passes `PlatformSecurityContext::outbound_marker()`. Over REST the generated client attaches the
process's workload token, `internal_auth_middleware` validates it, and the resolver receives a context with the
validated workload identity; an in-process call carries none.

- **Audit.** The resolver writes one INFO line on `tenant_resolver.audit` for every `ignore` call that reaches it,
  before validation and selection: calls the resolver itself refuses (a bad limit or cursor, no plugin) and calls
  the plugin fails are audited too. A call refused before the resolver service is not audited: by the host
  (`401`, a body above the limit, a malformed request) or by the SDK's REST client, which checks bounds before
  sending. A raw HTTP request with a valid token, `ignore` and a bad limit reaches the service and is audited. A
  gear's own cache of `ignore` reads (credstore v1) means a read it serves from that cache is not logged again.
- **Caller identity.** The identity recorded is the one the middleware derived from the accepted credential. With a
  shared internal secret every process that holds it presents the same label, so the record names the credential,
  not a unique process; per-workload credentials make it unique.
- **Owners.** Retention of and access to audit records belong to the platform's log pipeline. Issuing, rotating and
  scoping workload credentials belong to the deployment's `internal_auth` configuration. The gear owns neither.
- **Risk.** Any holder of an accepted credential can read every tenant and pass every barrier (section 4.6). The
  audit makes that visible; it does not prevent it. The REST tests check that no token, a bearer only and both are
  refused, and that an `ignore` read with a token is answered; the audit line and its caller are checked in the
  service tests.

"Unauthorized barrier bypass" means a remote request without a valid workload token, or with a tenant bearer: it is
`401` before the resolver runs. Any authenticated platform workload may otherwise read any tenant and use `ignore`.

### 4.4 Decisions of this version

These decisions are recorded here rather than in ADRs.

| Decision | Why | Consequence |
|----------|-----|-------------|
| Both contracts on the platform plane | Every consumer calls as a trusted service; many calls (policy evaluation, background jobs) have no end-user bearer; a tenant-plane contract would make every remote call `401` and the answer would depend on the caller | Plugins drop tenant-from-context logic (single-tenant serves one configured tenant; rg finds the root without a context tenant); gating `ignore` per workload is a separate change |
| No cache of tenant answers in this version | The gears that need reuse keep their own chain caches, which work for both bindings; a cache in front of the remote client only would not replace them, could not hold credstore's `ignore` reads without hiding them from the audit, and would stack its window under a gear's own cache | Every call reaches the plugin unless refused first; an opt-in cache in the SDK comes in the next change ([#6529](https://github.com/constructorfabric/gears-rust/issues/6529)). The contract is ready for it: a response field that states reuse means "do not store" when absent, and options can gain `fresh` |
| The status filter emits, it does not prune | Account Management already behaved so; pruning would hide an active tenant below a suspended one | static and rg changed; a PDP subtree with `[active]` now includes active tenants under a suspended one |
| One root per plugin | Platform topology (ADR-0004) | single-tenant serves one configured tenant; a deployment with several subject tenants moves to static-tr-plugin |
| Paging in the SDK, not in plugins | One cursor format and resume rule | Every page rebuilds the subtree; native keyset paging is later |
| The remote role is opt-in per instance | Embedded instances must not attract remote traffic | `rest.enabled` gates both the routes and the directory listing |

Caches of hierarchy reads that consumers keep in this version, all over the new contract and for both bindings:

| Gear | Cache |
|------|-------|
| credstore v1 | Ancestor chains read with `ignore`; TTL 300 s (`hierarchy.ancestor_cache_ttl_secs`), 4096 entries |
| model-registry | `chain_cache`: ancestor chains read with `respect`; LRU, single flight, 10 % jitter, TTL 30 s |
| credstore v2 | None, deliberately |

The SDK cache of the next change ([#6529](https://github.com/constructorfabric/gears-rust/issues/6529)) is meant to replace the first two.

### 4.5 Testing approach

- SDK unit tests pin the wire form (golden JSON, query-string round trips, OpenAPI optionality), the cursor and every
  bound, `normalize` for every category, and the drain's failure cases and cost.
- `testing::conformance` runs against every plugin; `MockTenantResolver` passes it too.
- The resolver's tests cover config validation, start-up selection, normalisation, the audit lines, and every route,
  status and Problem of section 3.3 except `403` and `500`: no plugin produces `403`, and `500` is covered by the
  service and normalisation tests, not over a route.
- The SDK is checked to build with no default features, with `rest-client` only, with `rest-server` only, and
  without `test-util`; its REST tests run with all three features.
- `gearbox validate` is compared with the recorded baseline: a new diagnostic is fixed or acknowledged with its reason
  in the change.
- Remote integration tests run the resolver on a real out-of-process host found through the directory. They cover
  all operations, equivalence of the local and REST bindings on one tree, the remote role against an embedded instance,
  and a diagnostics gate in which failing peers and a failing directory send a marker that must not appear in any
  error or log line.
- The e2e suite `testing/e2e/suites/tenant_resolver` runs four topologies (dedicated, a consumer worker without a
  resolver, mixed, and hosted beside Account Management) and has its own CI step.

### 4.6 Known limitations

- **Barrier bypass is not gated.** Any authenticated platform workload can read any tenant and use `ignore`; the audit
  records it.
- **Drain cost.** A whole-subtree read costs about one subtree load per page; no plugin pages natively, and there is
  no latency budget.
- **No answer cache.** Nothing reuses an answer: a valid call is answered by the plugin unless it is refused first, for
  example by the client's circuit breaker or an unreachable resolver. Remote reads are a network hop each. Only the
  selected plugin instance is kept.
- **Fixed endpoint without readiness.** A consumer configured with a fixed endpoint starts and reports ready whether or
  not the resolver is reachable.
- **Placement.** A resolver co-hosted in an out-of-process service is not discoverable; the Account Management tree
  is available only where the resolver runs beside account-management; rg-tr-plugin only beside resource-group.
- **Embedded resolver and REST host.** A process with an embedded resolver needs a REST host even with
  `rest.enabled: false`.
- **Linked consumers.** A binary that links a consumer crate gets a readiness dependency on the resolver when it has
  no local resolver.
- **One tree is assumed.** Nothing checks that all instances of a deployment serve the same tree.
- **Cursor depth.** A page whose next cursor lies more than 256 levels below the starting tenant fails with
  `Internal`, and so does a drain through it. Account Management does not cap depth unless its
  `depth_strict_mode` is on (its `depth_threshold` is advisory by default).
- **No rate or concurrency limit.** Small pages multiply the load on the source (a walk with `limit` 1 loads the
  subtree once per tenant), and any authenticated workload can cause it.

### 4.7 Deferred

| Topic | Note |
|-------|------|
| SDK cache ([#6529](https://github.com/constructorfabric/gears-rust/issues/6529)) | The next change: an opt-in cache in the SDK for both bindings, from model-registry's chain cache; credstore v1 and model-registry move to it |
| Gating `ignore` ([#5830](https://github.com/constructorfabric/gears-rust/issues/5830), related AuthN workload controls [#6440](https://github.com/constructorfabric/gears-rust/issues/6440), [#6441](https://github.com/constructorfabric/gears-rust/issues/6441)) | Per workload or action, before the plugin is called |
| Account Management plugin as its own crate ([#6532](https://github.com/constructorfabric/gears-rust/issues/6532)) | Over a read-only role, so the AM tree can be served from `tenant-resolver-oop` |
| Native keyset paging in the sources; a drain latency budget | Replaces one load per page |
| A check that every instance serves one tree | For example an expected root id |
| Resolver observability ([#6689](https://github.com/constructorfabric/gears-rust/issues/6689)) | Define the telemetry catalogue, then add operation counts, latency and trace correlation for embedded and remote reads |
| Image and chart for `tenant-resolver-oop` ([#6307](https://github.com/constructorfabric/gears-rust/issues/6307)) | |
| gRPC projection ([#6688](https://github.com/constructorfabric/gears-rust/issues/6688)) | |
| Advertising co-hosted application providers from an out-of-process host | A toolkit change |
| Cache invalidation from Account Management tenant events | No such events yet |
| A hierarchy revision for subtree moves | Needed once `parent_id` can change |
| A product check (Gearbox) that a deployment serves one tree ([#5766](https://github.com/constructorfabric/gears-rust/issues/5766)) | |
| Gear ordering derived from `consumes` ([#6285](https://github.com/constructorfabric/gears-rust/issues/6285)) | Not needed here: consumers take the resolver lazily |
| Out-of-tree plugins ([#6277](https://github.com/constructorfabric/gears-rust/issues/6277)) | |

### 4.8 Not covered by this design

- **Persistence, migrations and backup**: the gear keeps no state (section 3.7).
- **Performance and capacity targets**: none in this version; the bounds are in section 4.1.
- **Metrics and dashboards**: deferred (section 4.7). Monitoring relies on the logs named in sections 3.2 and 4.3.
- **Readiness of the resolver itself**: the gear exposes no health endpoint of its own; its host's readiness applies,
  and a remote role is listed only after selection (section 3.6). Consumer readiness is the toolkit's probe on
  `consumes`.
- **User interface, sessions and localisation**: none; the gear has no end users.
- **Compliance, physical security and credential management**: owned by the platform and the deployment.

### 4.9 Replaced interfaces

This version replaces the SDK's earlier interfaces; every consumer and plugin moves in the same change.

| Before | Now |
|--------|-----|
| `TenantResolverClient` | `TenantResolverApi` |
| `TenantResolverPluginClient` | `TenantResolverPluginBackend` |
| `TenantResolverError` | `CanonicalError` with `tenant_not_found` / `is_tenant_not_found` |
| Positional arguments and `GetTenantsOptions` | Options, request and response structs (section 3.1) |
| `GetDescendantsResponse` (whole subtree) | `GetDescendantsPage`, and `get_all_descendants` for a whole subtree |

## 5. Traceability

- **PRD**: [PRD.md](./PRD.md)
- **ADRs**: none for this gear; see section 4.4
- **Platform design**: [docs/arch/authorization/DESIGN.md](../../../../docs/arch/authorization/DESIGN.md)
