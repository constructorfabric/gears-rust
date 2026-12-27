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

- [x] `p1` - **ID**: `cpt-cf-user-groups-flow-retirement-delete-group`

**Actor**: `cpt-cf-user-groups-actor-manage`

**Success Scenarios**:
- Nothing depends on the group. It is deleted with its links and the answer is 204.
- The check needs more time. The answer is 202 with the address of the outcome and `Retry-After`.

**Error Scenarios**:
- The group has a role or a pending role reservation (409). It returns to `active`.
- `If-Match` is missing (428) or stale (412).

**Steps**:
1. [x] - `p1` - API: DELETE /account-management/v1/tenants/{tenant_id}/user-groups/{group_id} with `If-Match` - `inst-delg-request`
2. [x] - `p1` - Authorize `delete` for the tenant and compile the caller's scope - `inst-delg-authorize`
3. [x] - `p1` - Open the tenant write transaction and look for a stored answer - `inst-delg-tx`
4. [x] - `p1` - DB: SELECT user_groups (tenant, group, caller scope), **RETURN** 404 if no row is visible and 412 if the version differs - `inst-delg-load`
5. [x] - `p1` - **IF** the group is already `deleting` **RETURN** 202 with the address of the running deletion, without a check of its own - `inst-delg-running`
6. [x] - `p1` - DB: UPDATE user_groups (state `deleting`, version plus one, membership revision plus one) - `inst-delg-mark`
7. [x] - `p1` - DB: INSERT user_group_operations (pending deletion of this group, with the caller and the request ID for the audit) in the same transaction, then commit. The row is the queue for `algo-retirement-recover-group` - `inst-delg-record`
8. [x] - `p1` - Try to finish through `algo-retirement-finish-group`. The whole request has 65 seconds from its first step on, less than the gateway gives it. **IF** they are over, the deletion is undecided. **IF** they are over before step 7 has ended, **RETURN** unavailable: nothing was changed if step 3 had not begun, else say that the change may have been made - `inst-delg-finish`
9. [x] - `p1` - **RETURN** 204 when deleted, 409 when blocked and 202 when undecided. Store the 2xx answer for replay - `inst-delg-return`

A request with an `Idempotency-Key` has a row of its own for its answer, which names the deletion. The transaction of step 7 stores there that the deletion is unfinished, so a repetition gets the address during the check and after a crash. The transaction that finishes the deletion for this request replaces that with "deleted", or removes the row when the answer is 409. After an answer of 202 it stays as it is, with one exception: when the 65 seconds end during that transaction, the client gets 202, and the transaction still changes the row. A repetition gets the answer only while the caller may delete the group, see `algo-group-management-replay`.

### Follow a Group Deletion

- [x] `p1` - **ID**: `cpt-cf-user-groups-flow-retirement-outcome`

**Actor**: `cpt-cf-user-groups-actor-manage`

**Success Scenarios**:
- The answer names the group and the outcome `pending`, `blocked` or `deleted`, also after the group is gone.

**Error Scenarios**:
- The operation is unknown, belongs to another tenant, is outside the caller's scope or ended more than 24 hours ago. All give 404.

**Steps**:
1. [x] - `p1` - API: GET /account-management/v1/tenants/{tenant_id}/user-group-deletions/{operation_id} - `inst-outcome-request`
2. [x] - `p1` - Authorize `delete` for the tenant and test the stored target against the compiled scope - `inst-outcome-authorize`
3. [x] - `p1` - DB: SELECT user_group_operations (tenant, operation). The ID of a stored answer is no deletion - `inst-outcome-select`
4. [x] - `p1` - **RETURN** the group ID, the outcome and, when blocked, a public reason that names no role - `inst-outcome-return`

### Delete a User

- [x] `p1` - **ID**: `cpt-cf-user-groups-flow-retirement-delete-user`

**Actor**: `cpt-cf-user-groups-actor-manage`

**Success Scenarios**:
- The IdP removes the user, AM removes the links, the existing cleanup and the hooks run, and the answer is 204.
- A repeated call finishes a deletion that stopped earlier.

