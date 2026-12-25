---
description: "Behavior of direct user group membership in Account Management: adding, removing and looking up members with identity and delegation checks."
---

# Feature: Direct Membership

- [ ] `p1` - **ID**: `cpt-cf-user-groups-featstatus-direct-membership-implemented`

<!-- reference to DECOMPOSITION entry -->
- [ ] `p1` - `cpt-cf-user-groups-feature-direct-membership`

<!-- toc -->

- [1. Feature Context](#1-feature-context)
  - [1.1 Overview](#11-overview)
  - [1.2 Purpose](#12-purpose)
  - [1.3 Actors](#13-actors)
  - [1.4 References](#14-references)
- [2. Actor Flows (CDSL)](#2-actor-flows-cdsl)
  - [Add a Member](#add-a-member)
  - [Remove a Member](#remove-a-member)
  - [Look Up Links](#look-up-links)
- [3. Processes / Business Logic (CDSL)](#3-processes--business-logic-cdsl)
  - [Admission Snapshot](#admission-snapshot)
  - [Delegation Check](#delegation-check)
  - [Link Commit](#link-commit)
  - [Grant Mode at Startup](#grant-mode-at-startup)
  - [Labels](#labels)
- [4. States (CDSL)](#4-states-cdsl)
- [5. Definitions of Done](#5-definitions-of-done)
  - [Membership Changes](#membership-changes)
  - [Lookups](#lookups)
  - [Grant Guard Contract](#grant-guard-contract)
  - [Test Grant Authority](#test-grant-authority)
- [6. Acceptance Criteria](#6-acceptance-criteria)

<!-- /toc -->

## 1. Feature Context

### 1.1 Overview

An administrator adds users to a group and removes them. Before a link is written, AM confirms with the IdP that the user belongs to the tenant and asks the grant authority whether this administrator may hand out every role the group holds.

### 1.2 Purpose

Adding someone to a group that holds a role gives that person the role. Without these checks an administrator could grant a role they are not allowed to assign.

**Requirements**: `cpt-cf-user-groups-fr-eligibility`, `cpt-cf-user-groups-fr-delegation`, `cpt-cf-user-groups-nfr-point-reads`, `cpt-cf-user-groups-nfr-retry-safety`

**Principles**: `cpt-cf-user-groups-principle-one-writer`

### 1.3 Actors

| Actor | Role in Feature |
|-------|-----------------|
| `cpt-cf-user-groups-actor-manage` | Adds and removes members, looks up links |
| `cpt-cf-user-groups-actor-grant` | Assigns roles to groups. The rules live in the grant authority. |
| `cpt-cf-user-groups-actor-client` | Reads links through the SDK |

### 1.4 References

- **PRD**: [PRD.md](../PRD.md)
- **Design**: [DESIGN.md](../DESIGN.md), sections [grant authority boundary](../DESIGN.md#grant-authority-boundary), [identity provider](../DESIGN.md#identity-provider) and [concurrent changes](../DESIGN.md#concurrent-changes-and-retirement)
- **Dependencies**: `cpt-cf-user-groups-feature-group-management`, `cpt-cf-account-management-feature-idp-user-operations-contract`

## 2. Actor Flows (CDSL)

**Use cases**: `cpt-cf-user-groups-usecase-add-member`

### Add a Member

- [ ] `p1` - **ID**: `cpt-cf-user-groups-flow-direct-membership-add`

**Actor**: `cpt-cf-user-groups-actor-manage`

**Success Scenarios**:
- The link is created, or was already there. Both give 204 after the same checks, so the answer does not tell which it was.

**Error Scenarios**:
- `Idempotency-Key` is missing or malformed (400). Nothing is checked or written.
- The deployment does not use native groups (400 with `USER_GROUPS_DISABLED`). Neither the IdP nor the grant authority is asked.
- The user is absent, belongs to another tenant or is a service account. All give the same 404.
- The IdP record of the user cannot be verified, the IdP is unavailable or it has no point read.
- The grant authority refuses (403 with its reason) or cannot answer (503).
- The user is being deleted, the group is being deleted or it changed during the checks (409).
- The user already belongs to the maximum number of groups (429 with a quota subject).

**Steps**:
1. [ ] - `p1` - API: PUT /account-management/v1/tenants/{tenant_id}/user-groups/{group_id}/members/{user_id} with `Idempotency-Key`, **RETURN** 400 without it - `inst-add-request`
2. [ ] - `p1` - Authorize `add` on the membership type for the tenant and compile the caller's scope - `inst-add-authorize`
3. [ ] - `p1` - Resolve the tenant under that scope and require it to be active - `inst-add-tenant`
4. [ ] - `p1` - Look for a stored answer through `algo-group-management-replay` and **RETURN** it if found - `inst-add-replay`
5. [ ] - `p1` - **IF** `user_groups.enabled` is off **RETURN** 400 with `USER_GROUPS_DISABLED` - `inst-add-disabled`
6. [ ] - `p1` - Take the admission snapshot through `algo-direct-membership-snapshot` - `inst-add-snapshot`
7. [ ] - `p1` - Ask the IdP for the user with one point read, outside any transaction - `inst-add-verify-user`
8. [ ] - `p1` - Ask the grant authority through `algo-direct-membership-delegation`, outside any transaction - `inst-add-delegation`
9. [ ] - `p1` - Commit through `algo-direct-membership-commit` - `inst-add-commit`
10. [ ] - `p1` - **IF** the commit reports that the snapshot is out of date - `inst-add-if-stale`
    1. [ ] - `p1` - Start again from the snapshot once, then **RETURN** 409 - `inst-add-stale`
11. [ ] - `p1` - **RETURN** 204 - `inst-add-return`

### Remove a Member

- [ ] `p1` - **ID**: `cpt-cf-user-groups-flow-direct-membership-remove`

**Actor**: `cpt-cf-user-groups-actor-manage`

**Success Scenarios**:
- The link is gone after the call, whether or not it existed. The answer is 204.

**Error Scenarios**:
- The caller may not remove members, or the group is not visible.

**Steps**:
1. [ ] - `p1` - API: DELETE /account-management/v1/tenants/{tenant_id}/user-groups/{group_id}/members/{user_id} - `inst-remove-request`
2. [ ] - `p1` - Authorize `remove` on the membership type for the tenant and compile the caller's scope - `inst-remove-authorize`
3. [ ] - `p1` - Resolve the tenant under that scope and require it to be active - `inst-remove-tenant`
4. [ ] - `p1` - Open the tenant write transaction and look for a stored answer - `inst-remove-tx`
5. [ ] - `p1` - DB: SELECT user_groups (tenant, group, caller scope), also in state `deleting` - `inst-remove-group`
6. [ ] - `p1` - DB: DELETE user_group_memberships (tenant, group, user) - `inst-remove-delete`
7. [ ] - `p1` - DB: UPDATE user_groups (membership revision plus one), also when no link existed, so that an addition already in progress cannot commit - `inst-remove-revision`
8. [ ] - `p1` - Record audit intent and the replay answer, then commit - `inst-remove-commit`
9. [ ] - `p1` - **RETURN** 204 - `inst-remove-return`

Removal never asks the IdP or the grant authority. It works for a user who no longer exists, while either of them is down and while `user_groups.enabled` is off.

### Look Up Links

- [ ] `p1` - **ID**: `cpt-cf-user-groups-flow-direct-membership-lookup`

**Actor**: `cpt-cf-user-groups-actor-client`

**Success Scenarios**:
- A page of the members of one group, with an optional count.
- A page of links for 1 to 100 users, or for one group.

**Error Scenarios**:
- An empty user list or more than 100 users is refused. It never widens to the whole tenant.
- The caller may not list memberships.

**Steps**:
1. [ ] - `p1` - API: GET .../user-groups/{group_id}/members or GET .../user-group-memberships - `inst-lookup-request`
2. [ ] - `p1` - Authorize `list` on the membership type and compile the caller's scope for links and groups - `inst-lookup-authorize`
3. [ ] - `p1` - Resolve the tenant under that scope and require it to be active - `inst-lookup-tenant`
4. [ ] - `p1` - Remove duplicate user IDs and check the bounds and the cursor - `inst-lookup-bounds`
5. [ ] - `p1` - DB: SELECT user_group_memberships (tenant, user IDs or group, caller scope) ordered by user and then group, through the reverse index for user lookups - `inst-lookup-select`
6. [ ] - `p1` - **IF** a count was asked for, count with the same filter and scope - `inst-lookup-count`
7. [ ] - `p1` - Add user labels if the caller holds `user_list` and group names if the caller holds `user_group_read`, through `algo-direct-membership-labels` - `inst-lookup-labels`
8. [ ] - `p1` - **RETURN** the page with the next cursor - `inst-lookup-return`

## 3. Processes / Business Logic (CDSL)

### Admission Snapshot

- [ ] `p1` - **ID**: `cpt-cf-user-groups-algo-direct-membership-snapshot`

**Input**: Tenant, group, user, caller scope

**Output**: Membership revision, grant mode and deadline

**Steps**:
1. [ ] - `p1` - Read everything below in one read transaction on the primary - `inst-snap-open`
2. [ ] - `p1` - DB: SELECT user_groups (tenant, group, caller scope), refuse an absent group as not found and a `deleting` group as a conflict - `inst-snap-group`
3. [ ] - `p1` - DB: SELECT pending_user_deprovisions (tenant, user) and refuse with a conflict if a record exists - `inst-snap-retirement`
4. [ ] - `p1` - DB: SELECT user_group_grant_mode and fail as unavailable if it differs from the mode of this process - `inst-snap-mode`
5. [ ] - `p1` - Take the time from the database and set the deadline 60 seconds later - `inst-snap-deadline`
6. [ ] - `p1` - Release the connection and **RETURN** the snapshot - `inst-snap-return`

### Delegation Check

- [ ] `p1` - **ID**: `cpt-cf-user-groups-algo-direct-membership-delegation`

**Input**: Caller context, tenant, group, user, grant mode

**Output**: Allowed, refused with a reason, or unavailable

**Steps**:
1. [ ] - `p1` - **IF** the mode is `disabled` **RETURN** allowed without a call - `inst-deleg-disabled`
2. [ ] - `p1` - Call `check_member_addition` of the bound guard with the caller's context and a time limit - `inst-deleg-call`
3. [ ] - `p1` - **MATCH** the outcome - `inst-deleg-match`
   - [ ] - `p1` - **CASE** allowed: **RETURN** allowed - `inst-deleg-allowed`
   - [ ] - `p1` - **CASE** refused: **RETURN** refused with the guard's stable reason, keep its detail in the log only - `inst-deleg-refused`
   - [ ] - `p1` - **DEFAULT**: treat an error, a timeout and a panic as unavailable - `inst-deleg-unavailable`

### Link Commit

- [ ] `p1` - **ID**: `cpt-cf-user-groups-algo-direct-membership-commit`

**Input**: Snapshot, tenant, group, user

**Output**: Committed, replayed, out of date, or refused

**Steps**:
1. [ ] - `p1` - Open the tenant write transaction through `algo-group-management-tenant-write` - `inst-commit-tx`
2. [ ] - `p1` - Look for a stored answer through `algo-group-management-replay` a second time and **RETURN** replayed if found - `inst-commit-replay`
3. [ ] - `p1` - Take the database time after the lock is held, not the start time of the transaction, and report out of date past the deadline - `inst-commit-deadline`
4. [ ] - `p1` - Read the group, the retirement record and the grant mode again. Report out of date if the revision or the mode changed, and refuse if the group or the user is being deleted - `inst-commit-recheck`
5. [ ] - `p1` - **IF** the link exists, commit the replay answer and **RETURN** committed - `inst-commit-existing`
6. [ ] - `p1` - Count the user's groups in the tenant and refuse at the configured maximum - `inst-commit-capacity`
7. [ ] - `p1` - DB: INSERT user_group_memberships (tenant, group, user). Leave the membership revision as it is - `inst-commit-insert`
8. [ ] - `p1` - Record audit intent and the replay answer, then commit and **RETURN** committed - `inst-commit-return`

The second lookup is not a repetition of the first. A client that got no answer can send its request again while the first one is still being checked. When the first one is committed and the user is removed before the second one commits, only the stored answer keeps the second one from undoing the removal.

An addition only compares the revision, so two people can be added to one group at the same time and each needs one IdP call and one guard call.

### Grant Mode at Startup

- [ ] `p1` - **ID**: `cpt-cf-user-groups-algo-direct-membership-mode`

**Input**: Configured mode, admitted guard instances, stored mode

**Output**: Ready, or a startup failure that names the reason

**Steps**:
1. [ ] - `p1` - After every gear has finished `init`, resolve the guard instances admitted in this process - `inst-mode-resolve`
2. [ ] - `p1` - **IF** the mode is `required`, demand exactly one guard with a bound client and the policy `roster_independent` - `inst-mode-required`
3. [ ] - `p1` - **MATCH** the stored mode - `inst-mode-match`
   - [ ] - `p1` - **CASE** no row: store the configured mode - `inst-mode-first`
   - [ ] - `p1` - **CASE** same mode: continue - `inst-mode-same`
   - [ ] - `p1` - **CASE** `disabled` stored, `required` configured: store `required` - `inst-mode-enable`
   - [ ] - `p1` - **CASE** `required` stored, `disabled` configured: demand a bound guard that reports no blocking assignment for every group, then store `disabled` - `inst-mode-disable`
4. [ ] - `p1` - Change the row only if it still holds the mode that was read. If another process was faster, read the row again and continue if it holds the configured mode - `inst-mode-conditional`
5. [ ] - `p1` - **IF** any demand is not met, or another process stored a different mode, fail startup. Never fall back to `disabled` - `inst-mode-fail`

This check does not depend on `user_groups.enabled`, because a group can have members while the switch is off. Replicas that store or change the mode at the same moment all start if their modes are equal. A replica that lost the race for `disabled` has finished its own check before it tried the change.

### Labels

- [ ] `p1` - **ID**: `cpt-cf-user-groups-algo-direct-membership-labels`

**Input**: Caller, tenant, up to 100 user IDs

**Output**: The users that could be read, by ID

**Steps**:
1. [ ] - `p1` - Read each distinct user with the IdP point read, a bounded number at a time - `inst-label-read`
2. [ ] - `p1` - Leave a user without a label if the read finds nothing or fails. Keep the link in the page - `inst-label-missing`
3. [ ] - `p1` - **RETURN** the labels. They never decide whether a link exists - `inst-label-return`

## 4. States (CDSL)

None. A link exists or does not. Group and user states belong to `cpt-cf-user-groups-feature-retirement`.

## 5. Definitions of Done

### Membership Changes

- [ ] `p1` - **ID**: `cpt-cf-user-groups-dod-direct-membership-changes`

The system **MUST** add and remove one link per call with the checks above. An addition **MUST** carry an `Idempotency-Key`, and the SDK **MUST** take it as a mandatory argument. A removal may carry one. It **MUST NOT** hold a database connection during an IdP or guard call. It **MUST** store no name, profile or tenant binding of a user.

While `user_groups.enabled` is off, an addition **MUST** be refused as a failed precondition with the reason `USER_GROUPS_DISABLED`, unless it repeats a request that has a stored answer. Removals and lookups **MUST** keep working.

**Implements**:
- `cpt-cf-user-groups-flow-direct-membership-add`
- `cpt-cf-user-groups-flow-direct-membership-remove`
- `cpt-cf-user-groups-algo-direct-membership-snapshot`
- `cpt-cf-user-groups-algo-direct-membership-commit`

**Constraints**: `cpt-cf-user-groups-constraint-tenant-context`

**Touches**:
- API: `PUT, DELETE /account-management/v1/tenants/{tenant_id}/user-groups/{group_id}/members/{user_id}`
- DB Table: `cpt-cf-user-groups-dbtable-user-group-memberships`
- Entities: `UserGroupMembership`

### Lookups

- [ ] `p1` - **ID**: `cpt-cf-user-groups-dod-direct-membership-lookups`

The system **MUST** answer both lookup directions with pages of at most 100 rows. Links, counts and labels **MUST** follow the caller's visibility. A failed label **MUST NOT** remove or add a link.

**Implements**:
- `cpt-cf-user-groups-flow-direct-membership-lookup`
- `cpt-cf-user-groups-algo-direct-membership-labels`

**Touches**:
- API: `GET /account-management/v1/tenants/{tenant_id}/user-groups/{group_id}/members`
- API: `GET /account-management/v1/tenants/{tenant_id}/user-group-memberships`

### Grant Guard Contract

- [ ] `p1` - **ID**: `cpt-cf-user-groups-dod-direct-membership-guard`

The system **MUST** publish `UserGroupGrantGuard` in the AM SDK with `check_member_addition` and `has_blocking_assignments`, and a plugin type whose instance declares its assignment policy. The registration **MUST** follow the Resource Group guard pattern: publish before `init`, bind in `init`, resolve in `post_init`. A guard **MUST** treat a reservation as a blocking assignment.

**Implements**:
- `cpt-cf-user-groups-algo-direct-membership-delegation`
- `cpt-cf-user-groups-algo-direct-membership-mode`

**Constraints**: `cpt-cf-user-groups-constraint-deployment`

**Touches**:
- DB Table: `cpt-cf-user-groups-dbtable-user-group-grant-mode`

### Test Grant Authority

- [ ] `p1` - **ID**: `cpt-cf-user-groups-dod-direct-membership-test-authority`

The repository **MUST** contain a grant authority for tests that assigns roles to groups, reserves before it activates, can fail or stall on request and can declare either assignment policy.

**Implements**:
- `cpt-cf-user-groups-algo-direct-membership-delegation`

## 6. Acceptance Criteria

- [ ] Assigning a role before a user joins and after a user joined give the same decision for the same administrator. A race of the two never leaves a member with a role the administrator could not assign.
- [ ] Two users added to one group at the same time both end up in it. Each addition makes one IdP call and one guard call.
- [ ] A removal during a pending addition makes that addition fail or start again. The user is not in the group afterwards unless a new addition succeeds.
- [ ] An addition that takes longer than 60 seconds does not commit.
- [ ] A lost answer followed by a repeat of the same keyed request leaves one link. Within 24 hours a removal in between is not undone by that repeat. A request with a new key adds the user again.
- [ ] An addition without a key gives 400 and calls neither the IdP nor the grant authority.
- [ ] With the maximum of groups minus one, two concurrent additions of one user end with one success.
- [ ] Verification of a member makes one point request and no tenant listing at 9,999, 10,000 and 15,000 users.
- [ ] A service account, an absent user and a user of another tenant are refused alike. A record that cannot be verified is an error, not "absent".
- [ ] Startup fails without a guard, with two guards, with a missing policy and with a roster-dependent policy when the mode is `required`. It succeeds in both initialization orders.
- [ ] Two replicas with different modes cannot both add members. Switching to `disabled` with a live assignment fails startup.
- [ ] A removal succeeds while the IdP and the grant authority are down.
