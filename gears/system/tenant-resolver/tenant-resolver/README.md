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
- **REST role** (opt-in, `rest.enabled`) — Serves the contract at `/tenant-resolver/v1/platform` on the platform plane and is
  advertised in the directory, so gears in other processes reach it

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
A consumer does not declare the resolver in `deps`; it holds the client of `from_hub`, which looks the resolver up on
every call (`ServiceUnavailable` while none is registered):

```rust
use tenant_resolver_sdk::{
    GetAllDescendantsOptions, GetAncestorsOptions, GetDescendantsOptions, GetTenantOptions, GetTenantsRequest,
    IsAncestorOptions, PlatformTenantResolverApi, PlatformTenantResolverApiExt,
};
use toolkit_security::PlatformSecurityContext;

let resolver = tenant_resolver_sdk::from_hub(&gear_ctx.client_hub());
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
let is_anc = resolver.is_ancestor(ctx, parent_id, child_id, IsAncestorOptions::new()).await?.is_ancestor;
```

Errors are `CanonicalError`; a missing tenant is a tenant `NotFound` (`tenant_resolver_sdk::is_tenant_not_found`).

The answer never depends on the caller: any platform workload can read any tenant and use `BarrierMode::Ignore` (a
known limitation of V1). V1 does not cache tenant answers: a call that is not refused first (an invalid request, an
open circuit breaker) reaches the plugin, and a drain (`get_all_descendants`) costs about one subtree load per page of
up to 5000.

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
        enabled: false              # serve /tenant-resolver/v1/platform and advertise in the directory
        max_body_bytes: 65536       # body limit of POST /tenants/lookup (1 B..1 MiB; >= 39 051 when enabled)
```

Selection considers locally registered plugins for the configured vendor. The lowest priority value wins.
On ties the resolver takes the first instance in registry order (ascending `gts_id`). Unknown config keys are refused.

`rest.enabled` is off by default: an embedded resolver serves its own process only and is neither reachable nor
listed in the directory. Turn it on for the one resolver that plays the remote role. Its routes are internal
(never published to the edge) and accept only the internal workload token (`x-toolkit-internal-token`); a request
that also carries a bearer is `401 MIXED_CREDENTIALS`, and one without a valid token is `401` too, so a barrier
bypass (`BarrierMode::Ignore`) without a workload token never reaches the resolver. Responses carry
`Cache-Control: no-store`.

All instances publish GTS documents before application `init`. Registry outages at this stage can exhaust the
publication budget (120 s by default) and fail startup. After publication, a remote resolver selects its plugin
in `post_init` before serving. Selection retries registry outages until recovery or shutdown. A vendor mismatch
or an unbound selected plugin fails startup. An embedded resolver selects on first use.
See [startup and deployment](../docs/DESIGN.md#start-up-of-the-remote-role).

### Deployment variants

| Variant | Where it runs | `rest.enabled` |
|---|---|---|
| Embedded | in its consumers' process | `false` |
| Hosted | in a server-hosted service that also serves other processes | `true` |
| Dedicated | `tenant-resolver-oop`, its own process | `true` |
| Mixed | embedded instances plus one hosted or dedicated instance | `false` / `true` |

Host dependencies:
- The gear declares the `rest` capability, so its process needs a REST host (api-gateway) even with `rest.enabled:
  false`.
- A gear with `#[toolkit::consumes]` and no resolver in its process is ready only once a `tenant-resolver` endpoint
  resolves in the directory.
- `rest.enabled` does not configure authentication: the resolver's host validates the workload token with its
  `internal_auth` (`api-gateway` on a server host, `oop_http.internal_auth` out of process), and each consumer's host
  presents a token from its own; without matching credentials every remote call is `401`.
- The routes are listed in the directory only when the host registers there (a server host with a directory, or an
  out-of-process host with `oop_http.advertise_uri`).
- An out-of-process host advertises only its root gear and co-hosted system providers, so a resolver co-hosted in an
  out-of-process service is not discoverable; use a server host or `tenant-resolver-oop`.
- A consumer can bypass the directory with `gears.<consumer>.clients.consumes.tenant-resolver.endpoint`.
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
The e2e suite `testing/e2e/suites/tenant_resolver` runs it beside flight-control and a worker without a resolver,
and also runs the resolver hosted beside Account Management (`config/e2e-tenant-resolver-am.yaml`)
(`make e2e-local SUITE=tenant-resolver`).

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