**Error Scenarios**:
- The IdP refuses. The links stay and the user can be added to groups again.
- The outcome of the IdP call is unknown. The links stay, additions are refused and removals still work. The answer is an error that says so. The caller can repeat the request. If nobody does, AM finds out whether the user still exists and never deletes the user on its own.
- The IdP has removed the user, and a later step fails or takes too long, also a hook that fails for good. The answer is 503 with the reason `USER_DELETED_CLEANUP_PENDING`. The sweep goes on.

**Steps**:
1. [x] - `p1` - API: DELETE /account-management/v1/tenants/{tenant_id}/users/{user_id} - `inst-delu-request`
2. [x] - `p1` - Authorize, resolve the tenant and ask the IdP for the user as today - `inst-delu-admit`
3. [x] - `p1` - **IF** the IdP has the user, in the tenant write transaction DB: UPSERT pending_user_deprovisions (tenant, user, pending) with a new attempt ID, the actor and the correlation id of the request. **IF** the user is absent, continue an unfinished deletion with the confirmed outcome and without another call, or **RETURN** 204 if there is none - `inst-delu-record`
4. [x] - `p1` - Ask the IdP to delete the user, outside any transaction - `inst-delu-idp`
5. [x] - `p1` - Apply the outcome through `algo-retirement-user-outcome` - `inst-delu-outcome`
6. [x] - `p1` - **IF** the removal is confirmed, run the existing Resource Group cleanup and then the lifecycle hooks - `inst-delu-hooks`
7. [x] - `p1` - DB: UPDATE pending_user_deprovisions (confirmed to completed) after every hook has succeeded. Whoever makes this change writes the audit line `user_deprovisioned` after its commit, this request or the sweep - `inst-delu-complete`
8. [x] - `p1` - **RETURN** 204, or 503. After the confirmation of the IdP it has the reason `USER_DELETED_CLEANUP_PENDING`, whatever has failed. Before, it says that the outcome is not known, or that the IdP was not asked - `inst-delu-return`

The request has 65 seconds for all steps, five less than its limit in the gateway. Each step has a limit of its own, and together these are about eight minutes: about three minutes for the IdP, up to 70 seconds for each of the three changes in the database, 60 seconds for the cleanup in Resource Group and 30 seconds for each hook. Nobody waits that long, so the sweep does the rest. It begins five minutes after the last step.

Both audit lines name the person who asked for the deletion and the correlation id of the request, also when the sweep writes them: the record keeps who made the last attempt. The second one stands for the end, and normally there is one for each deletion. When the answer of the database to the commit got lost, the line says `outcome="unknown"` in the place of `ok`. If the change was not made, another line follows later. There are two exceptions:

- Nobody writes it when the tenant is deleted while the record is unfinished, because the sweep leaves deleted tenants alone.
- There are two when a second request has seen the user before the first one deleted it, and records its attempt after the first one has completed the record. That attempt goes through all steps again.

## 3. Processes / Business Logic (CDSL)

### Finish a Group Deletion

- [x] `p1` - **ID**: `cpt-cf-user-groups-algo-retirement-finish-group`

**Input**: Operation ID

**Output**: Deleted, blocked or undecided

**Steps**:
1. [x] - `p1` - Load the pending operation. If it already ended, ask nobody and go on with its outcome - `inst-fin-load`
2. [x] - `p1` - **IF** the grant mode is `required`, ask `has_blocking_assignments` outside any transaction - `inst-fin-guard`
3. [x] - `p1` - **IF** the guard fails or does not answer in time **RETURN** undecided and leave the operation pending - `inst-fin-undecided`
4. [x] - `p1` - Open the tenant write transaction, also in a tenant that was suspended in the meantime. Require the same pending operation, a group in state `deleting` and a stored grant mode that is the mode of this process. Otherwise **RETURN** undecided or the outcome that is already stored - `inst-fin-tx`
5. [x] - `p1` - **IF** the guard reported an assignment - `inst-fin-if-blocked`
   1. [x] - `p1` - DB: UPDATE user_groups (state `active`, version plus one) and the operation (blocked, public reason) - `inst-fin-restore`
   2. [x] - `p1` - Record audit intent (`denied` with the public reason), commit and **RETURN** blocked - `inst-fin-blocked`
