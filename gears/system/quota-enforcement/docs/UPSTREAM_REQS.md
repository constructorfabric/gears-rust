---
description: "Requirements that License Manager places on quota-enforcement, with the phase each one blocks, its acceptance check and its interim."
---

# UPSTREAM_REQS — Quota Enforcement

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

This document lists what License Manager needs from quota-enforcement. License Manager turns what a tenant bought into Quotas here and into a Pack in license-enforcement. It is the component that the "Quota Manager" actor of the [PRD](PRD.md) describes for licensing Quotas.

Every requirement has the status **Proposed — awaiting the quota-enforcement owner**. The owner accepts it with a phase, rejects it, or replaces it with the interim. A rejected row changes the [License Manager PRD](../../license-manager/docs/PRD.md), not only this file. Nothing here claims that quota-enforcement already provides the behavior.

Each requirement names the License Manager phase it blocks. License Manager phases are: 1 provisioning from BSS and by administrators, 2 named seats, 3 user shares, 4 child delegation, 5 scheduled replacement.

### 1.2 Requesting Gears

| Gear | Why it needs this gear |
|------|------------------------|
| License Manager (`gears/system/license-manager`) | It writes one licensing Quota for each capacity Entitlement a tenant holds, changes it when the purchase changes, and deactivates it on revoke or cleanup. From Phase 3 it also writes user Quotas for shares. |

## 2. Requirements

### 2.1 License Manager

#### QE-U01 Quota writes from License Manager's service identity

- [ ] `p1` - **ID**: `cpt-cf-quota-enforcement-upreq-lm-service-identity`

Quota Enforcement **MUST** accept Quota create, update, deactivate and read from License Manager's service identity when the PDP authorizes that identity for the Quota's tenant. This **MUST** hold when no user of that tenant started the work.

- **Rationale**: Provisioning from BSS, retries, cleanup after expiry and the tenant-deletion cascade have no tenant user behind them. The PRD today lets Quota Manager act "only within the original caller's tenant scope" and rejects cross-tenant operations (§5.2, source value semantics).
- **Source**: `gears/system/license-manager` ([PRD](../../license-manager/docs/PRD.md))
- **Blocks**: Phase 1, all Quota writes that License Manager makes.
- **Acceptance**: With a PDP grant for tenant T, License Manager's service identity creates, updates, deactivates and reads a Quota in T. Without the grant, each call is denied.
- **Interim**: None.
- **Status**: Proposed — awaiting the quota-enforcement owner.

#### QE-U02 License Manager named as the Quota Manager for licensing Quotas

- [ ] `p1` - **ID**: `cpt-cf-quota-enforcement-upreq-lm-quota-manager-actor`

The quota-enforcement PRD **MUST** name License Manager as the component behind the "Quota Manager" actor for licensing Quotas. The actor text **MUST** limit that role to provisioning and redistribution. Plan templates and editions **MUST NOT** be assigned to License Manager; BSS Products owns them.

- **Rationale**: Each fact needs one owner. quota-enforcement owns Quotas, usage and leases. License Manager owns what was ordered and the link from an order to its Quotas. The actor text today also gives the license-pack catalog and plan templates to Quota Manager.
- **Source**: `gears/system/license-manager` ([PRD](../../license-manager/docs/PRD.md))
- **Blocks**: No runtime behavior. It is needed before the License Manager PRD is approved.
- **Acceptance**: The actor section names License Manager and links its PRD. No text assigns plan templates or a license-pack catalog to it.
- **Interim**: The License Manager PRD states the mapping on its side.
- **Status**: Proposed — awaiting the quota-enforcement owner.

#### QE-U03 Licensing Quotas written only by License Manager

- [ ] `p1` - **ID**: `cpt-cf-quota-enforcement-upreq-licensing-source-writer`

Quota Enforcement **MUST** allow only License Manager's service identity to create, update or deactivate a Quota whose `source` is `licensing`.

