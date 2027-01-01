# Tenant Resolver SDK

SDK crate for the Tenant Resolver gear, providing public API contracts for multi-tenant hierarchy resolution in Gears.

## Overview

This crate defines the transport-agnostic interface for the Tenant Resolver gear:

- **`PlatformTenantResolverApi`** — `#[toolkit::contract]` for consumers (get tenants, traverse hierarchy, check ancestry)
- **`TenantResolverPluginBackend`** — `#[toolkit::contract]` for plugin implementations (same methods and types)
- **`PlatformTenantResolverApiExt`** — `get_many_tenants` batches large lookups and `get_all_descendants` collects a subtree across pages.
- **`TenantInfo`** / **`TenantRef`** — Tenant data models (full info vs. lightweight reference)
- **Options, requests and responses** — One struct per method, all `#[non_exhaustive]`, built with `new` / `with_*`.
  `GetAllDescendantsOptions` has no `new`: it starts with `bounded(n)` or `unbounded()`
- **`error`** — Canonical errors; `is_tenant_not_found` recognizes tenant absence
- **`paging`** — The opaque `DescendantsCursor`; for plugins, `paginate` over a loaded subtree, or `resume_path` and
  `cursor_after` over a source that pages itself
- **`testing`** (feature `test-util`) — `MockTenantResolver`, the in-memory `TenantTree` and the plugin `conformance` suite
- **`TenantResolverPluginSpecV1`** — GTS schema for plugin registration

Both contracts are on the **platform plane**: callers pass `PlatformSecurityContext::outbound_marker()`, and the
answer never depends on the caller. Over REST the client attaches the process's internal workload token; in process,
calls carry no identity.

