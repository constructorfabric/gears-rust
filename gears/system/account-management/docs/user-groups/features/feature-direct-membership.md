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

- [x] `p1` - **ID**: `cpt-cf-user-groups-flow-direct-membership-add`

**Actor**: `cpt-cf-user-groups-actor-manage`

**Success Scenarios**:
- The link is created, or was already there. Both give 204 after the same checks, so the answer does not tell which it was.

**Error Scenarios**:
- `Idempotency-Key` is missing or malformed (400). Nothing is checked or written.
- The deployment does not use native groups (400 with `USER_GROUPS_DISABLED`). Neither the IdP nor the grant authority is asked.
- The user is absent, belongs to another tenant or is a service account. All give the same 404.
- The IdP record of the user cannot be verified, the IdP is unavailable or it has no point read.
- The grant authority refuses (403 with its reason) or cannot answer (503).
- The stored grant mode is not the mode of this process (503). Sending the request again to this process does not help.
- The user is being deleted or the group is being deleted (409).
- During the checks the same user was removed from the group, or a deletion of the group began and was blocked, or the checks took longer than the deadline (409 with `GROUP_CHANGED`). The answer is not stored, so the caller can send the same request with the same key again.
- The user already belongs to the maximum number of groups (429 with a quota subject).

**Steps**:
1. [x] - `p1` - API: PUT /account-management/v1/tenants/{tenant_id}/user-groups/{group_id}/members/{user_id} with `Idempotency-Key`, **RETURN** 400 without it - `inst-add-request`
2. [x] - `p1` - Authorize `add` on the membership type for the tenant and compile the caller's scope - `inst-add-authorize`
3. [x] - `p1` - Resolve the tenant under that scope and require it to be active - `inst-add-tenant`
4. [x] - `p1` - Look for a stored answer through `algo-group-management-replay` and **RETURN** it if found - `inst-add-replay`
5. [x] - `p1` - **IF** `user_groups.enabled` is off **RETURN** 400 with `USER_GROUPS_DISABLED` - `inst-add-disabled`
6. [x] - `p1` - Take the admission snapshot through `algo-direct-membership-snapshot` - `inst-add-snapshot`
7. [x] - `p1` - Ask the IdP for the user with one point read, outside any transaction - `inst-add-verify-user`
8. [x] - `p1` - Ask the grant authority through `algo-direct-membership-delegation`, outside any transaction - `inst-add-delegation`
9. [x] - `p1` - Commit through `algo-direct-membership-commit` - `inst-add-commit`
10. [x] - `p1` - **IF** the commit reports that the snapshot is out of date **RETURN** 409 with `GROUP_CHANGED` and do not store this answer - `inst-add-stale`
11. [x] - `p1` - **RETURN** 204 - `inst-add-return`

An addition runs once and never starts again by itself. Somebody can have removed the user during the checks and got a 204 for it. A confirmed removal must not be undone by a request that was sent before it, so only the caller can decide to add the user again.

### Remove a Member

- [x] `p1` - **ID**: `cpt-cf-user-groups-flow-direct-membership-remove`

**Actor**: `cpt-cf-user-groups-actor-manage`

**Success Scenarios**:
- The link is gone after the call, whether or not it existed. The answer is 204.

**Error Scenarios**:
- The caller may not remove members, or the group is not visible.

**Steps**:
1. [x] - `p1` - API: DELETE /account-management/v1/tenants/{tenant_id}/user-groups/{group_id}/members/{user_id} - `inst-remove-request`
2. [x] - `p1` - Authorize `remove` on the membership type for the tenant and compile the caller's scope - `inst-remove-authorize`
3. [x] - `p1` - Resolve the tenant under that scope and require it to be active - `inst-remove-tenant`
4. [x] - `p1` - Open the tenant write transaction and look for a stored answer - `inst-remove-tx`
5. [x] - `p1` - DB: SELECT user_groups (tenant, group, caller scope), also in state `deleting` - `inst-remove-group`
6. [x] - `p1` - DB: DELETE user_group_memberships (tenant, group, user) - `inst-remove-delete`
7. [x] - `p1` - DB: UPSERT user_group_removals (tenant, group, user, write revision of the tenant, database time), also when no link existed, so that an addition of this user already in progress cannot commit - `inst-remove-revision`
8. [x] - `p1` - Record the replay answer, and audit intent if a link was deleted, then commit. A removal without a link changes no membership and leaves no audit event, like a rename to the same name. A stored answer writes nothing - `inst-remove-commit`
9. [x] - `p1` - **RETURN** 204 - `inst-remove-return`

