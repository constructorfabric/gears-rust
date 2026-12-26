---
description: "Splits the Account Management user groups design into five features with their dependencies and coverage."
---

# Decomposition: Account Management User Groups

**Overall implementation status:**
- [ ] `p1` - **ID**: `cpt-cf-user-groups-status-overall`

<!-- toc -->

- [1. Overview](#1-overview)
- [2. Entries](#2-entries)
  - [2.1 Group Management - HIGH](#21-group-management---high)
  - [2.2 Direct Membership - HIGH](#22-direct-membership---high)
  - [2.3 Trusted Reads - HIGH](#23-trusted-reads---high)
  - [2.4 Retirement - HIGH](#24-retirement---high)
  - [2.5 Identity Directory - HIGH](#25-identity-directory---high)
- [3. Feature Dependencies](#3-feature-dependencies)

<!-- /toc -->

## 1. Overview

This document splits the [User Groups design](DESIGN.md) into five features. Every functional requirement, NFR, principle, constraint, component, sequence and table of the [PRD](PRD.md) and the design belongs to exactly one of them. The parent [AM decomposition](../DECOMPOSITION.md) keeps its own entry for the existing Resource Group delegation until ADR-0009 is accepted. Groups are flat under ADR-0011, so no feature covers nesting.

**Strategy.** Each feature ends with behavior that can be tested through a public surface. The first four follow the life of a grant recipient: a group exists, users join it, authorization reads it, it goes away. The fifth puts AM behind the [Identity Resolver](https://github.com/constructorfabric/gears-rust/pull/6984), the gear that authorization and other gears ask.

**Delivery gate.** A deployment may enable group grants only when features 2.1 to 2.4 and the plugin for complete facts of feature 2.5 are complete, because authorization asks the Identity Resolver. Until then no group can receive a role. The plugin for names does not block that gate.

**Work outside this decomposition.** Point verification of a user is part of the AM IdP contract and belongs to `cpt-cf-account-management-feature-idp-user-operations-contract` in the parent system. Features below consume it. The guard that keeps members out of the old Resource Group type belongs to `cpt-cf-account-management-feature-user-groups`. The contracts that authorization and other gears call belong to the Identity Resolver.

**Traceability.** The artifacts are registered as DOCS-ONLY, like the nested Tenant Resolver Plugin system. The code lives in the parent gear and carries no markers for this namespace.

## 2. Entries

### 2.1 [Group Management](features/feature-group-management.md) - HIGH

- [ ] `p1` - **ID**: `cpt-cf-user-groups-feature-group-management`

- **Purpose**: Give a tenant administrator groups that only AM can change. The feature brings the native store, the unique names, the permissions and the audit path that every later change uses.

- **Depends On**: None in this system. Uses tenant resolution from `cpt-cf-account-management-feature-tenant-hierarchy-management` and the error envelope from `cpt-cf-account-management-feature-errors-observability`.

- **Scope**:
  - Create, read, list and rename groups over REST and the SDK
  - Tenant write serialization and unique names in a tenant
  - ETag preconditions and replay of keyed requests
  - Permission targets for groups and memberships
  - Audit intent committed with each change through the ToolKit outbox
  - Block tenant deletion while the tenant has groups

- **Out of scope**:
  - Membership links and grant checks, owned by `direct-membership`
  - Group deletion, owned by `retirement`
  - Any change to Resource Group types, storage or cleanup

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-user-groups-fr-ownership`
  - [ ] `p1` - `cpt-cf-user-groups-fr-group-identity`
  - [ ] `p1` - `cpt-cf-user-groups-fr-management`
  - [ ] `p1` - `cpt-cf-user-groups-fr-audit`

- **Design Principles Covered**:

  - [ ] `p1` - `cpt-cf-user-groups-principle-one-writer`

- **Design Constraints Covered**:

  - None

- **Domain Model Entities**:
  - User group

- **Design Components**:

  - [ ] `p1` - `cpt-cf-user-groups-component-management`

- **API**:
  - GET /account-management/v1/tenants/{tenant_id}/user-groups
  - POST /account-management/v1/tenants/{tenant_id}/user-groups
  - GET /account-management/v1/tenants/{tenant_id}/user-groups/{group_id}
  - PATCH /account-management/v1/tenants/{tenant_id}/user-groups/{group_id}

- **Sequences**:

  - None

- **Data**:

  - [ ] `p3` - `cpt-cf-user-groups-db-native-groups`
  - `cpt-cf-user-groups-dbtable-user-groups`
  - `cpt-cf-user-groups-dbtable-user-group-write-state`
  - `cpt-cf-user-groups-dbtable-user-group-operations`

### 2.2 [Direct Membership](features/feature-direct-membership.md) - HIGH

- [ ] `p1` - **ID**: `cpt-cf-user-groups-feature-direct-membership`

- **Purpose**: Add and remove members without letting anyone confer a role they cannot assign. Each addition verifies the user with the IdP and the editor with the grant authority.

- **Depends On**: `cpt-cf-user-groups-feature-group-management`, `cpt-cf-account-management-feature-idp-user-operations-contract`

- **Scope**:
  - Add and remove one direct member, list members, look up memberships by user or by group
  - Identity, type and home tenant verification through the IdP point read
  - Grant guard contract in the AM SDK, its registration and the `required` and `disabled` modes
  - Admission deadline, revision check, removals of the same user and the limit on groups per user
  - Test grant authority for both assignment policies

- **Out of scope**:
  - Role assignment rules, owned by the grant authority
  - Membership reads for authorization, owned by `trusted-reads`

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-user-groups-fr-eligibility`
  - [ ] `p1` - `cpt-cf-user-groups-fr-delegation`
  - [ ] `p1` - `cpt-cf-user-groups-nfr-point-reads`
  - [ ] `p1` - `cpt-cf-user-groups-nfr-retry-safety`

- **Design Principles Covered**:

  - None

- **Design Constraints Covered**:

  - [ ] `p1` - `cpt-cf-user-groups-constraint-tenant-context`
  - [ ] `p1` - `cpt-cf-user-groups-constraint-deployment`

- **Domain Model Entities**:
  - Direct membership

- **Design Components**:

  - None. Extends the management component of feature 2.1.

- **API**:
  - GET /account-management/v1/tenants/{tenant_id}/user-groups/{group_id}/members
  - PUT /account-management/v1/tenants/{tenant_id}/user-groups/{group_id}/members/{user_id}
  - DELETE /account-management/v1/tenants/{tenant_id}/user-groups/{group_id}/members/{user_id}
  - GET /account-management/v1/tenants/{tenant_id}/user-group-memberships

- **Sequences**:

  - `cpt-cf-user-groups-seq-add-member`

- **Data**:

  - `cpt-cf-user-groups-dbtable-user-group-memberships`
  - `cpt-cf-user-groups-dbtable-user-group-removals`
  - `cpt-cf-user-groups-dbtable-user-group-grant-mode`

### 2.3 [Trusted Reads](features/feature-trusted-reads.md) - HIGH

- [ ] `p1` - **ID**: `cpt-cf-user-groups-feature-trusted-reads`

- **Purpose**: Tell authorization which groups a verified user belongs to, completely and from the primary database, whatever the caller may browse.

- **Depends On**: `cpt-cf-user-groups-feature-direct-membership`

- **Scope**:
  - Direct group IDs in one indexed query, and whether a group can get a new assignment
  - First version of the contract: the crate `identity-resolver-sdk` of AM with tenant-qualified references and `PlatformUserGroupReadApi`. Feature 2.5 replaces it
  - Explicit failure on incomplete, unavailable or oversized results
  - Reader registration and readiness checks
  - Native reader benchmark and fault injection for Resource Group

- **Out of scope**:
  - Role evaluation, scope inheritance and barriers
  - The plugin of the Identity Resolver, owned by `identity-directory`
  - A reader in another process than AM, see [Services in Platform 1.0](DESIGN.md#services-in-platform-10)

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-user-groups-fr-direct-membership`
  - [ ] `p1` - `cpt-cf-user-groups-fr-revocation`
  - [ ] `p1` - `cpt-cf-user-groups-fr-isolation`
  - [ ] `p1` - `cpt-cf-user-groups-fr-trusted-reads`
  - [ ] `p1` - `cpt-cf-user-groups-nfr-read-latency`
  - [ ] `p1` - `cpt-cf-user-groups-nfr-query-bound`
  - [ ] `p1` - `cpt-cf-user-groups-nfr-rg-independence`

- **Design Principles Covered**:

  - [ ] `p1` - `cpt-cf-user-groups-principle-read-isolation`

- **Design Constraints Covered**:

  - None

- **Domain Model Entities**:
  - Direct membership, read only

- **Design Components**:

  - [ ] `p1` - `cpt-cf-user-groups-component-reader`

- **API**:
  - `PlatformUserGroupReadApi`, in-process SDK only, until feature 2.5 replaces it. No REST route.

- **Sequences**:

  - `cpt-cf-user-groups-seq-recheck`

- **Data**:

  - None. Reads the tables of features 2.1 and 2.2.

### 2.4 [Retirement](features/feature-retirement.md) - HIGH

- [ ] `p1` - **ID**: `cpt-cf-user-groups-feature-retirement`

- **Purpose**: Remove groups and users without cutting live access or leaving links behind, including after a lost response or a restart.

- **Depends On**: `cpt-cf-user-groups-feature-direct-membership`, `cpt-cf-user-groups-feature-trusted-reads`

- **Scope**:
  - Group deletion with its `deleting` state, blocker check, monitor and recovery
  - User deletion phases on the existing pending deprovision record, link cleanup and retention
  - Report of links whose user no longer exists

- **Out of scope**:
  - Tenant deletion itself. Feature 2.1 blocks it while groups remain.
  - Existing Resource Group cleanup, which runs unchanged

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-user-groups-fr-retirement`

- **Design Principles Covered**:

  - None

- **Design Constraints Covered**:

  - None

- **Domain Model Entities**:
  - User group
  - Direct membership

- **Design Components**:

  - None. Extends the management component of feature 2.1.

- **API**:
  - DELETE /account-management/v1/tenants/{tenant_id}/user-groups/{group_id}
  - GET /account-management/v1/tenants/{tenant_id}/user-group-deletions/{operation_id}

- **Sequences**:

  - None

- **Data**:

  - `cpt-cf-user-groups-dbtable-pending-user-deprovisions`

### 2.5 [Identity Directory](features/feature-identity-directory.md) - HIGH

- [ ] `p1` - **ID**: `cpt-cf-user-groups-feature-identity-directory`

- **Purpose**: Make AM a provider behind the Identity Resolver. One plugin gives authorization the complete facts, the other one gives the names that a viewer may see. Callers stay the same when another provider takes the place of AM.

- **Depends On**: `cpt-cf-user-groups-feature-group-management`, `cpt-cf-user-groups-feature-trusted-reads`, `cpt-cf-account-management-feature-idp-user-operations-contract`. Uses the contracts of the Identity Resolver.

- **Scope**:
  - Plugin for complete facts: the direct groups of a user, the state of a group and its mark `role_assignable`
  - Removal of the first version of the contract with its crate in AM
  - Plugin for a viewer (`p2`): names of users and groups, and whether a user belongs to a tenant
  - Permission `user_tenant_verify`
  - Conformance suites of the Identity Resolver against both plugins

- **Out of scope**:
  - The contracts, the selection of a plugin and the REST role, owned by the Identity Resolver
  - The plugin as a crate of its own beside authorization, see [Services in Platform 1.0](DESIGN.md#services-in-platform-10)
  - Changes in the gears that ask the Identity Resolver

- **Requirements Covered**:

  - None of its own. The plugin for complete facts gives `cpt-cf-user-groups-fr-trusted-reads` of feature 2.3 its outer contract. The PRD has no requirement for names.

- **Design Principles Covered**:

  - None

- **Design Constraints Covered**:

  - None

- **Domain Model Entities**:
  - User group and direct membership, read only. Names of users come from the IdP and are not stored.

- **Design Components**:

  - None. Extends the reader component of feature 2.3 and the management component of feature 2.1.

- **API**:
  - `IdentityResolverApi` and `IdentityDirectoryApi` of the Identity Resolver, as a plugin. No REST route of AM.

- **Sequences**:

  - None

- **Data**:

  - None. Reads the tables of features 2.1 and 2.2.

---

## 3. Feature Dependencies

```text
cpt-cf-user-groups-feature-group-management
    ↓
cpt-cf-user-groups-feature-direct-membership
    ↓
cpt-cf-user-groups-feature-trusted-reads
    ↓
    ├─→ cpt-cf-user-groups-feature-retirement
    └─→ cpt-cf-user-groups-feature-identity-directory
```

**Dependency Rationale**:

- `cpt-cf-user-groups-feature-direct-membership` requires `cpt-cf-user-groups-feature-group-management`: links reference groups and use the same write serialization, replay records and audit path.
- `cpt-cf-user-groups-feature-trusted-reads` requires `cpt-cf-user-groups-feature-direct-membership`: it reads the links and depends on the grant mode.
- `cpt-cf-user-groups-feature-retirement` requires `cpt-cf-user-groups-feature-trusted-reads`: keeping access during a pending deletion is a property of the reader.
- `cpt-cf-user-groups-feature-identity-directory` requires `cpt-cf-user-groups-feature-trusted-reads`: its plugin for complete facts is the new outer contract of that reader.
- `cpt-cf-user-groups-feature-retirement` and `cpt-cf-user-groups-feature-identity-directory` are independent of each other and can be developed in parallel.
