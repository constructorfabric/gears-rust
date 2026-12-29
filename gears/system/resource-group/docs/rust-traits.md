# Resource Group Rust Interfaces

The public contracts live in
[`resource-group-sdk/src/api.rs`](../resource-group-sdk/src/api.rs), together with
their HTTP binding; [`rest.rs`](../resource-group-sdk/src/rest.rs) re-exports the
generated REST items.
Both are ToolKit contracts (`#[toolkit::contract(gear = "resource-group",
version = "v1", rest(...))]`): async, `Send + Sync` interfaces that RG provides over the
`local` and `rest` transports and wires into ClientHub. Every fallible method
returns `CanonicalError`, in process and over REST alike; consumers can project
it into the SDK's `ResourceGroupError` when they need typed dispatch.

## Authorized client: `ResourceGroupApi`

This contract is for application consumers and the REST adapter. Operations use
the caller's `SecurityContext` and enforce PolicyEnforcer constraints. It was
named `ResourceGroupClient`, and `ResourceGroupClient` remains an alias of it,
so `dyn ResourceGroupClient` and `dyn ResourceGroupApi` are the same ClientHub key.

| Method | Purpose | REST route (tenant plane, `/resource-group/v1`) |
| --- | --- | --- |
| `create_group` | Create a group from `CreateGroupRequest` | `POST /groups` |
| `get_group` | Read a scoped group by UUID | `GET /groups/{group_id}` |
| `list_groups` | List groups using `&ODataQuery` | `GET /groups` |
| `update_group` | Replace name, parent and metadata; type and tenant are immutable | `PUT /groups/{group_id}` |
| `delete_group` | Delete an empty group | `DELETE /groups/{group_id}` |
| `delete_group_cascade` | Delete a subtree and its memberships | `DELETE /groups/{group_id}/cascade` |
| `get_group_descendants` | Read descendants with relative depth | `GET /groups/{group_id}/descendants` |
| `get_group_ancestors` | Read ancestors with relative depth | `GET /groups/{group_id}/ancestors` |
| `add_membership` | Add `(group_id, resource_type, resource_id)` | `POST /memberships/{group_id}/{resource_type}/{resource_id}` |
| `remove_membership` | Remove a scoped membership by that key | `DELETE /memberships/{group_id}/{resource_type}/{resource_id}` |
| `remove_resource_memberships` | Remove one resource's links whose type is a family or derives from it | `DELETE /memberships/{group_id}/type-family/{type_family}/{resource_id}` |
| `list_memberships` | List memberships through the owning groups' scope | `GET /memberships` |

List and hierarchy methods return `toolkit_odata::Page<T>`. Every method is
required: `#[toolkit::contract]` keeps no default bodies, so an implementation
provides `delete_group_cascade` and `remove_resource_memberships` itself (a test
double without cascade semantics delegates to `delete_group` or returns
`Unimplemented`).

Publish the group's GTS type through Types Registry before creating a group:

```rust
use resource_group_sdk::{CreateGroupRequest, ResourceGroup, ResourceGroupApi};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;

async fn create_team(
    client: &dyn ResourceGroupApi,
    ctx: &SecurityContext,
    type_code: &str,
) -> Result<ResourceGroup, CanonicalError> {
    client
        .create_group(ctx, CreateGroupRequest::new(type_code, "Engineering"))
        .await
}
```

A caller outside a group's scope observes the same not-found result as for a
missing group. Membership reads and removal enforce scope through the owning
group. An idempotent cleanup caller may treat not found as already removed only
when its enumeration scope is no wider than its deletion scope.

Over REST the generated client forwards the bearer token of the
`SecurityContext` it is given, and RG authorizes the caller it rebuilds from
that token. A context without a bearer (an internal actor context, for example)
sends none, and the call fails with `Unauthenticated`.

## Trusted reads: `PlatformResourceGroupReadApi`

This contract serves AuthZ and tenant resolver consumers. Its methods bypass
PolicyEnforcer: a PDP reading RG as a policy information source must not
re-enter itself. The caller owns tenant scoping and must supply the appropriate
filters or check the returned `tenant_id`. It was the in-process-only
`ResourceGroupReadHierarchy`; its methods now take a `PlatformSecurityContext`,
which states that the call is made by the platform workload, not on behalf of a
tenant. A co-located caller with no validated platform context passes
`PlatformSecurityContext::outbound_marker()`.

