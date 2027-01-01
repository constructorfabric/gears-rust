# Feature: Upstream & Route Management


<!-- toc -->

- [1. Feature Context](#1-feature-context)
  - [1.1 Overview](#11-overview)
  - [1.2 Purpose](#12-purpose)
  - [1.3 Actors](#13-actors)
  - [1.4 References](#14-references)
- [2. Actor Flows (CDSL)](#2-actor-flows-cdsl)
  - [Create Upstream Flow](#create-upstream-flow)
  - [Update Upstream Flow](#update-upstream-flow)
  - [Delete Upstream Flow](#delete-upstream-flow)
  - [List and Get Upstreams Flow](#list-and-get-upstreams-flow)
  - [Create Route Flow](#create-route-flow)
  - [Route Update, Delete, List, and Get Flow](#route-update-delete-list-and-get-flow)
- [3. Processes / Business Logic (CDSL)](#3-processes--business-logic-cdsl)
  - [Upstream Validation Algorithm](#upstream-validation-algorithm)
  - [Alias Enforcement Algorithm](#alias-enforcement-algorithm)
  - [Route Validation Algorithm](#route-validation-algorithm)
  - [Enable/Disable Propagation Algorithm](#enabledisable-propagation-algorithm)
- [4. States (CDSL)](#4-states-cdsl)
- [5. Definitions of Done](#5-definitions-of-done)
  - [Implement Upstream CRUD Handlers](#implement-upstream-crud-handlers)
  - [Implement Route CRUD Handlers](#implement-route-crud-handlers)
  - [Implement Alias Enforcement and Uniqueness](#implement-alias-enforcement-and-uniqueness)
  - [Implement Enable/Disable Semantics](#implement-enabledisable-semantics)
  - [Implement OData Query Support for List Endpoints](#implement-odata-query-support-for-list-endpoints)
  - [Implement RFC 9457 Error Responses](#implement-rfc-9457-error-responses)
- [6. Acceptance Criteria](#6-acceptance-criteria)
- [7. Additional Context](#7-additional-context)
  - [Performance Considerations](#performance-considerations)
  - [Security Considerations](#security-considerations)
  - [Observability Considerations](#observability-considerations)
  - [Compliance Considerations](#compliance-considerations)
  - [Accessibility / UX Considerations](#accessibility--ux-considerations)

<!-- /toc -->

- [ ] `p1` - **ID**: `cpt-cf-oagw-featstatus-management-api-implemented`

<!-- reference to DECOMPOSITION entry -->
- [ ] `p1` - `cpt-cf-oagw-feature-management-api`

## 1. Feature Context

### 1.1 Overview

Implement Control Plane CRUD operations for upstreams and routes with REST API handlers, validation, alias enforcement, enable/disable semantics, OData query support, and RFC 9457 error responses.

### 1.2 Purpose

Provides the management API for configuring upstreams and routes — the core configuration objects that define how OAGW routes and processes outbound API requests. Covers `cpt-cf-oagw-fr-upstream-mgmt`, `cpt-cf-oagw-fr-route-mgmt`, `cpt-cf-oagw-fr-enable-disable`, `cpt-cf-oagw-fr-error-codes`.

Adheres to `cpt-cf-oagw-principle-tenant-scope` (all operations tenant-scoped via secure ORM) and `cpt-cf-oagw-principle-rfc9457` (all error responses use Problem Details format with GTS type identifiers).

### 1.3 Actors

| Actor | Role in Feature |
|-------|-----------------|
| `cpt-cf-oagw-actor-platform-operator` | Creates and manages global upstream/route configurations |
| `cpt-cf-oagw-actor-tenant-admin` | Manages tenant-scoped upstream/route configurations |

### 1.4 References

- **PRD**: [PRD.md](../PRD.md)
- **Design**: [DESIGN.md](../DESIGN.md)
- **ADRs**: [0009 Storage Schema](../ADR/0009-storage-schema.md), [0010 Resource Identification](../ADR/0010-resource-identification.md), [0018 Optional Persistence](../ADR/0018-optional-persistence.md), [0020 Proxy Configuration Cache](../ADR/0020-proxy-config-cache.md)
- **Dependencies**: `cpt-cf-oagw-feature-domain-foundation`

**Out of scope**:

<!-- out-of-scope feature reference -->
- [x] `p2` - `cpt-cf-oagw-feature-tenant-hierarchy`

- Plugin CRUD (`cpt-cf-oagw-feature-plugin-system`)
- Proxy endpoint (`cpt-cf-oagw-feature-proxy-engine`)
- Hierarchical configuration merge and sharing modes (cpt-cf-oagw-feature-tenant-hierarchy)

## 2. Actor Flows (CDSL)

> **Authorization note**: every upstream and route operation of the Management API and the SDK asks the policy engine for the GTS permission named in its steps (`create`, `override`, `read` or `delete` on `gts.cf.core.oagw.upstream.v1~` or `gts.cf.core.oagw.route.v1~`, with the caller's tenant as owner) before it reads or writes, and a denial returns 403 `permission_denied` on the upstream or route resource. An update needs only `override`. The one exception to that order is the SDK's `get_upstream_by_alias`: it first looks the alias up in the caller's tenant, to know which upstream to ask about, and asks before it answers, so a storage error can reach a caller that was not checked yet, but no upstream can. It needs `read` on the upstream found, as a get by ID does; when there is none it needs `read` on upstreams in the caller's tenant to answer 404, and answers the same 403 otherwise, so that a denied caller does not learn which aliases exist. The SDK's `resolve_proxy_target`, which returns the resolved upstream and route configuration merged across the tenant hierarchy, needs `read` on upstreams in the caller's tenant (checked first), on the upstreams of every tenant in its chain, on the returned route, and on each ancestor route the returned route shadows at least one of whose enforced plugins the answer carries (one whose every `plugin_ref` a level closer to the root already enforces adds nothing and is not asked about) (a denial is the same 403 on the route resource as for the returned route); the proxy's own resolution needs a `proxy:invoke` grant instead. A grant the policy engine constrains to less than the caller's tenant is refused, since the repositories filter by tenant only. The registry reconcile writes as the gear itself and asks the policy engine only for ancestor binds (`cpt-cf-oagw-adr-optional-persistence`). A write that changes or removes a rate limit, on any path, drops the rate-limit buckets it made stale.

> **Storage note**: `Repo:` steps run against the repositories selected at startup by `cpt-cf-oagw-algo-domain-storage-selection` — in-memory without a database, the `cpt-cf-oagw-adr-storage-schema` tables with one (`cpt-cf-oagw-adr-optional-persistence`). With a database, each `Repo:` create and update runs in one transaction that covers the parent row and its child rows (tags, match keys, methods, plugin bindings), and a failure rolls the whole write back; each delete is one statement. Get and list read the parent and child rows in one read-only snapshot transaction.

> **Cache note**: with a database, every `Repo:` create, update and delete also evicts the proxy configuration cache entries it affects and appends the change to the cluster change log, so every replica evicts them too (`cpt-cf-oagw-adr-proxy-config-cache`). This happens at the repository boundary after the call ends, succeeded or failed, so it covers the Management API, the SDK and the registry reconcile. The write waits at most 2 s for the append (a registry reconcile run waits once, at its end); a failed or slow append is logged and counted, and the write keeps its own result.

### Create Upstream Flow

- [x] `p1` - **ID**: `cpt-cf-oagw-flow-mgmt-create-upstream`

**Actor**: `cpt-cf-oagw-actor-platform-operator`, `cpt-cf-oagw-actor-tenant-admin`

**Success Scenarios**:
- Upstream is created with enforced alias (auto-derived or explicit) and stored (persisted when a database is configured)
- Response contains the created upstream with GTS anonymous identifier

**Error Scenarios**:
- Validation fails (invalid endpoint format, missing required fields, a value the gateway cannot serve: see [Upstream Validation Algorithm](#upstream-validation-algorithm))
- Alias conflict: `(tenant_id, alias)` uniqueness violation
- Credential reference invalid: a malformed value of any key listed in `inst-val-us-5` (400 `invalid_argument` on `auth.config.{key}`)
- Credential reference not found in the credential store (400 `failed_precondition` on `auth.config.{key}`)
- Credential store unavailable while checking that a reference is accessible (500 Internal, fail-closed; a secret the store does not serve to the writer, for example access denied or expired, is a 400 `failed_precondition` on `auth.config.{key}`)

**Steps**:
1. [x] - `p1` - Actor sends POST /api/oagw/v1/upstreams with server endpoints, protocol, auth config, headers, rate limit config, tags - `inst-create-us-1`
2. [x] - `p1` - API: Extract SecurityContext (tenant_id, principal_id, permissions) - `inst-create-us-2`
3. [x] - `p1` - API: Validate actor has `gts.cf.core.oagw.upstream.v1~:create` permission - `inst-create-us-3`
4. [x] - `p1` - API: Deserialize and validate DTO structure - `inst-create-us-4`
5. [x] - `p1` - Domain: Execute upstream validation algorithm (`cpt-cf-oagw-algo-mgmt-validate-upstream`) - `inst-create-us-5`
6. [x] - `p1` - **IF** validation fails - `inst-create-us-6`
   1. [x] - `p1` - **RETURN** 400 ValidationError (RFC 9457 Problem Details) - `inst-create-us-6a`
7. [x] - `p1` - Domain: Execute alias enforcement algorithm (`cpt-cf-oagw-algo-mgmt-enforce-alias`) - `inst-create-us-7`
8. [x] - `p1` - Repo: INSERT upstream row, tag rows, and plugin binding rows (one transaction) - `inst-create-us-9`
9. [x] - `p1` - **IF** `(tenant_id, alias)` uniqueness violation - `inst-create-us-11`
   1. [x] - `p1` - **RETURN** 409 Conflict - `inst-create-us-11b`
10. [x] - `p1` - **RETURN** 201 Created with upstream resource (GTS ID: `gts.cf.core.oagw.upstream.v1~{uuid}`) - `inst-create-us-13`

### Update Upstream Flow

- [x] `p1` - **ID**: `cpt-cf-oagw-flow-mgmt-update-upstream`

**Actor**: `cpt-cf-oagw-actor-platform-operator`, `cpt-cf-oagw-actor-tenant-admin`

**Success Scenarios**:
- Upstream configuration is updated; alias is re-enforced if endpoints change
- Alias-only update (no endpoint change) is accepted for IP-based endpoints; normalized and validated
- Response contains the updated upstream

**Error Scenarios**:
- Upstream not found (wrong ID or tenant)
- Validation fails (same as create)
- Alias conflict after re-enforcement
- Alias override rejected for hostname-based endpoints (400 Validation) — applies to both endpoint-change and alias-only updates
- Hostname→IP endpoint transition without explicit alias (400 Validation)
- Upstream is managed by the types registry (400 `failed_precondition`, violation type `REGISTRY_MANAGED`)
- `If-Match` does not name the upstream's current `ETag` (412, violation type `VERSION`) or unreadable (400, reason `INVALID_IF_MATCH`)

**Steps**:
1. [x] - `p1` - Actor sends PUT /api/oagw/v1/upstreams/{id} with updated configuration - `inst-update-us-1`
2. [x] - `p1` - API: Extract SecurityContext and validate `gts.cf.core.oagw.upstream.v1~:override` permission - `inst-update-us-2`
3. [x] - `p1` - API: Parse GTS anonymous identifier from path to extract UUID - `inst-update-us-3`
4. [x] - `p1` - Repo: SELECT upstream WHERE id = :uuid AND tenant_id = :tenant_id - `inst-update-us-4`
5. [x] - `p1` - **IF** upstream not found - `inst-update-us-5`
   1. [x] - `p1` - **RETURN** 404 Not Found - `inst-update-us-5a`
6. [x] - `p1` - **IF** the upstream is registry-managed (`managed_by = registry`) - `inst-update-us-5b`
   1. [x] - `p1` - **RETURN** 400 `failed_precondition` (`REGISTRY_MANAGED`): the upstream changes only with its types-registry instance - `inst-update-us-5c`
7. [x] - `p1` - **IF** `If-Match` is present and does not name the upstream's current `ETag` (`"<revision>"`) - `inst-update-us-5d`
   1. [x] - `p1` - **RETURN** 412 `failed_precondition` (`VERSION`) - `inst-update-us-5e`
8. [x] - `p1` - Domain: Execute upstream validation algorithm (`cpt-cf-oagw-algo-mgmt-validate-upstream`) - `inst-update-us-6`
9. [x] - `p1` - **IF** server endpoints changed - `inst-update-us-7`
   1. [x] - `p1` - Domain: Re-execute alias enforcement algorithm (`cpt-cf-oagw-algo-mgmt-enforce-alias`) with old/new endpoint transition rules - `inst-update-us-7a`
   2. [x] - `p1` - **ELSE IF** alias field provided without endpoint change - `inst-update-us-7b`
      1. [x] - `p1` - **IF** endpoints are hostname-based AND normalized alias differs from derived value → **RETURN** 400 Validation: "alias cannot be overridden for hostname-based endpoints" - `inst-update-us-7b1`
      2. [x] - `p1` - **ELSE** (IP-based endpoints): normalize and validate alias; accept update - `inst-update-us-7b2`
10. [x] - `p1` - Repo: UPDATE upstream row, `revision = revision + 1`, WHERE id = :uuid AND tenant_id = :tenant_id AND, with `If-Match`, revision = :expected (no row: 412 if the tenant still has the upstream, else 404); replace tag and plugin binding rows (one transaction) - `inst-update-us-9`
11. [x] - `p1` - **IF** `(tenant_id, alias)` uniqueness violation - `inst-update-us-11`
    1. [x] - `p1` - **RETURN** 409 Conflict - `inst-update-us-11b`
12. [x] - `p1` - **RETURN** 200 OK with updated upstream resource and its new `ETag` - `inst-update-us-13`

### Delete Upstream Flow

- [x] `p1` - **ID**: `cpt-cf-oagw-flow-mgmt-delete-upstream`

**Actor**: `cpt-cf-oagw-actor-platform-operator`, `cpt-cf-oagw-actor-tenant-admin`

**Success Scenarios**:
- Upstream and all associated routes are deleted (database: one `DELETE`, whose foreign-key cascade removes the routes and every child row)

**Error Scenarios**:
- Upstream not found
- Upstream is managed by the types registry (400 `failed_precondition`, violation type `REGISTRY_MANAGED`)
- `If-Match` does not name the upstream's current `ETag` (412, violation type `VERSION`) or unreadable (400, reason `INVALID_IF_MATCH`)

**Steps**:
1. [x] - `p1` - Actor sends DELETE /api/oagw/v1/upstreams/{id} - `inst-delete-us-1`
2. [x] - `p1` - API: Extract SecurityContext and validate `gts.cf.core.oagw.upstream.v1~:delete` permission - `inst-delete-us-2`
3. [x] - `p1` - API: Parse GTS anonymous identifier from path to extract UUID - `inst-delete-us-3`
4. [x] - `p1` - Repo: SELECT upstream WHERE id = :uuid AND tenant_id = :tenant_id, to check its owner - `inst-delete-us-4`
5. [x] - `p1` - **IF** the upstream is registry-managed (`managed_by = registry`) - `inst-delete-us-4a`
   1. [x] - `p1` - **RETURN** 400 `failed_precondition` (`REGISTRY_MANAGED`): the upstream changes only with its types-registry instance - `inst-delete-us-4b`
6. [x] - `p1` - **IF** `If-Match` is present and does not name the upstream's current `ETag` (`"<revision>"`) - `inst-delete-us-4c`
   1. [x] - `p1` - **RETURN** 412 `failed_precondition` (`VERSION`) - `inst-delete-us-4d`
7. [x] - `p1` - Repo: DELETE upstream WHERE id = :uuid AND tenant_id = :tenant_id AND, with `If-Match`, revision = :expected (database: the cascade removes its tags, plugin bindings, routes, and the routes' child rows) - `inst-delete-us-6`
8. [x] - `p1` - **IF** the upstream was not found or no upstream was deleted - `inst-delete-us-5`
   1. [x] - `p1` - **RETURN** 404 Not Found, or 412 if the tenant still has the upstream at another revision - `inst-delete-us-5a`
9. [x] - `p1` - Repo: delete the tenant's routes left on the upstream (in-memory only; database: a no-op, the cascade has removed them) - `inst-delete-us-6a`
10. [x] - `p1` - **RETURN** 204 No Content - `inst-delete-us-7`

### List and Get Upstreams Flow

- [ ] `p1` - **ID**: `cpt-cf-oagw-flow-mgmt-list-upstreams`

**Actor**: `cpt-cf-oagw-actor-tenant-admin`

**Success Scenarios**:
- List returns paginated upstreams for the tenant with OData query support
- Get returns a single upstream by GTS anonymous identifier

**Error Scenarios**:
- Invalid OData query syntax
- Upstream not found (get by ID)

**Steps**:
1. [x] - `p1` - Actor sends GET /api/oagw/v1/upstreams[?limit=...&offset=...] or GET /api/oagw/v1/upstreams/{id} (OData parameters are planned, see `inst-list-us-3a`) - `inst-list-us-1`
2. [x] - `p1` - API: Extract SecurityContext and validate `gts.cf.core.oagw.upstream.v1~:read` permission - `inst-list-us-2`
3. [x] - `p1` - **IF** list request - `inst-list-us-3`
   1. [ ] - `p1` - API: Parse OData query parameters ($filter, $select, $orderby, $top with default 50 / max 100, $skip) - `inst-list-us-3a`
   2. [x] - `p1` - **IF** a query parameter value does not parse (today `limit` or `offset`; OData expressions once `inst-list-us-3a` is implemented) - `inst-list-us-3b`
      1. [x] - `p1` - **RETURN** 400 ValidationError with parse error details (field `query`, reason `VALIDATION`) - `inst-list-us-3b1`
   3. [x] - `p1` - Repo: SELECT upstreams WHERE tenant_id = :tenant_id with pagination applied - `inst-list-us-3c`
   4. [x] - `p1` - **RETURN** 200 OK with paginated upstream list - `inst-list-us-3d`
   5. [x] - `p1` - API: before the query runs, reject any parameter other than `limit` and `offset` (route lists: also `upstream_id`), OData `$…` parameters included, with 400 `invalid_argument`, reason `UNSUPPORTED_QUERY_PARAM` - `inst-list-us-3e`
4. [x] - `p1` - **IF** get-by-ID request - `inst-list-us-4`
   1. [x] - `p1` - API: Parse GTS anonymous identifier from path - `inst-list-us-4a`
   2. [x] - `p1` - Repo: SELECT upstream WHERE id = :uuid AND tenant_id = :tenant_id - `inst-list-us-4b`
   3. [x] - `p1` - **IF** not found - `inst-list-us-4c`
      1. [x] - `p1` - **RETURN** 404 Not Found - `inst-list-us-4c1`
   4. [x] - `p1` - **RETURN** 200 OK with upstream resource - `inst-list-us-4d`

### Create Route Flow

- [x] `p1` - **ID**: `cpt-cf-oagw-flow-mgmt-create-route`

**Actor**: `cpt-cf-oagw-actor-platform-operator`, `cpt-cf-oagw-actor-tenant-admin`

**Success Scenarios**:
- Route is created and linked to its upstream
- Response contains the created route with GTS anonymous identifier

**Error Scenarios**:
- Referenced upstream not found or not owned by tenant
- Validation fails (invalid match rules, duplicate priority/path combination)

**Steps**:
1. [x] - `p1` - Actor sends POST /api/oagw/v1/routes with upstream_id, match rules (type, path, methods, query allowlist), priority, enabled, rate limit, cors, plugins, tags - `inst-create-rt-1`
2. [x] - `p1` - API: Extract SecurityContext and validate `gts.cf.core.oagw.route.v1~:create` permission - `inst-create-rt-2`
3. [x] - `p1` - API: Deserialize and validate DTO structure - `inst-create-rt-3`
4. [x] - `p1` - Domain: Execute route validation algorithm (`cpt-cf-oagw-algo-mgmt-validate-route`) - `inst-create-rt-4`
5. [x] - `p1` - **IF** validation fails - `inst-create-rt-5`
   1. [x] - `p1` - **RETURN** 400 ValidationError (RFC 9457 Problem Details) - `inst-create-rt-5a`
6. [x] - `p1` - Repo: INSERT route row, HTTP or gRPC match row, method rows, tag rows, and plugin binding rows (one transaction) - `inst-create-rt-7`
7. [x] - `p1` - **RETURN** 201 Created with route resource (GTS ID: `gts.cf.core.oagw.route.v1~{uuid}`) - `inst-create-rt-12`

### Route Update, Delete, List, and Get Flow

- [x] `p1` - **ID**: `cpt-cf-oagw-flow-mgmt-route-crud`

**Actor**: `cpt-cf-oagw-actor-tenant-admin`

**Success Scenarios**:
- Update: Route configuration updated; match rules re-validated
- Delete: Route and its match, method, tag, and plugin binding rows deleted (cascade)
- List: Paginated routes with OData query support; filterable by upstream_id
- Get: Single route by GTS anonymous identifier

**Error Scenarios**:
- Route not found (wrong ID or tenant)
- Update validation fails
- Update or delete of a route managed by the types registry (400 `failed_precondition`, violation type `REGISTRY_MANAGED`)
- `If-Match` does not name the route's current `ETag` (412, violation type `VERSION`) or unreadable (400, reason `INVALID_IF_MATCH`)
- Invalid OData query syntax

**Steps**:
1. [x] - `p1` - **IF** PUT /api/oagw/v1/routes/{id} - `inst-route-crud-1`
   1. [x] - `p1` - API: Extract SecurityContext and validate `gts.cf.core.oagw.route.v1~:override` permission - `inst-route-crud-1a`
   2. [x] - `p1` - Repo: SELECT route WHERE id = :uuid AND tenant_id = :tenant_id - `inst-route-crud-1b`
   3. [x] - `p1` - **IF** not found, **RETURN** 404 Not Found - `inst-route-crud-1c`
   4. [x] - `p1` - **IF** the route is registry-managed (`managed_by = registry`), **RETURN** 400 `failed_precondition` (`REGISTRY_MANAGED`); **IF** `If-Match` is present and does not name the route's current `ETag`, **RETURN** 412 (`VERSION`) - `inst-route-crud-1g`
   5. [x] - `p1` - Domain: Execute route validation algorithm (`cpt-cf-oagw-algo-mgmt-validate-route`) - `inst-route-crud-1d`
   6. [x] - `p1` - Repo: UPDATE route row, `revision = revision + 1`, at the revision `If-Match` names if any (no row: 412 or 404, as for DELETE) (all fields except `managed_by`; the Management API passes the stored `upstream_id`, so a route never moves through the API: only the registry reconcile moves a registry route to another upstream, ADR-0018) WHERE id = :uuid AND tenant_id = :tenant_id; replace match, method, tag, and plugin binding rows (one transaction) - `inst-route-crud-1e`
   7. [x] - `p1` - **RETURN** 200 OK with updated route and its new `ETag` - `inst-route-crud-1f`
2. [x] - `p1` - **IF** DELETE /api/oagw/v1/routes/{id} - `inst-route-crud-2`
   1. [x] - `p1` - API: Validate `gts.cf.core.oagw.route.v1~:delete` permission - `inst-route-crud-2a`
   2. [x] - `p1` - Repo: SELECT route WHERE id = :uuid AND tenant_id = :tenant_id; **IF** not found, **RETURN** 404 Not Found; **IF** registry-managed, **RETURN** 400 `failed_precondition` (`REGISTRY_MANAGED`); **IF** `If-Match` is present and does not name the current `ETag`, **RETURN** 412 (`VERSION`) - `inst-route-crud-2b`
   3. [x] - `p1` - Repo: DELETE route WHERE id = :uuid AND tenant_id = :tenant_id, at the revision `If-Match` names if any (database: cascades to match, method, tag, and plugin binding rows) - `inst-route-crud-2d`
   4. [x] - `p1` - **IF** no route was deleted, **RETURN** 404 Not Found, or 412 if the tenant still has the route at another revision - `inst-route-crud-2c`
   5. [x] - `p1` - **RETURN** 204 No Content - `inst-route-crud-2e`
3. [x] - `p1` - **IF** GET /api/oagw/v1/routes or GET /api/oagw/v1/routes/{id} - `inst-route-crud-3`
   1. [x] - `p1` - API: Validate `gts.cf.core.oagw.route.v1~:read` permission - `inst-route-crud-3a`
   2. [x] - `p1` - **IF** list: Parse query params; Repo: SELECT with tenant scope, optional upstream filter, and pagination; **RETURN** 200 paginated list - `inst-route-crud-3b`
   3. [x] - `p1` - **IF** get-by-ID: Parse GTS identifier; Repo: SELECT by id+tenant; **RETURN** 200 or 404 - `inst-route-crud-3c`

## 3. Processes / Business Logic (CDSL)

### Upstream Validation Algorithm

- [x] `p1` - **ID**: `cpt-cf-oagw-algo-mgmt-validate-upstream`

**Input**: Upstream creation/update payload, tenant_id from SecurityContext

**Output**: Validation result with errors array

**Steps**:
1. [x] - `p1` - Parse and normalize input fields - `inst-val-us-1`
2. [x] - `p1` - **IF** server.endpoints is empty - `inst-val-us-2`
   1. [x] - `p1` - Add error: "At least one server endpoint is required" - `inst-val-us-2a`
3. [x] - `p1` - **FOR EACH** endpoint in server.endpoints - `inst-val-us-3`
   1. [x] - `p1` - **IF** scheme not in [https, wss, webtransport, grpc] - `inst-val-us-3a`
      1. [x] - `p1` - Add error: "Unsupported scheme: {scheme}" - `inst-val-us-3a1`
   2. [x] - `p1` - **IF** host is empty or not a valid hostname/IP - `inst-val-us-3b`
      1. [x] - `p1` - Add error: "Invalid host: {host}" - `inst-val-us-3b1`
   3. [x] - `p1` - **IF** port is out of range (1-65535): 0 is a 400 validation error, a value above 65535 fails request decoding with 422. An omitted port is the scheme's default: 80 for `http`, 443 for `https`, `wss`, `wt` and `grpc`; the stored and returned endpoint carries it - `inst-val-us-3c`
      1. [x] - `p1` - Add error: "Invalid port: {port}" - `inst-val-us-3c1`
   4. [x] - `p1` - **IF** scheme is `http` and the gear option `allow_http_upstream` is off - `inst-val-us-3d`
      1. [x] - `p1` - Add error on `server.endpoints.scheme`, reason `HTTP_UPSTREAM_FORBIDDEN` - `inst-val-us-3d1`
4. [x] - `p1` - **IF** multiple endpoints exist - `inst-val-us-4`
   1. [x] - `p1` - **IF** endpoints have mixed protocols, schemes, or ports - `inst-val-us-4a`
      1. [x] - `p1` - Add error: "All endpoints in a pool must share the same protocol, scheme, and port" - `inst-val-us-4a1`
5. [x] - `p1` - **FOR EACH** credential reference in the auth config: `secret_ref`, `client_id_ref`, `client_secret_ref`, `access_key_id_ref`, `secret_access_key_ref`, `session_token_ref`, `private_key_ref`, `username_ref` and `password_ref`, the keys the auth plugins read (`apikey`: `secret_ref`; OAuth2: `client_id_ref`, `client_secret_ref`, `private_key_ref`; `aws_sigv4`: `access_key_id_ref`, `secret_access_key_ref`, `session_token_ref`; `basic`: `username_ref`, `password_ref`), whatever the configured plugin; other keys are not resolved - `inst-val-us-5`
   1. [x] - `p1` - **IF** the value is not a valid secret reference (the `cred://` prefix is optional) - `inst-val-us-5a`
      1. [x] - `p1` - Add error on `auth.config.{key}`: "auth.config.{key}: invalid credential reference: {reason}" - `inst-val-us-5a1`
   2. [x] - `p1` - **IF** the credential store does not serve the secret to the caller (not provisioned yet or not shared: the store answers "not found"; access denied; expired; or its stored value is lost) - `inst-val-us-5b`
      1. [x] - `p1` - **RETURN** 400 `failed_precondition` with the violation subject `auth.config.{key}`; the value is not echoed - `inst-val-us-5b1`
   3. [x] - `p1` - **IF** the credential store refuses the reference for another reason - `inst-val-us-5d`
      1. [x] - `p1` - **RETURN** 400 `invalid_argument`, field violation on `auth.config.{key}` with reason `VALIDATION` - `inst-val-us-5d1`
   4. [x] - `p1` - The check is best effort and runs with the writer's security context; the proxy resolves the secret again with the caller's context on every request. A secret deleted or made unreadable after the write, or one the writer can read but a caller cannot, still fails at proxy time. A credential store that does not answer within 5 s fails the write with 500 - `inst-val-us-5c`
6. [ ] - `p1` - **IF** protocol not in [http, grpc] - `inst-val-us-6`
   1. [ ] - `p1` - Add error: "Unsupported protocol: {protocol}" - `inst-val-us-6a`
7. [x] - `p1` - **IF** tags, the protocol, the auth type, or a plugin reference exceed the stored field limits (see [Route Validation Algorithm](#route-validation-algorithm)) - `inst-val-us-tags`
   1. [x] - `p1` - Add error naming the limit - `inst-val-us-tags-a`
   2. [x] - `p1` - **IF** a tag does not match `^[a-z0-9_-]+$` - `inst-val-us-tags-b`
      1. [x] - `p1` - Add error: "tags[{i}] must match ^[a-z0-9_-]+$" - `inst-val-us-tags-b1`
8. [x] - `p1` - **IF** a rate limit has `sustained.rate`, `burst.capacity` or `cost` of 0 - `inst-val-us-rl`
   1. [x] - `p1` - Add error: "rate_limit.{field} must be at least 1" - `inst-val-us-rl-a`
9. [x] - `p1` - **IF** `auth.type` is not an implemented auth plugin, or a `plugins.items[].plugin_ref` is not an implemented guard or transform plugin (catalog-only, custom UUID and unknown ids alike) - `inst-val-us-plugins`
   1. [x] - `p1` - Add error with reason `NOT_IMPLEMENTED`; a plugin of the wrong kind (an auth plugin in `plugins.items`, a guard or transform in `auth.type`) is a `VALIDATION` error - `inst-val-us-plugins-a`
10. [x] - `p1` - **RETURN** { valid: errors.length == 0, errors } - `inst-val-us-7`

### Alias Enforcement Algorithm

- [x] `p1` - **ID**: `cpt-cf-oagw-algo-mgmt-enforce-alias`

**Input**: Server endpoints list, optional explicit alias from request, existing upstream (for update path)

**Output**: Resolved alias string or validation error

Alias behavior is determined entirely by endpoint type. Hostname-based endpoints always auto-derive; IP-based endpoints require explicit alias.

The update and alias-only paths below apply to Management API and SDK writes. A types-registry upstream, written only by the registry reconcile, takes its alias by the create path on every update, so its instance can change it ([ADR-0018](../ADR/0018-optional-persistence.md#provisioning-from-the-types-registry)).

**Create path** (`enforce_alias_create_with` / `enforce_alias_create_derived`):
1. [x] - `p1` - Attempt to derive alias from endpoints (`compute_derived_alias`) - `inst-alias-1`
2. [x] - `p1` - **IF** derivable (hostname-based) - `inst-alias-2`
   1. [x] - `p1` - **IF** user provided explicit alias AND it differs from derived value - `inst-alias-2a`
      1. [x] - `p1` - **RETURN** 400 Validation: "alias is auto-derived for hostname-based endpoints" - `inst-alias-2a1`
   2. [x] - `p1` - **RETURN** derived alias (normalized: lowercase, trailing dots stripped) - `inst-alias-2b`
3. [x] - `p1` - **IF** not derivable (IP-based or no common suffix) - `inst-alias-3`
   1. [x] - `p1` - **IF** no explicit alias provided - `inst-alias-3a`
      1. [x] - `p1` - **RETURN** 400 Validation: "explicit alias is required for IP-based or heterogeneous-host endpoints" - `inst-alias-3a1`
   2. [x] - `p1` - Normalize and validate explicit alias (charset, length; `_` allowed anywhere; trailing dots are stripped first, then a leading or trailing `.`, `-` or `:` is rejected) - `inst-alias-3b`
   3. [x] - `p1` - **RETURN** normalized alias - `inst-alias-3c`

**Update path** (`enforce_alias_update_with` / `enforce_alias_update_derived` — when endpoints change):
1. [x] - `p1` - Determine old and new endpoint derivability - `inst-alias-upd-1`
2. [x] - `p1` - **IF** new endpoints are hostname-based (derivable) - `inst-alias-upd-2`
   1. [x] - `p1` - Recompute alias from new endpoints; **IF** it differs from the existing alias **RETURN** 400 Validation ("endpoint change would alter the alias ...; delete and re-create the upstream instead"); otherwise retain it and reject any user-provided alias that differs from the derived value - `inst-alias-upd-2a`
3. [x] - `p1` - **IF** old derivable → new non-derivable (hostname → IP transition) - `inst-alias-upd-3`
   1. [x] - `p1` - Always **REJECT** — a hostname-derived alias must not point at raw IPs - `inst-alias-upd-3a`
      1. [x] - `p1` - **RETURN** 400 Validation: "cannot change hostname-based endpoints to IP-based; delete and re-create the upstream instead" - `inst-alias-upd-3a1`
   2. [x] - `p1` - An explicit alias does **not** bypass this rejection - `inst-alias-upd-3b`
4. [x] - `p1` - **IF** IP → IP (no transition) - `inst-alias-upd-4`
   1. [x] - `p1` - Retain existing alias; a user-provided alias that differs from it is **rejected** (400 Validation, delete and re-create) — only an exact match is tolerated - `inst-alias-upd-4a`

**Alias-only update path** (endpoints unchanged, alias field provided):
1. [x] - `p1` - **IF** the normalized alias differs from the existing alias (applies to both hostname- and IP-based upstreams) - `inst-alias-only-1`
   1. [x] - `p1` - **RETURN** 400 Validation: "alias cannot be changed from '{existing}' to '{new}'; delete and re-create the upstream instead" - `inst-alias-only-1a`
2. [x] - `p1` - **ELSE** (exact match with existing alias): tolerate as a no-op - `inst-alias-only-2`

**Derivation rules** (`compute_derived_alias`):
- Single hostname, standard port → hostname (e.g., `api.openai.com`)
- Single hostname, non-standard port → hostname:port (e.g., `api.openai.com:8443`)
- Multiple hostnames, all identical → treated as single-host
- Multiple hostnames, common domain suffix (≥2 labels) that is a registrable domain (i.e., has at least one label beyond the public suffix per the PSL) → common suffix (e.g., `vendor.com`); non-standard port appended (e.g., `vendor.com:8443`)
- Multiple hostnames, common suffix is a public suffix only (e.g., `co.uk`, `com.au`) or only TLD in common → `None` (explicit required); the PSL check prevents shared public suffixes from being returned as derived aliases
- IP addresses → `None` (explicit required)

**Standard ports** (omitted from derived alias): HTTP: 80, HTTPS/WSS/WebTransport/gRPC: 443.

**Hostname validation** (RFC 1123): max 253 chars total, each label 1–63 chars, labels ASCII alphanumeric + hyphen only, labels cannot start/end with hyphen. Trailing dot (FQDN) tolerated.

### Route Validation Algorithm

- [x] `p1` - **ID**: `cpt-cf-oagw-algo-mgmt-validate-route`

**Input**: Route creation/update payload, tenant_id from SecurityContext

**Output**: Validation result with errors array

**Steps**:
1. [x] - `p1` - Parse and normalize input fields - `inst-val-rt-1`
2. [x] - `p1` - Repo: SELECT upstream WHERE id = :upstream_id AND tenant_id = :tenant_id - `inst-val-rt-2`
3. [x] - `p1` - **IF** upstream not found - `inst-val-rt-3`
   1. [x] - `p1` - Add error: "Referenced upstream does not exist or is not accessible" - `inst-val-rt-3a`
4. [x] - `p1` - **IF** match_type == "http" - `inst-val-rt-4`
   1. [x] - `p1` - **IF** match.http.path is empty or does not start with `/`, or no request path could match it (an empty, `.` or `..` segment, a stray `%` or `;`, an encoded dot-segment) - `inst-val-rt-4a`
      1. [x] - `p1` - Add error on `match.http.path` with reason `INVALID_PROXY_PATH`, for example "route path must start with `/`" - `inst-val-rt-4a1`
   2. [x] - `p1` - **IF** match.http.methods is empty - `inst-val-rt-4e`
      1. [x] - `p1` - Add error: "match.http.methods must list at least one method" - `inst-val-rt-4e1`
   3. [x] - `p1` - **IF** match.http.methods contains invalid HTTP method - `inst-val-rt-4b`
      1. [x] - `p1` - Add error: "Invalid HTTP method: {method}" - `inst-val-rt-4b1`
   4. [x] - `p1` - **IF** match.http.path or match.http.query_allowlist exceeds the stored field limits - `inst-val-rt-4c`
      1. [x] - `p1` - Add error naming the limit - `inst-val-rt-4c1`
5. [x] - `p1` - **IF** match_type == "grpc" - `inst-val-rt-5`
   1. [ ] - `p1` - **IF** match.grpc.service is empty (not enforced yet) - `inst-val-rt-5a`
      1. [ ] - `p1` - Add error: "gRPC service name is required" - `inst-val-rt-5a1`
   2. [x] - `p1` - **IF** match.grpc.service or match.grpc.method exceeds the stored field limits - `inst-val-rt-5b`
      1. [x] - `p1` - Add error naming the limit - `inst-val-rt-5b1`
6. [x] - `p1` - Priority is any 32-bit signed integer; it is not validated - `inst-val-rt-6`
7. [x] - `p1` - **IF** the route is an enabled HTTP route: Repo, inside the create or update transaction: lock the upstream row the route is written to (`FOR UPDATE`), then read the tenant's enabled HTTP routes on that upstream that share the path_prefix, the priority, and at least one method (one query), so concurrent writes on any replica serialize and the later one sees the earlier - `inst-val-rt-7`
8. [x] - `p1` - **IF** one of them remains after excluding self on update (report the lowest route ID, then the first shared method) - `inst-val-rt-8`
   1. [x] - `p1` - **RETURN** 409 Conflict: "route overlap: an enabled route already exists on upstream {upstream_id} with path {path}, priority {priority}, method {method}" - `inst-val-rt-8a`
9. [x] - `p1` - **IF** tags or a plugin reference exceed the stored field limits, a tag does not match `^[a-z0-9_-]+$`, a rate limit value is 0, or a plugin reference is not an implemented guard or transform plugin (same rules as [Upstream Validation Algorithm](#upstream-validation-algorithm)) - `inst-val-rt-tags`
   1. [x] - `p1` - Add error naming the field - `inst-val-rt-tags-a`
10. [x] - `p1` - **RETURN** { valid: errors.length == 0, errors } - `inst-val-rt-9`

**Stored field limits**: an upstream or route carries at most 64 tags, each at most 128 bytes; an HTTP path prefix is at most 2048 bytes; an HTTP match allows at most 64 query parameters, each at most 128 bytes; a gRPC service and a gRPC method are at most 256 bytes each; an upstream's protocol and auth type, and every plugin reference of an upstream or route, are at most 256 bytes each; an upstream or route carries at most 32 plugin bindings. None of these may contain control characters, NUL included. Strings stored inside JSON (auth and plugin config, header rules, CORS lists) may not contain NUL, which PostgreSQL's `jsonb` cannot store; other control characters are allowed there. They apply on create and update, through the Management API, the SDK, and types-registry provisioning alike, and a violation is a 400 validation error. Each is stored in a `VARCHAR` sized to its limit (query parameters inside the route's JSON), and PostgreSQL rejects any text containing NUL, so without the limits such input would fail as a 500 on PostgreSQL and MySQL while SQLite and the in-memory repositories accepted it. The protocol is not checked against the known protocol identifiers.

### Enable/Disable Propagation Algorithm

- [ ] `p1` - **ID**: `cpt-cf-oagw-algo-mgmt-enable-disable`

**Input**: Resource (upstream or route), new enabled value, tenant hierarchy context

**Output**: Updated enabled state or rejection error

**Steps**:
1. [ ] - `p1` - **IF** setting enabled = true (re-enabling) - `inst-endis-1`
   1. [ ] - `p1` - **IF** resource is an upstream - `inst-endis-1a`
      1. [ ] - `p1` - Walk tenant hierarchy from current tenant to root - `inst-endis-1a1`
      2. [ ] - `p1` - **IF** any ancestor has the same alias with enabled = false - `inst-endis-1a2`
         1. [ ] - `p1` - **RETURN** error: "Cannot re-enable: ancestor upstream is disabled" - `inst-endis-1a2a`
   2. [ ] - `p1` - **IF** resource is a route - `inst-endis-1b`
      1. [ ] - `p1` - **IF** parent upstream is disabled - `inst-endis-1b1`
         1. [ ] - `p1` - **RETURN** error: "Cannot enable route: parent upstream is disabled" - `inst-endis-1b1a`
2. [ ] - `p1` - Repo: UPDATE resource SET enabled = :new_value - `inst-endis-2`
3. [ ] - `p1` - **RETURN** success - `inst-endis-3`

## 4. States (CDSL)

Not applicable. Upstreams and routes use a boolean `enabled` flag (true/false) rather than a multi-state lifecycle. Enable/disable semantics are handled by the enable/disable propagation algorithm (`cpt-cf-oagw-algo-mgmt-enable-disable`), not by state machine transitions.

## 5. Definitions of Done

### Implement Upstream CRUD Handlers

- [x] `p1` - **ID**: `cpt-cf-oagw-dod-mgmt-upstream-crud`

The system **MUST** provide REST handlers for POST, GET (list + by-ID), PUT (full replacement), and DELETE operations on `/api/oagw/v1/upstreams` with tenant-scoped data access via secure ORM. DTOs **MUST** use serde and utoipa annotations. Path parameters **MUST** accept GTS anonymous identifiers (`gts.cf.core.oagw.upstream.v1~{uuid}`).

**Implements**:
- `cpt-cf-oagw-flow-mgmt-create-upstream`
- `cpt-cf-oagw-flow-mgmt-update-upstream`
- `cpt-cf-oagw-flow-mgmt-delete-upstream`
- `cpt-cf-oagw-flow-mgmt-list-upstreams`
- `cpt-cf-oagw-algo-mgmt-validate-upstream`

**Touches**:
- API: `POST /api/oagw/v1/upstreams`, `GET /api/oagw/v1/upstreams`, `GET /api/oagw/v1/upstreams/{id}`, `PUT /api/oagw/v1/upstreams/{id}`, `DELETE /api/oagw/v1/upstreams/{id}`
- DB: `oagw_upstream`, `oagw_upstream_tag`, `oagw_upstream_plugin` (when a database is configured)
- Entities: Upstream, ServerConfig, Endpoint

### Implement Route CRUD Handlers

- [x] `p1` - **ID**: `cpt-cf-oagw-dod-mgmt-route-crud`

The system **MUST** provide REST handlers for POST, GET (list + by-ID), PUT (full replacement), and DELETE operations on `/api/oagw/v1/routes` with tenant-scoped data access via secure ORM. Route creation **MUST** validate upstream_id existence. DTOs **MUST** use serde and utoipa annotations. Path parameters **MUST** accept GTS anonymous identifiers (`gts.cf.core.oagw.route.v1~{uuid}`).

**Implements**:
- `cpt-cf-oagw-flow-mgmt-create-route`
- `cpt-cf-oagw-flow-mgmt-route-crud`
- `cpt-cf-oagw-algo-mgmt-validate-route`

**Touches**:
- API: `POST /api/oagw/v1/routes`, `GET /api/oagw/v1/routes`, `GET /api/oagw/v1/routes/{id}`, `PUT /api/oagw/v1/routes/{id}`, `DELETE /api/oagw/v1/routes/{id}`
- DB: `oagw_route`, `oagw_route_http_match`, `oagw_route_grpc_match`, `oagw_route_method`, `oagw_route_tag`, `oagw_route_plugin` (when a database is configured)
- Entities: Route

### Implement Alias Enforcement and Uniqueness

- [x] `p1` - **ID**: `cpt-cf-oagw-dod-mgmt-alias-enforcement`

The system **MUST** enforce alias rules based on endpoint type following `cpt-cf-oagw-algo-mgmt-enforce-alias`. Hostname-based endpoints auto-derive alias (user-provided alias is rejected). IP-based or non-derivable endpoints require explicit alias. Aliases **MUST** be normalized (ASCII lowercase, trailing dot stripped) and unique per `(tenant_id, alias)` with a database uniqueness constraint. On update, alias is re-enforced when endpoints change per the transition rules (hostname→hostname recomputes, hostname→IP requires explicit, IP→IP retains, IP→hostname recomputes). Alias-only updates (no endpoint change) **MUST** follow the same hostname/IP branching: hostname-based endpoints reject user-provided alias (unless it exactly matches the derived value); IP-based or non-derivable endpoints accept and normalize the new alias. Alias normalization and the `(tenant_id, alias)` uniqueness constraint apply to alias-only updates. Tests **MUST** cover the alias-only branches for both hostname-based (rejection) and IP-based (acceptance) endpoints. Endpoint hostnames **MUST** be validated per RFC 1123.

**Implements**:
- `cpt-cf-oagw-algo-mgmt-enforce-alias`

**Touches**:
- DB: `oagw_upstream` (alias column, UNIQUE constraint on `(tenant_id, alias)`)
- Entities: Upstream, ServerConfig, Endpoint

### Implement Enable/Disable Semantics

- [ ] `p1` - **ID**: `cpt-cf-oagw-dod-mgmt-enable-disable`

The system **MUST** support an `enabled` boolean field (default: `true`) on upstreams and routes. The system **MUST** prevent descendants from re-enabling an ancestor-disabled upstream. The system **MUST** prevent enabling a route whose parent upstream is disabled.

**Implements**:
- `cpt-cf-oagw-algo-mgmt-enable-disable`

**Touches**:
- DB: `oagw_upstream` (enabled column), `oagw_route` (enabled column)
- Entities: Upstream, Route

### Implement OData Query Support for List Endpoints

- [ ] `p1` - **ID**: `cpt-cf-oagw-dod-mgmt-odata-query`

The system **MUST** support OData query parameters on upstream and route list endpoints: `$filter`, `$select`, `$orderby`, `$top` (default: 50, max: 100), and `$skip`. Invalid OData syntax **MUST** return 400 ValidationError. Until then, any parameter other than `limit`, `offset` and (routes) `upstream_id` is rejected with 400 `UNSUPPORTED_QUERY_PARAM` rather than ignored.

**Implements**:
- `cpt-cf-oagw-flow-mgmt-list-upstreams`
- `cpt-cf-oagw-flow-mgmt-route-crud`

**Touches**:
- API: `GET /api/oagw/v1/upstreams`, `GET /api/oagw/v1/routes`
- DB: `oagw_upstream`, `oagw_route`

### Implement RFC 9457 Error Responses

- [x] `p1` - **ID**: `cpt-cf-oagw-dod-mgmt-error-responses`

The system **MUST** return all management API errors in RFC 9457 Problem Details format (`application/problem+json`) with GTS `type` identifiers. Error responses **MUST** include `type`, `title`, `status`, and `detail` fields. Management-specific error types: ValidationError (400), Not Found (404), Conflict (409).

**Implements**:
- All flows (error scenarios)

**Touches**:
- API: All management endpoints
- Entities: Error response DTOs

## 6. Acceptance Criteria

- [x] Upstream CRUD: create, read (single + list), update, and delete operations work with tenant scoping via secure ORM
- [x] Route CRUD: create, read (single + list), update, and delete operations work with upstream reference validation and tenant scoping
- [x] Alias enforcement: hostname-based endpoints auto-derive alias (user-provided rejected); IP-based/non-derivable require explicit alias; aliases normalized (lowercase, trailing dots stripped); update re-enforces on endpoint change per transition rules
- [x] Hostname validation: RFC 1123 (max 253 chars, labels 1–63 chars, ASCII alphanumeric + hyphen, no leading/trailing hyphen)
- [x] `(tenant_id, alias)` uniqueness enforced by the in-memory repository; 409 Conflict returned on violation
- [x] `(tenant_id, alias)` uniqueness enforced by a database unique constraint when a database is configured; 409 Conflict returned on violation
- [x] Deleting an upstream with a database configured writes with one `DELETE` statement, after a read of the upstream's owner; the foreign-key cascade removes the upstream's tags and plugin bindings, its routes, and the routes' child rows
- [x] Create, get and replace return a strong `ETag` that changes on every successful write; replace and delete accept an optional `If-Match`: the current tag or `*` applies, another or a weak tag returns 412 with violation type `VERSION`, an unreadable one 400 with reason `INVALID_IF_MATCH` before the resource is looked up, and neither changes anything; a resource of another tenant is 404 with any readable `If-Match`
- [x] Of concurrent writes with the same `If-Match`, exactly one applies on every storage backend
- [x] Update and delete of an upstream or route managed by the types registry return 400 `failed_precondition` with violation type `REGISTRY_MANAGED` and change nothing; a route created through the API on a registry-managed upstream is accepted
- [x] A failed multi-table write with a database configured leaves no partial rows
- [x] The SDK's `get_upstream_by_alias` returns the caller's own upstream as stored, needs `read` on that upstream only, and finds nothing of an ancestor's
- [x] With a database, each upstream and route create, update and delete evicts the proxy configuration cache entries it affects, on this replica before it answers and on the other replicas through the cluster change log; a write whose request is cancelled mid-call still evicts locally; a failed change log append does not fail the write
- [x] Tags, HTTP path prefixes and gRPC service and method names within the stored field limits are accepted on create and update; longer values or values with control characters are rejected with 400 on every storage backend
- [x] Tags and HTTP methods are de-duplicated and returned in canonical order (tags ascending; methods `GET, POST, PUT, DELETE, PATCH`) on both storage backends
- [ ] OData $filter, $select, $orderby, $top (default 50, max 100), $skip supported on list endpoints; invalid syntax returns 400
- [x] List endpoints reject unsupported query parameters, OData `$…` included, with 400 `UNSUPPORTED_QUERY_PARAM`
- [x] Create and update reject, with 400 on every write path (Management API, SDK, types-registry provisioning): port 0; tags outside `^[a-z0-9_-]+$`; an alias starting or ending with `.`, `-` or `:`; an HTTP route path that is empty or does not start with `/`; an empty method list; a rate limit `rate`, `capacity` or `cost` of 0; an auth type or plugin reference that is not an implemented plugin; an `http` endpoint while `allow_http_upstream` is off; an OAuth2 `token_endpoint` or `issuer_url` that is not `https` (`http` needs `allow_http_upstream`), carries credentials, or names a host or IP address the SSRF policy denies. Rows stored before these checks keep serving, except an OAuth2 row whose token endpoint breaks the new rule: its token fetch fails on each request (500 for a plaintext URL or one with credentials, 503 for an address the SSRF policy refuses). Updating a stored row requires fixing it
- [x] Every credential reference of the auth config (`secret_ref`, `client_id_ref`, `client_secret_ref`, `access_key_id_ref`, `secret_access_key_ref`, `session_token_ref`, `private_key_ref`, `username_ref`, `password_ref`, whatever the configured plugin) is checked on write (format and access); a malformed one is a 400 `invalid_argument`, one the credential store does not find a 400 `failed_precondition`, both naming the key
- [ ] Enable/disable: disabled upstream causes proxy requests to be rejected (503); disabled route excluded from matching; ancestor-disabled upstream cannot be re-enabled by descendant
- [x] All error responses use RFC 9457 Problem Details with GTS type identifiers
- [x] All operations require appropriate GTS permissions and return 403 on unauthorized access
- [x] Path parameters accept GTS anonymous identifiers (`gts.cf.core.oagw.{type}.v1~{uuid}`)
- [x] DTOs annotated with serde (serialization) and utoipa (OpenAPI schema generation)

## 7. Additional Context

### Performance Considerations

Not applicable. Management API operations are CRUD against the selected repositories (in-memory or database) and are not on the hot path (proxy execution). No special latency requirements beyond standard ToolKit API response times.

### Security Considerations

Management operations authenticate callers via `toolkit-auth` and use secure ORM to scope access by tenant. When an upstream write supplies a credential reference (any key listed in `inst-val-us-5`), management checks its format and asks CredStore, with the writer's context, whether it can be read. The proxy reads the secret again when handling a request. For proposed [named credentials](../ADR/0021-upstream-credentials.md), OAGW also pins and verifies the record ID. The credential resource uses create/read/override/delete/use actions. Operational suspend/resume remain available when CRUD is disabled, in REST and the new SDK; suspension needs no secret read. OAGW never stores secret values.

### Observability Considerations

Not applicable for this feature. Structured audit logging for configuration changes (create/update/delete) is covered by `cpt-cf-oagw-feature-observability`.

### Compliance Considerations

Not applicable. No PII handling, no regulatory data — upstream/route configurations are technical metadata.

### Accessibility / UX Considerations

Not applicable. This feature is a backend REST API with no user-facing UI.
