---
description: "Behavior of removing user groups and users in Account Management without cutting live access or leaving links behind."
---

# Feature: Retirement

- [ ] `p1` - **ID**: `cpt-cf-user-groups-featstatus-retirement-implemented`

<!-- reference to DECOMPOSITION entry -->
- [ ] `p1` - `cpt-cf-user-groups-feature-retirement`

<!-- toc -->

- [1. Feature Context](#1-feature-context)
  - [1.1 Overview](#11-overview)
  - [1.2 Purpose](#12-purpose)
  - [1.3 Actors](#13-actors)
  - [1.4 References](#14-references)
- [2. Actor Flows (CDSL)](#2-actor-flows-cdsl)
  - [Delete a Group](#delete-a-group)
  - [Follow a Group Deletion](#follow-a-group-deletion)
  - [Delete a User](#delete-a-user)
- [3. Processes / Business Logic (CDSL)](#3-processes--business-logic-cdsl)
  - [Finish a Group Deletion](#finish-a-group-deletion)
  - [Recover Group Deletions](#recover-group-deletions)
  - [Apply the Outcome of a User Deletion](#apply-the-outcome-of-a-user-deletion)
  - [Periodic Sweep](#periodic-sweep)
- [4. States (CDSL)](#4-states-cdsl)
  - [Group State Machine](#group-state-machine)
  - [User Deletion State Machine](#user-deletion-state-machine)
- [5. Definitions of Done](#5-definitions-of-done)
  - [Group Deletion](#group-deletion)
  - [User Deletion](#user-deletion)
  - [Sweep and Reporting](#sweep-and-reporting)
- [6. Acceptance Criteria](#6-acceptance-criteria)

<!-- /toc -->

## 1. Feature Context

### 1.1 Overview

An administrator deletes a group only when nothing depends on it. Members keep their access while AM is still checking. When a user is deleted, AM removes the user's links after the IdP confirms the removal. Both operations survive a lost answer and a restart.

### 1.2 Purpose

A deletion that stops halfway can take access from people who should keep it, or leave links that later give access to the wrong person.

**Requirements**: `cpt-cf-user-groups-fr-retirement`

**Principles**: `cpt-cf-user-groups-principle-one-writer`

### 1.3 Actors

| Actor | Role in Feature |
|-------|-----------------|
| `cpt-cf-user-groups-actor-manage` | Deletes groups and users, follows the outcome |
| `cpt-cf-user-groups-actor-audit` | Finds deletions that did not finish and links without a user |
| `cpt-cf-user-groups-actor-member` | Keeps access until a deletion is confirmed |

### 1.4 References

- **PRD**: [PRD.md](../PRD.md)
- **Design**: [DESIGN.md](../DESIGN.md), sections [pending deletion](../DESIGN.md#am-management-api) and [concurrent changes and retirement](../DESIGN.md#concurrent-changes-and-retirement)
- **Dependencies**: `cpt-cf-user-groups-feature-direct-membership`, `cpt-cf-user-groups-feature-trusted-reads`

## 2. Actor Flows (CDSL)

### Delete a Group

- [ ] `p1` - **ID**: `cpt-cf-user-groups-flow-retirement-delete-group`

**Actor**: `cpt-cf-user-groups-actor-manage`

**Success Scenarios**:
- Nothing depends on the group. It is deleted with its links and the answer is 204.
- The check needs more time. The answer is 202 with the address of the outcome and `Retry-After`.

**Error Scenarios**:
- The group has a role or a pending role reservation (409). It returns to `active`.
- `If-Match` is missing (428) or stale (412).

**Steps**:
1. [ ] - `p1` - API: DELETE /account-management/v1/tenants/{tenant_id}/user-groups/{group_id} with `If-Match` - `inst-delg-request`
2. [ ] - `p1` - Authorize `delete` for the tenant and compile the caller's scope - `inst-delg-authorize`
3. [ ] - `p1` - Open the tenant write transaction and look for a stored answer - `inst-delg-tx`
4. [ ] - `p1` - DB: SELECT user_groups (tenant, group, caller scope), **RETURN** 404 if no row is visible and 412 if the version differs - `inst-delg-load`
5. [ ] - `p1` - **IF** the group is already `deleting` **RETURN** 202 with the address of the running deletion - `inst-delg-running`
6. [ ] - `p1` - DB: UPDATE user_groups (state `deleting`, version plus one, membership revision plus one) - `inst-delg-mark`
7. [ ] - `p1` - DB: INSERT user_group_operations (pending deletion of this group) in the same transaction, then commit. The row is the queue for `algo-retirement-recover-group` - `inst-delg-record`
8. [ ] - `p1` - Try to finish through `algo-retirement-finish-group` within the time left for the request - `inst-delg-finish`
9. [ ] - `p1` - **RETURN** 204 when deleted, 409 when blocked and 202 when undecided. Store the 2xx answer for replay - `inst-delg-return`

### Follow a Group Deletion

- [ ] `p1` - **ID**: `cpt-cf-user-groups-flow-retirement-outcome`

**Actor**: `cpt-cf-user-groups-actor-manage`

**Success Scenarios**:
- The answer names the group and the outcome `pending`, `blocked` or `deleted`, also after the group is gone.

**Error Scenarios**:
- The operation is unknown, belongs to another tenant, is outside the caller's scope or ended more than 24 hours ago. All give 404.

**Steps**:
1. [ ] - `p1` - API: GET /account-management/v1/tenants/{tenant_id}/user-group-deletions/{operation_id} - `inst-outcome-request`
2. [ ] - `p1` - Authorize `delete` for the tenant and test the stored target against the compiled scope - `inst-outcome-authorize`
3. [ ] - `p1` - DB: SELECT user_group_operations (tenant, operation) - `inst-outcome-select`
4. [ ] - `p1` - **RETURN** the group ID, the outcome and, when blocked, a public reason that names no role - `inst-outcome-return`

### Delete a User

- [ ] `p1` - **ID**: `cpt-cf-user-groups-flow-retirement-delete-user`

**Actor**: `cpt-cf-user-groups-actor-manage`

**Success Scenarios**:
- The IdP removes the user, AM removes the links, the existing cleanup and the hooks run, and the answer is 204.
- A repeated call finishes a deletion that stopped earlier.

**Error Scenarios**:
- The IdP refuses. The links stay and the user can be added to groups again.
- The outcome of the IdP call is unknown. The links stay, additions are refused and removals still work. The answer is an error that says so. The caller can repeat the request. If nobody does, AM finds out whether the user still exists and never deletes the user on its own.

**Steps**:
1. [ ] - `p1` - API: DELETE /account-management/v1/tenants/{tenant_id}/users/{user_id} - `inst-delu-request`
2. [ ] - `p1` - Authorize, resolve the tenant and ask the IdP for the user as today - `inst-delu-admit`
3. [ ] - `p1` - **IF** the IdP has the user, in the tenant write transaction DB: UPSERT pending_user_deprovisions (tenant, user, pending) with a new attempt ID. **IF** the user is absent, continue an unfinished deletion with the confirmed outcome and without another call, or **RETURN** 204 if there is none - `inst-delu-record`
4. [ ] - `p1` - Ask the IdP to delete the user, outside any transaction - `inst-delu-idp`
5. [ ] - `p1` - Apply the outcome through `algo-retirement-user-outcome` - `inst-delu-outcome`
6. [ ] - `p1` - **IF** the removal is confirmed, run the existing Resource Group cleanup and then the lifecycle hooks - `inst-delu-hooks`
7. [ ] - `p1` - DB: UPDATE pending_user_deprovisions (confirmed to completed) after every hook has succeeded - `inst-delu-complete`
8. [ ] - `p1` - **RETURN** 204, or the error of the step that failed - `inst-delu-return`

## 3. Processes / Business Logic (CDSL)

### Finish a Group Deletion

- [ ] `p1` - **ID**: `cpt-cf-user-groups-algo-retirement-finish-group`

**Input**: Operation ID

**Output**: Deleted, blocked or undecided

**Steps**:
1. [ ] - `p1` - Load the pending operation. **RETURN** its outcome if it already ended - `inst-fin-load`
2. [ ] - `p1` - **IF** the grant mode is `required`, ask `has_blocking_assignments` outside any transaction - `inst-fin-guard`
3. [ ] - `p1` - **IF** the guard fails or does not answer in time **RETURN** undecided and leave the operation pending - `inst-fin-undecided`
4. [ ] - `p1` - Open the tenant write transaction. Require the same pending operation, a group in state `deleting` and a stored grant mode that is the mode of this process. Otherwise **RETURN** undecided or the outcome that is already stored - `inst-fin-tx`
5. [ ] - `p1` - **IF** the guard reported an assignment - `inst-fin-if-blocked`
   1. [ ] - `p1` - DB: UPDATE user_groups (state `active`, version plus one) and the operation (blocked, public reason) - `inst-fin-restore`
   2. [ ] - `p1` - Record audit intent, commit and **RETURN** blocked - `inst-fin-blocked`
6. [ ] - `p1` - DB: DELETE user_group_memberships and user_groups (tenant, group) and UPDATE the operation (deleted) - `inst-fin-delete`
7. [ ] - `p1` - Record audit intent, commit and **RETURN** deleted - `inst-fin-return`

A worker whose operation has already ended changes nothing. The stored mode counts because a process that still runs `disabled` does not ask the grant authority, while another one may already have accepted `required`.

### Recover Group Deletions

- [ ] `p1` - **ID**: `cpt-cf-user-groups-algo-retirement-recover-group`

**Input**: Pending group deletions, database time, batch limit

**Output**: Finished operations, or a later attempt

**Steps**:
1. [ ] - `p1` - Take the pending deletions in the periodic sweep, oldest first, those that failed last after the others - `inst-rec-select`
2. [ ] - `p1` - Run `algo-retirement-finish-group` for each of them - `inst-rec-run`
3. [ ] - `p1` - **IF** the result is undecided, keep the group `deleting` and try again in a later pass. Never give up - `inst-rec-retry`

The stored operation is the only queue. A message in an outbox would be a second one that can end as a dead letter while the group stays `deleting`.

### Apply the Outcome of a User Deletion

- [ ] `p1` - **ID**: `cpt-cf-user-groups-algo-retirement-user-outcome`

**Input**: Tenant, user, attempt ID, IdP outcome

**Output**: Next phase of the pending record

**Steps**:
1. [ ] - `p1` - Open the tenant write transaction - `inst-out-tx`
2. [ ] - `p1` - **MATCH** the outcome - `inst-out-case`
   - [ ] - `p1` - **CASE** refused with nothing deleted: DB: DELETE the record if it is pending and holds this attempt ID, keep the links - `inst-out-refused`
   - [ ] - `p1` - **CASE** unknown: keep the record pending - `inst-out-unknown`
   - [ ] - `p1` - **CASE** confirmed: DB: DELETE user_group_memberships (tenant, user) through the reverse index, advance the membership revision of each touched group and UPSERT the record (confirmed, first time of confirmation), whatever attempt it holds - `inst-out-confirmed`
3. [ ] - `p1` - Record audit intent for each removed link, with actor `system` when no request is behind the change, then commit - `inst-out-commit`

Only a refusal compares the attempt. A refusal says something about one attempt, and a later one can still succeed. A confirmation is true for every attempt, because a user who is gone does not come back under the same ID. So a late success after the refusal of another attempt still removes the links.

### Periodic Sweep

- [ ] `p1` - **ID**: `cpt-cf-user-groups-algo-retirement-sweep`

**Input**: Database time, batch limit

**Output**: Expired records removed, stalled work reported

**Steps**:
1. [ ] - `p1` - Once a minute DB: DELETE completed pending_user_deprovisions whose completion is over and whose confirmation is at least five minutes old - `inst-sweep-users`
2. [ ] - `p1` - For a pending user deletion without progress for five minutes, ask the IdP with a point read whether the user exists. Absent: apply the confirmed outcome. Present: nothing was deleted, so DELETE the record. Failure: keep the record. Never send a delete to the IdP - `inst-sweep-pending`
3. [ ] - `p1` - For a confirmed user deletion without progress for five minutes, run the Resource Group cleanup and the hooks again and complete it. Never expire it - `inst-sweep-confirmed`
4. [ ] - `p1` - Run `algo-retirement-recover-group` - `inst-sweep-groups`
5. [ ] - `p1` - DB: DELETE replay answers and ended deletions past their 24 hours. Never delete unfinished work - `inst-sweep-operations`
6. [ ] - `p1` - For a bounded batch of linked users ask the IdP with a point read and report those that are absent. Never remove a link on that ground, and never read a failure as absence - `inst-sweep-orphans`
7. [ ] - `p1` - Report the age of the oldest unfinished work - `inst-sweep-metrics`

AM never deletes a user without a request. An administrator who got an error may have changed their mind, and a record from an earlier release may belong to a deletion that was refused long ago.

One replica runs the sweep at a time. Five minutes is longer than the 60-second limit of an addition, so an addition that began before the deletion cannot commit after the record is gone.

## 4. States (CDSL)

### Group State Machine

- [ ] `p1` - **ID**: `cpt-cf-user-groups-state-retirement-group`

**States**: `active`, `deleting`, removed

**Initial State**: `active`

**Transitions**:
1. [ ] - `p1` - **FROM** `active` **TO** `deleting` **WHEN** a deletion is accepted - `inst-group-mark`
2. [ ] - `p1` - **FROM** `deleting` **TO** `active` **WHEN** an assignment blocks the deletion - `inst-group-restore`
3. [ ] - `p1` - **FROM** `deleting` **TO** removed **WHEN** the check is complete and finds nothing - `inst-group-remove`

In `deleting` existing links still give access and can be removed one by one. Edits, new links and new assignments are refused.

### User Deletion State Machine

- [ ] `p1` - **ID**: `cpt-cf-user-groups-state-retirement-user`

**States**: none, pending, confirmed, completed

**Initial State**: none

**Transitions**:
1. [ ] - `p1` - **FROM** none **TO** pending **WHEN** the deletion is admitted - `inst-user-admit`
2. [ ] - `p1` - **FROM** pending **TO** none **WHEN** the IdP refuses and deleted nothing, or the user still exists five minutes after the last attempt - `inst-user-refused`
3. [ ] - `p1` - **FROM** pending **TO** confirmed **WHEN** the IdP confirms the removal and the links are deleted - `inst-user-confirmed`
4. [ ] - `p1` - **FROM** confirmed **TO** completed **WHEN** the cleanup and every hook have succeeded - `inst-user-completed`
5. [ ] - `p1` - **FROM** completed **TO** none **WHEN** the retention time is over - `inst-user-expired`

Additions for the user are refused in every state except none.

## 5. Definitions of Done

### Group Deletion

- [ ] `p1` - **ID**: `cpt-cf-user-groups-dod-retirement-group`

The system **MUST** delete a group only after a complete check, keep access of its members until then and let the administrator follow the outcome. A 202 answer **MUST** be sent only after the operation and its recovery are stored. There **MUST** be no way to force a deletion.

**Implements**:
- `cpt-cf-user-groups-flow-retirement-delete-group`
- `cpt-cf-user-groups-flow-retirement-outcome`
- `cpt-cf-user-groups-algo-retirement-finish-group`
- `cpt-cf-user-groups-algo-retirement-recover-group`
- `cpt-cf-user-groups-state-retirement-group`

**Touches**:
- API: `DELETE /account-management/v1/tenants/{tenant_id}/user-groups/{group_id}`
- API: `GET /account-management/v1/tenants/{tenant_id}/user-group-deletions/{operation_id}`
- DB Table: `cpt-cf-user-groups-dbtable-user-group-operations`

### User Deletion

- [ ] `p1` - **ID**: `cpt-cf-user-groups-dod-retirement-user`

The system **MUST** extend the existing pending deprovision record with a phase, the ID of the last attempt and its times. Rows written before the upgrade **MUST** become pending. The system **MUST NOT** delete a user in the IdP without a request of an authorized caller. The order **MUST** be: IdP, native links, Resource Group cleanup, hooks, completion.

**Implements**:
- `cpt-cf-user-groups-flow-retirement-delete-user`
- `cpt-cf-user-groups-algo-retirement-user-outcome`
- `cpt-cf-user-groups-state-retirement-user`

**Touches**:
- API: `DELETE /account-management/v1/tenants/{tenant_id}/users/{user_id}`
- DB Table: `cpt-cf-user-groups-dbtable-pending-user-deprovisions`

### Sweep and Reporting

- [ ] `p1` - **ID**: `cpt-cf-user-groups-dod-retirement-sweep`

The system **MUST** clean finished records on time, resume stalled work and report links whose user is gone. Each pass **MUST** have a bounded batch and stop on shutdown.

**Implements**:
- `cpt-cf-user-groups-algo-retirement-sweep`

## 6. Acceptance Criteria

- [ ] The group Admins holds the Owner role and the assignment check times out. The answer is 202. After a restart its members still have Owner, new links and new assignments fail, and removing one member takes effect at once.
- [ ] When the check then reports the assignment, the outcome is `blocked` and the group is `active` with a new version. When it reports none, the group and its links are gone and the users remain.
- [ ] A second DELETE with the current ETag during the check returns 202 with the same address. A stale ETag gives 412.
- [ ] A reservation made before the check blocks the deletion. One made after it cannot become an assignment.
- [ ] A late result of an old worker changes nothing after the group returned to `active` or a new deletion began.
- [ ] A refused user deletion leaves no record and all links, and a new addition succeeds.
- [ ] A lost IdP answer and a restart leave the record pending: additions fail and removals work. Later the links are removed if the user is gone, and the record is removed if the user still exists. AM sends no second delete.
- [ ] A record from an earlier release whose user still exists disappears without touching the user.
- [ ] A refusal of an earlier attempt does not remove the record of a later one. A late success removes the links, also when another attempt was refused in between.
- [ ] An interruption before and after each hook is finished by a retry. Hooks run only after the links are gone.
- [ ] An addition that started before a user deletion cannot commit after the record has expired.
- [ ] Unfinished work never expires. Its age is visible in metrics.
