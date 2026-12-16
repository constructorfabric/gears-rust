<!-- Created: 2026-04-07 by Constructor Tech -->
<!-- Updated: 2026-04-20 by Constructor Tech -->

# Feature: Integration Read Port & Dual Authentication Modes

- [x] `p1` - **ID**: `cpt-cf-resource-group-featstatus-integration-auth`

- [x] `p1` - `cpt-cf-resource-group-feature-integration-auth`

<!-- toc -->

- [1. Feature Context](#1-feature-context)
  - [1.1 Overview](#11-overview)
  - [1.2 Purpose](#12-purpose)
  - [1.3 Actors](#13-actors)
  - [1.4 References](#14-references)
- [2. Actor Flows (CDSL)](#2-actor-flows-cdsl)
  - [JWT Request to RG REST API](#jwt-request-to-rg-rest-api)
  - [In-Process Hierarchy Read by AuthZ Plugin](#in-process-hierarchy-read-by-authz-plugin)
  - [Platform-Plane Read from Another Process](#platform-plane-read-from-another-process)
  - [Plugin Gateway Routing](#plugin-gateway-routing)
- [3. Processes / Business Logic (CDSL)](#3-processes--business-logic-cdsl)
  - [Tenant Scope Enforcement for Ownership-Graph Writes](#tenant-scope-enforcement-for-ownership-graph-writes)
  - [Authentication Mode Decision](#authentication-mode-decision)
- [4. States (CDSL)](#4-states-cdsl)
- [5. Definitions of Done](#5-definitions-of-done)
  - [Integration Read Service](#integration-read-service)
  - [JWT Authentication Routing](#jwt-authentication-routing)
  - [Dual Authentication Mode Routing](#dual-authentication-mode-routing)
  - [Tenant Scope Enforcement for Ownership-Graph Profile](#tenant-scope-enforcement-for-ownership-graph-profile)
  - [Unit Test Coverage for Integration Auth](#unit-test-coverage-for-integration-auth)
- [6. Acceptance Criteria](#6-acceptance-criteria)
- [7. Unit Test Plan](#7-unit-test-plan)
  - [Auth Mode Decision](#auth-mode-decision)
  - [Tenant Scope Enforcement](#tenant-scope-enforcement)
  - [Integration Read Service](#integration-read-service-1)
- [8. E2E Test Plan](#8-e2e-test-plan)
  - [S3: `test_authz_tenant_filter_applied`](#s3-test_authz_tenant_filter_applied)
  - [S4: `test_cross_tenant_invisible`](#s4-test_cross_tenant_invisible)
  - [Acceptance Criteria (S3, S4)](#acceptance-criteria-s3-s4)

<!-- /toc -->

## 1. Feature Context

### 1.1 Overview

Expose the integration read service (`PlatformResourceGroupReadApi`) for external consumers such as the AuthZ plugin, implement dual authentication modes (JWT with full AuthZ evaluation on the tenant plane; the platform internal credential on the read-only platform plane, which bypasses AuthZ for platform consumers), enforce tenant scope for ownership-graph profile, configure plugin gateway routing for vendor-specific providers, and store barrier as data in group metadata without enforcement.

### 1.2 Purpose

This feature bridges RG with the AuthZ ecosystem. The integration read port provides a stable, policy-agnostic data contract for hierarchy reads. Dual auth modes resolve the circular dependency between RG (needs AuthZ for its own endpoints) and AuthZ (needs RG for hierarchy data). Tenant scope enforcement ensures ownership-graph integrity for AuthZ-facing deployments.

**Requirements**: `cpt-cf-resource-group-fr-integration-read-port`, `cpt-cf-resource-group-fr-jwt-auth`, `cpt-cf-resource-group-fr-tenant-scope-ownership-graph`, `cpt-cf-resource-group-fr-dual-auth-modes`

**Principles**: `cpt-cf-resource-group-principle-tenant-scope-ownership-graph`, `cpt-cf-resource-group-principle-barrier-as-data`

### 1.3 Actors

| Actor | Role in Feature |
|-------|-----------------|
| `cpt-cf-resource-group-actor-authz-plugin-consumer` | Reads hierarchy data via `PlatformResourceGroupReadApi`: in process via `ClientHub`, or from another process over the platform-plane REST routes with the internal credential |
| `cpt-cf-resource-group-actor-instance-administrator` | Manages tenant hierarchy. Provisions the platform internal credential through the deployment (`oop_http` `internal_auth`) |
| `cpt-cf-resource-group-actor-tenant-administrator` | Operates within tenant scope; JWT-authenticated requests go through AuthZ |
| `cpt-cf-resource-group-actor-apps` | General consumers using `ResourceGroupClient` via JWT |

### 1.4 References

- **PRD**: [PRD.md](../PRD.md) — sections 5.7, 5.9, 3.3, 3.4
- **Design**: [DESIGN.md](../DESIGN.md) — sections 3.2 (Integration Read Service), 3.3 (API Contracts, Integration Read), 3.4 (sequences: authz-rg-sql-split, auth-modes, mtls-authz-read (platform-plane read), jwt-rg-request, e2e-authz-flow)
- **DECOMPOSITION**: [DECOMPOSITION.md](../DECOMPOSITION.md) entry 2.5
- **Dependencies**: Features 0003, 0004 — hierarchy data, membership data
- **Not applicable**: UX (backend API — no user interface); COMPL (internal platform gear — no regulatory data handling); OPS observability and rollout are managed at the gear infrastructure level (DESIGN §3.7 and platform runbooks); PERF targets are set at the system level in PRD.md NFR section.

## 2. Actor Flows (CDSL)

### JWT Request to RG REST API

- [x] `p1` - **ID**: `cpt-cf-resource-group-flow-integration-auth-jwt-request`

**Actor**: `cpt-cf-resource-group-actor-tenant-administrator`

**Success Scenarios**:
- User/service request authenticated via JWT, AuthZ evaluated via PolicyEnforcer, AccessScope applied to query, results returned

**Error Scenarios**:
- Invalid JWT → 401 Unauthorized
- Insufficient permissions → 403 Forbidden; on one existing group (get, update, delete, hierarchy) only when the caller may `get` that group, see below
- Any denial on one existing group the caller may not `get` (foreign or outside its visible tenants) → 404 Not Found, the same as an unknown id (S4)
- AuthZ service unavailable → 503

**Steps**:
1. [x] - `p1` - Actor sends request to any RG REST endpoint with JWT bearer token - `inst-jwt-1`
2. [x] - `p1` - API Gateway: authenticate JWT via AuthNResolverClient → SecurityContext {subject_id, subject_tenant_id} - `inst-jwt-2`
3. [x] - `p1` - RG domain service (`GroupService` / `MembershipService`): call PolicyEnforcer.access_scope(ctx, &resource_type, action, resource_id) (or `access_scope_with` when extra resource properties are sent) - `inst-jwt-3`
4. [x] - `p1` - PolicyEnforcer → AuthZ Resolver: evaluate(EvaluationRequest) - `inst-jwt-4`
5. [x] - `p1` - AuthZ plugin internally: call PlatformResourceGroupReadApi.list_group_depth() for tenant hierarchy resolution (in process via `ClientHub`, or over the platform-plane REST routes from another process — bypasses AuthZ to break the circular dependency) - `inst-jwt-5`
6. [x] - `p1` - AuthZ plugin: produce constraints (e.g., owner_tenant_id IN (...)) - `inst-jwt-6`
7. [x] - `p1` - PolicyEnforcer: compile_to_access_scope() → AccessScope - `inst-jwt-7`
8. [x] - `p1` - RG domain service: pass AccessScope to the repository, which applies it to the query via SecureORM (WHERE tenant_id IN (...)) - `inst-jwt-8`
9. [x] - `p1` - RG Service: execute query with SQL predicates, return results - `inst-jwt-9`
10. [x] - `p1` - **RETURN** response to actor - `inst-jwt-10`

**Single-group operations** (get, update, delete, hierarchy of one group): RG has no `tenant_closure`, so before step 3 the service prefetches the group's `tenant_id` (system-scoped, never an access decision) and sends it as `resource.properties.owner_tenant_id` (`AUTHZ_USAGE_SCENARIOS.md` S09-S11, rules R1-R4). An unknown id answers 404 without asking the PDP. The group is then read under the returned scope. A denial of any kind (PDP deny, a scope that matches nothing or excludes the group, an unadvertised predicate) answers 404 when the caller may not `get` the group and 403 when it may `get` it but not perform the action; the denial reason is logged at `debug` only.

### In-Process Hierarchy Read by AuthZ Plugin

- [x] `p1` - **ID**: `cpt-cf-resource-group-flow-integration-auth-plugin-read`

**Actor**: `cpt-cf-resource-group-actor-authz-plugin-consumer`

**Success Scenarios**:
- AuthZ plugin reads hierarchy data via the in-process `PlatformResourceGroupReadApi` trait registered in `ClientHub`; AuthZ evaluation is bypassed by construction (the plugin cannot evaluate itself)

**Error Scenarios**:
- Group not found (or inaccessible root) → domain not-found error surfaced by `RgReadService` (mirrors `GroupService::get_group_descendants` / `get_group_ancestors`, which perform a scope-aware preflight lookup and map missing/cross-tenant root to `GroupNotFound` → HTTP 404 on the REST path)
- DB unavailable → infrastructure error surfaced via `DomainError::Database`

**Steps**:
1. [x] - `p1` - AuthZ plugin resolves `dyn PlatformResourceGroupReadApi` from `ClientHub` - `inst-plugin-read-1`
2. [x] - `p1` - Plugin invokes `list_group_depth(system_ctx, group_id, query)` - `inst-plugin-read-2`
3. [x] - `p1` - `RgReadService` delegates to `GroupService` unscoped read methods (`AccessScope::allow_all()`) — no AuthZ evaluation - `inst-plugin-read-3`
4. [x] - `p1` - `GroupService` executes the closure-table query against the RG database - `inst-plugin-read-4`
5. [x] - `p1` - **RETURN** `Page<ResourceGroupWithDepth>` — hierarchy rows with `tenant_id` per group and `metadata` (including `self_managed`); the same narrow trait also exposes `get_group`, `list_groups`, and `list_memberships` for single-group and membership reads, all resolved unscoped (bypassing `PolicyEnforcer`) - `inst-plugin-read-5`

### Platform-Plane Read from Another Process

- [x] `p2` - **ID**: `cpt-cf-resource-group-flow-integration-auth-platform-request`

**Actor**: `cpt-cf-resource-group-actor-authz-plugin-consumer`

**Success Scenarios**:
- A platform consumer in another process (the tenant-resolver RG plugin, the AuthZ plane) reads hierarchy, groups or memberships through the generated `PlatformResourceGroupReadApiRestClient`; AuthZ evaluation is bypassed

**Error Scenarios**:
- No internal credential, or one the server does not validate → 401 Unauthorized
- A tenant bearer sent to a platform route → 401 Unauthorized (the plane's credential only)
- The internal credential sent to a tenant route → 401 Unauthorized
- A route outside the platform set → not served on the platform plane (the tenant routes require a bearer)

**Steps**:
1. [x] - `p2` - Consumer calls a `PlatformResourceGroupReadApi` method; the generated client discards the context value and attaches the process's internal credential (`X-ToolKit-Internal-Token`) - `inst-platform-1`
2. [x] - `p2` - Consumer sends one of the platform routes: `GET /resource-group/v1/platform/groups`, `/groups/{group_id}`, `/groups/{group_id}/descendants`, `/groups/{group_id}/ancestors` or `/memberships` - `inst-platform-2`
3. [x] - `p2` - Route-auth stack: the route is `platform_authenticated`; validate the internal credential into a `PlatformSecurityContext`, refuse a tenant bearer - `inst-platform-3`
4. [x] - `p2` - **IF** the credential is missing or invalid → **RETURN** 401 Unauthorized - `inst-platform-4`
5. [x] - `p2` - Handler calls `RgReadService` (unscoped, `AccessScope::allow_all()`, no `PolicyEnforcer`) with the parsed `OData` query - `inst-platform-5`
6. [x] - `p2` - **RETURN** the page or group as RFC 9457-mapped JSON; the client restores the same `CanonicalError` on failure - `inst-platform-6`

Admission is all-or-nothing: any workload holding the internal credential may call every platform route, as for AuthZ resolver's `/evaluate`. See DESIGN `cpt-cf-resource-group-seq-auth-modes` for the reason.

### Plugin Gateway Routing

- [x] `p1` - **ID**: `cpt-cf-resource-group-flow-integration-auth-plugin-routing`

**Actor**: `cpt-cf-resource-group-actor-authz-plugin-consumer`

**Success Scenarios**:
- Read request routed to built-in provider or vendor-specific plugin based on configuration

**Steps**:
1. [x] - `p1` - Integration read request arrives via PlatformResourceGroupReadApi trait - `inst-plugin-1`
2. [x] - `p1` - RG Gear resolves configured provider from gear config - `inst-plugin-2`
3. [x] - `p1` - **IF** built-in provider configured - `inst-plugin-3`
   1. [x] - `p1` - Route to local persistence path: execute query against RG database - `inst-plugin-3a`
4. [x] - `p1` - **IF** vendor-specific provider configured - `inst-plugin-4`
   1. [x] - `p1` - Resolve plugin instance by configured vendor via types-registry (scoped by GTS instance ID) - `inst-plugin-4a`
   2. [x] - `p1` - Delegate to ResourceGroupReadPluginClient with SecurityContext passthrough - `inst-plugin-4b`
5. [x] - `p1` - **RETURN** results from selected provider - `inst-plugin-5`

## 3. Processes / Business Logic (CDSL)

### Tenant Scope Enforcement for Ownership-Graph Writes

- [x] `p1` - **ID**: `cpt-cf-resource-group-algo-integration-auth-tenant-scope-enforcement`

**Input**: Write operation context (create/move group or add membership), caller SecurityContext, target group/parent tenant_id

**Output**: Pass or TenantIncompatibility

**Steps**:
1. [x] - `p1` - Extract caller effective tenant scope from SecurityContext.subject_tenant_id - `inst-tenant-enforce-1`
2. [x] - `p1` - **IF** caller is privileged platform-admin (provisioning exception) → **RETURN** pass (but data invariants still checked) - `inst-tenant-enforce-2`
3. [x] - `p1` - **IF** parent-child edge: validate parent and child are in same tenant or related via configured tenant hierarchy scope - `inst-tenant-enforce-3`
4. [x] - `p1` - **IF** membership write: validate target group's tenant_id is compatible with caller's effective tenant scope - `inst-tenant-enforce-4`
5. [x] - `p1` - **IF** tenant-incompatible → **RETURN** TenantIncompatibility with tenant details - `inst-tenant-enforce-5`
6. [x] - `p1` - **RETURN** pass - `inst-tenant-enforce-6`

### Authentication Mode Decision

- [x] `p2` - **ID**: `cpt-cf-resource-group-algo-integration-auth-auth-mode-decision`

The route's declared plane selects the credential (`OperationBuilder`
`.authenticated()` or `.platform_authenticated()`); the ToolKit route-auth stack
applies it before the handler runs.

**Input**: Incoming request with authentication credentials

**Output**: Authentication mode (tenant JWT or platform credential) and resulting context

**Steps**:
1. [x] - `p2` - Look up the matched route's plane - `inst-auth-decide-1`
2. [x] - `p2` - **IF** the route is a platform-plane route (`/resource-group/v1/platform/...`) - `inst-auth-decide-2`
   1. [x] - `p2` - Refuse a request presenting a tenant bearer - `inst-auth-decide-2a`
   2. [x] - `p2` - Validate `X-ToolKit-Internal-Token` with the configured internal authenticator - `inst-auth-decide-2b`
   3. [x] - `p2` - **IF** valid → insert `PlatformSecurityContext`, skip AuthZ → **RETURN** platform mode - `inst-auth-decide-2c`
   4. [x] - `p2` - **ELSE** → **RETURN** 401 Unauthorized - `inst-auth-decide-2d`
3. [x] - `p1` - **IF** request has JWT bearer token - `inst-auth-decide-3`
   1. [x] - `p1` - Authenticate via AuthNResolverClient → SecurityContext - `inst-auth-decide-3a`
   2. [x] - `p1` - Run PolicyEnforcer.access_scope() → AccessScope - `inst-auth-decide-3b`
   3. [x] - `p1` - **RETURN** JWT mode with SecurityContext + AccessScope - `inst-auth-decide-3c`
4. [x] - `p1` - **ELSE** → **RETURN** 401 Unauthorized - `inst-auth-decide-4`

## 4. States (CDSL)

Not applicable. This feature configures authentication routing and integration read service wiring. There are no entity lifecycle states — authentication mode is determined per-request, not via state transitions.

## 5. Definitions of Done

### Integration Read Service

- [x] `p1` - **ID**: `cpt-cf-resource-group-dod-integration-auth-read-service`

The system **MUST** implement an Integration Read Service that exposes `PlatformResourceGroupReadApi` to plugin consumers (AuthZ resolver plugin, tenant-resolver RG plugin, AuthZ PDP): via ClientHub in process, and over the platform-plane REST routes from another process.

**Required behavior**:
- Expose `list_group_depth(ctx, group_id, query)` returning `Page<ResourceGroupWithDepth>` with hierarchy data including `tenant_id` per group and `metadata` (including `self_managed` for applicable types)
- Expose `get_group(ctx, id)` returning a single `ResourceGroup` for PDP scope-existence checks (`/tenants/{t}/resourceGroups/{rg}`); the consumer reads the group and compares `tenant_id` itself
- Expose `list_memberships(ctx, query)` returning `Page<ResourceGroupMembership>` for PDP group-membership resolution; the caller MUST supply a subject-scoped filter (`resource_id eq '<subject_id>'`)
- Expose `list_groups(ctx, query)` for flat OData-filtered batch reads (`id in (…)`)
- These narrow-trait reads are resolved **unscoped** (bypass `PolicyEnforcer`): a consumer acting as the PDP must not route reads back through the PEP, which would re-enter and recurse
- Responses are policy-agnostic: no AuthZ decisions, no SQL fragments, no constraint objects
- Plugin gateway routing: resolve configured provider (built-in vs vendor-specific), delegate with SecurityContext passthrough
- In-process mode (monolith): direct ClientHub call, no network auth needed
- Out-of-process mode: the generated REST client over `/resource-group/v1/platform/...`, authenticated by the platform internal credential
- SecurityContext propagated without policy interpretation across gateway layer

**Implements**:
- `cpt-cf-resource-group-flow-integration-auth-plugin-routing`

**Touches**:
- Entities: `ResourceGroupWithDepth`, `ResourceGroupMembership`

### JWT Authentication Routing

- [x] `p1` - **ID**: `cpt-cf-resource-group-dod-integration-auth-jwt`

The system **MUST** authenticate every public RG REST/gRPC endpoint via JWT and run AuthZ evaluation.

**JWT mode (all endpoints)**:
- Authenticate via AuthNResolverClient → SecurityContext
- Run PolicyEnforcer.access_scope() for AuthZ evaluation
- Apply AccessScope via SecureORM to all queries
- Identical flow to any other domain service (courses, users, etc.)

**Implements**:
- `cpt-cf-resource-group-flow-integration-auth-jwt-request`
- `cpt-cf-resource-group-flow-integration-auth-plugin-read`

**Touches**:
- API: all RG REST endpoints (JWT)

### Dual Authentication Mode Routing

- [x] `p2` - **ID**: `cpt-cf-resource-group-dod-integration-auth-dual-auth`

The system **MUST** serve, besides the JWT tenant plane, a read-only platform
plane for consumers outside the RG process.

**Platform plane (read-only, internal)**:
- Routes: `GET /resource-group/v1/platform/groups`, `/groups/{group_id}`, `/groups/{group_id}/descendants`, `/groups/{group_id}/ancestors`, `/memberships`
- Declared `platform_authenticated`: only a validated internal credential is admitted; a tenant bearer is refused, and the internal credential is refused on every tenant route
- Bypass AuthZ evaluation entirely: the reads run unscoped through `RgReadService`
- All-or-nothing: any workload holding the internal credential may call every platform route (as AuthZ resolver's `/evaluate`); the platform callers need all five reads
- Not exposed at the gateway edge
- A certificate-bound (MTLS) credential is a deployment option of the internal credential, not a separate route

**Implements**:
- `cpt-cf-resource-group-flow-integration-auth-platform-request`
- `cpt-cf-resource-group-algo-integration-auth-auth-mode-decision`

**Touches**:
- API: `/resource-group/v1/platform/...` (platform plane)

### Tenant Scope Enforcement for Ownership-Graph Profile

- [x] `p1` - **ID**: `cpt-cf-resource-group-dod-integration-auth-tenant-scope`

The system **MUST** enforce tenant-hierarchy-compatible writes in ownership-graph profile.

**Required behavior**:
- Parent-child edges validated for tenant compatibility (same tenant or allowed related-tenant link)
- Membership writes validated against target group's tenant scope
- Platform-admin provisioning exception: privileged calls may bypass caller tenant scoping for cross-tenant management, but data invariants (parent-child type compat, tenant hierarchy rules) remain strict
- Tenant-scoped reads: in AuthZ query path, `SecurityContext.subject_tenant_id` determines effective tenant scope
- Barrier as data: `metadata.self_managed` stored in group metadata JSONB, returned in API responses within `metadata` object. RG does not filter, restrict, or alter query results based on barrier value.

**Implements**:
- `cpt-cf-resource-group-algo-integration-auth-tenant-scope-enforcement`

**Touches**:
- DB: `resource_group` (tenant_id validation, metadata.self_managed storage)

### Unit Test Coverage for Integration Auth

- [x] `p1` - **ID**: `cpt-cf-resource-group-dod-testing-integration-auth`

In-source `#[cfg(test)]` tests covering auth-mode decision and tenant-scope enforcement:
- Auth mode decision: JWT path dispatches to PolicyEnforcer (`p1`); platform path bypasses AuthZ with a `PlatformSecurityContext` (`p2`)
- Platform credential (`resource-group/tests/rest_contract_test.rs`): valid internal credential is admitted; a missing or wrong one returns 401; a tenant bearer on a platform route returns 401; the internal credential on a tenant route returns 401
- Tenant-scope enforcement: compatible tenant passes; incompatible tenant returns TenantIncompatibility; platform-admin provisioning exception bypasses caller scope but enforces data invariants
- Integration read service: policy-agnostic response (no AuthZ fields in output); plugin gateway routes to built-in vs vendor-specific provider

## 6. Acceptance Criteria

- [x] AuthZ plugin resolves `dyn PlatformResourceGroupReadApi` from ClientHub and successfully calls `list_group_depth`
- [x] In-process PDP resolves `dyn PlatformResourceGroupReadApi` and calls `get_group(ctx, id)` for scope-existence checks, resolved unscoped (no `PolicyEnforcer` re-entry)
- [x] In-process PDP calls `list_memberships(ctx, query)` with a subject-scoped filter (`resource_id eq '<subject_id>'`) for group-membership resolution, resolved unscoped
- [x] Integration read responses include `tenant_id` per group and `metadata` (including `self_managed`) but no AuthZ decision fields
- [x] JWT request to any RG endpoint goes through AuthN → AuthZ (PolicyEnforcer) → AccessScope → SecureORM pipeline
- [x] Platform-plane request to `/resource-group/v1/platform/groups/{group_id}/descendants` with the internal credential bypasses AuthZ and returns hierarchy data
- [x] The internal credential on a tenant route (e.g., `GET /resource-group/v1/groups/{group_id}`) returns 401 Unauthorized
- [x] Platform-plane request without the internal credential, or with an invalid one, returns 401 Unauthorized
- [x] A tenant bearer on a platform-plane route returns 401 Unauthorized
- [x] Plugin gateway routes to built-in provider by default; routes to vendor-specific plugin when configured
- [x] SecurityContext is passed through gateway to provider without policy interpretation
- [x] Parent-child edge in ownership-graph profile with incompatible tenants is rejected with TenantIncompatibility
- [x] Platform-admin provisioning call bypasses caller tenant scoping but still validates data invariants
- [x] Group with `metadata.self_managed = true` is stored and returned in API responses — RG does not filter based on barrier
- [x] In a single process, AuthZ plugin uses ClientHub direct call (no network credential)
- [x] From another process, platform consumers use the generated `PlatformResourceGroupReadApiRestClient` over the platform-plane routes (verified over TCP in one process; the multi-process test is open in [#6289](https://github.com/constructorfabric/gears-rust/issues/6289))

---

## 7. Unit Test Plan

### Auth Mode Decision

| TC | Priority | Scenario | Assert |
|----|----------|----------|--------|
| TC-AUTH-01 | `p2` | Platform route with a valid internal credential | `PlatformSecurityContext` created, AuthZ bypassed |
| TC-AUTH-02 | `p2` | Platform route without the internal credential, or with a wrong one | Returns 401 Unauthorized |
| TC-AUTH-03 | `p2` | Platform route with a tenant bearer | Returns 401 Unauthorized |
| TC-AUTH-04 | `p2` | Tenant route with the internal credential only | Returns 401 Unauthorized |
| TC-AUTH-05 | `p1` | Request with JWT bearer token | AuthNResolverClient called, PolicyEnforcer evaluated |
| TC-AUTH-06 | `p1` | Request with no credentials | Returns 401 Unauthorized |

### Tenant Scope Enforcement

| TC | Scenario | Assert |
|----|----------|--------|
| TC-TENANT-01 | Write with parent and child in same tenant | Passes |
| TC-TENANT-02 | Write with parent in tenant A, child in tenant B (incompatible) | Returns TenantIncompatibility |
| TC-TENANT-03 | Platform-admin provisioning call (cross-tenant) | Bypasses caller scope; data invariants still enforced |
| TC-TENANT-04 | Membership write: group and resource in compatible tenant | Passes |
| TC-TENANT-05 | Membership write: tenant mismatch | Returns TenantIncompatibility |

### Integration Read Service

| TC | Scenario | Assert |
|----|----------|--------|
| TC-READ-01 | `list_group_depth` response | Contains `tenant_id` and `metadata` per group; no AuthZ decision fields |
| TC-READ-02 | Plugin gateway with built-in provider configured | Routes to local persistence path |
| TC-READ-03 | Plugin gateway with vendor-specific provider configured | Delegates to the vendor's `dyn PlatformResourceGroupReadApi` implementation |

---

## 8. E2E Test Plan

> General E2E testing philosophy, patterns, and infrastructure: [`docs/toolkit_unified_system/13_e2e_testing.md`](../../../../../docs/toolkit_unified_system/13_e2e_testing.md).

Tests S3 and S4 verify the real AuthZ wiring in `gear.rs` that unit tests cannot reach: `authz_integration_test.rs` mocks the PDP, `tenant_filtering_db_test.rs` constructs `AccessScope` manually — neither exercises the live `PolicyEnforcer` → `SecureORM` pipeline.

### S3: `test_authz_tenant_filter_applied`

**Seam**: AuthZ → SecureORM full chain — SecurityContext → PolicyEnforcer → AccessScope → `WHERE tenant_id IN (...)`.

**Why not in unit tests**: Unit tests mock the PDP or pass a manually constructed `AccessScope` directly to the repo. Neither verifies the real wiring in `gear.rs` where `PolicyEnforcer` is created from `ClientHub` and injected into `GroupService`.

```
POST /groups {name: "AuthZ Test"}       → 201, note tenant_id from response
GET  /groups                            → 200
  assert created group appears in list   (tenant filter allows own groups)
GET  /groups/{id}                       → 200
  assert tenant_id matches              (single-entity fetch also scoped)
```

Positive-only test. Cross-tenant negative testing is in S4.

### S4: `test_cross_tenant_invisible`

**Seam**: AuthZ → SecureORM negative — tenant boundary enforced, existence hidden across tenants.

**Why not in unit tests**: `tenant_filtering_db_test.rs` creates two `AccessScope` objects manually on SQLite. E2E uses two real HTTP tokens producing different SecurityContexts, exercising the full authn → authz → scope → SQL chain on PostgreSQL.

> **Skip if** `E2E_AUTH_TOKEN_TENANT_B` not set.

```
[Token A] POST /groups              → 201, group_id
[Token B] GET  /groups/{group_id}   → 404 (not 403 — hides existence)
[Token B] GET  /groups              → 200, group_id NOT in items
[Token A] GET  /groups/{group_id}   → 200 (still visible to owner)
```

### Acceptance Criteria (S3, S4)

- [x] S3 verifies own data is visible through the real `PolicyEnforcer` + real DB pipeline
- [x] S4 uses two real HTTP tokens and verifies tenant boundary hides existence (404 not 403)
- [x] S4 skips gracefully when `E2E_AUTH_TOKEN_TENANT_B` is not set
