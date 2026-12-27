---
description: "Behavior of tenant-owned user groups in Account Management: create, read, list and rename, with unique names, replay, audit and tenant deletion rules."
---

# Feature: Group Management

- [ ] `p1` - **ID**: `cpt-cf-user-groups-featstatus-group-management-implemented`

<!-- reference to DECOMPOSITION entry -->
- [ ] `p1` - `cpt-cf-user-groups-feature-group-management`

<!-- toc -->

- [1. Feature Context](#1-feature-context)
  - [1.1 Overview](#11-overview)
  - [1.2 Purpose](#12-purpose)
  - [1.3 Actors](#13-actors)
  - [1.4 References](#14-references)
- [2. Actor Flows (CDSL)](#2-actor-flows-cdsl)
  - [Create a Group](#create-a-group)
  - [Read and List Groups](#read-and-list-groups)
  - [Rename a Group](#rename-a-group)
- [3. Processes / Business Logic (CDSL)](#3-processes--business-logic-cdsl)
  - [Tenant Write Transaction](#tenant-write-transaction)
  - [Name Check](#name-check)
  - [Replay of Keyed Requests](#replay-of-keyed-requests)
  - [Audit Capture](#audit-capture)
  - [Tenant Deletion Block](#tenant-deletion-block)
- [4. States (CDSL)](#4-states-cdsl)
- [5. Definitions of Done](#5-definitions-of-done)
  - [Native Store](#native-store)
  - [Management Operations](#management-operations)
  - [Permissions](#permissions)
  - [Audit](#audit)
  - [Tenant Lifecycle](#tenant-lifecycle)
- [6. Acceptance Criteria](#6-acceptance-criteria)

<!-- /toc -->

## 1. Feature Context

### 1.1 Overview

A tenant administrator creates groups, finds them by name and renames them. Groups are flat. AM is the only writer. This feature also builds what later features reuse: the tenant write transaction, replay of keyed requests, permissions and audit.

### 1.2 Purpose

A change to a group can change who has access. Every such change must pass the same checks and leave a record of who made it.

**Requirements**: `cpt-cf-user-groups-fr-ownership`, `cpt-cf-user-groups-fr-group-identity`, `cpt-cf-user-groups-fr-management`, `cpt-cf-user-groups-fr-audit`

**Principles**: `cpt-cf-user-groups-principle-one-writer`

### 1.3 Actors

| Actor | Role in Feature |
|-------|-----------------|
| `cpt-cf-user-groups-actor-manage` | Creates, renames and lists groups of a tenant |
| `cpt-cf-user-groups-actor-client` | Does the same through the SDK |
| `cpt-cf-user-groups-actor-audit` | Reads the record of changes |

### 1.4 References

- **PRD**: [PRD.md](../PRD.md)
- **Design**: [DESIGN.md](../DESIGN.md), sections [AM management API](../DESIGN.md#am-management-api), [permission model](../DESIGN.md#permission-model) and [storage](../DESIGN.md#37-database-schemas--tables)
- **Dependencies**: None in this system. Uses the tenant guard of `cpt-cf-account-management-feature-tenant-hierarchy-management`.

## 2. Actor Flows (CDSL)

Every flow is available over REST and through `AccountManagementClient` with the same checks. The SDK takes the expected version and the replay key as arguments in place of headers.

### Create a Group

- [x] `p1` - **ID**: `cpt-cf-user-groups-flow-group-management-create`

**Actor**: `cpt-cf-user-groups-actor-manage`

**Success Scenarios**:
- The group is created. The answer is 201 with `Location`, `ETag` and the group.

**Error Scenarios**:
- The caller may not create groups in the tenant.
- The tenant does not exist for the caller or is not active.
- The deployment does not use native groups (400 with `USER_GROUPS_DISABLED`).
- The name breaks the rules of `algo-group-management-name` (400).
- Another group of the tenant has the name, in any letter case (409).
- The body is larger than 8 KiB (413).

**Steps**:
1. [x] - `p1` - API: POST /account-management/v1/tenants/{tenant_id}/user-groups (name) - `inst-create-request`
2. [x] - `p1` - Authorize `create` on the user group type for the tenant and compile the caller's scope - `inst-create-authorize`
3. [x] - `p1` - Resolve the tenant under that scope and require it to be active - `inst-create-tenant`
4. [x] - `p1` - Normalize the name through `algo-group-management-name` - `inst-create-name`
5. [x] - `p1` - **IF** `user_groups.enabled` is off - `inst-create-if-disabled`
   1. [x] - `p1` - Look for a stored answer through `algo-group-management-replay` and **RETURN** it if found - `inst-create-disabled-replay`
   2. [x] - `p1` - **RETURN** 400 with `USER_GROUPS_DISABLED` - `inst-create-disabled`
6. [x] - `p1` - Open the tenant write transaction through `algo-group-management-tenant-write` - `inst-create-tx`
7. [x] - `p1` - Look for a stored answer through `algo-group-management-replay` and **RETURN** it if found - `inst-create-replay`
8. [x] - `p1` - Require a free name through `algo-group-management-name` - `inst-create-free-name`
9. [x] - `p1` - DB: INSERT user_groups (server-issued id, name, name key, version 1, membership revision 0, state active) - `inst-create-insert`
10. [x] - `p1` - Record audit intent and the replay answer in the same transaction, then commit - `inst-create-commit`
11. [x] - `p1` - **RETURN** 201 with the group, its location and its ETag - `inst-create-return`

The switch comes after authorization and the tenant check, so a caller without the permission does not learn how the deployment is configured. The other flows of this feature do not look at it.

### Read and List Groups

- [x] `p1` - **ID**: `cpt-cf-user-groups-flow-group-management-read`

**Actor**: `cpt-cf-user-groups-actor-client`

**Success Scenarios**:
- One group with its ETag, including a group in state `deleting`.
- A page of groups filtered by name or IDs, with a cursor for the next page.

**Error Scenarios**:
- A group that is absent and a group the caller may not see give the same 404.
- The page size is outside 1 to 100.
- The cursor was issued for another filter, tenant or caller visibility.

**Steps**:
1. [x] - `p1` - API: GET /account-management/v1/tenants/{tenant_id}/user-groups or the same path with /{group_id} - `inst-read-request`
2. [x] - `p1` - Authorize `list` for the collection or `read` for one group and compile the caller's scope - `inst-read-authorize`
3. [x] - `p1` - Resolve the tenant under that scope and require it to be active - `inst-read-tenant`
4. [x] - `p1` - Check the cursor against the normalized filter, the tenant and the caller's scope - `inst-read-cursor`
5. [x] - `p1` - Bring a text that the filter compares with the name into Unicode NFC, for every operator, because the stored names have that form. **RETURN** 400 for a text with U+0000, which PostgreSQL refuses - `inst-read-compose`
6. [x] - `p1` - DB: SELECT user_groups (tenant, filter, caller scope) ordered by name and then id - `inst-read-select`
7. [x] - `p1` - **IF** one group was asked for and no row is visible **RETURN** 404 - `inst-read-missing`
8. [x] - `p1` - **RETURN** the group with its ETag, or the page with the next cursor - `inst-read-return`

### Rename a Group

- [x] `p1` - **ID**: `cpt-cf-user-groups-flow-group-management-update`

**Actor**: `cpt-cf-user-groups-actor-manage`

**Success Scenarios**:
- The name changes. Members keep their access.
- A request that changes nothing returns the current group and leaves its version alone.

**Error Scenarios**:
- `If-Match` is missing (428) or stale (412).
- The new name breaks the rules (400), or another group of the tenant has it (409).
- The group is being deleted (409).

**Steps**:
1. [x] - `p1` - API: PATCH /account-management/v1/tenants/{tenant_id}/user-groups/{group_id} with `If-Match` - `inst-update-request`
2. [x] - `p1` - Authorize `update` for the tenant and compile the caller's scope - `inst-update-authorize`
3. [x] - `p1` - Resolve the tenant under that scope and require it to be active - `inst-update-tenant`
4. [x] - `p1` - Refuse an empty patch and normalize the name through `algo-group-management-name` - `inst-update-patch`
5. [x] - `p1` - Open the tenant write transaction through `algo-group-management-tenant-write` - `inst-update-tx`
6. [x] - `p1` - Look for a stored answer through `algo-group-management-replay` and **RETURN** it if found - `inst-update-replay`
7. [x] - `p1` - DB: SELECT user_groups (tenant, group, caller scope) and **RETURN** 404 if no row is visible - `inst-update-load`
8. [x] - `p1` - Compare the version with `If-Match` and **RETURN** 412 on a mismatch - `inst-update-version`
9. [x] - `p1` - **IF** the group is being deleted **RETURN** 409 - `inst-update-deleting`
10. [x] - `p1` - **IF** the name changes, require a free name through `algo-group-management-name` - `inst-update-free-name`
11. [x] - `p1` - DB: UPDATE user_groups (name, name key, version plus one, updated_at) when something changed - `inst-update-write`
12. [x] - `p1` - Record audit intent and the replay answer in the same transaction, then commit - `inst-update-commit`
13. [x] - `p1` - **RETURN** the group with its ETag - `inst-update-return`

## 3. Processes / Business Logic (CDSL)

### Tenant Write Transaction

- [x] `p1` - **ID**: `cpt-cf-user-groups-algo-group-management-tenant-write`

**Input**: Tenant, the change to apply

**Output**: The result of the change, a conflict after bounded retries, or unavailable after a bounded wait

**Steps**:
1. [x] - `p1` - Wait without a connection until fewer than two writers of the tenant are inside a transaction in this process, and then until the writers of all tenants leave a quarter of its connection pool to the reads, at least two connections, and three more to the audit outbox. **RETURN** unavailable with `Retry-After` when both waits together take ten seconds - `inst-tx-turn`
2. [x] - `p1` - Open a transaction on the AM primary database, and go on with it when the caller goes away. The turn ends with the transaction, or after the 60 seconds of the next step - `inst-tx-open`
3. [x] - `p1` - On PostgreSQL limit each wait for a lock in this transaction to ten seconds, and each statement to what is left of 54 seconds, or to the `statement_timeout` of the database if that is lower. Limit everything from the turn to the commit, with the repetitions, to 60 seconds. When it takes longer, roll back and **RETURN** unavailable with `Retry-After` - `inst-tx-lock-timeout`
4. [x] - `p1` - DB: UPSERT user_group_write_state (tenant, revision plus one) before any check, so that two writers of one tenant take turns - `inst-tx-lock`
5. [x] - `p1` - DB: SELECT tenants (tenant) in the same transaction and require it to be active - `inst-tx-tenant`
6. [x] - `p1` - Run every check and every write of the change on this connection - `inst-tx-change`
7. [x] - `p1` - **IF** the database reports transient contention - `inst-tx-if-contention`
   1. [x] - `p1` - Start again with a new transaction, up to the attempt limit AM already uses - `inst-tx-retry`
   2. [x] - `p1` - **RETURN** a conflict when the attempts are used up - `inst-tx-exhausted`
8. [x] - `p1` - Commit and **RETURN** the result - `inst-tx-commit`
9. [x] - `p1` - **IF** the database gives no answer to the commit, or the 60 seconds are over then, **RETURN** unavailable and say that the change may have been made. The connection does not come back before the answer, so keep its place in the pool until then - `inst-tx-unknown`

No IdP, guard or policy call runs inside this transaction. The first step keeps a bulk change of one tenant from taking the connections of all others, and many busy tenants from taking those of the reads. Authorization waits for a connection of the same pool. The soft and the hard deletion of a tenant take the same step, because they wait for the same row. In a pool that is too small for that, one writer works at a time. The wait is measured in `am_tenant_write_wait_milliseconds`.

A caller can go away in the middle of the change: the gateway gives up, or the client hangs up. The database does not notice, and goes on with the statement that it has. If the turn ended there, the next request would take another connection, and a client that repeats its request to a blocked tenant would use up the pool. So the transaction runs to its end without the caller, and can still commit. Its audit line does not depend on the caller either: the outbox has it, or for the deletions of users and tenants the transaction writes it itself after its commit. For the client that is a lost answer: it repeats the request with the same `Idempotency-Key`, or reads what is stored. When the process stops, it waits for these transactions, until 15 seconds after the beginning of the stop at the most. It does not wait for a commit that was given up, because the caller and the log have their answer. An error that no caller hears any more is in the log, with the tenant.

Every caller has an answer after 60 seconds, but the connection can need longer. The server ends a statement by itself, but its limit counts from the beginning of each statement, so one that begins late can go on for longer. It has no limit for a commit that waits for a synchronous standby, and a server whose host is gone ends nothing at all. So after 60 seconds only the turn in this process is free. The write row stays locked until the transaction is over, and the next writer of the tenant waits for it for ten seconds and can get unavailable. The place in the pool stays taken until the connection is back. Otherwise the next writer would take a connection that belongs to the reads, and after some such commits authorization would have none. For a host that is gone this is when the operating system closes the connection. That can take many minutes, and it does not happen by itself when the server had received everything before.

The connection to the database can break between the commit and its answer. Then nobody knows whether the change was made, and AM does not say that nothing has happened. The error tells the client how to find out. The request leaves an audit line with the outcome `failed` and the reason `OUTCOME_UNKNOWN`, and if the change was made, its own line follows from the outbox. The lines that the transaction writes itself, about deletions of users and tenants, are written with `outcome="unknown"`: a repeated request finds the change and writes none.

### Name Check

- [x] `p1` - **ID**: `cpt-cf-user-groups-algo-group-management-name`

**Input**: Tenant, the raw name, the group for a rename

**Output**: The normalized name, or the reason for refusal

**Steps**:
1. [x] - `p1` - Refuse a raw name of more than 4 KiB before anything is computed from it - `inst-name-raw`
2. [x] - `p1` - Bring the name into Unicode NFC, so that a composed and a decomposed `Ä` are one letter, and then trim it. Refuse it before the transaction opens if it is longer than 255 characters, has a character of the list below, or has none that a reader can see - `inst-name-normalize`
3. [x] - `p1` - Compute the comparison key as the lowercase form of the normalized name without the characters that leave nothing to see, trimmed and brought into NFC once more, in AM and not in the database, so that PostgreSQL and SQLite agree on non-ASCII letters - `inst-name-key`
4. [x] - `p1` - Inside the tenant write transaction DB: SELECT user_groups (tenant, key) in any state - `inst-name-select`
5. [x] - `p1` - **IF** another group holds the key **RETURN** 409 with a stable reason. Say nothing about that group, because the caller may not see it - `inst-name-taken`
6. [x] - `p1` - Answer a violation of the unique index in the same way - `inst-name-index`
7. [x] - `p1` - **RETURN** the normalized name and its key - `inst-name-return`

A group in state `deleting` keeps its name, because it can return to `active`. A group may change only the letter case of its own name.

An administrator chooses a group by its name, so two names of a tenant must not look the same. These characters are refused:

- control characters;
- the controls of the text direction: U+061C, U+200E, U+200F, U+202A to U+202E and U+2066 to U+2069. With them a name reads other than it is stored;
- the soft hyphen U+00AD, the zero width space U+200B, the word joiner U+2060 and the byte order mark U+FEFF. Nobody sees them, and no language needs them in a name.

The other characters that leave nothing to see are allowed: the rest of what Unicode calls `Default_Ignorable_Code_Point`, and the Braille pattern without a dot U+2800. Persian, some languages of India and many emoji need the zero width non-joiner U+200C and joiner U+200D, Japanese names and emoji need variation selectors, and some flags are written with tag characters. They stay in the stored name and do not count when two names are compared. So `Admins` with a variation selector is the name `Admins`. The flags of England and Scotland are one name too, because they differ only in tag characters.

A name still needs a character that a reader sees: one of white space and such characters alone is refused.

Not covered are letters of different alphabets that look alike, such as the Latin and the Cyrillic `a`, and different white space inside a name. Two such names are two groups.

### Replay of Keyed Requests

- [x] `p1` - **ID**: `cpt-cf-user-groups-algo-group-management-replay`

**Input**: Caller and its scope, tenant, operation, the ids that the request names, `Idempotency-Key`, digest of the body and the preconditions

**Output**: The stored answer, no answer, a conflict, or a hidden group

**Steps**:
1. [x] - `p1` - **IF** the request has no key **RETURN** no answer - `inst-replay-no-key`
2. [x] - `p1` - DB: SELECT user_group_operations (caller, tenant, operation, target, key) inside the tenant write transaction, after authorization - `inst-replay-select`
3. [x] - `p1` - **IF** a record exists with another digest **RETURN** 409, the key was reused for a different request - `inst-replay-mismatch`
4. [x] - `p1` - **IF** the caller's scope does not cover the group of the record **RETURN** 404 as for a hidden group. For a creation the text says that the group of this request is not visible any more - `inst-replay-hidden`
5. [x] - `p1` - **IF** a record exists with the same digest **RETURN** its answer with `Idempotency-Replayed: true`, before any test of a fresh `If-Match` - `inst-replay-hit`
6. [x] - `p1` - **RETURN** no answer. The flow stores what the request is told, with an expiry of 24 hours, in the same transaction as the change. Errors are not stored. - `inst-replay-store`

The record has the group as it was then, or the ID of its deletion and how that stood. It has no HTTP status, no header and no address. REST builds the first and the repeated answer from the same value, and the SDK gets that value.

The tenant write transaction makes two requests with one key run one after the other, so the second finds the answer of the first. While `user_groups.enabled` is off, a creation writes nothing, and its lookup is a plain read.

### Audit Capture

- [x] `p1` - **ID**: `cpt-cf-user-groups-algo-group-management-audit`

**Input**: Verified actor, tenant, group, affected user if any, operation, outcome, correlation ID

**Output**: One committed audit intent per change

**Steps**:
1. [x] - `p1` - Take the actor's ID, type and home tenant from the verified context. Keep them apart from the target tenant - `inst-audit-actor`
2. [x] - `p1` - Enqueue the intent with an event ID through the ToolKit outbox in the transaction of the change - `inst-audit-enqueue`
3. [x] - `p1` - Deliver it as a structured `am.events` line with the event ID and the correlation ID until the platform audit sink exists - `inst-audit-deliver`
4. [x] - `p1` - Log a refused or failed request with the same fields and a stable reason, without names or profile data. When nobody knows whether the change was made, the reason is `OUTCOME_UNKNOWN`. For a tenant that is not active it is `TENANT_NOT_ACTIVE`, and `VALIDATION` is left for bad input - `inst-audit-refusal`

### Tenant Deletion Block

- [x] `p1` - **ID**: `cpt-cf-user-groups-algo-group-management-tenant-block`

**Input**: Tenant to delete

**Output**: Blocked while the tenant has a group

**Steps**:
1. [x] - `p1` - Inside the existing tenant soft-delete transaction, next to the check for child tenants, DB: SELECT user_groups (tenant) for any row - `inst-block-check`
2. [x] - `p1` - **IF** a row exists refuse the deletion with the existing "tenant has resources" error and say only that a user group remains - `inst-block-refuse`
3. [x] - `p1` - On hard deletion remove the tenant's membership, group, write-state and operation rows with its other rows. A deleted tenant can still have a group when an AM version without user groups deleted it. Log a warning with the tenant and the numbers of groups and members then, because nobody asked the grant authority about their roles - `inst-block-cleanup`

The check runs in the transaction that marks the tenant deleted. A check before it could miss a group created in between, because the group transaction reads the same tenant row.

## 4. States (CDSL)

A group has the states `active` and `deleting`. This feature creates groups as `active` and refuses changes to a `deleting` group. The transitions belong to `cpt-cf-user-groups-feature-retirement`.

## 5. Definitions of Done

### Native Store

- [x] `p1` - **ID**: `cpt-cf-user-groups-dod-group-management-store`

The system **MUST** create the group, write-state and operation tables on PostgreSQL and SQLite with a migration that can be rolled back. A unique index **MUST** keep names unique in a tenant. Repository code **MUST** be the only writer of these tables.

**Implements**:
- `cpt-cf-user-groups-algo-group-management-tenant-write`

**Touches**:
- DB: `cpt-cf-user-groups-db-native-groups`
- DB Table: `cpt-cf-user-groups-dbtable-user-groups`, `cpt-cf-user-groups-dbtable-user-group-write-state`, `cpt-cf-user-groups-dbtable-user-group-operations`
- Entities: `UserGroup`

### Management Operations

- [x] `p1` - **ID**: `cpt-cf-user-groups-dod-group-management-operations`

The system **MUST** offer the four group operations of this feature over REST and the SDK with equal checks and errors. REST routes **MUST** be registered through `OperationBuilder` and described in the AM OpenAPI document.

`user_groups.enabled` says whether the deployment uses native groups and is off by default. While it is off, a creation **MUST** be refused as a failed precondition with the reason `USER_GROUPS_DISABLED`, and reading, listing and renaming **MUST** keep working.

**Implements**:
- `cpt-cf-user-groups-flow-group-management-create`
- `cpt-cf-user-groups-flow-group-management-read`
- `cpt-cf-user-groups-flow-group-management-update`
- `cpt-cf-user-groups-algo-group-management-name`
- `cpt-cf-user-groups-algo-group-management-replay`

**Touches**:
- API: `GET, POST /account-management/v1/tenants/{tenant_id}/user-groups`
- API: `GET, PATCH /account-management/v1/tenants/{tenant_id}/user-groups/{group_id}`

### Permissions

- [x] `p1` - **ID**: `cpt-cf-user-groups-dod-group-management-permissions`

The system **MUST** register `gts.cf.core.am.user_group.v1~` with separately grantable `create`, `read`, `list`, `update` and `delete` permissions. A caller holding one of them **MUST NOT** gain another. The compiled caller scope **MUST** filter every row returned to the caller.

This holds for the answer to a repeated keyed request too, because it has the name of the group. The scope is compared with the group ID of the stored answer and not with the group, so the answer can still be given after the group is deleted. A caller whose grant has moved to another group gets the 404 of a hidden group, and the change is not made a second time. The permission for the operation and the visibility of the tenant are checked on every repetition.

**Implements**:
- `cpt-cf-user-groups-flow-group-management-read`

### Audit

- [x] `p1` - **ID**: `cpt-cf-user-groups-dod-group-management-audit`

The system **MUST** commit audit intent together with every change and deliver it at least once. A rolled-back change **MUST** leave no intent. The outbox **MUST** run with one processor on SQLite and report dead letters.

**Implements**:
- `cpt-cf-user-groups-algo-group-management-audit`

### Tenant Lifecycle

- [x] `p1` - **ID**: `cpt-cf-user-groups-dod-group-management-tenant`

The system **MUST** refuse to delete a tenant that has a group, also when the group is created at the same moment. Existing Resource Group checks and cleanup **MUST** stay unchanged.

**Implements**:
- `cpt-cf-user-groups-algo-group-management-tenant-block`

## 6. Acceptance Criteria

- [x] On PostgreSQL and SQLite two concurrent creations with one name end with one group and one refusal. The same holds for two renames.
- [x] `Admins` and `admins`, and `Ärzte` and `ärzte`, are the same name on both databases. Another tenant may use them.
- [x] `Admins` with a joiner, a variation selector or a filler is the same name as `Admins`, and the stored name keeps the character. With a zero width space or a control of the text direction it is refused.
- [x] A group in state `deleting` still holds its name. A group can change the letter case of its own name.
- [x] The refusal for a taken name contains neither the ID nor the state of the other group.
- [x] A repeated create with the same key returns the first group's ID and `Idempotency-Replayed: true` and leaves one group. The same key with another body gives 409. An error answer is not replayed. After 24 hours the key is free.
- [x] A repeated request whose caller lost the right to the group gives the 404 of a hidden group and changes nothing. With the right it gets its first answer, also after the group is deleted.
- [x] `Location` has the prefix of the gateway, in the first and in the repeated answer.
- [x] While `user_groups.enabled` is off, a new creation gives 400 with `USER_GROUPS_DISABLED`, and a repeated create with a stored answer still gets that answer. Existing groups can be read, listed and renamed.
- [x] A stale `If-Match` gives 412, a missing one 428. A patch without changes keeps the version.
- [x] Each permission works alone and does not open another operation. A hidden group is absent from pages and gives 404 on read.
- [x] A group and a tenant deletion that race never leave a group in a deleted tenant.
- [x] Every change made over REST and the SDK produces one audit line with the actor's ID, type and home tenant. A refused change is distinguishable from an accepted one.
- [x] No operation of this feature calls Resource Group.
