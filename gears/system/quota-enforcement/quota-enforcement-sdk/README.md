# cf-gears-quota-enforcement-sdk

Public, transport-agnostic contract of the `quota-enforcement` gear.

## What this crate provides

- `QuotaEnforcementStoragePluginV1`: the storage plugin contract. One trait,
  a closed `StorageError` enum, and the thirteen invariants (I1 to I13) that
  every implementation upholds.
- Domain types and closed enums that the contract references: `Quota`,
  `QuotaSnapshot`, `DebitPlan`, `Decision`, `IdempotencyScope`,
  `NotificationEvent`, `MutationResult`, policy records, and pagination types.
- The GTS plugin spec used for discovery: `QuotaEnforcementStoragePluginSpecV1`.
- GTS resource identifiers for the canonical error envelope.

Singleton coordination for the sweepers is not a contract of this SDK. The
gear consumes the platform `cluster` gear's leader election, and the operator
selects the backend in the cluster profile YAML (ADR-0006).

## Client contracts

Three `#[toolkit::contract]` traits serve callers: `QuotaManagerApi` (Quota
lifecycle and credit), `QuotaEnforcementApi` (consumption, leases, snapshots)
and `QuotaOperatorApi` (policies). Resolve one from `ClientHub`; whether it is
the in-process implementation or a REST client is the deployment's wiring,
not the caller's concern:

```rust
let quotas = hub.get::<dyn QuotaManagerApi>()?;
let id = quotas.create_quota(&ctx, spec).await?;
```

Feature `rest-client` adds the generated REST clients (`*RestClient`, plus a
directory-resolving wrapper); `rest-server` adds the route registration the
gear hosts under `/quota-enforcement/v1` (internal, authenticated, one `POST`
per method). Over REST the caller's bearer token travels with the call, so QE
authorizes the original caller.

## Acting in a descendant tenant

A service that works for many tenants calls with its own identity and names the
target tenant in the request. It never builds a `SecurityContext` in the target
tenant by hand.

- **Debits, leases, returns and quota state**: new consumers use
  `PlatformQuotaResolverApi` of `cf-gears-quota-resolver-sdk`. It takes a
  `PlatformSecurityContext`, not a `SecurityContext`, and makes no policy check
  on the caller.
- **Quota management, and consumers of the contracts above**: the service
  passes the `SecurityContext` of its client-credentials identity in the root
  tenant. QE asks the PDP about the named tenant. The call works when the PDP
  answers with explicit tenant ids that include it:

| PDP plugin | Result for a descendant tenant |
|---|---|
| `tr-authz-plugin` | Works, except for a tenant behind a barrier (self-managed) |
| `static-authz-plugin` | Does not work: the scope is always the caller's own tenant |

`tr-authz-plugin` looks only at the caller's tenant. It checks neither the
action nor whether the caller is a service, so any caller of an ancestor tenant
gets the same access to the descendant's Quotas, bulk update and deactivation
included.

QE does not advertise `Capability::TenantHierarchy`, so it cannot use an
`in_tenant_subtree` constraint. A permit with no other constraint is refused
([#5563](https://github.com/constructorfabric/gears-rust/issues/5563)).

A read whose scope does not include the target tenant is not an error: the page
is empty.

Name the tenant in every request:

- `read_quotas` without `tenant_id` in the filter reads the caller's own tenant.
- `update_quota`, `deactivate_quota` and the REST read by id name only a Quota
  id. QE asks the PDP about the caller's own tenant, so under both plugins a
  descendant's Quota is `NotFound`. Read it with `read_quotas`, and change it
  with `bulk_update_quotas` or `bulk_deactivate_quotas`, also for one item:

```rust
let outcome = quotas
    .bulk_deactivate_quotas(
        &root_ctx,
        BulkDeactivateQuotasRequest {
            tenant_id: child_tenant,
            idempotency_key: format!("cleanup-{quota_id}"),
            items: vec![BulkDeactivateItem { idempotency_key: None, quota_id }],
        },
    )
    .await?;
```

## Test support

Enable the `test-util` feature to get `quota_enforcement_sdk::testing`. It
holds a complete in-memory double of the storage plugin contract. The double
is for tests only.

## Design source

`gears/system/quota-enforcement/docs/DESIGN.md`, section 3.3, defines the
contract. `docs/features/foundation.md` defines the foundation scope.
