---
description: "Requirements that License Manager places on license-enforcement, with the phase each one blocks, its acceptance check and its interim."
---

# UPSTREAM_REQS — License Enforcement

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

This document lists what License Manager needs from license-enforcement. License Manager receives what a tenant bought, from BSS or from an administrator, and issues it here as a Pack. It is the component behind the "License Management" actor of the [PRD](PRD.md), and it issues Packs the way the "Subscriptions" actor does today.

The ownership split is: license-enforcement owns Packs, grants, seat bindings and sub-grants. License Manager owns what was ordered, the result of each order, and the link from an order to its Pack. License Manager keeps no copy of grants or bindings and reads them here.

Every requirement has the status **Proposed — awaiting the license-enforcement owner**. The owner accepts it with a phase, rejects it, or replaces it with the interim. A rejected row changes the [License Manager PRD](../../license-manager/docs/PRD.md), not only this file. Nothing here claims that license-enforcement already provides the behavior.

Each requirement names the License Manager phase it blocks. License Manager phases are: 1 provisioning from BSS and by administrators, 2 named seats, 3 user shares, 4 child delegation, 5 scheduled replacement.

### 1.2 Requesting Gears

| Gear | Why it needs this gear |
|------|------------------------|
| License Manager (`gears/system/license-manager`) | It issues one Pack for the capability and seat Entitlements of each purchase, replaces it when the purchase changes, and suspends, reinstates and revokes it. From Phase 2 it binds seats, and from Phase 4 it delegates them to a direct child tenant. |

## 2. Requirements

### 2.1 License Manager

#### LE-U01 License Manager as an issuer of Packs

- [ ] `p1` - **ID**: `cpt-cf-license-enforcement-upreq-lm-issuer`

License Enforcement **MUST** accept the vendor operations on Packs and root grants from License Manager's service identity. The PDP **MUST** authorize that identity for the holder tenant. The operations are issue, replace, suspend, reinstate, revoke and renew. The PRD **MUST** name License Manager as an issuer next to Subscriptions, and as the component behind the "License Management" actor.

- **Rationale**: BSS sends each purchase to License Manager as its single entry for licenses and quotas, and License Manager issues the Pack. The PRD today names Subscriptions as the commercial entry point. It also says License Management "holds no licensing state of its own"; License Manager keeps order records and links, and no grants or bindings.
- **Source**: `gears/system/license-manager` ([PRD](../../license-manager/docs/PRD.md))
- **Blocks**: Phase 1, every Pack that License Manager issues.
- **Acceptance**: With a PDP grant for tenant T, License Manager's service identity issues a Pack to T and replaces, suspends, reinstates and revokes it. Without the grant, each call is denied. The PRD text names License Manager in both places.
- **Interim**: None.
- **Status**: Proposed — awaiting the license-enforcement owner.

#### LE-U02 Pack operations in a deleted tenant

- [ ] `p1` - **ID**: `cpt-cf-license-enforcement-upreq-deleted-tenant-operations`

License Enforcement **MUST** let License Manager's service identity revoke and read Packs and grants in a tenant that account-management reports as `deleted`. This **MUST** hold until the tenant is hard-deleted. The PRD **MUST** state what happens to the sub-grants of a deleted recipient tenant.

- **Rationale**: When a tenant is deleted, License Manager revokes its Packs and then verifies the result. The PRD lists the fate of sub-grants of a deleted recipient as an open question.
- **Source**: `gears/system/license-manager` ([PRD](../../license-manager/docs/PRD.md))
- **Blocks**: Completion of the tenant-deletion cascade in Phase 1.
- **Acceptance**: In a tenant with status `deleted`, revoke and read succeed for the authorized service identity. After the revoke no check in that tenant is granted from the Pack.
- **Interim**: License Manager keeps retrying the step and alerts the on-call owner. The cascade stays unfinished until the step succeeds.
- **Status**: Proposed — awaiting the license-enforcement owner.

#### LE-U03 Holder in a self-managed tenant

- [ ] `p2` - **ID**: `cpt-cf-license-enforcement-upreq-self-managed-holder`

License Enforcement **MUST** accept a holder that is a self-managed (barrier) tenant when the PDP authorizes License Manager's service identity for that tenant. Suspend, reinstate and revoke of a Pack **MUST** keep working when its holder becomes self-managed after the issue. The PRD **MUST** state which barrier mode the holder and recipient checks use.

