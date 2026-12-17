# Tenant Resolver

Tenant hierarchy and information resolution for Gears' multi-tenancy layer.

## Overview

The tenant model that Gears operate on is described in [TENANT_MODEL.md](../../../docs/arch/authorization/TENANT_MODEL.md).

The **tenant_resolver** gear provides a hierarchical tenant model with:

1. **Tenant information** — Retrieve tenant metadata (name, status, parent, type)
2. **Hierarchy traversal** — Navigate parent chains (ancestors) and children subtrees (descendants)
3. **Ancestry verification** — Check if one tenant is an ancestor of another

The gear supports **barrier semantics** where self-managed tenants act as boundaries that
block hierarchy traversal from parent tenants (unless explicitly ignored).

## Public API

The gear provides [`TenantResolverApi`](tenant-resolver-sdk/src/contract.rs) (a `#[toolkit::contract]`) in ClientHub
through `#[toolkit::provides]`, always locally:

- `get_tenant(ctx, id, options)` — Retrieve single tenant by ID (`GetTenantResponse { tenant }`)
- `get_root_tenant(ctx, options)` — Retrieve the root tenant (the unique tenant with no parent)
- `get_tenants(ctx, request)` — Retrieve multiple tenants by IDs (batch, at most 1000 ids per `GetTenantsRequest`)
- `get_ancestors(ctx, id, options)` — Get parent chain from tenant to root (`GetAncestorsResponse { tenant, ancestors }`)
- `get_descendants(ctx, id, options)` — Get one page of the children subtree; `page.tenant` contains the starting tenant, `page.descendants` contains the page, `page.next_cursor` asks for the next one
- `is_ancestor(ctx, ancestor_id, descendant_id, options)` — Check ancestry relationship (`IsAncestorResponse { is_ancestor }`)

`TenantResolverApiExt::get_all_descendants(ctx, id, options)` follows every page and returns the whole subtree, or an
error (it never returns a truncated subtree); it takes an optional deadline.

The contract is on the **platform plane**: callers pass `PlatformSecurityContext::outbound_marker()`, a plane marker
with no identity, and the answer never depends on the caller. Plugins take nothing from the context. Over REST the
caller presents its process's internal workload token; in process, calls carry no identity.

**The `Ignore` rule.** Any platform workload can read any tenant and use `BarrierMode::Ignore` (a known limitation:
gating by workload or action is not in V1). An unauthorized barrier bypass is a remote request without a valid
workload token, or with a tenant bearer: the REST role answers it `401` before the resolver runs. Every `Ignore` read
is logged at INFO on the `tenant_resolver.audit` target with the operation, the tenant ids and the caller's workload
identity (`local` for an in-process call).

A consumer gear does not declare the resolver in `deps`: it holds `HubTenantResolver::new(&ctx.client_hub())`, which
looks the resolver up on every call and answers `ServiceUnavailable` while none is registered.

### Hierarchy Model

```
T1 (root)
├── T2 (self_managed=true) ← BARRIER
│   └── T3
└── T4
```

- **`parent_id`**: Links a tenant to its parent (`None` for the root tenant — exactly one tenant in a single-root tree)
- **`self_managed`**: When true, this tenant is a barrier that blocks parent traversal into its subtree

### Status Filtering

Filter tenants by status via request and options structs:

```rust
let ctx = PlatformSecurityContext::outbound_marker();

// No filter (all tenants)
let tenants = resolver.get_tenants(ctx.clone(), GetTenantsRequest::new(ids.clone())).await?.tenants;

// Only active tenants
let req = GetTenantsRequest::new(ids).with_status(vec![TenantStatus::Active]);
let tenants = resolver.get_tenants(ctx, req).await?.tenants;
```

An empty `status` vector means "no constraint" (include all statuses).
`GetDescendantsOptions` has the same `status` field for filtering descendants.

### `BarrierMode`

Control barrier behavior during hierarchy traversal via options structs:

