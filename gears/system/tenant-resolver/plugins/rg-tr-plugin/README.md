# RG Tenant Resolver Plugin

Tenant resolver plugin that resolves tenant hierarchy via the Resource Group gear. Production replacement for `static-tr-plugin`.

## How It Works

Tenants are represented as RG groups whose type code is one of the configured `tenant_types` (default: `TENANT_GROUP_TYPE_ID` = `gts.cf.core.rg.group.v2~cf.core.rg.tenant.v1~`). The plugin reads tenant data via `PlatformResourceGroupReadApi` (platform plane, bypasses AuthZ), filters with `type in (<tenant_types>)`, and maps matching groups to `TenantInfo` / `TenantRef`.

### Metadata Convention

```json
{
  "status": "active",
  "self_managed": false
}
```

- `status` — maps to `TenantStatus` (active/suspended/deleted), default: active
- `self_managed` — barrier flag, default: false

### Barrier Semantics

Same as `static-tr-plugin`:
- **Ancestors**: if starting tenant is `self_managed`, return empty. Otherwise include barrier ancestor but stop traversal.
- **Descendants**: skip `self_managed` children and their subtrees.
- **is_ancestor**: `false` if descendant is `self_managed` or a barrier lies between them.

## Configuration

```yaml
gears:
  rg_tr_plugin:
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
- **`tenant-resolver-sdk`** — `TenantResolverPluginClient` trait, domain models
- **`types-registry-sdk`** — GTS plugin instance registration