| Method | Return type | REST route (platform plane, `/resource-group/v1/platform`) |
| --- | --- | --- |
| `get_group_descendants(ctx, group_id, &query)` | `Page<ResourceGroupWithDepth>` | `GET /groups/{group_id}/descendants` |
| `get_group_ancestors(ctx, group_id, &query)` | `Page<ResourceGroupWithDepth>` | `GET /groups/{group_id}/ancestors` |
| `list_groups(ctx, &query)` | `Page<ResourceGroup>` | `GET /groups` |
| `get_group(ctx, group_id)` | `ResourceGroup` | `GET /groups/{group_id}` |
| `list_memberships(ctx, &query)` | `Page<ResourceGroupMembership>` | `GET /memberships` |

## Tenant ownership: `ResourceGroupTenantOwnership`

This in-process interface answers account-management's tenant soft-delete
check. It bypasses PolicyEnforcer, because the answer must not depend on the
deleting caller. It is never reachable from the tenant plane; out of process
its remote form would be a platform-plane route with an SDK client. A group blocks unless its
type sets the `blocks_tenant_deletion` trait to `false` and the Types Registry
resolves it as an active global type.

| Method | Return type |
| --- | --- |
| `has_blocking_groups(&PlatformSecurityContext, tenant_id)` | `bool` |

Each result is wrapped in `Result<_, CanonicalError>`. A subject-membership
lookup must filter by `resource_id` and, where appropriate, `resource_type`;
an unfiltered call returns all membership rows. The REST routes are internal
and authenticated on the platform plane: the generated client attaches the
process's internal credential (`X-ToolKit-Internal-Token`) and discards the
context value, and the routes refuse a tenant bearer.

## REST clients

With the SDK's `rest-client` feature, `ResourceGroupApiRestClient` and
`PlatformResourceGroupReadApiRestClient` (and their directory-resolving
`...RestResolvingClient` wrappers) implement the contracts over HTTP. The
`rest-server` feature generates the five platform routes
(`register_platform_resource_group_read_api_rest_routes`). The tenant contract is
declared `server = manual`: the gear registers all twelve of its routes.
`register_resource_group_api_rest_routes` and its `_with` form remain for other
hosts and register the cascade deletion only; the gear does not use them.
The clients repeat a read only after a transient failure, and make at most
`RetryConfig::max_attempts` attempts, the first one included. A write is sent
once.

A list method's `&ODataQuery` is sent as `$filter`, `$orderby`, `$select`,
`limit` and `cursor` (the `Serialize` impl in `toolkit-odata`). A filter AST is
rendered to `$filter` text and checked to parse back to the same tree; one with
no `$filter` spelling (an identifier that is not an OData identifier, a year
outside 0..=9999) fails the call before it is sent.

## Models and query fields

`ResourceGroup` contains `id`, GTS `code`, `name`, `hierarchy` and optional
`metadata`. The hierarchy contains `parent_id` and `tenant_id`;
`ResourceGroupWithDepth` adds relative `depth`. In JSON the models have
`snake_case` keys, with `code` serialized as `type`; absent `metadata` has no
key. A root group is the one difference between the models and REST: serializing
a model leaves `parent_id` out, while the routes of both planes send
`"parent_id": null`. The models decode both. The routes convert groups to the
types in `resource-group-sdk/src/api/rest/dto.rs`, which are not consumer API.

`CreateGroupRequest::new(code, name)` supplies the required values; its `with_*`
setters add the optional ID, parent, target tenant and metadata.
`UpdateGroupRequest` contains `name`, `parent_id` and `metadata`.
`ResourceGroupMembership` contains `group_id`, `resource_type` and `resource_id`.

`ODataQuery` carries typed filters and pagination. The SDK's
[`odata` modules](../resource-group-sdk/src/odata/) define the supported fields.

## Wiring and type ownership

[`ResourceGroup::init`](../resource-group/src/gear.rs) publishes its group and
membership services under a crate-private ClientHub key, then calls the
`#[toolkit::provides]`-generated `wire_resource_group_api` and
`wire_platform_resource_group_read_api`. With no wiring configuration (or
`local`) they register `RgService` and `RgReadService` under the contract keys;
configured `rest`, they register the generated REST clients. The REST routes are
always served from the local services, never from a ClientHub lookup.

RG publishes the SDK's base schemas and consumers publish their derived
types. Type-dependent writes read materialized schemas through
`TypesRegistryApi` under the caller's context and validate with the SDK.
See [DESIGN.md](DESIGN.md) for persistence, transactions and type lifecycle.
