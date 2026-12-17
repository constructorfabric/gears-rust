# Single Tenant Resolver Plugin

Zero-config plugin for single-tenant deployments.

## Quick Reference

- No configuration required
- Serves exactly one tenant: `tenant_id` (default `toolkit_security::constants::DEFAULT_TENANT_ID`) and `name`
  (default `"Default"`) from its config; active, the root, not self-managed
- Any other id does not exist (`NotFound`, omitted from `get_tenants`); the caller's context is not used
- Implements `TenantResolverPluginBackend` on the platform plane; `get_descendants` is always one empty page (it still
  checks `limit` and the cursor)
- Runs in the resolver's process; priority 1000, so `static-tr-plugin` (100) wins when both are present

## Configuration

```yaml
gears:
  single-tenant-tr-plugin:
    config:
      vendor: "constructorfabric"   # must match tenant-resolver's vendor
      priority: 1000
      tenant_id: "00000000-df51-5b42-9538-d2b56b7ee953"
      name: "Default"
```

## Migration

Earlier versions treated the caller's `subject_tenant_id` as the tenant, so users of several tenants each saw their own
root. That is gone: the plugin serves only the configured tenant. A deployment that relied on several subject tenants
moves to `static-tr-plugin`, with one tenant as the root and the others as its children, self-managed so that
hierarchy reads under `BarrierMode::Respect` stop at them. That is not isolation: direct reads and `BarrierMode::Ignore`
still see every tenant.

## Within the resolver

The plugin serves whatever the resolver forwards. It receives the caller's `PlatformSecurityContext` (with the
workload identity when the call came over REST) and takes nothing from it; the REST role and the audit are the
resolver's. What callers are promised is in the [tenant-resolver README](../../README.md): the platform plane and the `Ignore` rule (in V1 any
platform workload may read any tenant and use `BarrierMode::Ignore`, and each such read is audited), paging
guarantees, no cache of tenant answers in V1, `rest.enabled` and the [deployment variants](../../README.md#deployment).