- **Rationale**: A holder tenant is accepted only inside the caller's scope, as tenant-resolver reports it. By default tenant-resolver leaves a self-managed tenant out of descendant lookups, so an issue to such a tenant may be rejected.
- **Source**: `gears/system/license-manager` ([PRD](../../license-manager/docs/PRD.md))
- **Blocks**: Serving self-managed tenants. This is not part of Phase 1.
- **Acceptance**: With a PDP grant for a self-managed tenant, License Manager's service identity issues a Pack to it. The PRD names the barrier mode of each check.
- **Interim**: License Manager refuses an issue to a self-managed tenant, and a change for a tenant that became self-managed, with a typed reason.
- **Status**: Proposed — awaiting the license-enforcement owner.

#### LE-U04 Holder operations for work that no user started

- [ ] `p2` - **ID**: `cpt-cf-license-enforcement-upreq-holder-verbs-for-system-work`

License Enforcement **MUST** accept `unbind` and `recall` from License Manager's service identity when the PDP authorizes it for the holder tenant. This **MUST** hold when no user of that tenant started the work.

- **Rationale**: A seat must be released when its user leaves the tenant, and a delegation must be recalled when the child tenant is deleted. No administrator is present in either case. The PRD limits these operations to the holder's tenant administrator. For work that an administrator starts, License Manager forwards the administrator's own context.
- **Source**: `gears/system/license-manager` ([PRD](../../license-manager/docs/PRD.md))
- **Blocks**: The user lifecycle cascade of Phase 2 and the child-deletion cascade of Phase 4.
- **Acceptance**: With a PDP grant for tenant T, the service identity unbinds a seat in T and recalls a delegation that T gave. Without the grant, each call is denied.
- **Interim**: None for the cascades. Changes that an administrator starts do not depend on this.
- **Status**: Proposed — awaiting the license-enforcement owner.

#### LE-U05 Recall of several seats that refuses a bound one

- [ ] `p3` - **ID**: `cpt-cf-license-enforcement-upreq-guarded-recall`

License Enforcement **MUST** offer a recall of several sub-grants as one operation that is rejected as a whole when any of them is bound.

- **Rationale**: A parent may take back only seats that the child does not use. Today a recall of a whole delegation is atomic, and it unbinds bound seats.
- **Source**: `gears/system/license-manager` ([PRD](../../license-manager/docs/PRD.md))
- **Blocks**: Nothing; the interim covers Phase 4.
- **Acceptance**: A guarded recall of five sub-grants, one of them bound, changes nothing and names the bound one. With none bound, all five are recalled together.
- **Interim**: License Manager recalls seats one at a time and stops at the first bound one.
- **Status**: Proposed — awaiting the license-enforcement owner.

#### LE-U06 Replacement of a Pack at a stated later instant

- [ ] `p3` - **ID**: `cpt-cf-license-enforcement-upreq-scheduled-replace`

License Enforcement **MUST** accept a replacement of a Pack that takes effect at a stated later instant. License Manager **MUST** be able to cancel it before that instant.

- **Rationale**: A scheduled replacement must take effect in both enforcement gears at the same instant, with no call at that instant.
- **Source**: `gears/system/license-manager` ([PRD](../../license-manager/docs/PRD.md))
- **Blocks**: Phase 5 (scheduled replacement).
- **Acceptance**: A replacement scheduled for instant T does not change a check before T and applies at T. A cancelled replacement never applies.
- **Interim**: Until then every replacement takes effect at once.
- **Status**: Proposed — awaiting the license-enforcement owner.

## 3. Priorities

| Priority | Requirements |
|----------|--------------|
| p1 (critical) | `cpt-cf-license-enforcement-upreq-lm-issuer`, `cpt-cf-license-enforcement-upreq-deleted-tenant-operations` |
| p2 (important) | `cpt-cf-license-enforcement-upreq-self-managed-holder`, `cpt-cf-license-enforcement-upreq-holder-verbs-for-system-work` |
| p3 (nice-to-have) | `cpt-cf-license-enforcement-upreq-guarded-recall`, `cpt-cf-license-enforcement-upreq-scheduled-replace` |

## 4. Traceability

- **PRD**: [PRD.md](./PRD.md). When the owner accepts a requirement, an FR or NFR there covers its ID through a `Covers` field.
- **Design**: [DESIGN.md](./DESIGN.md)
- **Requesting PRD**: [License Manager PRD](../../license-manager/docs/PRD.md), section 10, cites these IDs with the phase each one blocks.
