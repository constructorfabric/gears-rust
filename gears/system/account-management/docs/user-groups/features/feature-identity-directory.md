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
- The plugin for a viewer gives the names of users and groups, and says whether a user belongs to a tenant. It leaves out what this viewer may not see.

### 1.2 Purpose

Authorization needs every group of a user. A gear that shows who made a change needs names, but only those that the viewer may see. Both ask one gear, and neither depends on AM. A deployment with another source of users and groups has another plugin, and the callers stay as they are.

Both plugins are built. The reader behind the first one is described in [Trusted Reads](feature-trusted-reads.md). The second one asks the policy for each question. It reads the users from the IdP and the groups from the database of AM, and it stores nothing.

**Requirements**: `cpt-cf-user-groups-fr-viewer-names`. Also `cpt-cf-user-groups-fr-trusted-reads`, which `cpt-cf-user-groups-feature-trusted-reads` covers. This feature gives it its outer contract.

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

- [x] `p1` - **ID**: `cpt-cf-user-groups-flow-identity-directory-facts`

**Actor**: `cpt-cf-user-groups-actor-authz`

**Success Scenarios**:
- `get_direct_group_ids` gives all direct groups of the user in their home tenant, including groups in state `deleting`.
- `get_group_state` gives `active` or `deleting` for a group of the tenant, and `absent` when the tenant has no such group. It also gives the mark `role_assignable`.

**Error Scenarios**:
- The reader has no complete answer, for the reasons in `flow-trusted-reads-load`.
- The stored grant mode differs from the mode of this process, or none is stored. Only `get_group_state` depends on it.

**Steps**:
1. [x] - `p1` - The Identity Resolver calls the plugin on the platform plane. The plugin does not look at the caller - `inst-facts-call`
2. [x] - `p1` - **IF** the groups of a user are asked for, **RETURN** the answer of `flow-trusted-reads-load` - `inst-facts-groups`
3. [x] - `p1` - Read the group with `flow-trusted-reads-state` - `inst-facts-state`
4. [x] - `p1` - **IF** the stored mode is not the mode of this process **RETURN** an error, also while `closing` is stored - `inst-facts-mode`
5. [x] - `p1` - **RETURN** `absent` without the mark if the tenant has no such group - `inst-facts-absent`
6. [x] - `p1` - **RETURN** the stored state. The mark is set in the mode `required` and not in the mode `disabled`, and the state does not change it - `inst-facts-return`

**Errors.** `ServiceUnavailable` stands for what ends without a change of the code or of the data: no database, a read that took too long, and a grant mode that is not accepted yet or not the stored one. Everything else is `Internal`. No error has the ID of a user.

**What the mark means.** AM asks the grant authority before it adds a member to this group. So a role of the group reaches nobody whom the editor could not give it to. The mark does not allow an assignment.

**What the grant authority does with the answer.** It stores an inert reservation first and then asks. Only a group that is `active` and `role_assignable` lets it activate the reservation. For every other state it cancels the reservation. After an error the reservation stays inert, and nobody gets the role.

Existing grants never depend on `get_group_state`. A group in state `deleting` still gives its roles to its members.

### Resolve Users

- [x] `p2` - **ID**: `cpt-cf-user-groups-flow-identity-directory-users`

**Actor**: `cpt-cf-user-groups-actor-client`

**Success Scenarios**:
- `get_users` gives the users of one tenant with the given IDs. User name, first name, last name, display name and e-mail address are returned as the IdP gives them, each on its own.
- A user whom the IdP does not know in this tenant is left out.

**Error Scenarios**:
- The viewer may not list users of the tenant. An unknown tenant gives the same refusal.
- A read failed. The whole call fails, because a missing user means that there is no such user.

**Steps**:
1. [x] - `p2` - Authorize `list` on users of that tenant for the viewer and resolve the tenant. **IF** the policy refuses or there is no such active tenant **RETURN** the refusal - `inst-users-authorize`
2. [x] - `p2` - Read each user with the IdP point read, at most eight at a time and within the time limit for the whole call - `inst-users-read`
3. [x] - `p2` - **IF** any read fails with something other than "not found" **RETURN** an error at once, and drop the reads that still run - `inst-users-failure`
4. [x] - `p2` - **RETURN** the users that were found. Leave a name empty that the IdP does not have, and never build it from another one - `inst-users-return`

**No single user can be hidden.** AM has one permission for all users of a tenant, here as on its routes. A viewer who has it sees each of them, and one who does not is refused. The contract allows that, and its conformance suite has a form for it.

**The display name** is the one of the IdP plugin. The SDK of AM tells every IdP plugin to derive it from what the IdP has. The plugin for Keycloak, for example, joins the first and the last name. AM cannot tell such a name from another one.

