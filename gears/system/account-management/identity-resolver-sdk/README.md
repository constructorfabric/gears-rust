# Identity Resolver SDK

Read-only contracts about users and their groups. Account Management (AM) owns the crate and is the
default provider. A deployment can have another provider, and neither that provider nor a consumer
needs anything else of AM.

This is the first version of the contract. The
[design of user groups](../docs/user-groups/DESIGN.md#trusted-reader-for-rbac) replaces this crate with
the SDK of the Identity Resolver, a gear of its own. AM then answers as its plugin.

## What it contains

- `TenantId`, `UserId`, `UserGroupId`: UUIDs that cannot stand in for each other. `TenantId` is the
  type of the `tenant-resolver` SDK. The `Debug` form of a `UserId` leaves out the id.
- `UserRef`: a user, named by home tenant and id. The same id in another tenant is another user.
- `PlatformUserGroupReadApi`: which groups a user is in, and whether a group can get a role.

The crate depends on no AM crate, no IdP plugin and not on Resource Group. Its traits have no default
bodies, so a provider that lacks a method does not compile.

## The trusted reader

```rust,ignore
use identity_resolver_sdk::{PlatformUserGroupReadApi, TenantId, UserId, UserRef};

// In `post_init`, when every gear has registered its clients.
let reader = ctx.client_hub().get::<dyn PlatformUserGroupReadApi>()?;

// Only for a subject that is known to be a user.
let user = UserRef::new(TenantId(subject_tenant_id), UserId(subject_id));
let groups = reader.get_direct_group_ids(platform_ctx, user).await?;
```

**Who may call it.** Only a gear that decides about access: the one that evaluates policies, and the
one that assigns roles to groups. The answers contain groups that the user may not see. `ClientHub`
gives the reader to every gear that asks and cannot check who that is, so this is a rule for the
gears and not a protection. The `PlatformSecurityContext` is no protection either: it marks the
plane and names no caller. To show groups or members to somebody, use the listings of AM. They check
the permission of the caller. No route may expose the reader.

**The caller classifies the subject.** Build a `UserRef` only for a verified user, from the tenant
and the id of the verified identity. The tenant is that of the user, not that of the resource. For a
service account and any other subject that is no user, do not call: the reader cannot tell them apart
and gives an empty set. If the kind of the subject or one of the ids is unknown, fail the evaluation.

**An answer is complete, or it is an error.** After an error of any kind nothing is known, and the
request must be refused. Never go on with an empty set or an older answer. Errors are
`CanonicalError`s without ids.

**A new assignment.** Store a reservation, then ask `validate_group_principal`. Only `true` may
activate the reservation. After `false` remove it. After an error it stays a reservation: that is also
the answer while a deployment switches group grants off.

**Existing links always count.** `get_direct_group_ids` returns a group that is being deleted, and it
returns all groups while group grants are off. Do not filter its result with
`validate_group_principal`.