6. [x] - `p1` - DB: DELETE user_group_memberships and user_groups (tenant, group) and UPDATE the operation (deleted) - `inst-fin-delete`
7. [x] - `p1` - Record audit intent, one event for the group and none for each link, commit and **RETURN** deleted - `inst-fin-return`

A worker whose operation has already ended changes neither the group nor the outcome, and records no second event. Both events name the caller who asked for the deletion, also when the sweep finishes it. The stored mode counts because a process that still runs `disabled` does not ask the grant authority, while another one may already have accepted `required`.

### Recover Group Deletions

- [x] `p1` - **ID**: `cpt-cf-user-groups-algo-retirement-recover-group`

**Input**: Pending group deletions, database time, batch limit

**Output**: Finished operations, or a later attempt

**Steps**:
1. [x] - `p1` - Take the pending deletions that have not moved for 30 seconds in the periodic sweep, oldest first, those that failed last after the others - `inst-rec-select`
2. [x] - `p1` - Run `algo-retirement-finish-group` for each of them - `inst-rec-run`
3. [x] - `p1` - **IF** the result is undecided, keep the group `deleting`, put the deletion behind the others and try again in a later pass. Never give up. Do not wait for the tenant write row for that, because it can be the reason for the failure - `inst-rec-retry`
4. [x] - `p1` - **IF** the changes of the tenant were blocked for ten seconds, put its other deletions behind those of the other tenants without an attempt - `inst-rec-blocked-tenant`

If another grant mode is stored than the one of the process, the pass ends, because the result would be the same for every deletion. The error is logged once for the pass.

Stored data that contradict each other are there again at every later attempt, for example a group that is gone or `active` although its deletion is unfinished. That is logged as an error and counted as `broken`, apart from a grant authority or a database that does not answer. The sweep still tries again. A panic of the grant authority ends the attempt too, and the sweep goes on with the next deletion. It counts as `undecided`, because AM contains it at the guard and has no answer then. Its signs are the outcome `panicked` of the target `grant_guard` in `am_dependency_health_total` and an error line of the target `am.domain`. Any other panic counts as `broken`.

The stored operation is the only queue. A message in an outbox would be a second one that can end as a dead letter while the group stays `deleting`.

### Apply the Outcome of a User Deletion

- [x] `p1` - **ID**: `cpt-cf-user-groups-algo-retirement-user-outcome`

**Input**: Tenant, user, attempt ID, IdP outcome

**Output**: Next phase of the pending record

**Steps**:
1. [x] - `p1` - Open the tenant write transaction - `inst-out-tx`
2. [x] - `p1` - **MATCH** the outcome - `inst-out-case`
   - [x] - `p1` - **CASE** refused with nothing deleted: DB: DELETE the record if it is pending and holds this attempt ID, keep the links - `inst-out-refused`
   - [x] - `p1` - **CASE** unknown: keep the record pending - `inst-out-unknown`
   - [x] - `p1` - **CASE** confirmed: DB: DELETE user_group_memberships (tenant, user) through the reverse index and UPSERT the record (confirmed, first time of confirmation), whatever attempt it holds. The record stops an addition of this user that is being checked, so the groups stay as they are. A completed record stays completed, and the cleanup and the hooks do not run again - `inst-out-confirmed`
3. [x] - `p1` - Record audit intent for each removed link, then commit. The actor is the caller of the request, or for the sweep the one that the record names. It is `system` when the record names nobody, because an earlier release has written it. If the record was not confirmed before, write the audit line `user_deprovision_confirmed` with the same actor after the commit - `inst-out-commit`

Only a refusal compares the attempt. A refusal says something about one attempt, and a later one can still succeed. A confirmation is true for every attempt, because a user who is gone does not come back under the same ID. So a late success after the refusal of another attempt still removes the links.

### Periodic Sweep

- [x] `p1` - **ID**: `cpt-cf-user-groups-algo-retirement-sweep`

**Input**: Database time, batch limit

**Output**: Expired records removed, stalled work and links without a user reported