Removal never asks the IdP or the grant authority. It works for a user who no longer exists, while either of them is down and while `user_groups.enabled` is off. It ends every addition of the same user to the same group whose checks have begun, that is, which has its snapshot. It cannot end a request for which AM has checked nothing yet: such an addition counts as one that was sent after the removal.

Additions of other users go on. Otherwise somebody with nothing but the permission to remove could stop all additions to a group by removing users who are not in it, and a synchronization that adds and removes members at the same time would have to repeat its additions.

A row of `user_group_removals` stays for five minutes, by the clock of the database. No addition lives as long, because its deadline is 60 seconds after its snapshot by the same clock. The retention deletes older rows in batches. The row of a pair also goes with its group.

### Look Up Links

- [x] `p1` - **ID**: `cpt-cf-user-groups-flow-direct-membership-lookup`

**Actor**: `cpt-cf-user-groups-actor-client`

**Success Scenarios**:
- A page of the members of one group.
- A page of links for 1 to 100 users, or for one group.

**Error Scenarios**:
- An empty user list or more than 100 users is refused. It never widens to the whole tenant.
- The group that the caller asks for is absent or not visible to the caller. Both give the same 404 as a read of the group, and never an empty page.
- The caller may not list memberships.

**Steps**:
1. [x] - `p1` - API: GET .../user-groups/{group_id}/members or GET .../user-group-memberships - `inst-lookup-request`
2. [x] - `p1` - Authorize `list` on the membership type and compile the caller's scope for links and groups - `inst-lookup-authorize`
3. [x] - `p1` - Resolve the tenant under that scope and require it to be active - `inst-lookup-tenant`
4. [x] - `p1` - Remove duplicate user IDs and check the bounds and the cursor - `inst-lookup-bounds`
5. [x] - `p1` - **IF** one group was asked for, DB: SELECT user_groups (tenant, group, caller scope), also in state `deleting`, and **RETURN** 404 if no row is visible - `inst-lookup-group`
6. [x] - `p1` - DB: SELECT user_group_memberships (tenant, user IDs or group, caller scope) ordered by user and then group, through the reverse index for user lookups - `inst-lookup-select`
7. [x] - `p1` - Add user labels if the caller holds `user_list` and group names if the caller holds `user_group_read`, through `algo-direct-membership-labels` - `inst-lookup-labels`
8. [x] - `p1` - **RETURN** the page with the next cursor - `inst-lookup-return`

## 3. Processes / Business Logic (CDSL)

### Admission Snapshot

- [x] `p1` - **ID**: `cpt-cf-user-groups-algo-direct-membership-snapshot`

**Input**: Tenant, group, user, caller scope

**Output**: Membership revision, write revision of the tenant, grant mode and deadline

**Steps**:
1. [x] - `p1` - Read everything below in one read transaction on the primary - `inst-snap-open`
2. [x] - `p1` - DB: SELECT user_groups (tenant, group, caller scope), refuse an absent group as not found and a `deleting` group as a conflict - `inst-snap-group`
3. [x] - `p1` - DB: SELECT pending_user_deprovisions (tenant, user) and refuse with a conflict if a record exists - `inst-snap-retirement`
4. [x] - `p1` - DB: SELECT user_group_grant_mode. Fail as unavailable if it differs from the mode of this process or is not stored, and log both modes as an error - `inst-snap-mode`
5. [x] - `p1` - DB: SELECT user_group_write_state (tenant). The write revision is 0 when there is no row yet - `inst-snap-write-revision`
6. [x] - `p1` - Take the time from the database and set the deadline 60 seconds later - `inst-snap-deadline`
7. [x] - `p1` - Release the connection and **RETURN** the snapshot - `inst-snap-return`

### Delegation Check

- [x] `p1` - **ID**: `cpt-cf-user-groups-algo-direct-membership-delegation`

**Input**: Caller context, tenant, group, user, grant mode

**Output**: Allowed, refused with a reason, or unavailable

