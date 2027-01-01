# Resource Group SDK

SDK crate for the Resource Group gear, providing public API contracts for hierarchical resource group management with the GTS type system in Gears.

## Overview

This crate defines the interface of the Resource Group gear, usable in process
and over REST:

- **`ResourceGroupApi`** (alias `ResourceGroupClient`) — ToolKit contract for group and membership lifecycle, on the tenant plane (the caller's bearer)
- **`PlatformResourceGroupReadApi`** — Narrow read-only contract for platform consumers (e.g. AuthZ resolver, tenant-resolver RG plugin) that need unscoped ancestor/descendant walks plus flat OData listing, on the platform plane
- REST projections of these two contracts (`rest` module) with generated clients and route registration
- **`ResourceGroupTenantOwnership`** — Un-gated, in-process read for tenant-delete checks: whether a tenant still owns a group whose type blocks its deletion (the `blocks_tenant_deletion` type trait; never on the tenant plane)
- **`ResourceGroupTenantCleanup`** — Un-gated, in-process trait for tenant-lifecycle cleanup: removes a hard-deleted tenant's groups of one type (never on the tenant plane)
- Models: `ResourceGroup`, `ResourceGroupMembership`, `ResourceGroupWithDepth`, `GroupHierarchy`, etc.
- **`ResourceGroupError`** — Optional typed projection of the `CanonicalError` returned by client methods
- OData filter field definitions (behind the `odata` feature)

## Usage

### Getting the Client

Consumers obtain the client from `ClientHub`:

```rust
use resource_group_sdk::ResourceGroupApi;

let rg = hub.get::<dyn ResourceGroupApi>()?;
```

`ResourceGroupClient` is an alias of `ResourceGroupApi`, so existing
`hub.get::<dyn ResourceGroupClient>()` calls resolve the same entry.

### Calling RG from another process

With the `rest-client` feature, `ResourceGroupApiRestClient` and
`PlatformResourceGroupReadApiRestClient` implement the contracts over HTTP
(`...RestResolvingClient` resolves the endpoint through service discovery):

```rust
use resource_group_sdk::{ResourceGroupApi, ResourceGroupApiRestClient};
use toolkit_contract::runtime::config::ClientConfig;

let rg = ResourceGroupApiRestClient::new(ClientConfig::new(base_url))?;
let group = rg.get_group(&ctx, group_id).await?; // sends ctx's bearer
```

The tenant client forwards the bearer token of the `SecurityContext`; a context
without one is refused with `Unauthenticated`. The platform client attaches the
process's internal credential (`ClientConfig::with_internal_token_provider`)
and ignores the `PlatformSecurityContext` value. Errors arrive as the same
`CanonicalError` variants the in-process implementation returns.

### Publishing Types

RG publishes the SDK's abstract group and membership schemas. Owners publish
derived schemas through `gts_publication` before application initialization
or use Types Registry's platform API for dynamic publication. Publish group
and member resource types before creating links. SDK models expose GTS type
identifiers, and RG fetches definitions for type-dependent writes. See the
[type workflow](../docs/features/0002-type-management.md) and
[upgrade steps](../docs/DESIGN.md#upgrading-resource-group).

### Group Lifecycle

```rust
use resource_group_sdk::CreateGroupRequest;

let req = CreateGroupRequest::new(type_code, "Engineering").with_parent_id(Some(parent_id));
let group = rg.create_group(&ctx, req).await?;
let same = rg.get_group(&ctx, group.id).await?;
```

`CreateGroupRequest` is `#[non_exhaustive]`: build it through `::new` and the
`with_*` setters rather than a struct literal. This lets the gear add new
optional fields (as `tenant_id` was, below) without breaking existing
callers.

### Hierarchy Traversal

```rust
use toolkit_odata::ODataQuery;

let descendants = rg.get_group_descendants(&ctx, group.id, &ODataQuery::default()).await?;
let ancestors   = rg.get_group_ancestors(&ctx, group.id, &ODataQuery::default()).await?;
```

### Memberships

```rust
rg.add_membership(&ctx, group.id, &resource_type, &resource_id).await?;
rg.remove_membership(&ctx, group.id, &resource_type, &resource_id).await?;
// Every link of the resource whose type is `type_family` or derives from it:
rg.remove_resource_memberships(&ctx, group.id, &type_family, &resource_id).await?;
```

`resource_type` is a registered concrete GTS type identifier. On addition, the
UTF-8 length of `resource_id` must not exceed `MAX_MEMBERSHIP_RESOURCE_ID_BYTES`
(2600 bytes), on either supported database backend. Removal matches the stored
type without consulting the registry and works after type retirement.

## Platform Read Contract

Platform consumers that need only read access depend on the narrower
`PlatformResourceGroupReadApi` contract (formerly `ResourceGroupReadHierarchy`).
It exposes ancestor/descendant walks and OData-filtered listing — enough to
support batch lookups like `id in (id1, id2, …)` without pulling in the full
client surface. Its reads skip RG's authorization: the caller owns tenant
scoping. Over REST its routes accept only the platform internal credential.

```rust
use resource_group_sdk::PlatformResourceGroupReadApi;
use toolkit_security::PlatformSecurityContext;

let read = hub.get::<dyn PlatformResourceGroupReadApi>()?;
let page = read
    .list_groups(&PlatformSecurityContext::outbound_marker(), &query)
    .await?;
```

## Error Handling

```rust
use resource_group_sdk::ResourceGroupError;

match rg.get_group(&ctx, id).await.map_err(ResourceGroupError::from) {
    Ok(group) => { /* ... */ }
    Err(ResourceGroupError::NotFound { .. }) => { /* ... */ }
    Err(e) => return Err(e.into()),
}
```

## Features

- `odata` (default) — enables OData filter field definitions and typed query
  helpers (depends on `toolkit-sdk`).
- `rest-client` — the generated REST clients of both contracts.
- `rest-server` — the generated registration of the platform routes, used by
  the gear. The gear registers the tenant routes itself. For other hosts,
  `rest::register_resource_group_api_rest_routes` registers the cascade deletion
  route alone.
- `otel` — OpenTelemetry propagation and client metrics in the REST clients.

## Versioning notes

This crate has no separate `CHANGELOG` — notable pre-1.0 API changes are
recorded here.

- **Unreleased**: the traits became ToolKit contracts with REST projections.
  This breaks source compatibility; the crate is pre-1.0, so the contract
  version stays `v1`. To migrate:
  - Callers of `ResourceGroupClient` change nothing: the name is now an alias of
    `ResourceGroupApi`.
  - `ResourceGroupReadHierarchy` is replaced by `PlatformResourceGroupReadApi`.
    Use the new name in `hub.get::<dyn ...>()`, and pass
    `&PlatformSecurityContext::outbound_marker()` where the methods took a
    `&SecurityContext`.
  - Implementations of `ResourceGroupClient` outside this repository must define
    `delete_group_cascade` and `remove_resource_memberships`. Both had a default
    body, which `#[toolkit::contract]` does not keep. An implementation that
    relied on the defaults copies them:

    ```rust
    async fn delete_group_cascade(
        &self,
        ctx: &SecurityContext,
        group_id: Uuid,
    ) -> Result<(), CanonicalError> {
        self.delete_group(ctx, group_id).await
    }

    async fn remove_resource_memberships(
        &self,
        _ctx: &SecurityContext,
        _group_id: Uuid,
        _type_family: &str,
        _resource_id: &str,
    ) -> Result<(), CanonicalError> {
        #[toolkit_canonical_errors::resource_error(
            toolkit_gts::gts_id!("cf.core.rg.group_membership.v1~")
        )]
        struct Membership;
        Err(Membership::unimplemented("resource membership cleanup is unavailable").create())
    }
    ```
  - Code that serialized the models itself reads and writes `snake_case` field
    names, the REST wire form. They were `camelCase`, which no transport used.
  - Hierarchy reads refuse with `InvalidArgument` a `$filter` they cannot
    evaluate (`or`, `not`, `in` on `hierarchy/depth`). They ignored it before and
    returned extra rows. Split such a filter into several reads, or filter the
    rows in the caller.
- **0.3.0**: `CreateGroupRequest` gained an optional `tenant_id` field and
  became `#[non_exhaustive]` with a `::new` constructor plus `with_*`
  setters (see Group Lifecycle above). Per pre-1.0 SemVer, adding a field to
  a public struct is a breaking change for any consumer still constructing
  it with a struct literal, hence the minor bump rather than a patch.

## License

Apache-2.0