**Steps**:
1. [x] - `p1` - Once a minute DB: DELETE completed pending_user_deprovisions whose completion is over and whose confirmation is at least five minutes old - `inst-sweep-users`
2. [x] - `p1` - For a pending user deletion without progress for five minutes, ask the IdP with a point read whether the user exists. Absent: apply the confirmed outcome. Present: nothing was deleted, so DELETE the record. Failure: keep the record. Never send a delete to the IdP - `inst-sweep-pending`
3. [x] - `p1` - For a confirmed user deletion without progress for five minutes, run the Resource Group cleanup and the hooks again and complete it. Never expire it - `inst-sweep-confirmed`
   1. [x] - `p1` - **IF** a pending or a confirmed deletion could not be finished, put it behind the others. Do not wait for the tenant write row for that, because it can be the reason for the failure, and leave the record as it is when something has happened to it since it was read - `inst-sweep-retry`
   2. [x] - `p1` - **IF** the changes of the tenant were blocked for ten seconds, put its other user deletions behind those of the other tenants without an attempt - `inst-sweep-blocked-tenant`
4. [x] - `p1` - Run `algo-retirement-recover-group` - `inst-sweep-groups`
5. [x] - `p1` - DB: DELETE replay answers and ended deletions past their 24 hours, and user_group_removals older than five minutes, in batches. Never delete unfinished work - `inst-sweep-operations`
6. [x] - `p1` - For a bounded batch of linked users ask the IdP with a point read and report those that are absent. Never remove a link on that ground, and never read a failure as absence - `inst-sweep-orphans`
   1. [x] - `p1` - DB: SELECT the next users of user_group_memberships in the order of the reverse index, after the last one that the pass before has asked about, and once around. So every user has a turn, however the IDs are spread. The first pass of a process begins at a random ID, because no replica knows how far another one has come. Each user of a tenant comes once, and a user with a pending_user_deprovisions record does not come at all - `inst-orphans-select`
   2. [x] - `p1` - Ask the IdP for each of them. **IF** there is no answer, the check ends for this pass, and the next one goes on behind this user - `inst-orphans-read`
   3. [x] - `p1` - **IF** the user is absent and still has no pending_user_deprovisions record, count it - `inst-orphans-absent`
   4. [x] - `p1` - Log the number once for the pass, without IDs. The IDs are in a debug line of the target `am.events` - `inst-orphans-report`
7. [x] - `p1` - Report the age of the oldest unfinished work - `inst-sweep-metrics`

AM never deletes a user without a request. An administrator who got an error may have changed their mind, and a record from an earlier release may belong to a deletion that was refused long ago.

One replica runs the sweep at a time, and waits a minute after its pass, so that another one can have the next. A pass works for three minutes at the most, and what hangs then is cut off 20 seconds later. Confirmed and pending user deletions, group deletions and the check of the linked users are worked on side by side, so none can use up the time of another. Steps 1 and 5 do not wait for a row that somebody else has locked, and leave it for a later pass. When the process stops, step 5 ends between two batches. Within one kind the work goes one after the other. A pending user deletion that turns out to be confirmed goes on with its hooks at once, so a slow hook also holds up the pending ones behind it. The check of the linked users ends after 30 seconds at the latest, so it does not delay the next pass. `user_groups.orphan_check_batch` sets its size, by default 20 users, and 0 turns it off. Five minutes is longer than the 60-second limit of an addition, so an addition that began before the deletion cannot commit after the record is gone.

## 4. States (CDSL)

### Group State Machine

- [x] `p1` - **ID**: `cpt-cf-user-groups-state-retirement-group`

**States**: `active`, `deleting`, removed

**Initial State**: `active`

**Transitions**:
1. [x] - `p1` - **FROM** `active` **TO** `deleting` **WHEN** a deletion is accepted - `inst-group-mark`
2. [x] - `p1` - **FROM** `deleting` **TO** `active` **WHEN** an assignment blocks the deletion - `inst-group-restore`
3. [x] - `p1` - **FROM** `deleting` **TO** removed **WHEN** the check is complete and finds nothing - `inst-group-remove`

In `deleting` existing links still give access and can be removed one by one. Edits, new links and new assignments are refused.

### User Deletion State Machine

- [x] `p1` - **ID**: `cpt-cf-user-groups-state-retirement-user`

**States**: none, pending, confirmed, completed

