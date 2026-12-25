---
description: "Requirements that License Manager places on platform authorization (the PDP behind authz-resolver), with the phase each one blocks and its acceptance check."
---

# UPSTREAM_REQS — AuthZ Resolver

<!-- toc -->

- [1. Overview](#1-overview)
  - [1.1 Purpose](#11-purpose)
  - [1.2 Requesting Gears](#12-requesting-gears)
- [2. Requirements](#2-requirements)
  - [2.1 License Manager](#21-license-manager)
- [3. Priorities](#3-priorities)
- [4. Traceability](#4-traceability)

<!-- /toc -->

## 1. Overview

### 1.1 Purpose

This document lists what License Manager needs from platform authorization, the PDP that authz-resolver fronts. License Manager's background work runs as its own service identity, and the PDP authorizes each step for the tenant of the trigger. License Manager builds no scope of its own.

The [authorization design](../../../../docs/arch/authorization/DESIGN.md) says a service-to-service context passes through the standard pipeline with no change to the resolver. These requirements are therefore about what the platform policy can express and what it grants, not about new resolver code.

Every requirement has the status **Proposed — awaiting the platform authorization owner**. The owner accepts it with a phase, rejects it, or replaces it with the interim. A rejected row changes the [License Manager PRD](../../license-manager/docs/PRD.md), not only this file.

Each requirement names the License Manager phase it blocks. License Manager phases are: 1 provisioning from BSS and by administrators, 2 named seats, 3 user shares, 4 child delegation, 5 scheduled replacement.

### 1.2 Requesting Gears

| Gear | Why it needs this gear |
|------|------------------------|
| License Manager (`gears/system/license-manager`) | Its provisioning from BSS, retries, cleanup after expiry and tenant-deletion cascade have no user behind them. Each of these calls license-enforcement, quota-enforcement and account-management in the tenant of the trigger. |

## 2. Requirements

### 2.1 License Manager

#### AZ-U01 Permissions for License Manager's service identity

- [ ] `p1` - **ID**: `cpt-cf-authz-resolver-upreq-lm-service-identity-permissions`

The platform policy **MUST** be able to grant License Manager's service identity a named set of operations for one target tenant. The set is: Pack issue, replace, suspend, reinstate, revoke, renew and read in license-enforcement; Quota create, update, deactivate and read in quota-enforcement; tenant status read in account-management. The grant **MUST** apply to work that no user started.

- **Rationale**: The target tenant comes from the trigger: the tenant of a BSS order, the tenant of an administrator's request, or the tenant of a stored record. Without this grant License Manager cannot provision anything in Phase 1.
- **Source**: `gears/system/license-manager` ([PRD](../../license-manager/docs/PRD.md))
- **Blocks**: Phase 1.
- **Acceptance**: License Manager's service-to-service context passes the PDP for a listed operation in the granted tenant. It is denied for an operation or a tenant outside the grant.
- **Interim**: None.
- **Status**: Proposed — awaiting the platform authorization owner.

#### AZ-U02 The grant covers a deleted tenant

- [ ] `p1` - **ID**: `cpt-cf-authz-resolver-upreq-lm-deleted-tenant-scope`

The grant of AZ-U01 **MUST** stay valid for a tenant that account-management reports as `deleted`, until the tenant is hard-deleted.

- **Rationale**: License Manager revokes Packs and deactivates Quotas of a deleted tenant, then verifies the result. Neither enforcement gear nor the PDP states today that these calls are allowed in a deleted tenant.
- **Source**: `gears/system/license-manager` ([PRD](../../license-manager/docs/PRD.md))
- **Blocks**: Completion of the tenant-deletion cascade in Phase 1.
- **Acceptance**: For a tenant with status `deleted`, the PDP allows revoke, deactivate and read for License Manager's service identity. It denies issue and create.
- **Interim**: License Manager keeps retrying the step and alerts the on-call owner.
- **Status**: Proposed — awaiting the platform authorization owner.

#### AZ-U03 The grant can reach a direct child and a self-managed tenant

- [ ] `p2` - **ID**: `cpt-cf-authz-resolver-upreq-lm-child-and-self-managed-scope`

The platform policy **MUST** be able to extend the grant of AZ-U01 to a direct child of the trigger's tenant. It **MUST** also be able to extend it to a self-managed (barrier) tenant. For seat work that no user started, the grant **MUST** be able to include `unbind` and `recall` in license-enforcement.

- **Rationale**: A delegation to a child writes in the child's tenant on the parent's request. A self-managed tenant sits behind a barrier that default lookups do not cross. Seats are released without an administrator when a user leaves.
- **Source**: `gears/system/license-manager` ([PRD](../../license-manager/docs/PRD.md))
- **Blocks**: The user lifecycle cascade of Phase 2, Phase 4 (child delegation), and serving self-managed tenants.
- **Acceptance**: With the extended grant, the service identity writes in a direct child of the trigger's tenant and in a self-managed tenant. Without it, both are denied.
- **Interim**: License Manager refuses an issue to a self-managed tenant with a typed reason. Changes that an administrator starts use the administrator's own context.
- **Status**: Proposed — awaiting the platform authorization owner.

## 3. Priorities

| Priority | Requirements |
|----------|--------------|
| p1 (critical) | `cpt-cf-authz-resolver-upreq-lm-service-identity-permissions`, `cpt-cf-authz-resolver-upreq-lm-deleted-tenant-scope` |
| p2 (important) | `cpt-cf-authz-resolver-upreq-lm-child-and-self-managed-scope` |
| p3 (nice-to-have) | None |

## 4. Traceability

- **PRD**: authz-resolver has no PRD yet. When one is created, it covers these IDs through `Covers` fields.
- **Design**: [authorization design](../../../../docs/arch/authorization/DESIGN.md)
- **Requesting PRD**: [License Manager PRD](../../license-manager/docs/PRD.md), section 10, cites these IDs with the phase each one blocks.
