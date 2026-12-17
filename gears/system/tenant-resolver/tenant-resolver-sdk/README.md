# Tenant Resolver SDK

SDK crate for the Tenant Resolver gear, providing public API contracts for multi-tenant hierarchy resolution in Gears.

## Overview

This crate defines the transport-agnostic interface for the Tenant Resolver gear:

- **`TenantResolverApi`** — `#[toolkit::contract]` for consumers (get tenants, traverse hierarchy, check ancestry)
- **`TenantResolverPluginBackend`** — `#[toolkit::contract]` for plugin implementations (same methods and types)
- **`TenantResolverApiExt`** — `get_all_descendants`, the bounded drain of every page of `get_descendants`
- **`HubTenantResolver`** — What a consumer holds: takes the resolver from `ClientHub` on every call
- **`TenantInfo`** / **`TenantRef`** — Tenant data models (full info vs. lightweight reference)
- **Options, requests and responses** — One struct per method, all `#[non_exhaustive]`, built with `new` / `with_*`
- **`error`** — Canonical errors; `is_tenant_not_found` recognizes tenant absence
- **`paging`** — The opaque `DescendantsCursor` and `paginate` for plugins
- **`testing`** (feature `test-util`) — `MockTenantResolver`, the in-memory `TenantTree` and the plugin `conformance` suite
- **`TenantResolverPluginSpecV1`** — GTS schema for plugin registration

Both contracts are on the **platform plane**: callers pass `PlatformSecurityContext::outbound_marker()`, and the
answer never depends on the caller. Over REST the client attaches the process's internal workload token; in process,
calls carry no identity.

**The `Ignore` rule.** Any platform workload can read any tenant and use `BarrierMode::Ignore`; V1 does not gate it by
workload or action (a known limitation). A remote request without a valid workload token, or with a tenant bearer, is
`401` before the resolver runs. The resolver logs every `Ignore` read on `tenant_resolver.audit` with the caller's
workload identity.

**No cache.** V1 does not cache tenant answers, neither in the clients nor in the resolver: a call that is not
refused first (an invalid request, an open circuit breaker) reaches the plugin. A gear that needs to reuse hierarchy
reads keeps its own cache.

### Features

| Feature | For | Adds |
|---|---|---|
| `rest-client` | gears that may run without a resolver in their process | `TenantResolverApiRestClient` (a fixed endpoint) and `TenantResolverApiRestResolvingClient` (found in the directory, used by `#[toolkit::consumes]`); both sanitize errors |
| `rest-server` | the resolver | the generated `/tenant-resolver/v1` routes |
| `test-util` | tests | `testing`: `MockTenantResolver`, `TenantTree`, plugin `conformance` |

The REST clients keep a peer error's category and `retry_after` and replace its text. Remote hops need TLS or a
mutual mesh identity, because the workload token travels in a header. A call without a valid workload token, or with
a bearer as well, is `Unauthenticated`; a transport timeout is `Internal`. A tenant `NotFound` stays
absence only with the tenant resource type and a valid id; any other `404` becomes `ServiceUnavailable`; an
undecodable body is `Internal`.

## Usage

### Getting the Client

Consumers do not declare the resolver in `deps`. They declare `#[toolkit::consumes(contract =
tenant_resolver_sdk::TenantResolverApi, from = "tenant-resolver")]` (with the `rest-client` feature), so a process
without a resolver gets a directory-resolving REST client, and build a `HubTenantResolver` in `init` and keep it; it
looks the resolver up in `ClientHub` on every call and answers `ServiceUnavailable` while none is registered. With a
resolver in the process the local client wins. Without one, the client finds an advertised `tenant-resolver` (an
instance with `rest.enabled: true`) in the directory, and the host is ready only once one resolves; or it calls the
fixed endpoint of `gears.<consumer>.clients.consumes.tenant-resolver.endpoint`, with no directory and no readiness
probe. Calls answer `ServiceUnavailable` while no resolver is reachable. The gear README lists the deployment variants.

```rust
use tenant_resolver_sdk::{HubTenantResolver, TenantResolverApi};
use toolkit_security::PlatformSecurityContext;

let resolver = HubTenantResolver::new(&gear_ctx.client_hub());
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

### Hierarchy Traversal

```rust
use tenant_resolver_sdk::{
    BarrierMode, GetAllDescendantsOptions, GetAncestorsOptions, GetDescendantsOptions, TenantResolverApiExt,
};

// Get ancestor chain (parent → root)
let response = resolver.get_ancestors(ctx.clone(), tenant_id, GetAncestorsOptions::new()).await?;
for ancestor in &response.ancestors {
    println!("Ancestor: {}", ancestor.id);
}

// Get one page of descendants (pre-order, siblings by id; limit 500 by default, at most 5000)
let opts = GetDescendantsOptions::new()
    .with_max_depth(2)
    .with_barrier_mode(BarrierMode::Ignore); // audited on `tenant_resolver.audit`
let page = resolver.get_descendants(ctx.clone(), tenant_id, opts).await?;
// `page.next_cursor`: pass it with `with_cursor` on the same query for the next page

// Or the whole subtree: every page, or an error (never a truncated subtree)
let subtree = resolver
    .get_all_descendants(
        ctx.clone(),
        tenant_id,
        GetAllDescendantsOptions::new()
            .with_max_depth(2)
            .with_barrier_mode(BarrierMode::Ignore),
    )
    .await?;
```

The `status` filter of `get_descendants` decides which tenants are emitted; it does not prune their subtrees. Pages
are not a snapshot: a tenant that stays eligible (exists, passes the status filter, within `max_depth`, not behind a
barrier under `Respect`) and keeps its path for the whole walk is emitted exactly once; any other tenant may be
missed or emitted. The cursor is opaque and bound to the query (`id`, `status`, `barrier_mode`, `max_depth`): another
query, an undecodable cursor or one too long is `InvalidArgument`.

`get_all_descendants` requests pages of `MAX_DESCENDANTS_LIMIT` (5000) and never returns a truncated subtree. It fails
on any page's error; with `Internal` on a repeated cursor, a starting tenant that changes between pages, or more than
`MAX_DRAIN_TENANTS` (100 000) descendants; with `DeadlineExceeded` past `with_deadline`. Plugins rebuild the subtree
for each page, so a drain costs about one subtree load per page: up to 5000 tenants is one load, 50 000 are ten.

### Ancestry Check

```rust
use tenant_resolver_sdk::IsAncestorOptions;

let is_anc = resolver.is_ancestor(ctx, parent_id, child_id, IsAncestorOptions::new()).await?.is_ancestor;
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

Every operation returns `CanonicalError`. Tenant absence is a `NotFound` of resource type `gts.cf.core.am.tenant.v1~`;
check it with `is_tenant_not_found` rather than by category. A missing resolver or plugin is `ServiceUnavailable`;
a bad `limit`, cursor or too many ids is `InvalidArgument`.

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
an in-memory tree with per-operation error injection and call counters, registered as `dyn TenantResolverApi`.

## License

Apache-2.0