**Initial State**: none

**Transitions**:
1. [x] - `p1` - **FROM** none **TO** pending **WHEN** the deletion is admitted - `inst-user-admit`
2. [x] - `p1` - **FROM** pending **TO** none **WHEN** the IdP refuses and deleted nothing, or the user still exists five minutes after the last attempt - `inst-user-refused`
3. [x] - `p1` - **FROM** pending **TO** confirmed **WHEN** the IdP confirms the removal and the links are deleted - `inst-user-confirmed`
4. [x] - `p1` - **FROM** confirmed **TO** completed **WHEN** the cleanup and every hook have succeeded - `inst-user-completed`
5. [x] - `p1` - **FROM** completed **TO** none **WHEN** the retention time is over - `inst-user-expired`
6. [x] - `p1` - **FROM** none **TO** confirmed **WHEN** an attempt succeeds after the refusal of another one has removed the record - `inst-user-late`
7. [x] - `p1` - **FROM** confirmed or completed **TO** pending **WHEN** the IdP still returns the user to a new request, which starts a new attempt and forgets the time of the earlier confirmation - `inst-user-again`

Additions for the user are refused in every state except none.

## 5. Definitions of Done

### Group Deletion

- [x] `p1` - **ID**: `cpt-cf-user-groups-dod-retirement-group`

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

- [x] `p1` - **ID**: `cpt-cf-user-groups-dod-retirement-user`

The system **MUST** extend the existing pending deprovision record with a phase, the ID of the last attempt, who made it and in which request, and its times. Rows written before the upgrade **MUST** become pending. The system **MUST NOT** delete a user in the IdP without a request of an authorized caller. The order **MUST** be: IdP, native links, Resource Group cleanup, hooks, completion.

**Implements**:
- `cpt-cf-user-groups-flow-retirement-delete-user`
- `cpt-cf-user-groups-algo-retirement-user-outcome`
- `cpt-cf-user-groups-state-retirement-user`

**Touches**:
- API: `DELETE /account-management/v1/tenants/{tenant_id}/users/{user_id}`
- DB Table: `cpt-cf-user-groups-dbtable-pending-user-deprovisions`

### Sweep and Reporting

- [x] `p1` - **ID**: `cpt-cf-user-groups-dod-retirement-sweep`

The system **MUST** clean finished records on time, resume stalled work and report links whose user is gone. Each pass **MUST** have a bounded batch and stop on shutdown.

**Implements**:
- `cpt-cf-user-groups-algo-retirement-sweep`

## 6. Acceptance Criteria

- [x] The group Admins holds the Owner role and the assignment check times out. The answer is 202. After a restart its members still have Owner, new links and new assignments fail, and removing one member takes effect at once.
- [x] When the check then reports the assignment, the outcome is `blocked` and the group is `active` with a new version. When it reports none, the group and its links are gone and the users remain.
- [x] A second DELETE with the current ETag during the check returns 202 with the same address. A stale ETag gives 412.
- [x] A reservation made before the check blocks the deletion. One made after it cannot become an assignment.
- [x] A late result of an old worker changes nothing after the group returned to `active` or a new deletion began.
- [x] A refused user deletion leaves no record and all links, and a new addition succeeds.
- [x] A lost IdP answer and a restart leave the record pending: additions fail and removals work. Later the links are removed if the user is gone, and the record is removed if the user still exists. AM sends no second delete.
- [x] A record from an earlier release whose user still exists disappears without touching the user.
- [x] When the sweep ends a deletion, the audit of the user and of each group that the user leaves names the person who asked.
- [x] A refusal of an earlier attempt does not remove the record of a later one. A late success removes the links, also when another attempt was refused in between.
- [x] An interruption before and after each hook is finished by a retry. Hooks run only after the links are gone.
- [x] Whatever fails after the IdP has removed the user, the answer says that the user is deleted. An answer comes before the limit of the gateway.
- [x] An addition that started before a user deletion cannot commit after the record has expired.
- [x] Unfinished work never expires. Its age is visible in metrics.
- [x] A member who does not exist in the IdP any more is counted and logged without an ID, and keeps the links. While the IdP does not answer, nobody is counted as absent.
