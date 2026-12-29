---
description: "RBAC requirements for native access groups, role delegation and retirement coordinated with Account Management."
status: draft
date: 2026-12-25
---

# PRD — RBAC Access Groups


<!-- toc -->

- [1. Overview](#1-overview)
  - [1.1 Purpose](#11-purpose)
  - [1.2 Background / Problem Statement](#12-background--problem-statement)
  - [1.3 Goals (Business Outcomes)](#13-goals-business-outcomes)
  - [1.4 Glossary](#14-glossary)
- [2. Actors](#2-actors)
  - [2.1 Human Actors](#21-human-actors)
  - [2.2 System Actors](#22-system-actors)
- [3. Operational Concept & Environment](#3-operational-concept--environment)
  - [3.1 Gear-Specific Environment Constraints](#31-gear-specific-environment-constraints)
- [4. Scope](#4-scope)
  - [4.1 In Scope](#41-in-scope)
  - [4.2 Out of Scope](#42-out-of-scope)
- [5. Functional Requirements](#5-functional-requirements)
  - [5.1 Ownership and membership](#51-ownership-and-membership)
  - [5.2 Authorization and isolation](#52-authorization-and-isolation)
  - [5.3 Lifecycle and accountability](#53-lifecycle-and-accountability)
- [6. Non-Functional Requirements](#6-non-functional-requirements)
  - [6.1 Gear-Specific NFRs](#61-gear-specific-nfrs)
  - [6.2 NFR Exclusions](#62-nfr-exclusions)
- [7. Public Library Interfaces](#7-public-library-interfaces)
  - [7.1 Public API Surface](#71-public-api-surface)
  - [7.2 External Integration Contracts](#72-external-integration-contracts)
- [8. Use Cases](#8-use-cases)
  - [8.1 Add a member to a group with roles](#81-add-a-member-to-a-group-with-roles)
  - [8.2 Evaluate access after removal](#82-evaluate-access-after-removal)
- [9. Acceptance Criteria](#9-acceptance-criteria)
- [10. Dependencies](#10-dependencies)
- [11. Assumptions](#11-assumptions)
- [12. Risks](#12-risks)
- [13. Open Questions](#13-open-questions)
- [14. Traceability](#14-traceability)

<!-- /toc -->

## 1. Overview

### 1.1 Purpose

Role-based access control (RBAC) would own access groups, direct memberships and assignments. Account Management (AM) would keep user and tenant management and coordinate retirement. This proposal revises the ownership assumption in [#6331](https://github.com/constructorfabric/gears-rust/issues/6331) for discussion in [#6375](https://github.com/constructorfabric/gears-rust/issues/6375). The documents stay with the AM proposal during that review.

### 1.2 Background / Problem Statement

The [current AM contract](../features/feature-user-groups.md) allows clients to manage groups through Resource Group (RG). A membership change can confer roles. RG can check every addition through [membership guards](../../../resource-group/resource-group-sdk/src/membership_guard.rs). These checks are optional and do not cover removal or deletion of a group with live assignments.

Authorization reads direct memberships even when a caller cannot browse the directory. As the resource inventory grows, unrelated records can increase the cost of checking access.

### 1.3 Goals (Business Outcomes)

- Ensure every change that can confer group access receives consistent authorization.
- Apply revocation on the next fresh check while preserving independent grants.
- Keep access checks predictable under growth in unrelated data.

### 1.4 Glossary

| Term | Definition |
|---|---|
| Access group (native user group) | A tenant-owned role recipient. It cannot authenticate. It remains an access group even without any role. |
| Direct membership | An explicit link between one user and one group in the same tenant. |
| Resource scope | The resources to which a grant applies, independent of the group receiving the role. |
| IdP | Identity provider authoritative for user identity and home tenant. |
| RBAC | Role-based access control. |

## 2. Actors

### 2.1 Human Actors

#### Tenant administrator

**ID**: `cpt-cf-user-groups-actor-manage`

- **Role**: Manages groups and membership in the selected tenant.
- **Needs**: Change membership within delegated authority.

#### Role administrator

**ID**: `cpt-cf-user-groups-actor-grant`

- **Role**: Grants and revokes group roles.
- **Needs**: Identify eligible groups and review the people receiving access.

#### User

**ID**: `cpt-cf-user-groups-actor-member`

- **Role**: Receives access through direct memberships.
- **Needs**: Gain or lose group-derived access as membership changes.

#### Operator or auditor

**ID**: `cpt-cf-user-groups-actor-audit`

- **Role**: Investigates changes and failed retirements.
- **Needs**: Identify the responsible actor and incomplete cleanup.

### 2.2 System Actors

#### Authorization service

**ID**: `cpt-cf-user-groups-actor-authz`

- **Role**: Evaluates grants and validates group assignment targets.
- **Needs**: Obtain complete direct memberships without directory permissions.

#### Management client

**ID**: `cpt-cf-user-groups-actor-client`

- **Role**: Uses the tenant-scoped API to manage and show groups and members.
- **Needs**: Resolve visible records with stable identifiers and explicit errors.

## 3. Operational Concept & Environment

### 3.1 Gear-Specific Environment Constraints

The [architecture manifest](../../../../../docs/ARCHITECTURE_MANIFEST.md), [project guidelines](../../../../../guidelines/README.md) and [AM requirements](../PRD.md) apply. The initial rollout covers new installations with no RG-backed user groups or grants. Existing deployments retain their current source until a separate transition under [#6331](https://github.com/constructorfabric/gears-rust/issues/6331) preserves their memberships and grants.

## 4. Scope

### 4.1 In Scope

- Native tenant-owned groups, direct membership, management operations, audit and retirement.
- Direct memberships and the state of a group for trusted authorization services.
- Names of users and groups that a viewer may see, and whether a user belongs to a tenant, for other gears.

### 4.2 Out of Scope

- Changes to current RG behavior, resource scopes, migration of active assignments, product integration and client application work.
- General-purpose teams, departments, billing attribution, seat allocation, dynamic groups, nesting, IdP group synchronization and service account membership. See [uses beyond role assignment](../ADR/0009-cpt-cf-account-management-adr-user-group-ownership.md#uses-beyond-role-assignment).
- The read contract for users belongs to [Identity Resolver #6984](https://github.com/constructorfabric/gears-rust/pull/6984). AM is its provider. That gear has no contract for groups.

## 5. Functional Requirements

The CPT IDs are canonical. UG labels preserve review references. UG-11 was retired. The [release checks](DESIGN.md#native-release-checks) describe tests required of the implementation.

### 5.1 Ownership and membership

#### Control of group changes (UG-01)

- [ ] `p1` - **ID**: `cpt-cf-user-groups-fr-ownership`

RBAC **MUST** own all native group and membership changes, including administrative and cleanup operations. Generic resource operations must never change a native grant recipient or its members.

- **Rationale**: Every write that can confer access needs the same checks.
- **Actors**: `cpt-cf-user-groups-actor-manage`

#### Group identity (UG-02)

- [ ] `p1` - **ID**: `cpt-cf-user-groups-fr-group-identity`

RBAC **MUST** give each group a stable identifier, one immutable tenant and a name that is unique in that tenant without regard to letter case and to characters that nobody can see. Groups are flat: a group cannot contain another group. Support rename and search.

- **Rationale**: Administrators need to recognize a group in a list and see from the group alone who receives its roles.
- **Actors**: `cpt-cf-user-groups-actor-manage`

#### User eligibility (UG-03)

- [ ] `p1` - **ID**: `cpt-cf-user-groups-fr-eligibility`

RBAC **MUST** obtain authoritative verification from AM of the proposed user type, existence and home tenant before linking. Reject a stale verification after the RBAC retirement block commits. Permit authorized removal even when the identity has disappeared.

- **Rationale**: A stale identifier or a service account must never acquire a user’s rights.
- **Actors**: `cpt-cf-user-groups-actor-manage`

#### Tenant management and lookup (UG-08)

- [ ] `p1` - **ID**: `cpt-cf-user-groups-fr-management`

RBAC **MUST** provide tenant-scoped REST and SDK operations to manage groups and direct members. Support paginated lookup in both directions with caller permissions applied.

- **Rationale**: Administrators need to review both a group’s members and a user’s groups.
- **Actors**: `cpt-cf-user-groups-actor-manage`, `cpt-cf-user-groups-actor-client`

### 5.2 Authorization and isolation

#### Delegation checks (UG-04)

- [ ] `p1` - **ID**: `cpt-cf-user-groups-fr-delegation`

RBAC **MUST** check both permission to add a member and authority to confer every current group role at its actual scope. A grant to a group requires authority over eligible present and future members. Serialize assignment and membership changes and enforce equivalent checks on imports and retries.

- **Rationale**: Changing the order of joining and assigning a role must never enable privilege escalation.
- **Actors**: `cpt-cf-user-groups-actor-manage`, `cpt-cf-user-groups-actor-grant`

#### Direct membership only (UG-05)

- [ ] `p1` - **ID**: `cpt-cf-user-groups-fr-direct-membership`

RBAC **MUST** confer group roles only through direct membership. Preserve tenant scope inheritance and authorization barriers.

- **Rationale**: The members of a group are exactly the people who receive its roles.
- **Actors**: `cpt-cf-user-groups-actor-grant`, `cpt-cf-user-groups-actor-member`

#### Revocation visibility (UG-06)

- [ ] `p1` - **ID**: `cpt-cf-user-groups-fr-revocation`

RBAC **MUST** exclude a removed link from every fresh authorization check after removal succeeds, including checks on other instances. Preserve independent grants.

- **Rationale**: Revocation must take effect even if other requests are in progress.
- **Actors**: `cpt-cf-user-groups-actor-member`, `cpt-cf-user-groups-actor-authz`

#### Independence from resource memberships (UG-09)

- [ ] `p1` - **ID**: `cpt-cf-user-groups-fr-isolation`

RBAC **MUST** derive native group eligibility and membership independently of generic resource memberships, even when identifiers coincide.

- **Rationale**: Unrelated resources must never alter user grants.
- **Actors**: `cpt-cf-user-groups-actor-authz`

#### Trusted authorization reads (UG-12)

- [ ] `p1` - **ID**: `cpt-cf-user-groups-fr-trusted-reads`

RBAC **MUST** restrict access to the complete group set of a user to its own evaluator, for a verified user in their home tenant. Preserve grants when profile data is unavailable or browsing is denied. Fail closed on incomplete membership data.

- **Rationale**: Membership determines access independently of what the caller can browse.
- **Actors**: `cpt-cf-user-groups-actor-authz`, `cpt-cf-user-groups-actor-member`

#### Names for a viewer (UG-13)

- [ ] `p2` - **ID**: `cpt-cf-user-groups-fr-viewer-names`

AM and RBAC **MUST** apply the viewer’s permissions to user and group names respectively. AM **MUST** require a separate permission to confirm tenant membership. Hidden and missing records look alike. A failed part fails the whole lookup. A refusal **MUST NOT** disclose whether the requested record or tenant exists.

- **Rationale**: A page that shows an ID in place of a name does not help its reader, and a shorter list would hide a failure.
- **Actors**: `cpt-cf-user-groups-actor-client`

### 5.3 Lifecycle and accountability

#### Deletion and recovery (UG-07)

- [ ] `p1` - **ID**: `cpt-cf-user-groups-fr-retirement`

RBAC **MUST** reject group deletion with live grants or blocking references. Otherwise delete only the group and links atomically. AM **MUST** obtain a durable RBAC block before deleting a user at the IdP. Deny new grants, additions and fresh access for that subject until safe cancellation releases the block or confirmation makes it permanent. After dispatch, require definitive rejection before cancellation. Preserve explicit revocations. Report confirmed deletion separately from incomplete cleanup. Block tenant retirement while groups or assignments remain. Recover interrupted work without repeating destructive actions blindly.

- **Rationale**: Incomplete cleanup can leave dangling access or remove unrelated users.
- **Actors**: `cpt-cf-user-groups-actor-manage`, `cpt-cf-user-groups-actor-audit`

#### Attribution and audit (UG-10)

- [ ] `p1` - **ID**: `cpt-cf-user-groups-fr-audit`

AM and RBAC **MUST** record the original actor’s ID, type and home tenant separately from the affected tenant, group and user. Protect the operation, outcome, reason and correlation ID. Correlate any deferred cleanup with the request and distinguish uncertain outcomes from confirmed changes.

- **Rationale**: Reviewers need to distinguish edits, denials and lifecycle cleanup.
- **Actors**: `cpt-cf-user-groups-actor-audit`

## 6. Non-Functional Requirements

### 6.1 Gear-Specific NFRs

Use the [AM deployment profile](../PRD.md) of 100,000 tenants, 300,000 users, 30,000 groups and 300,000 direct memberships. Evaluate the RBAC membership query separately from end-to-end RBAC. Calibrate the proposed latency budget against repeated measurements.

#### Membership read latency (UG-P1)

- [ ] `p1` - **ID**: `cpt-cf-user-groups-nfr-read-latency`

RBAC **MUST** keep the latency of direct membership reads predictable as unrelated links grow.

- **Threshold**: Proposed maximum 10% p95 growth at 3 million and 30 million links versus 300,000 links at equal sustainable load with fixed test users.
- **Rationale**: Authorization runs on each protected request.
- **Architecture Allocation**: [NFR allocation](DESIGN.md#nfr-allocation)

#### Bounded membership reads (UG-P2)

- [ ] `p1` - **ID**: `cpt-cf-user-groups-nfr-query-bound`

RBAC **MUST** retrieve a user’s direct groups in a bounded number of database requests.

- **Threshold**: One indexed query per user for 0, 3, 25, 26, 100 and the supported maximum number of groups.
- **Rationale**: Page boundaries must never multiply authorization calls.
- **Architecture Allocation**: [NFR allocation](DESIGN.md#nfr-allocation)

#### Large-tenant identity checks (UG-P3)

- [ ] `p1` - **ID**: `cpt-cf-user-groups-nfr-point-reads`

AM **MUST** verify a single identity with work independent of the tenant population.

- **Threshold**: Zero tenant-wide enumerations for admission, profile reads and deletion checks at 9,999, 10,000 and 15,000 users.
- **Rationale**: Large tenants need the same membership controls as small tenants.
- **Architecture Allocation**: [NFR allocation](DESIGN.md#nfr-allocation)

#### Failure and retry safety (UG-P4)

- [ ] `p1` - **ID**: `cpt-cf-user-groups-nfr-retry-safety`

RBAC **MUST** reject incomplete authorization reads and handle retried changes without duplicate effects. A repeated request gets its first answer only while the caller may still make this change. An error **MUST** say when the change may have been made.

- **Threshold**: Zero successful partial reads and zero duplicate or obsolete membership changes on replay of the same request within the retry window.
- **Rationale**: A lost acknowledgement must never restore a revoked grant.
- **Architecture Allocation**: [NFR allocation](DESIGN.md#nfr-allocation)

#### Resource Group fault isolation (UG-P5)

- [ ] `p1` - **ID**: `cpt-cf-user-groups-nfr-rg-independence`

RBAC **MUST** keep direct group reads independent of slow or unavailable RG membership operations once services are running.

- **Threshold**: Zero RG calls and identical group sets under injected RG latency or failure. An RBAC membership read failure yields an explicit error.
- **Rationale**: Unrelated resource traffic must not disrupt user membership checks.
- **Architecture Allocation**: [NFR allocation](DESIGN.md#nfr-allocation)

### 6.2 NFR Exclusions

No project-wide security, availability or testing baseline is waived.

## 7. Public Library Interfaces

### 7.1 Public API Surface

#### Group administration

- [ ] `p1` - **ID**: `cpt-cf-user-groups-interface-management`

- **Type**: REST and Rust SDK
- **Stability**: Experimental until accepted
- **Description**: Use the RBAC API to manage groups, inspect links and add or remove a direct member.
- **Breaking Change Policy**: Publish incompatible changes under a new major and retain the prior contract during migration.

#### Authorization reader

- [ ] `p1` - **ID**: `cpt-cf-user-groups-interface-authorization`

- **Type**: Local RBAC read. No contract for other gears
- **Stability**: Experimental until accepted
- **Description**: Give the complete direct group IDs of a user and the state of a group.
- **Breaking Change Policy**: Publish incompatible changes under a new major and retain the prior contract during migration.

#### Names for a viewer

- [ ] `p2` - **ID**: `cpt-cf-user-groups-interface-viewer-names`

- **Type**: AM plugin of the [Identity Resolver](https://github.com/constructorfabric/gears-rust/pull/6984) for users, and the RBAC management API for groups
- **Stability**: Experimental until accepted
- **Description**: Give the names of users and groups that a viewer may see, and say whether a user belongs to a tenant.
- **Breaking Change Policy**: Publish incompatible changes under a new major and retain the prior contract during migration.

### 7.2 External Integration Contracts

#### Identity verification

- [ ] `p1` - **ID**: `cpt-cf-user-groups-contract-idp`

- **Direction**: RBAC requests verification from AM, which queries its configured IdP.
- **Protocol/Format**: Versioned platform contract with the target home tenant and user ID.
- **Compatibility**: An unsupported verification cannot admit a new member.

#### Retirement coordination

- [ ] `p1` - **ID**: `cpt-cf-user-groups-contract-retirement`

- **Direction**: AM requests a durable block and then completion or cancellation from RBAC.
- **Protocol/Format**: Versioned platform contract with tenant, optional user, attempt ID and monotonic generation.
- **Compatibility**: Retry the same attempt safely. A stale cancellation cannot release a newer block or undo retirement.

#### Viewer lookups

- [ ] `p2` - **ID**: `cpt-cf-user-groups-contract-viewer`

- **Direction**: A gear asks the Identity Resolver for users and tenant membership, and AM answers. It asks RBAC for groups. Both run under the original viewer context.
- **Protocol/Format**: Contract of the Identity Resolver for users. RBAC management contract for groups.
- **Compatibility**: Apply visibility before lookup. Fail the request on incomplete results.

#### Reads for authorization

- [ ] `p1` - **ID**: `cpt-cf-user-groups-contract-reads`

- **Direction**: The built-in evaluator reads complete facts from the RBAC store.
- **Protocol/Format**: Internal to RBAC. A deployment with another evaluator needs a contract of its own for these facts.
- **Compatibility**: The reader fails closed on an incomplete read.

## 8. Use Cases

### 8.1 Add a member to a group with roles

- [ ] `p1` - **ID**: `cpt-cf-user-groups-usecase-add-member`

**Actor**: `cpt-cf-user-groups-actor-manage`

**Preconditions**: The group is active and the administrator can edit membership.

**Main Flow**:
1. The administrator selects a user and group in the same tenant.
2. RBAC verifies the user through AM and checks delegation for every current group role.
3. RBAC commits the link, replay result and audit intent together. A repeated request leaves one link.

**Postconditions**: The user receives the group roles that apply at the requested scope.

**Alternative Flows**: A foreign or missing user, an unsupported identity type or insufficient grant authority prevents the addition.

### 8.2 Evaluate access after removal

- [ ] `p1` - **ID**: `cpt-cf-user-groups-usecase-recheck`

**Actor**: `cpt-cf-user-groups-actor-authz`

**Preconditions**: An administrator has removed a direct link and received confirmation.

**Main Flow**:
1. The user requests a protected resource.
2. Authorization loads the current memberships and evaluates the remaining grants.

**Postconditions**: The removed link supplies no access, even on another instance.

**Alternative Flows**: Incomplete membership data prevents approval. A missing display label leaves the decision unchanged.

## 9. Acceptance Criteria

- [ ] A generic RG edit cannot add a native member or change an eligible group.
- [ ] Renaming a group preserves direct grants. A tenant never has two groups with the same name, also when they are created at the same time, or when the names differ only in letter case or in characters that nobody can see.
- [ ] Neither joining first nor assigning a role first bypasses delegation checks.
- [ ] Repeating an addition with its key within 24 hours after a lost response never restores a link that was removed in between.
- [ ] Removing one access path preserves another. Removing the last denies the next fresh check.
- [ ] Race a grant with group deletion. Exactly one can succeed. No live assignment points at a missing group. Deletion preserves user accounts.
- [ ] An old token cannot exercise direct or group grants after the retirement block. Recover a lost reply and reject stale releases. An IdP outage cannot restore access.
- [ ] Administrators can inspect both directions of membership without exposing hidden records.
- [ ] A gear shows a viewer the names that they may see. A hidden and a missing group look the same, and a failed lookup is an error.
- [ ] An auditor can distinguish a rejected action, a successful edit and lifecycle cleanup.
- [ ] The deployment meets the [performance and failure checks](DESIGN.md#native-release-checks).

## 10. Dependencies

| Dependency | Description | Criticality |
|---|---|---|
| Identity provider and [Fabric principal model](https://github.com/constructorfabric/gears-rust/issues/5505) | Confirm the user, supported subtype and home tenant. | p1 |
| RBAC | Own the group store, delegation checks, user grants and retirement blocks. | p1 |
| AM lifecycle | Coordinate retirement and recovery. | p1 |
| [Identity Resolver](https://github.com/constructorfabric/gears-rust/pull/6984) | Supply the names of users that a viewer may see, and the tenant membership check, with AM as the provider. | p2 |
| Audit gear ([#5736](https://github.com/constructorfabric/gears-rust/issues/5736)) | Protected audit records that can be queried. Retain durable audit intent until delivery is available. | p1 |

## 11. Assumptions

- New installations start with empty native group tables. Existing RG publication and cleanup continue unchanged.
- All native grant writers share the RBAC transactional boundary. V1 supports grants that cover all eligible present and future members. Reject policies requiring a different coordination protocol.
- User and tenant IDs are never reassigned. Managed deletion flows through AM. A vendor with independent deletion must provide equivalent retirement guarantees before enabling native grants.

## 12. Risks

| Risk | Impact | Mitigation |
|---|---|---|
| Mixed group authorities | Inconsistent access | Select a single principal source and verify the transition before enabling it. |
| Concurrent retirement | A stale addition or token could restore access | Serialize admissions with retirement. Deny until the outcome is known and reconcile after restart. |
| IdP outage during deletion | A live user may temporarily lose access | Expose pending status, alert on age and require definitive evidence to release the block. |
| Incomplete actor records | An incorrect name could appear in an audit view | Preserve the record and omit the unresolved name. |

## 13. Open Questions

- What maximum direct membership count and latency budget can the deployment sustain under concurrent load?
- Before rollout, AM and authorization owners must agree on [#6375](https://github.com/constructorfabric/gears-rust/issues/6375), including how external IdP deletions participate in retirement and how restricted platform calls authenticate each peer.
- Which existing installations can preserve effective grants and delegation boundaries when migrating to flat RBAC groups?

## 14. Traceability

- **Design**: [Access Groups](DESIGN.md) and [verification matrix](DESIGN.md#native-release-checks).
- **ADRs**: [ADR-0009](../ADR/0009-cpt-cf-account-management-adr-user-group-ownership.md) · [ADR-0011](../ADR/0011-cpt-cf-account-management-adr-flat-user-groups.md).
- **Parent specification**: [Current AM requirements](../PRD.md#56-user-groups-management), [AM design](../DESIGN.md) and [decomposition](../DECOMPOSITION.md).
- **Features**: [Current RG delegation](../features/feature-user-groups.md) remains in force during review.

Before accepting ADR-0009 and ADR-0011, reconcile the parent documents with the [affected decisions](../ADR/0009-cpt-cf-account-management-adr-user-group-ownership.md#affected-decisions). The wider epic also tracks migration, role-engine integration and end-to-end benchmarks.