**Steps**:
1. [x] - `p1` - **IF** the mode is `disabled` **RETURN** allowed without a call - `inst-deleg-disabled`
2. [x] - `p1` - Call `check_member_addition` of the bound guard with the caller's context and a time limit - `inst-deleg-call`
3. [x] - `p1` - **MATCH** the outcome - `inst-deleg-match`
   - [x] - `p1` - **CASE** allowed: **RETURN** allowed - `inst-deleg-allowed`
   - [x] - `p1` - **CASE** refused: **RETURN** refused with the guard's stable reason, or with `REFUSED_BY_GRANT_AUTHORITY` if the reason does not have the documented form. Keep the detail in the log only - `inst-deleg-refused`
   - [x] - `p1` - **DEFAULT**: treat an error, a timeout and a panic as unavailable - `inst-deleg-unavailable`

### Link Commit

- [x] `p1` - **ID**: `cpt-cf-user-groups-algo-direct-membership-commit`

**Input**: Snapshot, tenant, group, user

**Output**: Committed, replayed, out of date, refused, or unavailable

**Steps**:
1. [x] - `p1` - Open the tenant write transaction through `algo-group-management-tenant-write` - `inst-commit-tx`
2. [x] - `p1` - Look for a stored answer through `algo-group-management-replay` a second time and **RETURN** replayed if found - `inst-commit-replay`
3. [x] - `p1` - Read the group and the retirement record again, and refuse if the group or the user is being deleted - `inst-commit-recheck`
4. [x] - `p1` - Read the grant mode again. **RETURN** unavailable if it differs from the mode of this process or is not stored, and log both modes as an error - `inst-commit-mode`
5. [x] - `p1` - Look for a removal of the user in user_group_removals (tenant, group, user), and only then take the database time. The retention deletes that row and the retirement record without a turn, each after the deadline of every addition that it concerns. With an earlier time the addition would miss a record that goes in between - `inst-commit-time`
6. [x] - `p1` - **IF** the time is past the deadline, the membership revision changed, or the removal has a higher revision than the write revision of the snapshot, **RETURN** out of date - `inst-commit-stale`
7. [x] - `p1` - **IF** the link exists, commit the replay answer and **RETURN** committed - `inst-commit-existing`
8. [x] - `p1` - Count the user's groups in the tenant and refuse at the configured maximum - `inst-commit-capacity`
9. [x] - `p1` - DB: INSERT user_group_memberships (tenant, group, user). Leave the membership revision as it is - `inst-commit-insert`
10. [x] - `p1` - Record audit intent and the replay answer, then commit and **RETURN** committed - `inst-commit-return`

The second lookup is not a repetition of the first. A client that got no answer can send its request again while the first one is still being checked. When the first one is committed before the second one, the second one gets the answer of the first. That holds also if the user was removed in between, and then the removal stays.

An addition changes neither the membership revision nor user_group_removals, so two people can be added to one group at the same time and each needs one IdP call and one guard call. The membership revision belongs to the state of the group. It advances when a deletion of the group begins, and that ends every addition in progress.

### Grant Mode at Startup

- [x] `p1` - **ID**: `cpt-cf-user-groups-algo-direct-membership-mode`

**Input**: Configured mode (`required` or `disabled`), admitted guard instances, stored mode (`required`, `closing` or `disabled`)

**Output**: Ready, or a startup failure that names the reason

**Steps**:
1. [x] - `p1` - After every gear has finished `init`, resolve the guard instances admitted in this process - `inst-mode-resolve`
2. [x] - `p1` - **IF** the mode is `required`, demand exactly one guard with a bound client and the policy `roster_independent` - `inst-mode-required`
3. [x] - `p1` - **MATCH** the stored mode - `inst-mode-match`
   - [x] - `p1` - **CASE** same mode: continue - `inst-mode-same`
   - [x] - `p1` - **CASE** `required` configured, any other mode or no row stored: store `required` - `inst-mode-enable`
   - [x] - `p1` - **CASE** `disabled` configured, no row stored and no group exists: store `disabled` - `inst-mode-first`
   - [x] - `p1` - **DEFAULT** `disabled` configured, and `required`, `closing` or no row stored: switch grants off with steps 4 to 7 - `inst-mode-disable`