```rust
// Default: respect barriers
let chain = resolver.get_ancestors(ctx.clone(), id, GetAncestorsOptions::new()).await?;

// Ignore barriers: traverse through self_managed tenants (audited)
let opts = GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Ignore);
let chain = resolver.get_ancestors(ctx, id, opts).await?;
```

### Barrier Semantics

When `self_managed = true` (barrier exists):
- Parent cannot traverse into this subtree (with `BarrierMode::Respect`, the default)
- Using `BarrierMode::Ignore` ignores barriers and traverses through
- **Barriers never produce errors** — traversal stops silently and returns truncated results

**`get_ancestors`** — if the starting tenant is a barrier, ancestors are **empty**; if a barrier is encountered in the chain, it **is included** but traversal stops after it:
- `get_ancestors(T2, barrier_mode=Respect)` → tenant=T2, ancestors=[] (T2 is a barrier, cannot see parent chain)
- `get_ancestors(T3, barrier_mode=Respect)` → tenant=T3, ancestors=[T2] (T2 is the barrier, included; T1 is not reached)
- `get_ancestors(T3, barrier_mode=Ignore)` → tenant=T3, ancestors=[T2, T1]

**`get_descendants`** — barrier tenant **is excluded** along with its subtree; but a barrier can see its own subtree:
- `get_descendants(T1, barrier_mode=Respect)` → tenant=T1, descendants=[T4] (T2 is a barrier, excluded along with T3)
- `get_descendants(T2, barrier_mode=Respect)` → tenant=T2, descendants=[T3] (T2 can see its own subtree)
- `get_descendants(T1, barrier_mode=Ignore)` → tenant=T1, descendants=[T2, T3, T4]

**`is_ancestor`** — returns `false` if a barrier blocks the path:
- `is_ancestor(T1, T3, barrier_mode=Respect)` → false (blocked by T2)
- `is_ancestor(T1, T3, barrier_mode=Ignore)` → true

### Filter Semantics

Filter is supported only for methods where it provides significant value:

| Method | Tenant `NotFound` error | Filter support |
|--------|------------------------|----------------|
| `get_tenant(id)` | `id` doesn't exist | — (no filter) |
| `get_tenants(request)` | — (skip missing) | filters results |
| `get_ancestors(id)` | `id` doesn't exist | — (no filter) |
| `get_descendants(id, options)` | `id` doesn't exist | filters descendants |
| `is_ancestor(a, d)` | `a` or `d` doesn't exist | — (no filter) |

**Design rationale:**

- **`get_ancestors`** returns the full chain — caller can filter the typically small result
- **`is_ancestor`** answers "is A ancestor of D?" — filtering the path is a rare use case
- **`get_descendants`** supports filter because descendants can be many and "all active descendants" is a common access control pattern

**Principles:**

1. **Tenant `NotFound`** — Raised only when the tenant source has no such tenant to show: it does not exist, or the
   source does not expose it (Account Management hides tenants still being provisioned). Never for a barrier or a
   filter
2. **Filter does NOT affect** existence check of the starting tenant
3. **Filter applies only to** results (descendants list), not to the starting tenant

### `get_descendants` Traversal Semantics

`get_descendants` uses **pre-order traversal**: each node is visited before its children, and siblings are ordered
by tenant id.

**Filter as emission predicate:** If a node doesn't pass the filter, it is not emitted, but its subtree is still
walked. Only barriers (`self_managed` under `BarrierMode::Respect`) and `max_depth` prune a subtree.

**Example:**

```
A (active) → B (suspended) → C (active)
          → D (active)
```

```rust
// Without filter: returns [B, C, D] (pre-order, assuming B < D by id)
resolver.get_all_descendants(ctx.clone(), A, GetAllDescendantsOptions::new()).await?;

// With filter={status: Active}: returns [C, D]
// B is not emitted (suspended), its child C still is
let opts = GetAllDescendantsOptions::new().with_status(vec![TenantStatus::Active]);
resolver.get_all_descendants(ctx, A, opts).await?;
```

**Paging:** `limit` defaults to 500 (maximum 5000); `next_cursor` is opaque and bound to the query (`id`, `status`,
`barrier_mode`, `max_depth`). Pages are not a snapshot: a tenant that stays eligible and keeps its path for the whole
walk is emitted exactly once; one created, deleted, moved or changing status during the walk may be missed or emitted.

