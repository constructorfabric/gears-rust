---
description: "Behavior of Account Management as a provider behind the Identity Resolver: complete facts for authorization, and the users and groups that a viewer may see."
---

# Feature: Identity Directory

- [ ] `p1` - **ID**: `cpt-cf-user-groups-featstatus-identity-directory-implemented`

<!-- reference to DECOMPOSITION entry -->
- [ ] `p1` - `cpt-cf-user-groups-feature-identity-directory`

<!-- toc -->

- [1. Feature Context](#1-feature-context)
  - [1.1 Overview](#11-overview)
  - [1.2 Purpose](#12-purpose)
  - [1.3 Actors](#13-actors)
  - [1.4 References](#14-references)
- [2. Actor Flows (CDSL)](#2-actor-flows-cdsl)
  - [Give Complete Facts](#give-complete-facts)
  - [Resolve Users](#resolve-users)
  - [Resolve Groups](#resolve-groups)
  - [Check a User's Tenant](#check-a-users-tenant)
- [3. Processes / Business Logic (CDSL)](#3-processes--business-logic-cdsl)
  - [Plugin Registration](#plugin-registration)
- [4. States (CDSL)](#4-states-cdsl)
- [5. Definitions of Done](#5-definitions-of-done)
  - [Plugin for Complete Facts](#plugin-for-complete-facts)
  - [Plugin for a Viewer](#plugin-for-a-viewer)
- [6. Acceptance Criteria](#6-acceptance-criteria)

<!-- /toc -->

## 1. Feature Context

### 1.1 Overview

The [Identity Resolver](https://github.com/constructorfabric/gears-rust/pull/6984) is a gear of its own. Other gears ask it about users and groups, and a plugin of the provider answers. AM is such a provider and has two plugins:

- The plugin for complete facts tells authorization the direct groups of a user and the state of a group. The answer does not depend on who asks.
- The plugin for a viewer gives the names of users and groups. It leaves out what this viewer may not see.

### 1.2 Purpose

Authorization needs every group of a user. A gear that shows who made a change needs names, but only those that the viewer may see. Both ask one gear, and neither depends on AM. A deployment with another source of users and groups has another plugin, and the callers stay as they are.

Nothing of this feature is built yet. Until then authorization asks the first version of the contract, see [Trusted Reads](feature-trusted-reads.md).

**Requirements**: `cpt-cf-user-groups-fr-trusted-reads`, which `cpt-cf-user-groups-feature-trusted-reads` covers. This feature gives it its outer contract.

**Principles**: `cpt-cf-user-groups-principle-read-isolation`

### 1.3 Actors

| Actor | Role in Feature |
|-------|-----------------|
| `cpt-cf-user-groups-actor-authz` | Asks for the complete facts through the Identity Resolver |
| `cpt-cf-user-groups-actor-client` | Shows names to a viewer and checks the tenant of a user |

### 1.4 References

- **PRD**: [PRD.md](../PRD.md)
- **Design**: [DESIGN.md](../DESIGN.md), sections [trusted reader](../DESIGN.md#trusted-reader-for-rbac), [names for a viewer](../DESIGN.md#names-for-a-viewer), [grant authority boundary](../DESIGN.md#grant-authority-boundary) and [wiring](../DESIGN.md#wiring-and-lifecycle)
- **Dependencies**: `cpt-cf-user-groups-feature-group-management`, `cpt-cf-user-groups-feature-trusted-reads`, `cpt-cf-account-management-feature-idp-user-operations-contract`

## 2. Actor Flows (CDSL)

The Identity Resolver checks each request and each answer. It bounds the number of IDs and removes repeated ones.

### Give Complete Facts

- [ ] `p1` - **ID**: `cpt-cf-user-groups-flow-identity-directory-facts`

**Actor**: `cpt-cf-user-groups-actor-authz`

**Success Scenarios**:
- `get_direct_group_ids` gives all direct groups of the user in their home tenant, including groups in state `deleting`.
- `get_group_state` gives `active` or `deleting` for a group of the tenant, and `absent` when the tenant has no such group. It also gives the mark `role_assignable`.

**Error Scenarios**:
- The reader has no complete answer, for the reasons in `flow-trusted-reads-load`.
- The stored grant mode differs from the mode of this process, or none is stored. Only `get_group_state` depends on it.

**Steps**:
1. [ ] - `p1` - The Identity Resolver calls the plugin on the platform plane. The plugin does not look at the caller - `inst-facts-call`
2. [ ] - `p1` - **IF** the groups of a user are asked for, **RETURN** the answer of `flow-trusted-reads-load` - `inst-facts-groups`
3. [ ] - `p1` - DB: SELECT user_groups (tenant, group) together with user_group_grant_mode in one statement on the primary - `inst-facts-state`
4. [ ] - `p1` - **IF** the stored mode is not the mode of this process **RETURN** an error, also while `closing` is stored - `inst-facts-mode`
5. [ ] - `p1` - **RETURN** `absent` without the mark if there is no row - `inst-facts-absent`
6. [ ] - `p1` - **RETURN** the stored state. The mark is set in the mode `required` and not in the mode `disabled`, and the state does not change it - `inst-facts-return`

**What the mark means.** AM asks the grant authority before it adds a member to this group. So a role of the group reaches nobody whom the editor could not give it to. The mark does not allow an assignment.

**What the grant authority does with the answer.** It stores an inert reservation first and then asks. Only a group that is `active` and `role_assignable` lets it activate the reservation. For every other state it cancels the reservation. After an error the reservation stays inert, and nobody gets the role.

Existing grants never depend on `get_group_state`. A group in state `deleting` still gives its roles to its members.

### Resolve Users

- [ ] `p2` - **ID**: `cpt-cf-user-groups-flow-identity-directory-users`

**Actor**: `cpt-cf-user-groups-actor-client`

**Success Scenarios**:
- `get_users` gives the visible users among the given IDs of one tenant. Given name, family name and display name are returned as the IdP has them, each on its own.

**Error Scenarios**:
- The viewer may not list users of the tenant. An unknown tenant gives the same refusal.
- A read failed. The whole call fails, because a missing user means "absent or not visible".

**Steps**:
1. [ ] - `p2` - Authorize `list` on users of that tenant for the viewer and resolve the tenant - `inst-users-authorize`
2. [ ] - `p2` - Read each user with the IdP point read, a bounded number at a time and within a time limit for the whole call - `inst-users-read`
3. [ ] - `p2` - **IF** any read fails with something other than "not found" **RETURN** an error - `inst-users-failure`
4. [ ] - `p2` - **RETURN** the users that were found. Leave a name empty that the IdP does not have, and never build it from another one - `inst-users-return`

### Resolve Groups

- [ ] `p2` - **ID**: `cpt-cf-user-groups-flow-identity-directory-groups`

**Actor**: `cpt-cf-user-groups-actor-client`

**Success Scenarios**:
- `get_groups` gives the visible groups among the given IDs of one tenant, with their names.

**Error Scenarios**:
- The viewer may not read groups of the tenant, or the tenant is unknown. Both give the same refusal.
- The read failed.

**Steps**:
1. [ ] - `p2` - Authorize `read` on user groups of the tenant for the viewer, resolve the tenant and compile the scope - `inst-groups-authorize`
2. [ ] - `p2` - DB: SELECT user_groups (tenant, IDs, scope of the viewer) in one statement - `inst-groups-select`
3. [ ] - `p2` - **RETURN** the groups, without a sign of hidden and absent ones - `inst-groups-return`

### Check a User's Tenant

- [ ] `p2` - **ID**: `cpt-cf-user-groups-flow-identity-directory-tenant`

**Actor**: `cpt-cf-user-groups-actor-client`

**Success Scenarios**:
- `is_user_in_tenant` is true when the IdP confirms the user in the tenant now, and false when the IdP reports no such user there.

**Error Scenarios**:
- The viewer lacks `user_tenant_verify`. The refusal is the same whether or not the user exists.
- The IdP is unavailable, has no point read or holds a record that it cannot verify.

**Steps**:
1. [ ] - `p2` - Require the permission `user_tenant_verify` for the given tenant, before anything is read about the user. It is a permission of its own, because the answer says whether a person exists - `inst-tenant-authorize`
2. [ ] - `p2` - Read the user with the IdP point read, without any cache - `inst-tenant-read`
3. [ ] - `p2` - **RETURN** true or false for the two certain answers and an error for every other one - `inst-tenant-return`

## 3. Processes / Business Logic (CDSL)

### Plugin Registration

- [ ] `p1` - **ID**: `cpt-cf-user-groups-algo-identity-directory-binding`

**Input**: AM configuration and the plugin instances that the runtime has admitted

**Output**: Bound plugins of AM, or none if the deployment has another provider

**Steps**:
1. [ ] - `p1` - **IF** AM is the provider of the deployment, publish an instance for each plugin with the manifest of AM - `inst-bind-publish`
2. [ ] - `p1` - During `init` bind the plugins to the admitted instances, and resolve neither the Identity Resolver nor authorization - `inst-bind-init`
3. [ ] - `p1` - Answer `get_direct_group_ids` and `get_group_state` only after the grant mode check of `algo-direct-membership-mode` has passed. Until then **RETURN** an error - `inst-bind-ready`

The Identity Resolver selects the provider of the deployment. Authorization has one source of groups and never a mix of two.

## 4. States (CDSL)

None. The plugins store nothing and keep no cache.

## 5. Definitions of Done

### Plugin for Complete Facts

- [ ] `p1` - **ID**: `cpt-cf-user-groups-dod-identity-directory-facts`

The system **MUST** answer `IdentityResolverApi` as a plugin with the reader of `cpt-cf-user-groups-feature-trusted-reads`. What that reader guarantees **MUST** stay: one statement on the primary for each question, a time limit, no call to a policy check, the IdP or Resource Group, and never a shortened answer. The plugin **MUST** pass the conformance suite of the contract. The crate `identity-resolver-sdk` of AM and its trait `PlatformUserGroupReadApi` **MUST** go away.

**Implements**:
- `cpt-cf-user-groups-flow-identity-directory-facts`
- `cpt-cf-user-groups-algo-identity-directory-binding`

**Touches**:
- DB Table: `cpt-cf-user-groups-dbtable-user-group-memberships`, `cpt-cf-user-groups-dbtable-user-groups`, `cpt-cf-user-groups-dbtable-user-group-grant-mode`

### Plugin for a Viewer

- [ ] `p2` - **ID**: `cpt-cf-user-groups-dod-identity-directory-names`

The system **MUST** answer `IdentityDirectoryApi` as a plugin with the same permission checks as the routes of AM, and register the permission `user_tenant_verify`. The plugin **MUST** pass the conformance suite of the contract. A name, an address or the ID of a user in an error or a log is not allowed.

**Implements**:
- `cpt-cf-user-groups-flow-identity-directory-users`
- `cpt-cf-user-groups-flow-identity-directory-groups`
- `cpt-cf-user-groups-flow-identity-directory-tenant`
- `cpt-cf-user-groups-algo-identity-directory-binding`

**Touches**:
- DB Table: `cpt-cf-user-groups-dbtable-user-groups`

## 6. Acceptance Criteria

- [ ] Both plugins pass the conformance suites of the Identity Resolver.
- [ ] A group that is being deleted is in the set of its members and has the state `deleting`. A group of another tenant is `absent`.
- [ ] In the mode `required` every group of the tenant is `role_assignable`, and in the mode `disabled` none is. During the switch to `disabled` the state of a group is an error.
- [ ] A failure of the database is an error, and never an empty set or `absent`.
- [ ] A reservation becomes an assignment only for a group that is `active` and `role_assignable`.
- [ ] A hidden user and an absent user look the same. A failed lookup is an error and not a shorter answer.
- [ ] The same user ID in two tenants gives two different users. A miss in the given tenant causes no lookup in another one.
- [ ] A call for 100 users makes at most 100 point reads and no tenant listing.
- [ ] The tenant check returns false only for a confirmed absence.