**The `Ignore` rule.** Any platform workload can read any tenant and use `BarrierMode::Ignore`; V1 does not gate it by
workload or action (a known limitation). A remote request without a valid workload token, or with a tenant bearer, is
`401` before the resolver runs. See [request observability](../docs/DESIGN.md#43-platform-plane-and-request-observability)
for the request context available to operators.

**No cache.** V1 does not cache tenant answers, neither in the clients nor in the resolver: a call that is not
refused first (an invalid request, an open circuit breaker) reaches the plugin. A gear that needs to reuse hierarchy
reads keeps its own cache.

### REST transport and features

Every build includes:

- for gears that may run without a resolver in their process, `PlatformTenantResolverApiRestClient` (a fixed
  endpoint) and `PlatformTenantResolverApiRestResolvingClient` (found in the directory, used by
  `#[toolkit::consumes]`); both sanitize errors;
- for the resolver, the generated `/tenant-resolver/v1/platform` routes and `MAX_GET_TENANTS_REQUEST_BYTES` for the
  minimum lookup body limit.

The `test-util` feature adds `testing` for tests: `MockTenantResolver`, `TenantTree`, plugin `conformance`. The
`rest-client` and `rest-server` features have no effect and are kept for existing manifests.

The REST clients keep a peer error's category and `retry_after` and replace its text. Remote hops need TLS or a
mutual mesh identity, because the workload token travels in a header. A call without a valid workload token, or with
a bearer as well, is `Unauthenticated`; a transport timeout is `DeadlineExceeded`. A generic `404` or a `NotFound`
without a valid tenant resource type and id becomes `ServiceUnavailable`. An undecodable body is `Internal`.

## Usage

### Getting the Client

Consumers do not declare the resolver in `deps`. They declare `#[toolkit::consumes(contract =
tenant_resolver_sdk::PlatformTenantResolverApi, from = "tenant-resolver")]`, so a process
without a resolver gets a directory-resolving REST client. For a required dependency, keep the lazy client
returned by `bind` during `init`. ToolKit checks the local registration or remote proxy during startup.
Use `try_get::<dyn PlatformTenantResolverApi>()` at call time for an optional lookup. With a
resolver in the process the local client wins. Without one, the client finds an advertised `tenant-resolver` (an
instance with `rest.enabled: true`) in the directory, and the host is ready only once one resolves; or it calls the
fixed endpoint of `gears.<consumer>.clients.consumes.tenant-resolver.endpoint`, with no directory and no readiness
probe. Calls answer `ServiceUnavailable` while no resolver is reachable. The gear README lists the deployment variants.

```rust
use tenant_resolver_sdk::PlatformTenantResolverApi;
use toolkit_security::PlatformSecurityContext;

let resolver = gear_ctx.client_hub().bind::<dyn PlatformTenantResolverApi>()?;
let ctx = PlatformSecurityContext::outbound_marker();
```

### Get Tenant

```rust
use tenant_resolver_sdk::GetTenantOptions;

let tenant = resolver.get_tenant(ctx.clone(), tenant_id, GetTenantOptions::new()).await?.tenant;
println!("Name: {}, Status: {:?}", tenant.name, tenant.status);
```

### Get Root Tenant

```rust
use tenant_resolver_sdk::GetRootTenantOptions;

// The unique tenant with no parent (single-root tree).
let root = resolver.get_root_tenant(ctx.clone(), GetRootTenantOptions::new()).await?.tenant;
println!("Root: {} ({})", root.id, root.name);
```

### Batch Get

```rust
use tenant_resolver_sdk::{GetTenantsRequest, TenantStatus};

// All statuses; missing ids are skipped, at most 1000 ids (`MAX_GET_TENANTS_IDS`)
let tenants = resolver.get_tenants(ctx.clone(), GetTenantsRequest::new(vec![id1, id2])).await?.tenants;

// Active only
let req = GetTenantsRequest::new(vec![id1, id2]).with_status(vec![TenantStatus::Active]);
let active = resolver.get_tenants(ctx.clone(), req).await?.tenants;
```

For any number of ids, use `get_many_tenants`. It requests each distinct id once and applies the same
status filter to every batch. Each batch can be empty if no tenants match. The stream stops at the
first error. Collect it with `try_concat` when you need the complete result.

```rust
use futures_util::TryStreamExt;
use tenant_resolver_sdk::PlatformTenantResolverApiExt;

let active = resolver
    .get_many_tenants(ctx.clone(), GetTenantsRequest::new(ids).with_status([TenantStatus::Active]))
    .try_concat()
    .await?;
```

### Hierarchy Traversal

```rust
use tenant_resolver_sdk::{
    BarrierMode, GetAllDescendantsOptions, GetAncestorsOptions, GetDescendantsOptions, PlatformTenantResolverApiExt,
};

// Get ancestor chain (parent → root)
let response = resolver.get_ancestors(ctx.clone(), tenant_id, GetAncestorsOptions::new()).await?;
for ancestor in &response.ancestors {
    println!("Ancestor: {}", ancestor.id);
}

// Get one page of descendants (pre-order, siblings by id; limit 500 by default, at most 5000)
let opts = GetDescendantsOptions::new()
    .with_max_depth(2)
    .with_barrier_mode(BarrierMode::Ignore);
let page = resolver.get_descendants(ctx.clone(), tenant_id, opts).await?;
// `page.items` holds the descendants; pass `page.page_info.next_cursor` with `with_cursor`
// on the same query for the next page

// Or the whole subtree: every page, or an error (never a truncated subtree).
// `bounded(n)` instead of `unbounded()` refuses more than `n` descendants.
let subtree = resolver
    .get_all_descendants(
        ctx.clone(),
        tenant_id,
        GetAllDescendantsOptions::unbounded()
            .with_max_depth(2)
            .with_barrier_mode(BarrierMode::Ignore),
    )
    .await?;
```

For a stable tree, concatenating the pages yields the same pre-order as a single traversal. Without a `status` filter,
each parent is the starting tenant or comes before its children, possibly on an earlier page. To link descendants as
pages arrive, keep a stack of ids across pages, initially the starting tenant: for each descendant, pop until the top is
its `parent_id`, then push its id. If the stack empties, the current path cannot be reconstructed from the pages.
Do not attach the node to a different parent. The cursor is not needed for this and stays opaque.

The `status` filter of `get_descendants` decides which tenants are emitted; it does not prune their subtrees. The
children of a tenant it leaves out keep that tenant as their `parent_id`.

Pages are not a snapshot: a tenant that stays eligible (exists, passes the status filter, within `max_depth`, not
behind a barrier under `Respect`) and keeps its path for the whole walk is emitted exactly once; any other tenant may be
missed or emitted. A tenant moved past the cursor can appear again. The drain preserves duplicates. If the tree
changes during the walk, a parent can be missing or come after its children.
The cursor is opaque and bound to the query (`id`, `status`, `barrier_mode`, `max_depth`): another
query, an undecodable cursor or one too long is `InvalidArgument`.

`get_all_descendants` never returns a truncated subtree. The caller chooses how many descendants it accepts; there is no
default:

- `GetAllDescendantsOptions::bounded(n)` accepts at most `n`. More is `FailedPrecondition` with the violation type
  `error::MAX_DESCENDANTS_EXCEEDED`. A tenant returned twice counts twice; the starting tenant does not count.
- `GetAllDescendantsOptions::unbounded()` returns all matching descendants without a count limit. The result is still
  held in memory, and the cursor depth (`paging::MAX_CURSOR_DEPTH`) still applies.

Use `bounded` when the operation has a limit that counts the returned descendants, `unbounded` when it needs the subtree
whatever its size. Do not use `bounded` to cut a list: it fails instead. Add `with_deadline` when the time of the read
matters.

```rust
use tenant_resolver_sdk::error::MAX_DESCENDANTS_EXCEEDED;
use toolkit_canonical_errors::CanonicalError;

// `max_targets` and `read_timeout` are the limits of your own operation.
let opts = GetAllDescendantsOptions::bounded(max_targets)
    .with_status(vec![TenantStatus::Active])
    .with_deadline(tokio::time::Instant::now() + read_timeout);

match resolver.get_all_descendants(ctx.clone(), tenant_id, opts).await {
    Ok(subtree) => { /* the whole subtree, at most `max_targets` descendants */ }
    Err(CanonicalError::FailedPrecondition { ctx, .. })
        if ctx.violations.iter().any(|v| v.type_ == MAX_DESCENDANTS_EXCEEDED) =>
    {
        // More than `max_targets`: refuse the operation, retrying does not help.
    }
    Err(err) => return Err(err.into()), // `DeadlineExceeded`, an outage, a missing tenant, …
}
```

It also fails on any page's error; with `Internal` when a page or its next cursor does not continue the walk of the
query; with `DeadlineExceeded` past the deadline. It requests pages of `paging::MAX_DESCENDANTS_LIMIT` (5000), or fewer when less
of the bound remains. On a stable tree without retries, 50,000 matches take ten calls. Account Management
resumes each page at the cursor path. A plugin using `paginate` needs the full subtree for every call.

### Ancestry Check

`IsAncestorRequest::new(ancestor_id, descendant_id)` respects self-managed boundaries.
Use `.with_barrier_mode(BarrierMode::Ignore)` to check across them. The REST client sends
the pair and mode to `POST /tenants:checkAncestry`.

```rust
use tenant_resolver_sdk::IsAncestorRequest;

let request = IsAncestorRequest::new(parent_id, child_id);
let is_anc = resolver.is_ancestor(ctx, request).await?.is_ancestor;
```

## Models

### TenantInfo

Full tenant information returned by `get_tenant` and `get_tenants`:

```rust
pub struct TenantInfo {
    pub id: TenantId,              // Unique identifier (UUID)
    pub name: String,              // Human-readable name
    pub status: TenantStatus,      // Active, Suspended, or Deleted
    pub tenant_type: Option<String>, // Classification
    pub parent_id: Option<TenantId>, // None for the root tenant (single-root tree)
    pub self_managed: bool,        // Barrier flag
}
```

### TenantRef

Lightweight reference (without name) used by hierarchy operations:

```rust
pub struct TenantRef {
    pub id: TenantId,
    pub status: TenantStatus,
    pub tenant_type: Option<String>,
    pub parent_id: Option<TenantId>,
    pub self_managed: bool,
}
```

### BarrierMode

Controls traversal through self-managed (barrier) tenants:

- `BarrierMode::Respect` (default) — Stop at barrier boundaries
- `BarrierMode::Ignore` — Traverse through barriers

## Error Handling

Every operation returns `CanonicalError`. The resolver and its REST clients accept a tenant `NotFound` only for the
requested id or either input of `is_ancestor`. An unrelated id or a tenant `NotFound` on a root or batch read becomes
`Internal`, and so does a success answer about a tenant that was not asked for. Check absence with
`is_tenant_not_found`.
A missing resolver or plugin is `ServiceUnavailable`. A bad `limit`, cursor or too many ids is `InvalidArgument`.

```rust
use tenant_resolver_sdk::{GetTenantOptions, is_tenant_not_found};

match resolver.get_tenant(ctx, id, GetTenantOptions::new()).await {
    Ok(resp) => println!("Found: {}", resp.tenant.name),
    Err(e) if is_tenant_not_found(&e) => println!("Not found: {id}"),
    Err(e) => println!("Error: {e}"),
}
```

## Implementing a Plugin

Implement `TenantResolverPluginBackend` and register it in `ClientHub` under the plugin's GTS instance scope. A plugin
takes nothing from `ctx`, orders siblings by id, pages `get_descendants` with `paginate`, and returns canonical
errors; the resolver turns any other category into `Internal` and never forwards a plugin's text. A plugin runs in the
resolver's process; the resolver calls `get_descendants` once per page.

`paginate` needs the whole subtree on every call. A plugin whose source can seek by path pages there instead:
`resume_path` gives the path to resume after, `cursor_after` the next cursor, and the `conformance` suite checks the
result (`tests/native_paging.rs` is such a source).

```rust
use async_trait::async_trait;
use tenant_resolver_sdk::{GetTenantOptions, GetTenantResponse, TenantId, TenantResolverPluginBackend};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

struct MyPlugin { /* ... */ }

#[async_trait]
impl TenantResolverPluginBackend for MyPlugin {
    async fn get_tenant(&self, _ctx: PlatformSecurityContext, id: TenantId, _options: GetTenantOptions)
        -> Result<GetTenantResponse, CanonicalError> {
        // Your implementation; `tenant_resolver_sdk::tenant_not_found(id)` when it does not exist
    }
    // ... other methods
}
```

Check the plugin with `tenant_resolver_sdk::testing::conformance` (feature `test-util`).

## Testing

Consumers test against `tenant_resolver_sdk::testing::MockTenantResolver` (feature `test-util`, dev-dependency only):
register the mock as `dyn PlatformTenantResolverApi`. Seed a tree with `with_tenants`, create independent roots
with `with_isolated_tenants`, or exercise a real plugin with `with_backend`.

Each call records its number, options for ancestor and descendant reads, and the current configuration before
running the `on_call` hook. Use `set_delay` with Tokio time or `hang` to test deadlines and cancellation.
Use `fail`, `fail_call` and `clear_failures` to test recovery. For malformed answers, `set_tenants_response`
and `set_descendants_response` return fixed responses even without a tree. Injected failures take priority.

## License

Apache-2.0