**Draining:** `get_all_descendants` requests pages of 5000 and fails rather than return a truncated subtree: on any
page's error, a repeated cursor, a starting tenant that changes between pages, more than 100 000 descendants
(`MAX_DRAIN_TENANTS`), or a passed deadline. Plugins rebuild the subtree for every page, so a drain costs about one
subtree load per page: up to 5000 tenants is one load, 50 000 tenants are ten.

### Models

See [`models.rs`](tenant-resolver-sdk/src/models.rs): `TenantId`, `TenantInfo`, `TenantRef`, `TenantStatus`, `BarrierMode`, `GetTenantOptions`, `GetTenantResponse`, `GetRootTenantOptions`, `GetRootTenantResponse`, `GetTenantsRequest`, `GetTenantsResponse`, `GetAncestorsOptions`, `GetAncestorsResponse`, `GetDescendantsOptions`, `GetDescendantsPage`, `IsAncestorOptions`, `IsAncestorResponse`. All but `TenantId` (a public newtype over `Uuid`) are `#[non_exhaustive]` and built with `new` and `with_*`.

**`TenantInfo`** — Full tenant information (for `get_tenant`, `get_tenants`):
- `id` — Unique tenant identifier
- `name` — Human-readable tenant name
- `status` — Lifecycle status (`Active`, `Suspended`, `Deleted`)
- `tenant_type` — Optional classification string (e.g., `"enterprise"`, `"trial"`)
- `parent_id` — Parent tenant ID (`None` for the root tenant — exactly one tenant in a single-root tree)
- `self_managed` — True if this tenant is a barrier

**`TenantRef`** — Tenant reference without name (for `get_ancestors`, `get_descendants`):
- All fields except `name`
- Use `get_tenants(ids)` if display names are needed

### Errors

Both contracts return `CanonicalError` (see [`error.rs`](tenant-resolver-sdk/src/error.rs)):

| Case | Canonical |
|---|---|
| tenant does not exist | `NotFound` of resource type `gts.cf.core.am.tenant.v1~`; check with `is_tenant_not_found` |
| bad `limit`, a cursor that is undecodable, too long or from another query, too many ids, a status repeated in `get_tenants` | `InvalidArgument` |
| a plugin that refuses the caller (reserved; no plugin does in V1) | `PermissionDenied` (`TENANT_RESOLVER_CALL_DENIED`) |
| no plugin, plugin not registered yet, types registry or plugin unavailable | `ServiceUnavailable` |
| invalid plugin instance, plugin invariant violated, a next cursor that cannot be encoded (path deeper than 256), anything else | `Internal` (neutral detail) |

The resolver keeps a plugin's tenant `NotFound`, `InvalidArgument`, `PermissionDenied` and `ServiceUnavailable` (with
its `retry_after`), each with fixed text; any other category becomes `Internal`, and plugin text never reaches the
caller. Over REST a call without a valid workload token, or with a bearer as well, is `Unauthenticated` (`401`), and a
transport timeout is `Internal`.

## Plugin API

Plugins implement [`TenantResolverPluginBackend`](tenant-resolver-sdk/src/contract.rs) (same methods and types as
`TenantResolverApi`, no REST projection) and register via GTS. A plugin takes nothing from `ctx`, orders siblings by
id, pages with `tenant_resolver_sdk::paginate`, and passes `tenant_resolver_sdk::testing::conformance` (feature
`test-util`).

Plugins run in the resolver's process. Gears include:
- [`static-tr-plugin`](plugins/static-tr-plugin/) — Config-based plugin with hierarchical tenant support (priority 100)
- [`single-tenant-tr-plugin`](plugins/single-tenant-tr-plugin/) — Serves exactly one configured tenant (`tenant_id`,
  `name`) for single-tenant deployments (priority 1000)
- [`rg-tr-plugin`](plugins/rg-tr-plugin/) — Tenants as resource-group groups; needs resource-group in the same process
  (priority 50)
