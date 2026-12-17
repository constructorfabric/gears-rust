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
- `self_managed` — barrier flag, default: false

### Root Tenant

`get_root_tenant` answers the only tenant-typed group without a parent, whatever the caller. None or several is an
`Internal` error naming the count: the platform has a single root (ADR-0004). Resource-group cannot filter on a missing
parent, so the lookup reads every tenant-typed group.

### Barrier Semantics

Under `BarrierMode::Respect` (the default), as `static-tr-plugin`; under `BarrierMode::Ignore` none of these stops
apply and traversal passes through self-managed tenants:
- **Ancestors**: if starting tenant is `self_managed`, return empty. Otherwise include barrier ancestor but stop traversal.
- **Descendants**: skip `self_managed` children and their subtrees. Pre-order with siblings ordered by id, paged with
  `tenant_resolver_sdk::paginate`; the status filter selects what is emitted, not what is walked. Every page reads the
  whole subtree from resource-group again (all group types), so a drain costs one subtree read per page.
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

The plugin serves whatever the resolver forwards. It receives the caller's `PlatformSecurityContext` (with the
workload identity when the call came over REST) and takes nothing from it; the REST role and the audit are the
resolver's. What callers are promised is in the [tenant-resolver README](../../README.md): the platform plane and the `Ignore` rule (in V1 any
platform workload may read any tenant and use `BarrierMode::Ignore`, and each such read is audited), paging
guarantees, no cache of tenant answers in V1, `rest.enabled` and the [deployment variants](../../README.md#deployment).
