# RG Tenant Resolver Plugin

Tenant resolver plugin that resolves tenant hierarchy via the Resource Group gear. Production replacement for `static-tr-plugin`.

It implements `TenantResolverPluginBackend` on the platform plane and takes nothing from the caller's context, so every
caller sees the same tree. It runs in the resolver's process and reads resource-group in process, so resource-group (with
its database and dependencies) runs there too; `tenant-resolver-oop` does not link it. It calls resource-group's
`PlatformResourceGroupReadApi` as the platform workload.

## How It Works

Tenants are represented as RG groups whose type code is one of the configured `tenant_types` (default: `TENANT_GROUP_TYPE_ID` = `gts.cf.core.rg.group.v2~cf.core.rg.tenant.v1~`). The plugin reads tenant data via `PlatformResourceGroupReadApi` (platform plane, bypasses AuthZ), filters with `type in (<tenant_types>)`, and maps matching groups to `TenantInfo` / `TenantRef`.

### Metadata Convention

```json
{
  "status": "active",
  "self_managed": false
}
```

- `status` — maps to `TenantStatus` (active/suspended/deleted); absent: active; any other value is an `Internal` error (fail closed)
- `self_managed` — barrier flag; absent: false; anything but a boolean is an `Internal` error (fail closed)

Resource Group validates metadata against the tenant type's registered GTS schema. To reject invalid values
on write, declare `self_managed` as a boolean and restrict `status` to `active`, `suspended` or `deleted`.

If the schema allows a malformed value, every read that decodes it fails with `Internal`. For example, one
child's invalid `status` can break an ancestor's `get_descendants` request. Branches skipped because of a
barrier or `max_depth` do not affect that read.

When `tr-authz` authorizes group updates, it reads the existing tenant metadata before allowing the update.
That read fails, so even a valid corrective `PUT` through the Resource Group API cannot repair the value.
[#7122](https://github.com/constructorfabric/gears-rust/issues/7122) tracks write validation and recovery
for existing data.

### Root Tenant

`get_root_tenant` returns the only tenant without a tenant ancestor (ADR-0004). It scans every tenant-typed group
and skips intervening non-tenant groups when tracing parents. Zero or multiple roots yield an `Internal` error
with the count.

### Barrier Semantics

Under `BarrierMode::Respect` (the default), as `static-tr-plugin`; under `BarrierMode::Ignore` none of these stops
apply and traversal passes through self-managed tenants:
- **Ancestors**: if starting tenant is `self_managed`, return empty. Otherwise include barrier ancestor but stop traversal.
- **Descendants**: skip `self_managed` children and their subtrees. Pre-order with siblings ordered by id, paged with
  `tenant_resolver_sdk::paginate`; the status filter selects what is emitted, not what is walked. Every page reads all
  tenant groups of the subtree again, 200 per resource-group request, and resource-group loads the whole subtree (all
  group types) for each of these requests. Groups of other types are read, by id, only where a tenant hangs under one.
- **is_ancestor**: `false` if descendant is `self_managed` or a barrier lies between them. A missing tenant is a tenant
  `NotFound`; when both are missing, the ancestor is reported.

### Errors

Canonical: a missing tenant is a tenant `NotFound`; a bad request (`limit`, cursor, more than 1000 ids, a repeated status in `get_tenants`) is
`InvalidArgument`; resource-group
unavailable is `ServiceUnavailable`; anything else is `Internal` with a neutral detail (the cause is logged).

## Configuration

```yaml
gears:
  rg-tr-plugin:
    config:
      vendor: "constructorfabric"
      priority: 50
      # Exact RG type paths treated as tenants. Default: [TENANT_GROUP_TYPE_ID].
      # Unlike resource-group's `tenant_type_paths` (prefixes), list every
      # concrete tenant type. A type RG does not know matches no group and
      # reports no error, so a typo silently hides the tenants of that type.
      # Every lookup sends the whole list in its `$filter`, which RG limits to
      # 8192 bytes: startup fails when the list does not fit with one tenant id.
      tenant_types:
        - "gts.cf.core.rg.group.v2~acme.core._.tenant.v1~"
```

## Dependencies

- **`resource-group-sdk`** — `PlatformResourceGroupReadApi` contract for hierarchy queries (platform plane: unscoped reads, over REST authenticated by the internal credential)
- **`tenant-resolver-sdk`** — `TenantResolverPluginBackend` trait, domain models
- **`types-registry-sdk`** — GTS plugin instance registration

## Within the resolver

The plugin receives the caller's `PlatformSecurityContext` and ignores the identity. The resolver handles REST
and request tracing. Any platform workload may read any tenant and use `BarrierMode::Ignore` in V1.
The [tenant-resolver README](../../README.md) covers the platform plane, paging guarantees, caching,
`rest.enabled` and the [deployment variants](../../README.md#deployment).
