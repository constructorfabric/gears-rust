# Tenant Resolver

Tenant Resolver gives gears read-only access to tenant details and the tenant hierarchy, in process or over internal REST.

[Requirements](docs/PRD.md) · [Design](docs/DESIGN.md) · [SDK examples](tenant-resolver-sdk/README.md) ·
[Running the gear](tenant-resolver/README.md) · [E2E tests](../../../testing/e2e/suites/tenant_resolver/README.md)

## Overview

The tenant model that Gears operate on is described in [TENANT_MODEL.md](../../../docs/arch/authorization/TENANT_MODEL.md).

The resolver delegates reads to a [plugin](#plugin-api). Consumers use the same SDK to look up tenants,
walk the hierarchy and check ancestry across [deployments](#deployment). By default, self-managed tenants
form [barriers](#barrier-semantics) that limit traversal.

## Consumer setup

In an existing workspace gear, enable the SDK's REST client so ToolKit can wire a remote resolver
when needed. The `consumes` macro also requires a direct dependency on `anyhow`.

```toml
[dependencies]
anyhow = { workspace = true }
toolkit = { workspace = true }
tenant-resolver-sdk = { workspace = true, features = ["rest-client"] }
toolkit-security = { workspace = true }
toolkit-canonical-errors = { workspace = true }
```

Place this declaration above the consumer's `#[toolkit::gear(...)]` attribute. The resolver needs no
entry in the consumer's `deps` list.

```rust
#[toolkit::consumes(contract = tenant_resolver_sdk::PlatformTenantResolverApi, from = "tenant-resolver")]
```

For a required dependency, bind once in the consumer's `init` and store the returned client.

```rust
use tenant_resolver_sdk::PlatformTenantResolverApi;

let resolver = ctx.client_hub().bind::<dyn PlatformTenantResolverApi>()?;
```

The resolver can register later during startup. ToolKit checks that the local provider or the consumer's
remote proxy was registered. For optional lookups, use `hub.try_get::<dyn PlatformTenantResolverApi>()`
at call time. A declared consumer still affects [host readiness](#consumers-and-hosts) either way.
See [Usage](#usage) for calls through the bound client.

## Public API

The gear always provides [`PlatformTenantResolverApi`](tenant-resolver-sdk/src/contract.rs) locally through
`ClientHub`. With `rest.enabled: true`, the same six reads are available under `/tenant-resolver/v1/platform`.

| SDK operation | Internal REST route relative to the base path | Result |
|---|---|---|
| `get_tenant(ctx, id, options)` | `GET /tenants/{id}` | One tenant |
| `get_root_tenant(ctx, options)` | `GET /root-tenant` | The unique tenant without a parent |
| `get_tenants(ctx, request)` | `POST /tenants:batchGet` | Matching tenants for up to 1000 input IDs |
| `get_ancestors(ctx, id, options)` | `GET /tenants/{id}/ancestors` | Starting tenant and ancestors, direct parent first |
| `get_descendants(ctx, id, options)` | `GET /tenants/{id}/descendants` | Starting tenant, one page of `items` and `page_info.next_cursor` |
| `is_ancestor(ctx, request)` | `POST /tenants:checkAncestry` | Strict ancestry. A tenant is never its own ancestor. |

Send GET options as query parameters. Both POST operations are retryable reads with JSON bodies.
For `batchGet`, send `ids` and an optional `status` array. For `checkAncestry`, send `ancestor_id` and
`descendant_id`. The optional `barrier_mode` defaults to `respect`.
See [REST parameters and wire examples](docs/DESIGN.md#endpoints-overview).

`PlatformTenantResolverApiExt::get_many_tenants(ctx, request)` streams batches for any number of ids.
It skips duplicate ids and stops at the first error.

`PlatformTenantResolverApiExt::get_all_descendants(ctx, id, options)` follows every page and returns the whole subtree, or an
error (it never returns a truncated subtree). The caller chooses `GetAllDescendantsOptions::bounded(n)` or
`unbounded()`, and can set a deadline.

SDK callers pass `PlatformSecurityContext::outbound_marker()`. Local calls carry no identity. Over REST,
the caller's host supplies its workload credential in `X-ToolKit-Internal-Token`. The resolver returns
the same answer to every caller for the same tree and query.

**The `Ignore` rule.** Any authenticated platform workload can read any tenant and use `BarrierMode::Ignore`.
V1 has no per-workload or per-action gate. The host rejects remote requests with missing, invalid or mixed
credentials with `401` before they reach the resolver.
See [request observability](docs/DESIGN.md#43-platform-plane-and-request-observability) for diagnostic fields.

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

// Traverse through self-managed tenants
let opts = GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Ignore);
let chain = resolver.get_ancestors(ctx, id, opts).await?;
```

### Barrier Semantics

With `BarrierMode::Respect`, a self-managed tenant defines a boundary. Reaching it is a successful read.
In the [example tree](#hierarchy-model), T2 is self-managed. Assume T2 sorts before T4 by ID.

| Query | `Respect` (default) | `Ignore` |
|---|---|---|
| Ancestors of T2 | `[]` | `[T1]` |
| Ancestors of T3 | `[T2]` | `[T2, T1]` |
| Descendants of T1 | `[T4]` | `[T2, T3, T4]` |
| Descendants of T2 | `[T3]` | `[T3]` |
| Is T1 an ancestor of T3? | `false` | `true` |

An upward walk includes the first self-managed ancestor and stops there. A downward walk skips each
self-managed descendant and its subtree. A self-managed starting tenant can still see its own descendants.

### Filter Semantics

| Method | Missing tenant | Status filter |
|---|---|---|
| `get_tenant` | `NotFound` | None |
| `get_root_tenant` | Zero or multiple roots yield `Internal` | None |
| `get_tenants` | Skip missing IDs | Returned tenants |
| `get_ancestors` | `NotFound` for the starting tenant | None |
| `get_descendants` | `NotFound` for the starting tenant | Returned descendants |
| `is_ancestor` | `NotFound` for either missing tenant | None |

A tenant may be absent from the source's visible tree. For example, Account Management hides tenants
still being provisioned. Neither a barrier nor a status filter produces a tenant `NotFound`.
The starting tenant remains in the response even when its status falls outside the filter.

### `get_descendants` Traversal Semantics

`get_descendants` uses **pre-order traversal**: each node is visited before its children, and siblings are ordered
by tenant id. For a stable tree, concatenating the pages yields the same pre-order as a single traversal. Without a
status filter, each parent is the starting tenant or comes before its children, possibly on an earlier page. See
[Paging and draining](docs/DESIGN.md#41-paging-and-draining) for linking descendants as pages arrive.

**Filter as emission predicate:** If a node doesn't pass the filter, it is not emitted, but its subtree is still
walked. Only barriers (`self_managed` under `BarrierMode::Respect`) and `max_depth` prune a subtree. The children of
a node that is not emitted keep it as their `parent_id`.

**Example:**

```
A (active) → B (suspended) → C (active)
          → D (active)
```

```rust
// Without filter: returns [B, C, D] (pre-order, assuming B < D by id)
resolver.get_all_descendants(ctx.clone(), A, GetAllDescendantsOptions::unbounded()).await?;

// With filter={status: Active}: returns [C, D]
// B is not emitted (suspended), its child C still is
let opts = GetAllDescendantsOptions::unbounded().with_status(vec![TenantStatus::Active]);
resolver.get_all_descendants(ctx, A, opts).await?;
```

**Paging.** The default `limit` is 500, with a valid range of 1–5000. A `max_depth` of 0 returns the starting
tenant with empty `items` and no cursor. Depth 1 includes only direct children.

If `page.page_info.next_cursor` is `Some(cursor)`, pass `cursor` to `with_cursor` for the next page.
Keep `id`, `status`, `barrier_mode` and `max_depth` unchanged. The page size can change. If a continuation
needs a path deeper than 256 levels, the read fails with `Internal`. The final page needs no cursor and
can end deeper.

Pages do not share a snapshot. A tenant that stays eligible and keeps its path for the whole
walk is emitted exactly once. Other tenants may be missed or emitted. A tenant that moves past the cursor after
it was emitted can appear again. The drain preserves both occurrences. If the tree changes during the walk, a
parent can be missing or come after its children.

**Draining.** `get_all_descendants` requests up to 5000 items per page and returns the complete result
or an error. It propagates page errors, returns `DeadlineExceeded` when the deadline expires and returns
`Internal` if a page or cursor fails to advance the walk.

A `bounded(n)` read counts matching descendants only. Exceeding the bound returns `FailedPrecondition`
with `MAX_DESCENDANTS_EXCEEDED`. An `unbounded()` read still observes the cursor depth limit.
Both modes hold all returned descendants in memory.

Each page costs one plugin call. Account Management
[seeks by path](../account-management/docs/tr-plugin/DESIGN.md#descendant-query-barrier-aware)
and reads the starting tenant and descendant paths in one transaction per page. Resource Group
rebuilds the subtree for each page.

### Models

The [SDK models](tenant-resolver-sdk/src/models.rs) use `TenantId`, a wrapper around `Uuid`.
Build requests with `new` and `with_*` so callers can keep using them as optional fields are added.

| Field | `TenantInfo` | `TenantRef` |
|---|---|---|
| `id` | Tenant ID | Same |
| `name` | Display name | Omitted |
| `status` | `Active`, `Suspended` or `Deleted` | Same |
| `tenant_type` | Optional classification, serialized as `type` | Same |
| `parent_id` | Parent ID or `None` for the root | Same |
| `self_managed` | Boolean barrier flag | Same |

Single, root and batch lookups return `TenantInfo`. Ancestor and descendant reads return `TenantRef`.
Use `get_tenants(ctx, GetTenantsRequest::new(ids))` to fetch display names.
JSON responses must include a boolean `self_managed` on both models. The SDK rejects a missing flag
because it cannot determine whether traversal should stop.

### Errors

Both contracts return `CanonicalError` (see [`error.rs`](tenant-resolver-sdk/src/error.rs)):

| Case | Canonical |
|---|---|
| tenant does not exist | `NotFound` of resource type `gts.cf.core.am.tenant.v1~`; check with `is_tenant_not_found` |
| bad `limit`, a cursor that is undecodable, too long or from another query, too many ids, a status repeated in `get_tenants` | `InvalidArgument` |
| a plugin that refuses the caller (reserved; no plugin does in V1) | `PermissionDenied` (`TENANT_RESOLVER_CALL_DENIED`) |
| no plugin, plugin not registered yet, types registry or plugin unavailable | `ServiceUnavailable` |
| invalid plugin data, zero or multiple roots, or a required cursor deeper than 256 levels | `Internal` (neutral detail) |
| transport timeout, host request deadline or `get_all_descendants` deadline exceeded | `DeadlineExceeded` |
| `get_all_descendants` only: more descendants than `bounded(n)` accepts | `FailedPrecondition` (`MAX_DESCENDANTS_EXCEEDED`) |

A tenant `NotFound` must name the requested id or either input of `is_ancestor`. An unrelated id or a tenant
`NotFound` on a root or batch read becomes `Internal`. The REST client maps a generic HTTP `404`
without a valid tenant resource, such as a missing proxy route, to `ServiceUnavailable`.

The resolver preserves valid tenant `NotFound`, `InvalidArgument`, `PermissionDenied` and `ServiceUnavailable`
(including `retry_after`) with fixed text. Other plugin errors become `Internal`.
Over REST a call without a valid workload token, or with a bearer as well, is `Unauthenticated` (`401`).
See [the REST error table](docs/DESIGN.md#error-surface) for HTTP status codes.

## Plugin API

Plugins implement [`TenantResolverPluginBackend`](tenant-resolver-sdk/src/contract.rs) (same methods and types as
`PlatformTenantResolverApi`, no REST projection) and register via GTS. A plugin takes nothing from `ctx`, orders siblings by
id, pages with `tenant_resolver_sdk::paginate` (or in its source, with `resume_path` and `cursor_after`), and
passes `tenant_resolver_sdk::testing::conformance` (feature `test-util`).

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
        enabled: false             # true enables platform REST routes and allows directory registration
        max_body_bytes: 65536      # Body limit for both POST operations
```

The body limit must be positive. With REST enabled, startup fails below 39,051 bytes, the size of
a compact SDK lookup with 1,000 UUIDs and all three statuses. A request over the configured limit
receives HTTP `413`.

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

| Consumer binding | How the consumer calls Tenant Resolver |
|---|---|
| Local | A consumer in the resolver's process calls it through ClientHub, regardless of `rest.enabled`. |
| Remote | A consumer without a local resolver calls an instance with `rest.enabled: true` over REST. |

An existing server can serve remote callers alongside its own gears. For independent scaling or
upgrades, run a separate process such as [`tenant-resolver-oop`](tenant-resolver/README.md#out-of-process).
See [Deployment Topology](docs/DESIGN.md#38-deployment-topology) for the trade-offs.

### Resolver configuration

- Every deployment must publish GTS documents before application `init`. A refusal or an expired publication
  budget (120 s by default) fails startup. The resolver and its plugins each need access to the Types Registry.
- Local and REST calls share the plugin selected on first use. A resolver with `rest.enabled: true` can
  serve routes and appear in the directory before it selects a plugin. If the registry is unavailable or
  no plugin matches the vendor, the read returns `ServiceUnavailable` and the next read retries selection.
  Use `get_root_tenant` to verify the configured backend.
- `rest.enabled` does not configure authentication. The resolver's host validates the workload token with its
  `internal_auth` (an `api-gateway` setting on a server host, `oop_http.internal_auth` out of process), and every
  consumer's host presents a token from its own `internal_auth`; without matching credentials every remote call is
  `401`.
- To advertise the resolver, connect the server host to the directory. On an out-of-process host,
  Tenant Resolver must be the root gear and `oop_http.advertise_uri` must be set.
- The [plugin](#plugin-api) runs in the resolver's process. The Account Management tree is available
  only where the resolver runs beside account-management, and rg-tr-plugin only beside resource-group.
- Every instance of a deployment must serve the same tree (same plugin and data); V1 does not check it.

### Consumers and hosts

- For a [declared consumer](#consumer-setup) using discovery, the host waits for the directory to resolve
  `tenant-resolver` before reporting readiness. Calls return `ServiceUnavailable` while no resolver is reachable.
- Setting `gears.<consumer>.clients.consumes.tenant-resolver.endpoint` bypasses discovery and its readiness
  probe for that consumer. Other consumers in the same process can still require discovery.
- The wait covers consumers that need the resolver for one operation, such as graph-storage (a request to offboard a
  tenant) and construct (its tenant-exit job): a host with either of them and no resolver, no directory and no fixed
  endpoint never reports ready.
- Tenant Resolver declares the `rest` capability, so it requires a REST host even with `rest.enabled: false`.
- Every remote hop needs TLS or a mutual mesh identity: the workload token travels in a header.

### Caching

The resolver remembers the selected plugin ID. Neither the resolver nor the SDK caches tenant data.
REST responses carry `Cache-Control: no-store`. Consumers control their own caches. For example,
Model Registry caches ancestor chains for 30 seconds by default. CredStore reads the chain on demand.

## Usage

Pass the client from [consumer setup](#consumer-setup) as `resolver.as_ref()`. To process one page at a time,
reuse the query options and advance the cursor until the server returns `None`.

```rust
use tenant_resolver_sdk::{GetDescendantsOptions, PlatformTenantResolverApi, TenantId};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

async fn count_descendants(
    resolver: &dyn PlatformTenantResolverApi,
    tenant_id: TenantId,
) -> Result<usize, CanonicalError> {
    let ctx = PlatformSecurityContext::outbound_marker();
    let mut options = GetDescendantsOptions::new().with_limit(500);
    let mut count = 0;
    loop {
        let page = resolver.get_descendants(ctx.clone(), tenant_id, options.clone()).await?;
        count += page.items.len();
        let Some(cursor) = page.page_info.next_cursor else {
            return Ok(count);
        };
        options = options.with_cursor(cursor);
    }
}
```

This counts returned items. A tenant that moves during traversal can appear twice.
For an operation that needs the complete result, use `PlatformTenantResolverApiExt`. The example below
returns `None` for a missing starting tenant and `Some(vec![])` for a tenant with no active descendants.
More than 10,000 matches or a failed page returns an error.

```rust
use tenant_resolver_sdk::{
    GetAllDescendantsOptions, PlatformTenantResolverApi, PlatformTenantResolverApiExt,
    TenantId, TenantRef, TenantStatus, is_tenant_not_found,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

async fn active_descendants(
    resolver: &dyn PlatformTenantResolverApi,
    tenant_id: TenantId,
) -> Result<Option<Vec<TenantRef>>, CanonicalError> {
    let ctx = PlatformSecurityContext::outbound_marker();
    let options = GetAllDescendantsOptions::bounded(10_000).with_status([TenantStatus::Active]);
    match resolver.get_all_descendants(ctx, tenant_id, options).await {
        Ok(tree) => Ok(Some(tree.descendants)),
        Err(err) if is_tenant_not_found(&err) => Ok(None),
        Err(err) => Err(err),
    }
}
```

The [SDK usage guide](tenant-resolver-sdk/README.md#usage) also covers single and batch lookups,
root and ancestor reads, and ancestry checks.

## Technical Decisions

### Resolver and plugins

The resolver selects a plugin, validates requests and responses, and normalizes errors. Each
[plugin](#plugin-api) reads its own tenant source and applies the same traversal rules.

### Traversal boundaries

Barriers limit hierarchy traversal. Platform workloads can still look up a tenant directly with
`get_tenant` or `get_tenants`, or cross a barrier with `BarrierMode::Ignore`. Consumers must enforce
their own authorization rules.

### Batch Semantics

The 1000-ID limit on `get_tenants` counts all input IDs, including duplicates. The response omits
missing tenants and tenants excluded by the status filter.

- **Order**: Output order is not guaranteed (may differ from input order)
- **Duplicates**: Duplicate IDs in the input are deduplicated
- **Empty input**: Returns an empty list when `ids` is empty

## Known Limitations

- Any authenticated platform workload can read any tenant and use `BarrierMode::Ignore` (see the `Ignore` rule above).
- The Resource Group plugin reloads its subtree for each page (#7074).
- With [`rg-tr-plugin`](plugins/rg-tr-plugin/README.md#metadata-convention), a malformed `self_managed` or
  `status` on one tenant causes every read that decodes that value to fail with `Internal`. When `tr-authz`
  authorizes group updates, the Resource Group API cannot correct the value
  ([#7122](https://github.com/constructorfabric/gears-rust/issues/7122)).
- Pages do not share a snapshot. See [traversal semantics](#get_descendants-traversal-semantics).
- No cache of remote calls (see [Caching](#caching)).

## Status

**V1 (current):** both contracts as `#[toolkit::contract]` on the platform plane with canonical errors; paged
`get_descendants` and the `get_all_descendants` drain; the REST role (`rest.enabled`) and the directory-resolved
remote client; the `tenant-resolver-oop` binary; static, single-tenant, rg and Account Management plugins.

**Deferred:** a chain cache helper in the SDK (#6529); the Account Management plugin as its own crate (#6532); gating
`BarrierMode::Ignore` by workload or action (#5830); Resource Group keyset paging (#7074); resolver metrics; a check that
every instance serves one tree; a gRPC projection; advertising a resolver co-hosted in an out-of-process service.
