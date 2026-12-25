---
description: "Requirements that License Manager places on account-management, with the phase each one blocks, its acceptance check and its interim."
---

# UPSTREAM_REQS — Account Management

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

This document lists what License Manager needs from account-management, the platform gear that owns tenants and tenant status. License Manager ends a tenant's licenses when the tenant is deleted, and from Phase 2 it releases a seat when its user leaves the tenant.

Every requirement has the status **Proposed — awaiting the account-management owner**. The owner accepts it with a phase, rejects it, or replaces it with the interim. A rejected row changes the [License Manager PRD](../../license-manager/docs/PRD.md), not only this file. Nothing here claims that account-management already provides the behavior.

Each requirement names the License Manager phase it blocks. License Manager phases are: 1 provisioning from BSS and by administrators, 2 named seats, 3 user shares, 4 child delegation, 5 scheduled replacement.

### 1.2 Requesting Gears

| Gear | Why it needs this gear |
|------|------------------------|
| License Manager (`gears/system/license-manager`) | It reads tenant status to start the tenant-deletion cascade. From Phase 2 it needs to know when a user leaves a tenant, so that the user's seat is released. |

## 2. Requirements

### 2.1 License Manager

#### AM-U01 Deleted is a final tenant status

- [ ] `p1` - **ID**: `cpt-cf-account-management-upreq-deleted-is-final`

A tenant that Account Management reports with status `deleted` **MUST NOT** return to `active` or `suspended`.

- **Rationale**: When a tenant is reported as `deleted`, License Manager revokes its Packs and deactivates its Quotas. That cannot be undone. The PRD limits status updates to `active` and `suspended`, and describes soft delete followed by hard deletion. It does not say that a restore is impossible.
- **Source**: `gears/system/license-manager` ([PRD](../../license-manager/docs/PRD.md))
- **Blocks**: Nothing. It confirms the assumption behind the Phase 1 tenant-deletion cascade.
- **Acceptance**: The PRD states the rule. No operation moves a tenant out of `deleted`.
- **Interim**: License Manager starts the cascade only from the status `deleted`, never from a missing tenant.
- **Status**: Proposed — awaiting the account-management owner.

#### AM-U02 Events for tenant status changes

- [ ] `p2` - **ID**: `cpt-cf-account-management-upreq-tenant-status-events`

Account Management **MUST** emit an event when a tenant's status changes to `suspended`, `active` or `deleted`, once the platform event bus is available.

- **Rationale**: License Manager must start the tenant-deletion cascade soon after the deletion. The PRD defers tenant lifecycle events until the Events and Audit Bus exists.
- **Source**: `gears/system/license-manager` ([PRD](../../license-manager/docs/PRD.md))
- **Blocks**: Nothing; the interim covers Phase 1.
- **Acceptance**: A consumer receives one event for each status change, with the tenant and the new status.
- **Interim**: License Manager reads the status of every tenant it holds records for at each periodic check.
- **Status**: Proposed — awaiting the account-management owner.

#### AM-U03 Signal that a user left a tenant

- [ ] `p2` - **ID**: `cpt-cf-account-management-upreq-user-lifecycle-signal`

Account Management **MUST** let License Manager learn that a user was deprovisioned from a tenant. An event or a read by user and tenant both satisfy this.

- **Rationale**: A user who left a tenant must not keep a seat. The PRD coordinates user provisioning and deprovisioning with the IdP, and defines no user lifecycle event.
- **Source**: `gears/system/license-manager` ([PRD](../../license-manager/docs/PRD.md))
- **Blocks**: The latency target of the Phase 2 user lifecycle cascade.
- **Acceptance**: After a user is deprovisioned from tenant T, License Manager learns it within the agreed time without listing all users of T.
- **Interim**: License Manager compares seat holders with the tenant-scoped user query at each periodic check. The seat is released later than the target.
- **Status**: Proposed — awaiting the account-management owner.

## 3. Priorities

| Priority | Requirements |
|----------|--------------|
| p1 (critical) | `cpt-cf-account-management-upreq-deleted-is-final` |
| p2 (important) | `cpt-cf-account-management-upreq-tenant-status-events`, `cpt-cf-account-management-upreq-user-lifecycle-signal` |
| p3 (nice-to-have) | None |

## 4. Traceability

- **PRD**: [PRD.md](./PRD.md). When the owner accepts a requirement, an FR or NFR there covers its ID through a `Covers` field.
- **Design**: [DESIGN.md](./DESIGN.md)
- **Requesting PRD**: [License Manager PRD](../../license-manager/docs/PRD.md), section 10, cites these IDs with the phase each one blocks.
