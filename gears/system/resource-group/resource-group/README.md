# Resource Group

Main gear for hierarchical resource group management in Gears. Backed by `cf-gears-resource-group-sdk`, persisted via SeaORM, exposed over REST, and integrated with the AuthZ resolver and types registry.

## Overview

The `cf-gears-resource-group` gear provides:

- **GTS-typed groups** — every group is bound to a GTS type (validated against the types registry)
- **Hierarchy** — parent/child relationships with ancestor/descendant traversal and depth tracking
- **Memberships** — `(resource_type, resource_id)` links to groups
- **OData listing** — filterable, cursor-paginated reads for groups and memberships
- **AuthZ enforcement** — every mutation and read goes through `PolicyEnforcer` from `cf-gears-authz-resolver-sdk`
- **Contracts over `local` and `rest`** — provides `ResourceGroupApi` (full surface, tenant plane; alias `ResourceGroupClient`) and `PlatformResourceGroupReadApi` (narrow unscoped reads, platform plane), wired into ClientHub and served over REST for out-of-process consumers
- **In-process tenant-lifecycle traits** — registers `ResourceGroupTenantOwnership` (un-gated tenant-delete ownership read) and `ResourceGroupTenantCleanup` (un-gated tenant hard-delete cleanup) in ClientHub, in-process only today and never on the tenant plane

The gear owns its database schema via `DatabaseCapability`. Its REST surface follows from `expose = [rest]` on the two provided contracts: the gear registers the tenant routes, the SDK declaration generates the platform routes.

## Architecture

```
Consumer Gear
    │
    ▼
ResourceGroupApi / PlatformResourceGroupReadApi  (SDK contracts: ClientHub or REST client)
    │
    ▼
cf-gears-resource-group  (this crate — services, repos, REST handlers)
    │
    ├──▶ AuthZ resolver  (PolicyEnforcer)
    ├──▶ Types registry  (GTS schema validation)
    └──▶ Database         (SeaORM, sqlite + pg)
```

## Capabilities

- `db` — SeaORM-backed storage with gear-owned migrations
- `rest` — REST API for groups, hierarchy traversal, and memberships (OpenAPI-described)
- Gear dependencies: `authz-resolver`, `types-registry`

## Type Publication and Upgrade

RG publishes its SDK's base schemas. Owners publish derived group schemas and
member resource types through `gts_publication` before application initialization.
Dynamic publishers use Types Registry's platform API.

- Derive group types from `gts.cf.core.rg.group.v2~`. Constrain the
  `parent_type` payload field, which receives the actual parent's GTS type or
  `null` at the root. Use `x-gts-type-ref` for parent families.
- Derive a membership schema from `gts.cf.core.rg.group_membership.v1~`.
  Bind it through `x-gts-traits.membership_type` and lock that value with
  `const` in `x-gts-traits-schema.properties.membership_type`. Several group
  types can share one membership schema. Group creation requires an active,
  concrete binding.
- Membership additions use the group type's current binding to validate
  `{resource_type}`. Use `anyOf` with `x-gts-type-ref` for type families or
  `enum` for exact IDs.

Compatible revisions can widen placement and membership rules for existing
groups. Types Registry rejects incompatible revisions, including changing the
locked membership schema ID. See the [type contracts](../docs/features/0002-type-management.md)
and [schema revision tests](../../../../testing/e2e/suites/resource_group/test_type_revisions.py).

