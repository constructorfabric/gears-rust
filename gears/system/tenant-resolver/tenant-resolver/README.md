# Tenant Resolver

Main gear for tenant resolution in Gears. Discovers plugins via GTS types-registry and routes tenant operations to the selected plugin.

## Overview

The `cf-gears-tenant-resolver` gear provides:

- **Plugin discovery** — Finds tenant-resolver plugins via GTS types-registry
- **Vendor-based selection** — Selects plugin by vendor and priority
- **Error normalization** — Plugin errors become canonical errors; plugin text never reaches the caller
- **Request observability** — [Request spans](../docs/DESIGN.md#43-platform-plane-and-request-observability)
  include the caller, tenant identifiers or batch size, and applicable hierarchy and paging options
- **ClientHub integration** — Provides `PlatformTenantResolverApi` (`#[toolkit::provides]`) to gears in the same process
- **REST role** (opt-in, `rest.enabled`) — Serves the contract at `/tenant-resolver/v1/platform` on the platform plane and
  allows the host to advertise the resolver in the directory

This is a **main gear** — it contains no tenant data itself. All operations are delegated to the active plugin (e.g., `cf-gears-static-tr-plugin`, `cf-gears-single-tenant-tr-plugin`, `cf-gears-rg-tr-plugin`, Account Management's plugin, or a custom implementation).

## Architecture

```
Consumer Gear
    │
    ▼
PlatformTenantResolverApi  (SDK contract, provided in ClientHub)
    │
    ▼
tenant-resolver gateway  (this crate — discovers & routes)
    │
    ▼
TenantResolverPluginBackend  (SDK contract, scoped by GTS instance ID)
    │
    ▼
Plugin implementation  (provides tenant data)
```

## Usage

Consumers interact with the resolver through the `PlatformTenantResolverApi` contract from the SDK, on the platform plane.
Declare `#[toolkit::consumes]` and keep a lazy binding from `init`. The consumer can bind before the resolver
registers and needs no `deps` edge to the resolver.

```rust
use tenant_resolver_sdk::{
    GetAllDescendantsOptions, GetAncestorsOptions, GetDescendantsOptions, GetTenantOptions, GetTenantsRequest,
    IsAncestorRequest, PlatformTenantResolverApi, PlatformTenantResolverApiExt,
};
use toolkit_security::PlatformSecurityContext;

let resolver = gear_ctx.client_hub().bind::<dyn PlatformTenantResolverApi>()?;
let ctx = PlatformSecurityContext::outbound_marker();

// Get single tenant
let tenant = resolver.get_tenant(ctx.clone(), tenant_id, GetTenantOptions::new()).await?.tenant;

// Batch get
let tenants = resolver.get_tenants(ctx.clone(), GetTenantsRequest::new(vec![id1, id2])).await?.tenants;

// Hierarchy traversal
let chain = resolver.get_ancestors(ctx.clone(), tenant_id, GetAncestorsOptions::new()).await?;
let page = resolver.get_descendants(ctx.clone(), tenant_id, GetDescendantsOptions::new()).await?;
// The whole subtree of any size; `bounded(n)` refuses more than `n` descendants
let subtree = resolver.get_all_descendants(ctx.clone(), tenant_id, GetAllDescendantsOptions::unbounded()).await?;

// Ancestry check
let request = IsAncestorRequest::new(parent_id, child_id);
let is_anc = resolver.is_ancestor(ctx, request).await?.is_ancestor;
```

Errors are `CanonicalError`; a missing tenant is a tenant `NotFound` (`tenant_resolver_sdk::is_tenant_not_found`).

The answer never depends on the caller: any platform workload can read any tenant and use `BarrierMode::Ignore` (a
known limitation of V1). V1 does not cache tenant answers: a call that is not refused first (an invalid request, an
open circuit breaker) reaches the plugin. A drain (`get_all_descendants`) requests up to 5000 descendants
per call. Account Management resumes by path. Plugins that use `paginate` rebuild the subtree for each call.

A gear that calls the resolver also declares it, so a process without a resolver gets a remote client:

```rust
#[toolkit::consumes(contract = tenant_resolver_sdk::PlatformTenantResolverApi, from = "tenant-resolver")]
#[toolkit::gear(name = "my-gear", ...)]
pub struct MyGear { ... }
```

With a resolver in the same process the local client wins; otherwise the hub holds a client that finds an
advertised `tenant-resolver` in the directory and calls it over REST with the process's workload credential
(sanitized: a peer's error keeps its category, never its text). The SDK dependency then needs `features =
["rest-client"]`.

## Configuration

```yaml
gears:
  tenant-resolver:
    config:
      vendor: "constructorfabric"   # selects the plugin by vendor, lowest priority wins
      rest:
        enabled: false              # true enables platform REST routes and allows directory registration
        max_body_bytes: 65536       # Both POST routes share this limit (minimum 39051 bytes with REST enabled)
```

Selection considers locally registered plugins for the configured vendor. The lowest priority value wins.
On ties the resolver takes the first instance in registry order (ascending `gts_id`). Unknown config keys are refused.

By default, `rest.enabled` is `false`. Enable it on each instance that should accept remote calls.
Keep the routes off the public edge. The host requires a valid workload token (`x-toolkit-internal-token`)
and rejects requests carrying an additional bearer with `401 MIXED_CREDENTIALS`. Missing or invalid
tokens also return `401`, including for `BarrierMode::Ignore`. Responses carry `Cache-Control: no-store`.

All instances publish GTS documents before application `init`. Registry outages at this stage can exhaust the
publication budget (120 s by default) and fail startup. The first read that needs a plugin
triggers selection. Local and REST calls share the selected instance id. If selection fails, the next
read tries again. A listed resolver can return `503` when no plugin matches its vendor.
See [startup and deployment](../docs/DESIGN.md#start-up-of-the-remote-role).

### Local and remote access

| Binding | Consumer | Provider |
|---|---|---|
| Local | Uses ClientHub in the resolver's process. | Always binds the contract locally, even with REST enabled. |
| Remote | Uses directory discovery or a fixed endpoint. | Serves the platform routes with `rest.enabled: true`. |

The remote role can run in an existing server or a [dedicated process](#out-of-process).
See [Deployment Topology](../docs/DESIGN.md#38-deployment-topology) for guidance on choosing a host.

- The gear declares the `rest` capability and requires a REST host even with `rest.enabled: false`.
- For discovery, connect the server host to a directory. On an out-of-process host, Tenant Resolver
  must be the root gear and `oop_http.advertise_uri` must be set.
- A consumer using discovery waits for a `tenant-resolver` endpoint before reporting readiness.
  Setting `gears.<consumer>.clients.consumes.tenant-resolver.endpoint` bypasses that check.
- Configure workload credentials separately. The provider verifies the consumer's token with
  `api-gateway`'s `internal_auth` on a server host or `oop_http.internal_auth` out of process.
- The plugin runs in the resolver's process: rg-tr-plugin needs resource-group beside it, and Account Management's
  plugin needs account-management beside it (`tenant-resolver-oop` links only the static plugin).
- Remote hops need TLS or a mutual mesh identity.

## Out of process

The `tenant-resolver-oop` binary (feature `oop_module`) runs the resolver with the static plugin as its own process:

```bash
TOOLKIT_DIRECTORY_ENDPOINT=http://127.0.0.1:50051 \
  cargo run -p cf-gears-tenant-resolver --features oop_module --bin tenant-resolver-oop \
    -- --config config/oop-tenant-resolver.yaml
```

`config/oop-tenant-resolver.yaml` turns the REST role on and takes the types registry from the directory.
The [E2E suite](../../../../testing/e2e/suites/tenant_resolver/README.md) runs the dedicated resolver
with Flight Control and a worker that consumes it. A separate example server exercises the Account
Management plugin against SQLite. Run all three groups with `make e2e-local SUITE=tenant-resolver`.

## Writing a Plugin

Implement the `TenantResolverPluginBackend` contract from `cf-gears-tenant-resolver-sdk` and register it with a GTS instance ID derived from the `TenantResolverPluginSpecV1` schema. A plugin takes nothing from `ctx`, returns canonical errors, orders siblings by id, pages with `tenant_resolver_sdk::paginate` (or in its source, with `resume_path` and `cursor_after`), and passes `tenant_resolver_sdk::testing::conformance` (feature `test-util`). `get_descendants` is called once per page; a plugin that builds the subtree for each call pays one subtree load per page.

## Testing

```bash
cargo test -p cf-gears-tenant-resolver
```

`tests/` runs the gear's REST role on a real OoP host: the remote role and directory listing, local-versus-REST
equivalence, and a gate that no peer text reaches a result or a log.

## License

Apache-2.0
