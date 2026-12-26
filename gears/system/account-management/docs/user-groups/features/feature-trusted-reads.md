---
description: "Behavior of the trusted membership reader in Account Management that tells authorization a user's direct groups and whether a group can receive a role."
---

# Feature: Trusted Reads

- [ ] `p1` - **ID**: `cpt-cf-user-groups-featstatus-trusted-reads-implemented`

<!-- reference to DECOMPOSITION entry -->
- [ ] `p1` - `cpt-cf-user-groups-feature-trusted-reads`

<!-- toc -->

- [1. Feature Context](#1-feature-context)
  - [1.1 Overview](#11-overview)
  - [1.2 Purpose](#12-purpose)
  - [1.3 Actors](#13-actors)
  - [1.4 References](#14-references)
- [2. Actor Flows (CDSL)](#2-actor-flows-cdsl)
  - [Load a User's Groups](#load-a-users-groups)
  - [Check a Group Before a New Assignment](#check-a-group-before-a-new-assignment)
- [3. Processes / Business Logic (CDSL)](#3-processes--business-logic-cdsl)
  - [Reader Registration](#reader-registration)
- [4. States (CDSL)](#4-states-cdsl)
- [5. Definitions of Done](#5-definitions-of-done)
  - [Identity Resolver SDK](#identity-resolver-sdk)
  - [Native Reader](#native-reader)
  - [Benchmark](#benchmark)
- [6. Acceptance Criteria](#6-acceptance-criteria)

<!-- /toc -->

## 1. Feature Context

### 1.1 Overview

Authorization asks AM two questions: which groups is this user a direct member of, and may this group receive a new role. The answers come from the primary database and are complete or an error.

This document describes the first version of the contract, `PlatformUserGroupReadApi` in a crate of AM. The [design](../DESIGN.md#trusted-reader-for-rbac) puts the [Identity Resolver](https://github.com/constructorfabric/gears-rust/pull/6984) in its place. `cpt-cf-user-groups-feature-identity-directory` makes that change. The reader and its guarantees stay. The second question then becomes `get_group_state`: AM gives the state of the group and the mark `role_assignable`, and the grant authority draws the conclusion.

### 1.2 Purpose

A user may have access through a group they are not allowed to browse. A public listing would hide that group, and its permission check would call authorization again. This reader does neither.

**Requirements**: `cpt-cf-user-groups-fr-direct-membership`, `cpt-cf-user-groups-fr-revocation`, `cpt-cf-user-groups-fr-isolation`, `cpt-cf-user-groups-fr-trusted-reads`, `cpt-cf-user-groups-nfr-read-latency`, `cpt-cf-user-groups-nfr-query-bound`, `cpt-cf-user-groups-nfr-rg-independence`

**Principles**: `cpt-cf-user-groups-principle-read-isolation`

### 1.3 Actors

| Actor | Role in Feature |
|-------|-----------------|
| `cpt-cf-user-groups-actor-authz` | Asks both questions on the platform plane |
| `cpt-cf-user-groups-actor-member` | Gains or loses access as links change |

### 1.4 References

- **PRD**: [PRD.md](../PRD.md)
- **Design**: [DESIGN.md](../DESIGN.md), sections [trusted reader](../DESIGN.md#trusted-reader-for-rbac), [wiring](../DESIGN.md#wiring-and-lifecycle) and [benchmark plan](../DESIGN.md#native-reader-benchmark-plan)
- **Dependencies**: `cpt-cf-user-groups-feature-direct-membership`

## 2. Actor Flows (CDSL)

**Use cases**: `cpt-cf-user-groups-usecase-recheck`

### Load a User's Groups

- [x] `p1` - **ID**: `cpt-cf-user-groups-flow-trusted-reads-load`

**Actor**: `cpt-cf-user-groups-actor-authz`

**Success Scenarios**:
- All direct groups of the user in their home tenant, including groups in state `deleting`. A user without groups gives an empty set.

**Error Scenarios**:
- The process has not accepted its grant mode yet.
- The database is unavailable or the call runs out of time.
- More links exist than any configuration allows.

**Steps**:
1. [x] - `p1` - The caller classifies the subject. Only a verified user with both IDs becomes a user reference - `inst-load-classify`
2. [x] - `p1` - The caller passes a platform context and the reference built from the verified home tenant and subject ID - `inst-load-call`
3. [x] - `p1` - DB: SELECT group IDs from user_group_memberships (user, tenant) through the reverse index, one row more than the highest maximum that can be configured, 10,000 - `inst-load-select`
4. [x] - `p1` - **IF** the extra row is present **RETURN** an error, never a shortened set. Log the tenant, not the user - `inst-load-overflow`
5. [x] - `p1` - **IF** the read fails or does not end within `user_groups.read_timeout_ms` **RETURN** an error, never an empty set - `inst-load-failure`
6. [x] - `p1` - **RETURN** the distinct group IDs - `inst-load-return`

**Why not the configured maximum.** While a higher `user_groups.max_groups_per_user` is rolled out, a new replica already accepts more groups than an old one is configured with. If the old one compared with its own maximum, a user who has just got one more group would lose all access there. For the same reason a maximum below what a user already has changes no answer. The user keeps every group and only cannot join another one.

**The time limit** is `user_groups.read_timeout_ms`, 2 seconds by default. It covers the wait for a database connection and holds for both questions. A timeout is logged as a warning with the question and the limit, without the user. A caller can also drop a call at any time. The connection is then free again as soon as the database has ended the statement.

**Each question is counted** in `am_dependency_health_total` with the target `user_group_reader` and one of the outcomes `answered`, `timeout`, `unavailable` and `inconsistent`. A question that the reader refuses without a read is `unavailable`, and so is a statement that the database did not answer, for example because the connection was lost. `inconsistent` stands for more than 10,000 links, a stored value that cannot be decoded and a call inside a database transaction. A call that the caller drops is not counted.

### Check a Group Before a New Assignment

- [x] `p1` - **ID**: `cpt-cf-user-groups-flow-trusted-reads-validate`

**Actor**: `cpt-cf-user-groups-actor-authz`

**Success Scenarios**:
- True for an active group of the given tenant while group grants are enabled.
- False for a group that is absent, belongs to another tenant or is being deleted, and for every group in `disabled` mode.

**Error Scenarios**:
- The process has not accepted its grant mode yet.
- The database is unavailable or the call runs out of time.
- The stored mode differs from the mode of this process, or none is stored.

**Steps**:
1. [x] - `p1` - The caller passes a platform context, the group's tenant and the group - `inst-validate-call`
2. [x] - `p1` - DB: SELECT user_groups (tenant, group) together with user_group_grant_mode in one statement on the primary - `inst-validate-select`
3. [x] - `p1` - **IF** the stored mode is not the mode of this process **RETURN** an error. Log both modes and the tenant - `inst-validate-mode`
4. [x] - `p1` - **RETURN** whether the mode is `required` and the group is `active` - `inst-validate-return`

**During the switch to `disabled`** the stored mode is `closing`. It is the mode of no process, so no process answers. The answer is an error and not false: after false the authority removes its reservation, but the switch can still fail or be cancelled, and then grants go on. After an error the reservation stays inert, and the check of the switch finds it.

False does not say why. An absent, a foreign and a deleting group and a deployment without group grants look the same to the caller.

## 3. Processes / Business Logic (CDSL)

### Reader Registration

- [x] `p1` - **ID**: `cpt-cf-user-groups-algo-trusted-reads-registration`

**Input**: AM configuration and database provider

**Output**: One bound reader

**Steps**:
1. [x] - `p1` - During `init` register the native reader in ClientHub by its type - `inst-reg-bind`
2. [x] - `p1` - Accept requests only after the grant mode check of `algo-direct-membership-mode` has passed. Until then **RETURN** an error for both questions - `inst-reg-ready`

AM does not call authorization during `init`, and the authorization gear resolves the reader in `post_init`. The two can start in either order.

`user_groups.enabled` changes nothing here. It stops new groups and members, and the existing ones still count.

## 4. States (CDSL)

None. The reader keeps no state and no cache.

## 5. Definitions of Done

### Identity Resolver SDK

- [x] `p1` - **ID**: `cpt-cf-user-groups-dod-trusted-reads-sdk`

The system **MUST** publish the crate `identity-resolver-sdk` with distinct tenant, user and group ID types, a tenant-qualified user reference and `PlatformUserGroupReadApi`. The crate **MUST NOT** depend on the AM crates, an IdP plugin or Resource Group. The trait **MUST NOT** have default bodies. The crate goes away with `cpt-cf-user-groups-dod-identity-directory-facts`.

**Implements**:
- `cpt-cf-user-groups-flow-trusted-reads-load`
- `cpt-cf-user-groups-flow-trusted-reads-validate`

**Touches**:
- Entities: `UserRef`

### Native Reader

- [x] `p1` - **ID**: `cpt-cf-user-groups-dod-trusted-reads-reader`

The system **MUST** answer each question with one statement on the primary. It **MUST NOT** call a policy check, the IdP, authorization or Resource Group, and **MUST NOT** expose a REST route. A user ID in an error, a log or a metric label is not allowed.

**Implements**:
- `cpt-cf-user-groups-flow-trusted-reads-load`
- `cpt-cf-user-groups-flow-trusted-reads-validate`
- `cpt-cf-user-groups-algo-trusted-reads-registration`

**Touches**:
- DB Table: `cpt-cf-user-groups-dbtable-user-group-memberships`, `cpt-cf-user-groups-dbtable-user-groups`

### Benchmark

- [ ] `p1` - **ID**: `cpt-cf-user-groups-dod-trusted-reads-benchmark`

The repository **MUST** contain a repeatable benchmark that follows the plan in the design and reports the latency percentiles, the number of statements and the pool wait. The measured numbers and the machine **MUST** be recorded in the design.

**Implements**:
- `cpt-cf-user-groups-flow-trusted-reads-load`

## 6. Acceptance Criteria

- [x] After a removal is confirmed, a read on another replica no longer returns the group.
- [x] A group the user cannot browse is returned.
- [x] For a user of tenant A who asks for a resource in tenant B only the groups of A are returned, also when the same user ID exists in B.
- [x] A Resource Group membership with the same group ID and user ID changes no answer.
- [x] A read makes one statement for 0, 3, 25, 26, 100 and the maximum number of groups.
- [x] A read with Resource Group slow or down gives the same answer and makes no call to it.
- [x] A database failure, a timeout and one link above 10,000 are errors.
- [x] In `disabled` mode every group is ineligible for a new assignment, while existing links are still returned.
- [ ] The p95 of the read grows by at most 10% from 300,000 to 3 million and 30 million links under equal load.
