# Static Tenant Resolver Plugin

Config-based plugin for testing multi-tenant deployments.

## Quick Reference

- The tenant tree is defined in YAML config: exactly one root, unique ids, every parent configured, no cycles
  (checked at start-up)
- In-memory tenant data (the plugin itself needs no database)
- Publishes its plugin instance through the database-backed Types Registry, so `types-registry` needs a database binding
- Implements `TenantResolverPluginBackend` on the platform plane; takes nothing from the caller's context, so every
  caller sees the same tree
- Barriers (`self_managed`) stop traversal under `BarrierMode::Respect` and not under `BarrierMode::Ignore`
- Siblings are ordered by id; `get_descendants` pages with the SDK cursor, and its status filter selects what is
  emitted, not what is walked. Each page walks the subtree again from memory.
- Runs in the resolver's process; `tenant-resolver-oop` links it

## Configuration

```yaml
gears:
  static-tr-plugin:
    config:
      vendor: "constructorfabric"   # must match tenant-resolver's vendor
      priority: 100                 # lower wins
      tenants:
        - id: "550e8400-e29b-41d4-a716-446655440001"
          name: "Root"
        - id: "550e8400-e29b-41d4-a716-446655440002"
          name: "Child"
          parent_id: "550e8400-e29b-41d4-a716-446655440001"
          status: active            # active (default), suspended, deleted
          type: enterprise          # optional
          self_managed: true        # a barrier; default false
```

## Within the resolver

The plugin serves whatever the resolver forwards. It receives the caller's `PlatformSecurityContext` (with the
workload identity when the call came over REST) and takes nothing from it; the REST role and the audit are the
resolver's. What callers are promised is in the [tenant-resolver README](../../README.md): the platform plane and the `Ignore` rule (in V1 any
platform workload may read any tenant and use `BarrierMode::Ignore`, and each such read is audited), paging
guarantees, no cache of tenant answers in V1, `rest.enabled` and the [deployment variants](../../README.md#deployment).