- **Rationale**: BSS sends purchased capacity through License Manager as its single quota target. A second writer on one tenant and metric would add capacity that nobody sold. The PRD today applies the same mutation rules to every `source` value.
- **Source**: `gears/system/license-manager` ([PRD](../../license-manager/docs/PRD.md))
- **Blocks**: Nothing in Phase 1; the interim covers it. It is needed before a second writer of licensing Quotas exists.
- **Acceptance**: A write of a licensing Quota by any other identity is denied. The same write by License Manager's service identity is accepted.
- **Interim**: License Manager changes only Quotas that are linked to its own records. Its periodic check reports any other licensing Quota on the same tenant and metric.
- **Status**: Proposed — awaiting the quota-enforcement owner.

#### QE-U04 Validity window applied before any engine runs

- [ ] `p1` - **ID**: `cpt-cf-quota-enforcement-upreq-window-cutoff-in-core`

Quota Enforcement **MUST** exclude a Quota that is outside its validity window before any engine or policy evaluates a request. For a licensing Quota the end of the window **MUST** be exclusive. A policy **MUST NOT** be able to admit a new debit or lease against an out-of-window Quota. A lease opened inside the window **MUST** still be able to settle.

- **Rationale**: A purchase ends at its end date with no call from License Manager, so the window is the only cutoff. Today only the default engine skips an out-of-window Quota. The core leaves the decision to the engine, the `cel` environment has no window and no time, and the window end is inclusive. A `cel` policy on a licensed metric therefore reopens expired capacity for every tenant on that metric.
- **Source**: `gears/system/license-manager` ([PRD](../../license-manager/docs/PRD.md)); code: `quota-enforcement/src/domain/quotas/window.rs`, `plugins/quota-enforcement-engine-most-restrictive/src/lib.rs`, `plugins/quota-enforcement-engine-cel/src/lib.rs`
- **Blocks**: Phase 3 (user shares). Phase 1 ships with the interim.
- **Acceptance**: With any engine, including a `cel` policy on the metric, a Quota after its window end admits no new debit or lease. A Quota before its window start admits none. A debit at the exact end instant of a licensing Quota is denied.
- **Interim**: Phase 1 has the stated precondition "no `cel` policy on a licensed metric". License Manager writes the window end one step earlier, so the end instant is excluded.
- **Status**: Proposed — awaiting the quota-enforcement owner.

#### QE-U05 Quota operations in a deleted tenant

- [ ] `p1` - **ID**: `cpt-cf-quota-enforcement-upreq-deleted-tenant-operations`

Quota Enforcement **MUST** let License Manager's service identity deactivate and read Quotas in a tenant that account-management reports as `deleted`. This **MUST** hold until the tenant is hard-deleted.

- **Rationale**: When a tenant is deleted, License Manager deactivates its licensing Quotas and then verifies the result. The PRD does not state how Quota operations behave for a deleted tenant.
- **Source**: `gears/system/license-manager` ([PRD](../../license-manager/docs/PRD.md))
- **Blocks**: Completion of the tenant-deletion cascade in Phase 1.
- **Acceptance**: In a tenant with status `deleted`, deactivate and read succeed for the authorized service identity. New debits and leases are refused.
- **Interim**: License Manager keeps retrying the step and alerts the on-call owner. The cascade stays unfinished until the step succeeds.
- **Status**: Proposed — awaiting the quota-enforcement owner.

#### QE-U06 Hard limit for a user Quota

- [ ] `p2` - **ID**: `cpt-cf-quota-enforcement-upreq-user-hard-limit`

A user can have a user Quota while the tenant has a tenant Quota on the same metric. A debit by that user **MUST** then fit both Quotas and **MUST** count against both. When the user Quota is exhausted, the debit **MUST** be denied, even if the tenant Quota has room. A user with no user Quota **MUST** keep debiting the tenant Quota only. This **MUST** hold together with QE-U04.