4. [x] - `p1` - Demand a bound guard, then store `closing` unless it is stored already - `inst-mode-closing`
5. [x] - `p1` - Ask the guard about every group of every tenant, at most 8 at the same time, and log the number of groups after each page - `inst-mode-ask`
6. [x] - `p1` - **IF** a group has a blocking assignment, the check is not complete or the start is cancelled, change `closing` back to `required` and fail startup. If another process has changed the mode in the meantime, leave it and fail startup all the same. When one of several checking replicas is stopped, the others therefore fail their start with "another process stored another grant mode" and succeed at the next one - `inst-mode-reopen`
7. [x] - `p1` - Change `closing` to `disabled` - `inst-mode-disabled`
8. [x] - `p1` - Change the row only if nobody has changed it since it was read. The row has a revision for that, because `closing` can go away and come back. If another process was faster, read the row again and continue if it holds the configured mode, or with the check if it holds `closing` - `inst-mode-conditional`
9. [x] - `p1` - **IF** any demand is not met, or another process stored a different mode, fail startup. Never fall back to `disabled` - `inst-mode-fail`
10. [x] - `p1` - **IF** a guard is published and the mode is `disabled`, log a warning that nobody asks it - `inst-mode-unused`

This check does not depend on `user_groups.enabled`, because a group can have members while the switch is off. Replicas that store or change the mode at the same moment all start if their modes are equal. Several replicas can check the groups at the same time.

**Why `closing`.** The proof that no group has an assignment counts only if no assignment can follow it. While `closing` is stored it is the mode of no process, so every process refuses additions, and the grant authority cannot read the state of a group and activates no reservation. An assignment that was reserved earlier is found by the check, because the guard reports reservations too. An assignment that is reserved later never becomes active. So the replicas need not stop at the same time for the switch. During the check every replica refuses additions, and after it each one that still runs with the old mode, until the last one is restarted.

A start that is cancelled during the check still has a few seconds to change the mode back. If it is cancelled while it stores `closing` and the database does not answer in time, nobody knows whether `closing` is stored, and the log says so. A process that dies during the check leaves `closing`. Additions stay refused until the next start, with either mode, settles it. One replica is enough for that, also when all of them have the same setting already.

While `closing` is stored a restart would disturb the switch. So the log line about it says that a switch is in progress, and to restart a replica only if none is starting.

### Labels

- [x] `p1` - **ID**: `cpt-cf-user-groups-algo-direct-membership-labels`

**Input**: Caller, tenant, up to 100 user IDs and up to 100 group IDs

**Output**: The users and the names of groups that could be read in time, by ID

**Steps**:
1. [x] - `p1` - Start one time budget of two seconds for all labels of the page. It covers the policy checks and the tenant lookup too, and users and groups are read at the same time - `inst-label-budget`
2. [x] - `p1` - Ask the policy whether the caller may list users and read groups. Without the permission leave out these labels. That is no failure - `inst-label-authorize`
3. [x] - `p1` - Read each distinct user with the IdP point read, a bounded number at a time, until the budget is used up - `inst-label-read`
4. [x] - `p1` - **IF** the IdP answers that it is unavailable or has no point read, start no further read for this page - `inst-label-stop`
5. [x] - `p1` - DB: SELECT user_groups (tenant, group IDs, caller scope) within the same budget - `inst-label-groups`
6. [x] - `p1` - Leave a user or a group without a label if the read finds nothing, fails or is not finished in time. A record that is absent or cannot be verified affects only its own label. Keep the link in the page - `inst-label-missing`
7. [x] - `p1` - **IF** labels are missing because of a failure, write one log line for the users of the page and one for its groups, with the number of missing labels and the kind of the failure, without a user ID or a name. A failed policy check, tenant lookup or database read is such a failure too - `inst-label-log`
8. [x] - `p1` - **RETURN** the labels. They never decide whether a link exists - `inst-label-return`

Without the budget an IdP or a policy service that accepts connections and does not answer would make the lookup fail, although AM has every link.

## 4. States (CDSL)

None. A link exists or does not. Group and user states belong to `cpt-cf-user-groups-feature-retirement`.

## 5. Definitions of Done

### Membership Changes