- Account Management's `tr_plugin` — The Account Management tree; opt-in (`account-management` config
  `tr_plugin.enabled: true`, its `vendor` equal to the resolver's), priority 1000. It lives in the account-management
  gear, so the resolver that uses it runs in Account Management's process.

## Configuration

### Tenant Resolver Gear

See [`config.rs`](tenant-resolver/src/config.rs)

```yaml
gears:
  tenant-resolver:
    config:
      vendor: "constructorfabric"  # Selects plugin by matching vendor
      rest:
        enabled: false             # true: serve /tenant-resolver/v1 (platform plane) and advertise in the directory
        max_body_bytes: 65536      # body limit of POST /tenants/lookup
```

Only the resolver that plays the remote role enables `rest`; gears in other processes reach it through
`#[toolkit::consumes]` (see [Deployment](#deployment) and [the gear's README](tenant-resolver/README.md#out-of-process)).

### Static Plugin

See [`config.rs`](plugins/static-tr-plugin/src/config.rs)

```yaml
gears:
  static-tr-plugin:
    config:
      vendor: "constructorfabric"
      priority: 100           # Lower = higher priority
      tenants:
        - id: "550e8400-e29b-41d4-a716-446655440001"
          name: "Root Tenant"
          status: active
          type: enterprise
        - id: "550e8400-e29b-41d4-a716-446655440002"
          name: "Child Tenant"
          status: active
          parent_id: "550e8400-e29b-41d4-a716-446655440001"
          self_managed: false
```

## Deployment

### Variants

Each resolver instance chooses its role with `rest.enabled`:

| Variant | Where tenant-resolver runs | `rest.enabled` |
|---|---|---|
| Embedded | in the process of its consumers (monolith, development, quickstart) | `false` |
| Hosted | in a service that also serves other processes (e.g. the authorization service) | `true` |
| Dedicated | its own process (`tenant-resolver-oop`); every consumer calls it remotely | `true` |
| Mixed | embedded where some consumers want local calls, plus a hosted or dedicated instance for the others | `false` on the embedded ones |

- Only an instance with `rest.enabled: true` serves `/tenant-resolver/v1`, and only after it has selected its plugin:
  a vendor mismatch or an unbound plugin fails start-up, a types-registry outage is retried. It is listed in the
  directory when its host also registers there: a server host with a directory, or an out-of-process host with
  `oop_http.advertise_uri`. An embedded instance selects its plugin on first use and is never reachable from another
  process.
- `rest.enabled` does not configure authentication. The resolver's host validates the workload token with its
  `internal_auth` (an `api-gateway` setting on a server host, `oop_http.internal_auth` out of process), and every
  consumer's host presents a token from its own `internal_auth`; without matching credentials every remote call is
  `401`.
- A hosted resolver needs a server host: an out-of-process host advertises only its root gear and co-hosted system
  providers, and tenant-resolver is an application gear, so out of process it is discoverable only as the root of
  `tenant-resolver-oop`.
- The plugin runs in the resolver's process (see [Plugin API](#plugin-api)): the Account Management tree is available
  only where the resolver runs beside account-management, and rg-tr-plugin only beside resource-group.
- Every instance of a deployment must serve the same tree (same plugin and data); V1 does not check it.

### Consumers and hosts

- A consumer declares `#[toolkit::consumes(contract = tenant_resolver_sdk::TenantResolverApi, from =
  "tenant-resolver")]`. With a resolver in its process it calls it locally; otherwise it calls an advertised instance
  over REST with the process's workload token, and its host reports ready only once a `tenant-resolver` endpoint
  resolves in the directory. While none is reachable, calls answer `ServiceUnavailable`.
- A consumer can skip the directory with a fixed endpoint: `gears.<consumer>.clients.consumes.tenant-resolver.endpoint`
  (no readiness probe then).
- An embedded resolver needs a REST host (api-gateway) even with `rest.enabled: false`: the gear declares the `rest`
  capability.
- Every remote hop needs TLS or a mutual mesh identity: the workload token travels in a header.

### Caching

V1 does not cache tenant answers: neither the resolver nor the SDK clients keep them, so a call reaches the plugin
unless it is refused first (an invalid request, an open circuit breaker), and REST responses carry
`Cache-Control: no-store`. Gears that cache hierarchy reads keep their own caches: credstore v1 (ancestor chains, TTL
300 s by default) and model-registry (`chain_cache`, TTL 30 s by default).

## Usage

```rust
// In the consumer's init: no `deps` edge, the resolver is looked up per call
let resolver = HubTenantResolver::new(&gear_ctx.client_hub());
let ctx = PlatformSecurityContext::outbound_marker();

// Get tenant info
match resolver.get_tenant(ctx.clone(), tenant_id, GetTenantOptions::new()).await {
    Ok(resp) => println!("Tenant: {}", resp.tenant.name),
    Err(err) if is_tenant_not_found(&err) => { /* the tenant does not exist */ }
    Err(err) => return Err(err.into()),
}

// Get multiple tenants (batch)
let tenants = resolver.get_tenants(ctx.clone(), GetTenantsRequest::new(vec![id1, id2])).await?.tenants;

// Get ancestor chain
let response = resolver.get_ancestors(ctx.clone(), tenant_id, GetAncestorsOptions::new()).await?;
println!("Tenant: {:?}, Ancestors: {:?}", response.tenant, response.ancestors);

// Get one page of descendants (no max_depth means unlimited)
let page = resolver.get_descendants(ctx.clone(), tenant_id, GetDescendantsOptions::new()).await?;
println!("Tenant: {:?}, Descendants: {:?}, next: {:?}", page.tenant, page.descendants, page.next_cursor);

// Get every active descendant (all pages)
let opts = GetAllDescendantsOptions::new().with_status(vec![TenantStatus::Active]);
let subtree = resolver.get_all_descendants(ctx.clone(), tenant_id, opts).await?;

// Check ancestry
let is_parent = resolver
    .is_ancestor(ctx, parent_id, child_id, IsAncestorOptions::new())
    .await?
    .is_ancestor;
```

## Technical Decisions

### Tenant ResolverGear + Plugin Pattern

Multiple backends are planned (config-based, DB-driven, external API). The Tenant Resolver gear handles cross-cutting concerns consistently while plugins can be developed independently.

### Barrier Semantics

The `self_managed` field on tenants creates traversal barriers. This enables:
- Delegated administration: self-managed tenants control their own subtrees
- Traversal boundaries: under `BarrierMode::Respect` a parent's hierarchy reads stop at a self-managed subsidiary.
  This is not isolation: `get_tenant`, `get_tenants` and `BarrierMode::Ignore` reads still see it, and any platform
  workload may make them
- Flexible traversal: callers can opt to ignore barriers when needed (e.g., system operations)

### Batch Semantics

The `get_tenants` method returns only found tenants — missing IDs are silently skipped.
This simplifies callers who want to fetch multiple tenants without handling per-item errors.

- **Order**: Output order is not guaranteed (may differ from input order)
- **Duplicates**: Duplicate IDs in the input are deduplicated
- **Empty input**: Returns an empty list when `ids` is empty

## Known Limitations

- Any authenticated platform workload can read any tenant and use `BarrierMode::Ignore` (see the `Ignore` rule above).
- A drain costs about one subtree load per page; plugins do not page natively.
- Pages are not a snapshot (see Paging).
- No cache of remote calls (see [Caching](#caching)).

## Status

**V1 (current):** both contracts as `#[toolkit::contract]` on the platform plane with canonical errors; paged
`get_descendants` and the `get_all_descendants` drain; the REST role (`rest.enabled`) and the directory-resolved
remote client; the `tenant-resolver-oop` binary; static, single-tenant, rg and Account Management plugins.

**Deferred:** a chain cache helper in the SDK (#6529); the Account Management plugin as its own crate (#6532); gating
`BarrierMode::Ignore` by workload or action (#5830); plugin-native keyset paging; resolver metrics; a check that
every instance serves one tree; a gRPC projection; advertising a resolver co-hosted in an out-of-process service.