- **Rationale**: A user share in License Manager is a hard limit that reserves nothing. Today the default engine charges one Quota per request, so an exhausted user Quota falls through to the tenant Quota. The PRD already plans a per-user sub-cap inside a tenant license under the `tenant_admin` source.
- **Source**: `gears/system/license-manager` ([PRD](../../license-manager/docs/PRD.md)); code: `plugins/quota-enforcement-engine-most-restrictive/src/lib.rs`
- **Blocks**: Phase 3 (user shares and the per-seat default).
- **Acceptance**: With a tenant Quota of 1,000 and a user Quota of 100, the user's debits stop at 100. Total consumption of the tenant never passes 1,000. A user without a user Quota is limited only by the tenant Quota.
- **Interim**: None.
- **Status**: Proposed — awaiting the quota-enforcement owner.

#### QE-U07 Suspend and reinstate a Quota without losing usage

- [ ] `p2` - **ID**: `cpt-cf-quota-enforcement-upreq-quota-suspend`

Quota Enforcement **MUST** let License Manager suspend a Quota so that it admits no new debit or lease, and reinstate it later. The usage counter and the open leases **MUST** survive both steps.

- **Rationale**: An overdue invoice suspends a purchase and payment restores it. The management API has create, update and deactivate, and no suspend. License Manager can block new use with an update today, but an update races with new debits and its effect on open leases is not stated.
- **Source**: `gears/system/license-manager` ([PRD](../../license-manager/docs/PRD.md)); code: `quota-enforcement-sdk/src/rest.rs`
- **Blocks**: Nothing. It replaces the interim with one atomic operation.
- **Acceptance**: A suspended Quota denies a new debit and a new lease. After reinstate it admits them again, with the same consumed amount as before the suspend.
- **Interim**: License Manager blocks new use with a Quota update: it closes the validity window and reopens it on reinstate. The owner is asked to confirm that usage and open leases stay intact, and that an ended window can be reopened.
- **Status**: Proposed — awaiting the quota-enforcement owner.

#### QE-U08 Change of a Quota at a stated later instant

- [ ] `p3` - **ID**: `cpt-cf-quota-enforcement-upreq-scheduled-quota-change`

Quota Enforcement **MUST** accept a change to an existing Quota that takes effect at a stated later instant. The change **MUST** keep the usage counter and the leases. License Manager **MUST** be able to cancel it before that instant.

- **Rationale**: A scheduled replacement must take effect in both enforcement gears at the same instant, with no call at that instant.
- **Source**: `gears/system/license-manager` ([PRD](../../license-manager/docs/PRD.md))
- **Blocks**: Phase 5 (scheduled replacement).
- **Acceptance**: A change scheduled for instant T is not visible to a debit before T and is visible at T. A cancelled change never takes effect.
- **Interim**: Until then every change takes effect at once.
- **Status**: Proposed — awaiting the quota-enforcement owner.

## 3. Priorities

| Priority | Requirements |
|----------|--------------|
| p1 (critical) | `cpt-cf-quota-enforcement-upreq-lm-service-identity`, `cpt-cf-quota-enforcement-upreq-lm-quota-manager-actor`, `cpt-cf-quota-enforcement-upreq-licensing-source-writer`, `cpt-cf-quota-enforcement-upreq-window-cutoff-in-core`, `cpt-cf-quota-enforcement-upreq-deleted-tenant-operations` |
| p2 (important) | `cpt-cf-quota-enforcement-upreq-user-hard-limit`, `cpt-cf-quota-enforcement-upreq-quota-suspend` |
| p3 (nice-to-have) | `cpt-cf-quota-enforcement-upreq-scheduled-quota-change` |

## 4. Traceability

- **PRD**: [PRD.md](./PRD.md). When the owner accepts a requirement, an FR or NFR there covers its ID through a `Covers` field.
- **Design**: [DESIGN.md](./DESIGN.md)
- **Requesting PRD**: [License Manager PRD](../../license-manager/docs/PRD.md), section 10, cites these IDs with the phase each one blocks.