### Resolve Groups

- [x] `p2` - **ID**: `cpt-cf-user-groups-flow-identity-directory-groups`

**Actor**: `cpt-cf-user-groups-actor-client`

**Success Scenarios**:
- `get_groups` gives the visible groups among the given IDs of one tenant, with their names. A group that is being deleted has a name too.

**Error Scenarios**:
- The viewer may not read groups of the tenant, or the tenant is unknown. Both give the same refusal.
- The read failed.

**Steps**:
1. [x] - `p2` - Authorize `read` on user groups of the tenant for the viewer, compile the scope and resolve the tenant. **IF** the policy refuses or there is no such active tenant **RETURN** the refusal. Without a look at the tenant an unknown one would be an empty answer for a viewer whose scope covers several tenants - `inst-groups-authorize`
2. [x] - `p2` - DB: SELECT user_groups (tenant, IDs, scope of the viewer) in one statement - `inst-groups-select`
3. [x] - `p2` - **RETURN** the groups, without a sign of hidden and absent ones - `inst-groups-return`

### Check a User's Tenant

- [x] `p2` - **ID**: `cpt-cf-user-groups-flow-identity-directory-tenant`

**Actor**: `cpt-cf-user-groups-actor-client`

**Success Scenarios**:
- `is_user_in_tenant` is true when the IdP confirms the user in the tenant now, and false when the IdP reports no such user there.

**Error Scenarios**:
- The viewer lacks `user_tenant_verify`. The refusal is the same whether or not the user exists.
- The IdP is unavailable, has no point read or holds a record that it cannot verify.

**Steps**:
1. [x] - `p2` - Require the permission `user_tenant_verify` for the given tenant and resolve the tenant, before anything is read about the user. It is a permission of its own, because the answer says whether a person exists - `inst-tenant-authorize`
2. [x] - `p2` - Read the user with the IdP point read, without any cache - `inst-tenant-read`
3. [x] - `p2` - **RETURN** true or false for the two certain answers and an error for every other one - `inst-tenant-return`

The rest holds for all three questions of a viewer.

**One refusal.** A viewer without the permission, a tenant outside of their scope, an unknown tenant and one that is not active all give the same `PermissionDenied` with the same text. Otherwise the error would say which tenants there are.

**Errors.** `ServiceUnavailable` stands for what can end by itself: the policy, the IdP, the types registry or the database does not answer, or the time is up. `Unauthenticated` says that the types registry does not accept the credential of the viewer. AM asks it with that credential for the type of the tenant, so only questions about users can end this way. The policy and the IdP do not tell a refused credential of the viewer apart, so no error of theirs becomes `Unauthenticated`. Everything else is `Internal`, for example an IdP without a point read or a database error that AM cannot classify. AM puts no name, no address and no ID of a user into an error.

**Time.** AM ends a question after four seconds, the policy and the tenant included. That is below `plugin_timeout_ms` of the Identity Resolver, 5 seconds by default, so AM can say why there is no answer. If the other setting is below four seconds, the resolver gives up first and AM logs nothing. For 100 users there are 13 rounds of point reads, so one read may take 300 milliseconds on average.

**Log.** A question that fails leaves one line of this service, with the question, the tenant, the number of IDs, the kind of the failure and the reason. It is a warning for `ServiceUnavailable` and an error for `Internal`. Nothing about a user is in it. The layers below can write lines of their own, for example about the database (`am.db`) or the type of the tenant (`am.tenant.resolve`). A refusal leaves no line of this service and does not count in `am_cross_tenant_denial_total`: a viewer without a right is normal use here.

**Metrics.** AM does not count these questions, only each read of a user at the IdP, in `am_dependency_health_total` with `target="idp"` and `op="get_user"`. The Identity Resolver counts each one in `identity_resolver_operation` with its outcome: `answered`, `denied` for a refusal, `viewer_unauthenticated`, `plugin_unavailable`, `plugin_error` for `Internal`, and `plugin_timeout` if the resolver gave up before AM.

**No circle.** AM asks the policy, the types registry and the IdP. None of them may ask `IdentityDirectoryApi`, because it would wait for itself. The policy may ask for complete facts: the first plugin does not ask the policy.

## 3. Processes / Business Logic (CDSL)

### Plugin Registration

- [x] `p1` - **ID**: `cpt-cf-user-groups-algo-identity-directory-binding`

**Input**: AM configuration and the plugin instances that the runtime has admitted

**Output**: Bound plugins of AM, or none if the deployment has another provider