- [x] `p1` - **ID**: `cpt-cf-user-groups-dod-direct-membership-changes`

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
- DB Table: `cpt-cf-user-groups-dbtable-user-group-memberships`, `cpt-cf-user-groups-dbtable-user-group-removals`
- Entities: `UserGroupMembership`

### Lookups

- [x] `p1` - **ID**: `cpt-cf-user-groups-dod-direct-membership-lookups`

The system **MUST** answer both lookup directions with pages of at most 100 rows. Links and labels **MUST** follow the caller's visibility. A failed label **MUST NOT** remove or add a link. The names of the users and of the groups of a page **MUST NOT** delay it by more than two seconds together, including the policy checks for them.

**Implements**:
- `cpt-cf-user-groups-flow-direct-membership-lookup`
- `cpt-cf-user-groups-algo-direct-membership-labels`

**Touches**:
- API: `GET /account-management/v1/tenants/{tenant_id}/user-groups/{group_id}/members`
- API: `GET /account-management/v1/tenants/{tenant_id}/user-group-memberships`

### Grant Guard Contract

- [x] `p1` - **ID**: `cpt-cf-user-groups-dod-direct-membership-guard`

The system **MUST** publish `UserGroupGrantGuard` in the AM SDK with `check_member_addition` and `has_blocking_assignments`, and a plugin type whose instance declares its assignment policy. The registration **MUST** follow the Resource Group guard pattern: publish before `init`, bind in `init`, resolve in `post_init`. A guard **MUST** treat a reservation as a blocking assignment.

The reason of a refusal goes to the client and into the audit. AM **MUST** pass it on only if it is an `UPPER_SNAKE` token that starts with a letter, has at most 64 characters and is no reason of AM itself. In place of any other text it **MUST** send `REFUSED_BY_GRANT_AUTHORITY` and log an error without the text.

**Implements**:
- `cpt-cf-user-groups-algo-direct-membership-delegation`
- `cpt-cf-user-groups-algo-direct-membership-mode`

**Constraints**: `cpt-cf-user-groups-constraint-deployment`

**Touches**:
- DB Table: `cpt-cf-user-groups-dbtable-user-group-grant-mode`

### Test Grant Authority

- [x] `p1` - **ID**: `cpt-cf-user-groups-dod-direct-membership-test-authority`

The repository **MUST** contain a grant authority for tests that assigns roles to groups, reserves before it activates, asks the Identity Resolver for the state of the group before it activates, can fail or stall on request and can declare either assignment policy.

**Implements**:
- `cpt-cf-user-groups-algo-direct-membership-delegation`

## 6. Acceptance Criteria

- [x] Assigning a role before a user joins and after a user joined give the same decision for the same administrator. A race of the two never leaves a member with a role the administrator could not assign.
- [x] Two users added to one group at the same time both end up in it. Each addition makes one IdP call and one guard call.
- [x] A removal of the same user during the checks of an addition makes that addition fail with 409 `GROUP_CHANGED`, also if the user was a member before and if the removal found no link. The user is not in the group afterwards unless a new request adds the user. That request may have the same key.
- [x] Removals of other users during the checks of an addition, members or not, do not disturb it. Neither does a removal of the same user from another group, or one from before the snapshot.
- [x] A removal is forgotten after five minutes and with its group.
- [x] An addition that takes longer than 60 seconds does not commit.
- [x] A lost answer followed by a repeat of the same keyed request leaves one link. Within 24 hours a removal in between is not undone by that repeat. A request with a new key adds the user again.
- [x] An addition without a key gives 400 and calls neither the IdP nor the grant authority.
- [x] With the maximum of groups minus one, two concurrent additions of one user end with one success.
- [x] Verification of a member makes one point request and no tenant listing at 9,999, 10,000 and 15,000 users.
- [x] A service account, an absent user and a user of another tenant are refused alike. A record that cannot be verified is an error, not "absent".
- [x] Startup fails without a guard, with two guards, with a missing policy and with a roster-dependent policy when the mode is `required`. It succeeds in both initialization orders.
- [x] Two replicas with different modes cannot both add members. Switching to `disabled` with a live assignment fails startup, and `required` stays.
- [x] An assignment that is reserved before the switch to `disabled` begins stops the switch. One that is reserved later never becomes active. While the switch runs no replica adds a member.
- [x] A removal succeeds while the IdP and the grant authority are down.