Before upgrading, export and publish custom definitions. The migration
irreversibly removes local schemas and rules but preserves the stored type
keys used for reads and cleanup. It rejects legacy membership identifiers over
2600 UTF-8 bytes. Registries with the earlier `membership_type` payload field
also need a schema migration. See [upgrade steps](../docs/DESIGN.md#upgrading-resource-group).

## Membership Guards

Another gear can veto membership additions without RG knowing why (for example,
RBAC refusing to let a caller indirectly grant roles by adding a user to a group
that holds them). The gear implements
`resource_group_sdk::MembershipGuardV1`, publishes a
`PluginV1<MembershipGuardSpecV1>` instance
(`gts.cf.toolkit.plugins.plugin.v1~cf.core.rg.membership_guard.v1~<instance>`)
through its gear's `gts_publication(...)`, and in `init` binds the guard in
`ClientHub` as a scoped client under the instance id. Contract, in short (full
text in the SDK's `membership_guard` module docs):

- The guard set is fixed at start-up: the guards published by the gears of
  resource-group's process, resolved to their clients in resource-group's
  `post_init`. A published guard without a client fails start-up. A guard must
  run in resource-group's process; nothing is looked up per change.
- Every guard is consulted on every `add_membership`, concurrently, with the
  caller's `SecurityContext`, after RG's own authorization and validation and
  before anything is written (never inside the DB transaction). All must
  admit; the first guard in instance-id order that does not admit decides. No
  guards means admit.
- A refusal is HTTP 403 whose problem reason is the guard's `reason` code; the
  guard's `detail` is logged only. A guard that cannot decide or times out
  fails closed as 503; a panicking guard is a 500.
- Removal and listing are not guarded.

## Configuration

```yaml
gears:
  resource-group:
    config:
      # GTS type-path prefixes that make an RG type a tenant type
      # (`tenant_id = group.id`, tenant-root uniqueness). A type is a tenant
      # type when its code starts with ANY of the entries.
      # Default: [TENANT_GROUP_TYPE_ID] = ["gts.cf.core.rg.group.v2~cf.core.rg.tenant.v1~"]
      tenant_type_paths:
        - "gts.cf.core.rg.group.v2~acme.core._.tenant.v1~"
```

Entries must be canonical (trimmed, lowercase). `rg-tr-plugin`'s `tenant_types`
takes exact type paths, not prefixes: list there every concrete tenant type
that falls under these prefixes.

## Usage (in-process)

Consumers use the SDK trait from `cf-gears-resource-group-sdk`:

```rust
use resource_group_sdk::ResourceGroupClient;

let rg = hub.get::<dyn ResourceGroupClient>()?;
let group = rg.get_group(&ctx, group_id).await?;
```

For read-only consumers (e.g. AuthZ plugin, tenant-resolver RG plugin):

```rust
use resource_group_sdk::PlatformResourceGroupReadApi;
use toolkit_security::PlatformSecurityContext;

let read = hub.get::<dyn PlatformResourceGroupReadApi>()?;
let descendants = read
    .get_group_descendants(&PlatformSecurityContext::outbound_marker(), group_id, &query)
    .await?;
```

## REST API

The gear registers REST routes for groups, hierarchy traversal, and memberships
under `/resource-group/v1` (tenant plane, bearer-authenticated, authorized per
caller), and the platform reads under `/resource-group/v1/platform` (internal,
authenticated by the platform internal credential, unscoped). The SDK's REST
projections bind both contracts to these routes, so the generated clients
(`rest-client` feature) call RG from another process. See the generated OpenAPI
document and [DESIGN §3.3](../docs/DESIGN.md#33-api-contracts) for the full
surface, including cascade deletion and removal by type family.

## Testing

```bash
cargo test -p cf-gears-resource-group
```

`tests/multi_process_test.rs` runs the gear in a process of its own and compares
its HTTP responses and OpenAPI document with `tests/fixtures/multi_process/`. A
difference there is a change of the public API, and a missing fixture is an
error. To record an intended change, run the test once with `RG_MP_RECORD=1`,
which rewrites the fixtures and fails, and review the difference.

To run this checkout against the gear of another revision, clients and servers
both ways, build that side first. The script leaves the working tree alone:

```bash
bash gears/system/resource-group/resource-group/tests/build_multi_process_peer.sh <revision>
cargo test -p cf-gears-resource-group --test multi_process_test -- \
    --ignored --exact interoperates_with_another_release
```

## License

Apache-2.0