**Steps**:
1. [x] - `p1` - **IF** `identity_plugin.enabled` makes AM a provider in this deployment, publish an instance for each plugin with the manifest of AM - `inst-bind-publish`
2. [x] - `p1` - During `init` bind the plugins to the admitted instances, and resolve neither the Identity Resolver nor authorization - `inst-bind-init`
3. [x] - `p1` - Answer `get_direct_group_ids` and `get_group_state` only after the grant mode check of `algo-direct-membership-mode` has passed. Until then **RETURN** an error - `inst-bind-ready`

The Identity Resolver selects the provider of the deployment. Authorization has one source of groups and never a mix of two.

The section `identity_plugin` holds for both plugins. `enabled` is off by default, and then AM publishes nothing. `vendor` must be the one that the Identity Resolver is configured with. The resolver can take the two contracts from two providers: its setting `directory.vendor` selects the one for a viewer. `priority` is 50 by default, so AM is selected before the static plugin (100). The plugins work only where the gear of the Identity Resolver runs in the process of AM. AM starts without that gear too, and then nobody asks them.

`user_groups.enabled` stops only new groups and new members, and the existing links go on counting. So `identity_plugin.enabled` must stay on as long as groups of AM give access. Without it the Identity Resolver selects another provider, or it has none, and then every question to it is an error. Either way nobody has access through a group of AM any more. AM logs a warning at startup if it is off while `user_groups.enabled` is on or the grant mode is `required`.

At startup AM needs the GTS types of the plugins in the types registry. A registry in the same process has them from the beginning. One in another process gets them from the gear of the Identity Resolver. AM waits for that, and does not start without them. It waits two minutes, or as long as `gts_publication.timeout` says, which can be up to ten minutes.

## 4. States (CDSL)

None. The plugins store nothing and keep no cache.

## 5. Definitions of Done

### Plugin for Complete Facts

- [x] `p1` - **ID**: `cpt-cf-user-groups-dod-identity-directory-facts`

The system **MUST** answer `IdentityResolverApi` as a plugin with the reader of `cpt-cf-user-groups-feature-trusted-reads`. What that reader guarantees **MUST** stay: one statement on the primary for each question, a time limit, no call to a policy check, the IdP or Resource Group, and never a shortened answer. The plugin **MUST** pass the conformance suite of the contract. AM **MUST NOT** publish a contract of its own for these reads.

**Implements**:
- `cpt-cf-user-groups-flow-identity-directory-facts`
- `cpt-cf-user-groups-algo-identity-directory-binding`

**Touches**:
- DB Table: `cpt-cf-user-groups-dbtable-user-group-memberships`, `cpt-cf-user-groups-dbtable-user-groups`, `cpt-cf-user-groups-dbtable-user-group-grant-mode`

### Plugin for a Viewer

- [x] `p2` - **ID**: `cpt-cf-user-groups-dod-identity-directory-names`

The system **MUST** answer `IdentityDirectoryApi` as a plugin with the same permission checks as the routes of AM, and register the permission `user_tenant_verify`. The plugin **MUST** pass the conformance suite of the contract. AM puts no name, no address and no ID of a user into an error or into a log line of its own. What an IdP plugin writes into its log is not part of this.

**Implements**:
- `cpt-cf-user-groups-flow-identity-directory-users`
- `cpt-cf-user-groups-flow-identity-directory-groups`
- `cpt-cf-user-groups-flow-identity-directory-tenant`
- `cpt-cf-user-groups-algo-identity-directory-binding`

**Touches**:
- DB Table: `cpt-cf-user-groups-dbtable-user-groups`

## 6. Acceptance Criteria

- [x] The plugin for complete facts passes the conformance suite of the Identity Resolver in both grant modes.
- [x] The plugin for a viewer passes the conformance suite of its contract, in the form for a provider with one permission for all users of a tenant.
- [x] A group that is being deleted is in the set of its members and has the state `deleting`. A group of another tenant is `absent`.
- [x] In the mode `required` every group of the tenant is `role_assignable`, and in the mode `disabled` none is. During the switch to `disabled` the state of a group is an error.
- [x] A failure of the database is an error, and never an empty set or `absent`.
- [x] A reservation becomes an assignment only for a group that is `active` and `role_assignable`.
- [x] A hidden group and an absent group look the same. A failed lookup is an error and not a shorter answer.
- [x] An unknown tenant, one that is not active and one that the viewer may not see give the same refusal.
- [x] The same user ID in two tenants gives two different users. A miss in the given tenant causes no lookup in another one.
- [x] A call for 100 users makes at most 100 point reads and no tenant listing.
- [x] The tenant check returns false only for a confirmed absence, and its refusal comes before anybody looks for the user.
