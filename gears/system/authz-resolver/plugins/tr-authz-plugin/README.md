# TR AuthZ Plugin

AuthZ resolver plugin that resolves tenant hierarchy via `PlatformTenantResolverApi`. Delegates all tenant operations to the tenant-resolver gear instead of accessing Resource Group directly. The plugin binds the contract during `init`. ToolKit checks that the local resolver or remote proxy is registered during startup.

## How It Works

1. **Tenant resolution** — `subject.properties["tenant_id"]` is always required (missing or nil → deny). `TenantContext.root_id` is a separate, optional target tenant: together with `resource.id` and `TenantContext.mode` it selects one of the rules R1–R8.
   A subject whose home tenant has status `deleted`, or is unknown to the Tenant Resolver (hard-deleted after its retention window, or never registered), is denied (`INSUFFICIENT_PERMISSIONS`) before any rule, even in its own tenant, which the rules otherwise allow without a Tenant Resolver call. Each single evaluation checks the subject's home tenant with `get_tenant`. A `suspended` tenant is not denied here.
2. **Hierarchy query** — calls `PlatformTenantResolverApi::is_ancestor` and drains every page of `get_descendants` (`get_all_descendants`), on the platform plane (`PlatformSecurityContext::outbound_marker()`), with the barrier mode taken from the request's `TenantContext.barrier_mode` and the descendants filtered by its `tenant_status`.
3. **Predicate generation** — returns an `In` predicate on `owner_tenant_id` for tenant scoping (a single-value `In` for one tenant), plus `InGroup` when the resource has `group_ids` and the PEP advertises `GroupMembership`, and `InGroupSubtree` for `ancestor_group_ids` with `GroupMembership` and `GroupHierarchy`. A missing capability, an empty array or a malformed array is a deny
4. **Denials and failures** — every denial carries `deny_reason.error_code`: `INVALID_REQUEST` for missing or malformed input (subject tenant, tenant status, `owner_tenant_id`, group properties), `INSUFFICIENT_PERMISSIONS` when a rule refuses access or a tenant is not found. If the Tenant Resolver is unavailable, unregistered, times out or rejects the worker's credential, the evaluation fails with `ServiceUnavailable` (503). Other resolver failures yield `Internal` (500). These rules apply to `/evaluate` and to the whole batch.

## Configuration

```yaml
gears:
  tr-authz-plugin:
    config:
      vendor: "constructorfabric"
      priority: 50  # Set lower than static-authz (100) to take precedence
      batch:                  # batch fan-out bounds (optional)
        max_concurrency: 8    # items of one batch evaluated at once, 1..=64
        max_in_flight: 64     # items in flight across all batches, max_concurrency..=4096
```

The `batch` limits bound concurrent evaluations. Items in the same batch share one `get_tenant`
lookup per distinct home tenant, including its failure if the Tenant Resolver is unavailable.
The next batch checks the tenant again. Each item still runs its own policy and hierarchy queries.

## Dependencies

- **`tenant-resolver-sdk`** — `PlatformTenantResolverApi` contract for tenant hierarchy queries
- **`authz-resolver-sdk`** — `AuthZResolverPluginClient` trait, predicate types
- **`types-registry-sdk`** — GTS plugin instance publication into the platform catalogue (`PlatformTypesRegistryApi`), on the types-registry linked into the same process or on a remote one; an in-process registry without a database fails boot
