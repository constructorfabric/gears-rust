---
description: "Product requirements for the license-manager gear: it turns Entitlement sets from BSS and administrators into Packs and Quotas, and distributes seats and capacity."
---
# PRD — License Manager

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
  - [5.1 Entitlements and Entitlement sets](#51-entitlements-and-entitlement-sets)
  - [5.2 Provisioning from BSS](#52-provisioning-from-bss)
  - [5.3 Administrator issue and change](#53-administrator-issue-and-change)
  - [5.4 Suspend, reinstate, revoke and expiry](#54-suspend-reinstate-revoke-and-expiry)
  - [5.5 Keeping both gears in step](#55-keeping-both-gears-in-step)
  - [5.6 Reads](#56-reads)
  - [5.7 Authorization and audit](#57-authorization-and-audit)
  - [5.8 Named seats](#58-named-seats)
  - [5.9 Vendor attributes, lifecycle events and cross-tenant list](#59-vendor-attributes-lifecycle-events-and-cross-tenant-list)
  - [5.10 User shares](#510-user-shares)
  - [5.11 Delegation to direct child tenants](#511-delegation-to-direct-child-tenants)
  - [5.12 Scheduled changes](#512-scheduled-changes)
- [6. Non-Functional Requirements](#6-non-functional-requirements)
  - [6.1 Gear-Specific NFRs](#61-gear-specific-nfrs)
  - [6.2 NFR Exclusions](#62-nfr-exclusions)
- [7. Public Library Interfaces](#7-public-library-interfaces)
  - [7.1 Public API Surface](#71-public-api-surface)
  - [7.2 External Integration Contracts](#72-external-integration-contracts)
- [8. Use Cases](#8-use-cases)
  - [8.1 Phase 1](#81-phase-1)
  - [8.2 Phases 2 and 3](#82-phases-2-and-3)
  - [8.3 Phases 4 and 5](#83-phases-4-and-5)
- [9. Acceptance Criteria](#9-acceptance-criteria)
- [10. Dependencies](#10-dependencies)
  - [10.1 Dependencies](#101-dependencies)
  - [10.2 Requirements on sibling gears](#102-requirements-on-sibling-gears)
- [11. Assumptions](#11-assumptions)
- [12. Risks](#12-risks)
- [13. Open Questions](#13-open-questions)
- [14. Traceability](#14-traceability)

<!-- /toc -->

## 1. Overview

### 1.1 Purpose

License Manager is the single entry point for licensing in the platform. BSS, or an administrator, tells it what a tenant is entitled to. License Manager records that as an Entitlement set. It then turns the set into what the enforcement gears check: a Pack of Grants in license-enforcement and Quotas in quota-enforcement. Later phases let administrators hand seats and capacity to users and to child tenants.

License Manager is not on the check path. Applications ask license-resolver and quota-enforcement at run time. Those checks keep working when License Manager is down.

Each fact has exactly one owner:

| Fact                                                                        | Owner                                                                                               |
| --------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------- |
| What was sold: products, plans, editions and prices                         | [BSS](../../../bss/entitlements/docs/PRD.md)                                                        |
| What a source asked for a tenant, and the result: the Entitlement set       | License Manager                                                                                     |
| Which Pack and which Quotas came from which Entitlement set                 | License Manager                                                                                     |
| Share amounts (Phase 3) and delegation amounts (Phase 4)                    | License Manager                                                                                     |
| Packs, Grants, seat bindings, sub-grants and license checks                 | [license-enforcement](../../license-enforcement/docs/PRD.md)                                        |
| Quotas, usage, leases and admission decisions                               | [quota-enforcement](../../quota-enforcement/docs/PRD.md)                                            |
| Resource, Subject and Metric types, including the two License Manager types | [Types Registry](../../types-registry/docs/PRD.md)                                                  |
| Tenants and tenant status                                                   | The [account-management](../../account-management/docs/PRD.md) gear, the platform's tenant registry |

License Manager keeps no copy of Grants, bindings, Quotas or usage. It reads them live from the gears when it needs them.

The sibling PRDs each reserve a place for such a gear, and License Manager takes both. In license-enforcement it is the "License Management" actor (`cpt-cf-license-enforcement-actor-license-management`), and it also issues Packs for the platform vendor. In quota-enforcement it is the "Quota Manager" actor (`cpt-cf-quota-enforcement-actor-quota-manager`). Both actor texts are narrower than this role today. The requirements LE-U01 and QE-U02 in §10.2 ask their owners to change the wording.

### 1.2 Background / Problem Statement

BSS sells products to tenants. The platform can enforce what was sold: license-enforcement stores Grants, and quota-enforcement stores Quotas. Nothing connects the two sides.

- No component turns a purchase into Grants and Quotas. Today engineers do it through tickets or direct data changes, with no audit trail.
- One purchase often needs both gears, for example 10 seats and 500 GB of storage. Nothing keeps the gears in step when one write fails.
- BSS has no single place to send a purchase, a change, a suspension or a cancellation.
- Administrators cannot hand seats or capacity to users or child tenants without the risk of giving out more than was bought.

License Manager closes this gap. It is the entry point from BSS into the platform, and the place where administrators manage what a tenant holds.

### 1.3 Goals (Business Outcomes)

- **One entry point from sale to enforcement**: Every purchase, change, suspension and cancellation reaches the enforcement gears through License Manager. Target: 0 engineering tickets for routine provisioning.
- **Both gears always agree**: A change ends applied in both gears or in neither. An unfinished change is visible and has a named owner. Target: 0 changes unfinished after 24 hours, under the conditions of `cpt-cf-license-manager-nfr-unfinished-change-alerts`.
- **A tenant never gets more than it holds**: Seats assigned and capacity delegated through License Manager stay within the tenant's Entitlements. The tenant Quota bounds all use. Target: 0 cases above an Entitlement.
- **A fast, dependable stop**: Revoke and suspend cut access within minutes, and expiry cuts it at the end date with no action. Target: p99 1 minute and never over 5 minutes, when both gears accept the steps.
- **Every change is explained**: Each accepted or rejected attempt has an audit entry, and support can see what a tenant holds and why. Target: 0 attempts without an entry.

### 1.4 Glossary

| Term                            | Definition                                                                                                                                                        |
| ------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Entitlement                     | One right that a tenant holds. It has one of three kinds: capability, seat or capacity.                                                                           |
| Capability Entitlement          | The right to use a feature, for the whole tenant.                                                                                                                 |
| Seat Entitlement                | A number of named seats for a feature. Each seat is for one user.                                                                                                 |
| Capacity Entitlement            | An amount of a Metric for the tenant, such as sessions per month or GB of storage.                                                                                |
| Entitlement set                 | The Entitlements that one source holds for one tenant, with a start date, an end date and a status. It is License Manager's own record.                           |
| Source                          | Who created an Entitlement set: one BSS assignment source, or an administrator. Only the source changes the set.                                                  |
| Assignment source               | The BSS key of one logical right: namespace, resource tenant and assignment id. It is never a subscription id.                                                    |
| Feature                         | A license Resource type registered in Types Registry, for example an app or a part of an app.                                                                     |
| Pack, Grant, binding, sub-grant | license-enforcement terms. A Pack is a set of Grants issued together. A binding gives a seat Grant to a user. A sub-grant is a Grant delegated to a child tenant. |
| Quota, usage, lease, Metric     | quota-enforcement terms. A Quota caps one Metric for a tenant or a user. A licensing Quota is a Quota with `source=licensing`.                                    |
| Share (Phase 3)                 | A hard limit on what one user may consume of a capacity Entitlement. It reserves nothing.                                                                         |
| Delegation (Phase 4)            | Seats or capacity that a parent tenant hands to a direct child tenant. The amount leaves the parent's pool.                                                       |

The same thing has different names on its way from sale to enforcement:

| BSS Entitlements                              | License Manager                | license-enforcement                    | quota-enforcement              |
| --------------------------------------------- | ------------------------------ | -------------------------------------- | ------------------------------ |
| Assignment source                             | Source of one Entitlement set  | —                                      | —                              |
| Desired grant (member of a `DesiredGrantSet`) | Capability or seat Entitlement | Grants, in one Pack per set            | —                              |
| Quota amount (member of a `DesiredQuotaSet`)  | Capacity Entitlement           | —                                      | Licensing Quota of the tenant  |
| Source revision                               | Revision of the set            | —                                      | —                              |
| Posture Granted, Restricted, Revoked          | Active, suspended, revoked     | Reinstate, suspend, revoke on the Pack | Active, blocked, deactivated    |
| —                                             | Seat assignment (Phase 2)      | Binding                                | —                              |
| —                                             | Share (Phase 3)                | —                                      | Quota of the user              |
| —                                             | Delegation (Phase 4)           | Sub-grant                              | Quota of the child tenant      |

BSS sends one assignment source for each license right, and one for each quota set. A purchased plan therefore becomes several Entitlement sets.

## 2. Actors

People act through the administration UI or the API. The UI is not an actor. The gears that License Manager calls are dependencies and are listed in §10.

### 2.1 Human Actors

#### Multi-tenant administrator

**ID**: `cpt-cf-license-manager-actor-multi-tenant-admin`

- **Role**: Works across tenants. As an issuer, issues and manages Entitlement sets for the tenants the PDP grants. From Phase 4, as a parent-tenant administrator, hands part of the parent's Entitlements to direct child tenants.
- **Needs**: Provision a tenant in minutes, stop access at once, and hand capacity to child tenants safely.

#### Tenant administrator

**ID**: `cpt-cf-license-manager-actor-tenant-admin`

- **Role**: Manages one tenant. Reads what the tenant holds, assigns seats from Phase 2, and sets user shares from Phase 3. In Phase 1 binds seats directly in license-enforcement. A child tenant's administrator is a tenant administrator of the child.
- **Needs**: See the tenant's seats and capacity, hand them to users, and get a warning before seats run out.

#### Support

**ID**: `cpt-cf-license-manager-actor-support-auditor`

- **Role**: Reads Entitlement sets, their live state and their audit entries. Changes nothing.
- **Needs**: Explain why a tenant or a user has or lacks a right.

#### End user

**ID**: `cpt-cf-license-manager-actor-end-user`

- **Role**: Reads their own seats (Phase 2) and their own share (Phase 3). Changes nothing.
- **Needs**: See their rights and remaining capacity before a check is denied.

**Stakeholder: the vendor product owner.** This person decides what can be licensed and sold. They register features, their dependencies and their Metric links as types, and define plans and editions in BSS. They do not call License Manager, so they are not an actor. They need a new feature to become licensable without a License Manager change.

### 2.2 System Actors

#### BSS

**ID**: `cpt-cf-license-manager-actor-bss-license-adapter`

- **Role**: The machine caller. BSS Entitlements derives desired grants and quota amounts from committed subscriptions. Its license and quota adapters send them to License Manager and read the result.

#### Vendor system

**ID**: `cpt-cf-license-manager-actor-vendor-system`

- **Role**: From Phase 2, a system of the vendor, such as a CRM or a renewal tool. It receives lifecycle events through event-broker. It never calls License Manager.

No person operates License Manager day to day. A step that fails is retried, and after a set time it alerts the on-call of the gear that owns the step (`cpt-cf-license-manager-fr-unfinished-changes`).

## 3. Operational Concept & Environment

A purchase reaches enforcement in five steps:

1. A source sends an Entitlement set for a tenant. The source is BSS or an administrator.
2. License Manager checks the caller with the platform PDP (policy decision point) and validates the Entitlements against Types Registry. It then records the set.
3. License Manager issues one Pack in license-enforcement for the set's capability and seat Entitlements. It creates one Quota in quota-enforcement for each capacity Entitlement.
4. Applications check licenses through license-resolver and capacity through quota-enforcement. License Manager takes no part in a check.
5. Later changes, suspensions and revokes follow the same path. Expiry needs no call, because both gears stop at the end date.

An Entitlement set has one of five statuses:

- **Scheduled**: the start date is in the future.
- **Active**: the current time is between the start and end date, and the set is not suspended.
- **Suspended**: the source suspended the set. License checks fail and new use of capacity is blocked until it is reinstated.
- **Expired**: the end date has passed. The source can still extend the set until its cleanup. After the cleanup this status is final.
- **Revoked**: the set was ended by a revoke. This status is final.

Scheduled, active and expired follow from the dates alone. Suspended and revoked come only from operations.

Runtime, lifecycle and integration patterns are inherited from [docs/ARCHITECTURE_MANIFEST.md](../../../../docs/ARCHITECTURE_MANIFEST.md) and [guidelines/](../../../../guidelines/).

### 3.1 Gear-Specific Environment Constraints

- License Manager issues only in trusted deployments. An untrusted build has no issue path and no path that widens a right.
- "Untrusted build" is the license-enforcement term for an installation outside the vendor's control, such as on-premise. There, rights come from signed evidence that license-enforcement admits. This protection covers Grant-backed rights only. quota-enforcement has no signed admission, so Quotas in such an installation are not protected by it.
- Phase 1 needs every licensed Metric to run without a CEL policy in quota-enforcement (`cpt-cf-license-manager-fr-expiry-cutoff`). The expiry cutoff and the suspend of capacity both depend on it.

## 4. Scope

### 4.1 In Scope

The work is split into five phases. Priority `p1` is Phase 1, `p2` is Phases 2 and 3, and `p3` is Phases 4 and 5. Each requirement heading names its phase.

| Phase | What it delivers                                                                                                                             | What it waits for                                                                                                                                                                                                      |
| ----- | -------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1     | Provisioning from BSS; administrator issue and change; suspend, reinstate and revoke; capacity as Quotas; reads; audit; cleanup after expiry | The enforcement gears accept License Manager as the caller that issues Packs and writes licensing Quotas. The PDP grants its service identity the needed permissions. BSS answers its questions in §13. |
| 2     | Named seats through License Manager; vendor attributes; lifecycle events; cross-tenant list and export                                       | A signal from the account-management gear when a user leaves. A platform policy that limits direct seat binds to License Manager. event-broker for the events.                                                                     |
| 3     | User shares and the per-seat default                                                                                                         | quota-enforcement can make a user Quota a hard limit, and applies a Quota's validity window before any policy runs.                                                                                                    |
| 4     | Delegation to direct child tenants                                                                                                           | Phase 2. The PDP lets License Manager's service identity act in a direct child tenant.                                                                                    |
| 5     | Scheduled changes with version records                                                                                                       | Both enforcement gears can hold a change for a later instant.                                                                                                                                                          |

In Phase 1 the tenant administrator binds seats directly in license-enforcement, as today. Self-managed (barrier) tenants are not served in Phase 1. §10.2 lists the exact requirements on sibling gears.

### 4.2 Out of Scope

- **Runtime checks and enforcement.** license-resolver, license-enforcement and quota-enforcement own them.
- **Usage metering.** usage-collector and quota-enforcement own usage. License Manager reads usage only through quota-enforcement.
- **Pricing, billing, editions and plan templates.** BSS Products owns them. License Manager accepts Entitlements that are already expanded from a plan.
- **Grace after expiry.** Both gears must cut off at the same instant, and quota-enforcement has no grace. §13 keeps the question open.
- **Trials.** A trial is a normal Entitlement set with an end date. A vendor attribute can mark it from Phase 2.
- **Signed issuing for on-premise and other off-site installations.** It belongs to the issuer, the separate vendor-side component named in the license-enforcement PRD. That covers signed artifacts, activation, check-in and installation records. License Manager offers the issuer no interface; the issuer reads Packs from license-enforcement.
- **Import of existing Grants and Quotas.** A tenant moves to License Manager by a fresh issue.
- **Multi-level delegation.** A child cannot delegate further.
- **The administration UI.** It is a client of this gear.
- **Storage design.** DESIGN decides the data model and storage. This PRD sets only durability and retention.

## 5. Functional Requirements

### 5.1 Entitlements and Entitlement sets

#### Entitlement kinds, attributes and identity (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-entitlement-kinds`

An Entitlement **MUST** have one of three kinds and carry the attributes below. Quantities are non-negative integers.

| Kind       | What it gives                                 | Required attributes                                                                        |
| ---------- | --------------------------------------------- | ------------------------------------------------------------------------------------------ |
| Capability | Use of a feature by the whole tenant          | Resource (the feature)                                                                     |
| Seat       | Use of a feature by named users, one per seat | Resource, Subject type (which kind of user), number of seats                               |
| Capacity   | An amount of a Metric for the tenant          | Metric, amount in the Metric's unit, quota type, and the period for a `consumption` Metric |

Every Entitlement takes its start and end date from its set. A capacity Entitlement is always for the tenant; limits for single users come only from shares (Phase 3). In Phase 1 every Entitlement is for the whole tenant. A right that BSS sends for a smaller scope is refused with a typed reason. Each Entitlement **MUST** keep a stable id inside its set. A change that keeps the id keeps the Entitlement's seat bindings, its Quota and its usage. A change that drops the id removes the Entitlement, and a new id starts empty. An Entitlement's kind, Resource, Metric, quota type and period never change. To change one of them, the source removes the Entitlement and adds a new one.

- **Rationale**: Every later rule builds on these three kinds. Bindings and usage must follow a right through a change, and matching by id is never ambiguous.
- **Actors**: `cpt-cf-license-manager-actor-multi-tenant-admin`, `cpt-cf-license-manager-actor-bss-license-adapter`

#### Who can receive what (Phase 1, used from Phase 2)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-recipients`

The system **MUST** allow only the hand-overs in this table and refuse every other one.

| Kind       | The tenant itself  | A user of the tenant                | A direct child tenant                                |
| ---------- | ------------------ | ----------------------------------- | ---------------------------------------------------- |
| Capability | Always, as a whole | Never                               | Only together with seats that depend on it (Phase 4) |
| Seat       | Holds the seats    | One seat per user (Phase 2)         | A delegation (Phase 4)                               |
| Capacity   | Holds the amount   | A share, which is a limit (Phase 3) | A delegation (Phase 4)                               |

A group only selects users for a bulk change. A group never holds a seat or a share. A child tenant cannot delegate further.

- **Rationale**: One place states what can be given to whom. Later phases then add operations, not new rules.
- **Actors**: `cpt-cf-license-manager-actor-multi-tenant-admin`, `cpt-cf-license-manager-actor-tenant-admin`

#### Several Entitlement sets per tenant (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-sets-per-tenant`

The system **MUST** let a tenant hold several Entitlement sets at once: one per BSS assignment source, plus sets issued by administrators. BSS sends one assignment source for each license right and one for each quota set. A set from BSS therefore holds one capability or seat Entitlement, or capacity Entitlements only. A set from an administrator can mix all kinds. Each set has exactly one source. Only that source changes, suspends or reinstates the set. Revoke has one exception, stated in `cpt-cf-license-manager-fr-set-revoke`. Ending one set never affects another. For example, a tenant buys app A in January and app B in March. BSS sends separate assignment sources for A and for B, so the tenant holds separate sets. Cancelling A leaves B untouched.

- **Rationale**: Commerce systems sell add-ons and later purchases as separate rights. One set per tenant would force every seller to merge its purchases first.
- **Actors**: `cpt-cf-license-manager-actor-bss-license-adapter`, `cpt-cf-license-manager-actor-multi-tenant-admin`

#### One capacity Entitlement per Metric and period; seats add up (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-one-capacity-rule`

The system **MUST** reject an issue or change that would give a tenant two capacity Entitlements for the same Metric and period with overlapping dates. The rule applies across all sets of the tenant. Expired and revoked sets do not count. Two concurrent requests never both pass this check. Seat Entitlements differ: a tenant may hold several for one feature, and their seats add up.

- **Rationale**: One licensing Quota per Metric gives one clear cap. The source sends the final amount, so a top-up is a higher amount, not a second Entitlement. Seats are separate Grants and add up by nature.
- **Actors**: `cpt-cf-license-manager-actor-bss-license-adapter`, `cpt-cf-license-manager-actor-multi-tenant-admin`

#### Validate references (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-reference-validation`

On issue and change, the system **MUST** resolve every Resource, Subject and Metric reference in Types Registry. It rejects the whole request if a reference is missing, inactive, not available to the tenant or of the wrong base type. A Resource or Subject type derives from the license-resolver base types, and the Resource type admits the Subject type. A Metric type derives from the quota-resolver base type `gts.cf.core.quota.metric.v1~`, and quota-enforcement gates it. A capacity Entitlement keeps the unit, quota type and period that are registered for its Metric. An existing Entitlement keeps working on the type version it was issued against, also after its app is uninstalled. A new Entitlement against an inactive type is rejected.

- **Rationale**: This prevents Entitlement sets that the gears can never enforce, and a new app needs no License Manager change. Paid rights also stay alive when an app registration changes.
- **Actors**: `cpt-cf-license-manager-actor-multi-tenant-admin`, `cpt-cf-license-manager-actor-bss-license-adapter`

#### Feature dependencies and Metric links as registered types (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-licensing-types`

The system **MUST** publish two GTS types and read their instances from Types Registry. A **feature dependency** says that feature A needs feature B. A **Resource-to-Metric link** says that a feature is metered by a Metric. A caller can read what a feature needs before it submits a set. A dependency is met when any active set of the tenant holds the needed feature. The system **MUST** reject a request from an administrator that leaves a dependency unmet. It never refuses a right from BSS for an unmet dependency, because BSS sends each right on its own and in any order. Reads then show the unmet dependency as a warning. The system also rejects a set whose link is missing or ambiguous. License Manager keeps no catalog of its own. The allowed Subject types come from the Resource and Metric types themselves. For example, `proctor.advanced` needs `proctor.foundation` and is metered by a sessions Metric. The source still supplies the amount and the period.

- **Rationale**: Types Registry already holds the licensable types, their versions and their availability. A second catalog would give two answers to one question. Only these two kinds of data have no other owner.
- **Actors**: `cpt-cf-license-manager-actor-multi-tenant-admin`, `cpt-cf-license-manager-actor-bss-license-adapter`

### 5.2 Provisioning from BSS

#### Apply desired grants and quota amounts (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-desired-grant-apply`

The system **MUST** accept from BSS the complete desired state of one assignment source. A license source carries one right under the license adapter contract E-U02: one capability, or a number of seats. A quota source carries one complete quota set under the quota application contract E-U01. Both contracts are defined in the BSS [UPSTREAM_REQS.md](../../../bss/entitlements/docs/UPSTREAM_REQS.md). Each assignment source maps to one Entitlement set, and License Manager works out the steps. A purchased plan therefore arrives as several sources, and each one is applied, restricted and revoked on its own. A new source issues a set, and changed content changes it. Posture Restricted suspends the set, and a return to Granted reinstates it. Posture Revoked revokes it. BSS sends final amounts, never differences. Each Entitlement records the BSS grant definition it came from.

The result **MUST** be `pending`, `applied` or `refused`. `applied` is returned only once every step has succeeded in both gears. A set with a future start is `applied` as soon as its steps have succeeded, and reads show it as scheduled with its start date. License Manager itself never returns `unknown`; that answer belongs to the BSS adapter. `refused` means that nothing of the request remains in either gear. BSS can read the result of any of its own operations at any time, so a lost reply never creates a second set.

- **Rationale**: BSS states what should exist, and License Manager works out how. One manager for licenses and quotas gives BSS one entry point and the same rules for every source.
- **Actors**: `cpt-cf-license-manager-actor-bss-license-adapter`

#### Source revision check (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-source-fencing`

For each assignment source, the system **MUST** refuse a revision older than one it has accepted. It returns the saved result for a repeat of the same revision and content, and rejects different content under the same revision. An old request therefore never undoes a newer one and never restores access after a revoke. A revoke closes the source, and later revisions for it are refused. A revision for an expired set is accepted until the set's cleanup, so a late renewal works. After the cleanup it is refused, and a new assignment source is needed. A revision that was refused only because validation could not finish is not used up. A source belongs to the BSS service principal that created it, and no other caller can use it.

- **Rationale**: Delayed and repeated messages are normal between services. Without this check, a late "grant" could arrive after a "revoke" and silently restore access.
- **Actors**: `cpt-cf-license-manager-actor-bss-license-adapter`

#### Readiness during preparation (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-preparation-readiness`

BSS can mark a request as preparation for an activation. The system **MUST** then make the set usable at once and keep the requested service period with it. It keeps the set until BSS sends the outcome. An activation continues the same set; otherwise BSS revokes it as cleanup. A readiness read per operation **MUST** report `pending`, `ready`, `failed` or `withdrawn`. `ready` means that every Grant and Quota of the set is in place. `failed` means that the preparation request was rejected.

- **Rationale**: BSS must confirm that access works before the paid service period starts, and hold it until Subscriptions decides.
- **Actors**: `cpt-cf-license-manager-actor-bss-license-adapter`

### 5.3 Administrator issue and change

#### Issue an Entitlement set (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-set-issue`

The system **MUST** let an authorized administrator issue an Entitlement set to one tenant. The request carries one or more Entitlements, a start date, an end date and a reason. The tenant must be active in the account-management gear. A suspended or deleted tenant is rejected, and so is one whose status cannot be read. In Phase 1, a self-managed (barrier) tenant is rejected with its own typed reason. A change for a tenant that became self-managed after the issue is refused in the same way, while suspend and revoke still work. The request is also rejected if the tenant already has a licensing Quota on one of the set's Metrics that License Manager did not create. The same checks apply to a set that BSS creates.

- **Rationale**: Deployments without BSS, and support cases, need provisioning in minutes without an engineering ticket.
- **Actors**: `cpt-cf-license-manager-actor-multi-tenant-admin`

#### Change an Entitlement set (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-set-change`

The system **MUST** let the source change its set: add, remove or resize Entitlements, and move the dates. A change replaces the current state as a whole, or is rejected as a whole. License Manager keeps only the current state of a set. The audit entry of each change holds the state before and after.

- Every change names the revision it was based on. A change based on an old revision is rejected.
- In Phases 1 to 4 a change takes effect at once. Only a set that has not started may get a new start date.
- A change never lowers a capacity amount below what is already used, and never leaves fewer seats than are bound. Such a request is rejected and names the shortfall.
- A capacity Entitlement can be removed only when it has no usage and no leases. New use is blocked first, so no lease can start during the removal.
- A longer end date is a change like any other. The source can extend an expired set until its cleanup; the set is then active again with the same bindings and usage. A revoked set cannot be changed, and a suspended set stays suspended.
- When a Metric of the set was removed from Types Registry, or its type is inactive, reads flag the Entitlement. A resize of that Entitlement and a longer end date for its set are then rejected with a typed reason. Removing the Entitlement and revoking the set stay possible. A new version of the Metric type changes nothing for an existing Entitlement.

- **Rationale**: Customers upgrade, downgrade and renew. One current state gives one answer to "what does this tenant hold", and the audit log answers "what changed".
- **Actors**: `cpt-cf-license-manager-actor-multi-tenant-admin`, `cpt-cf-license-manager-actor-bss-license-adapter`

#### Status of an Entitlement set (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-set-status`

The system **MUST** derive scheduled, active and expired from the set's dates alone. A set is in its active period when `effective_from ≤ now < effective_until`. No timer changes stored data when a date passes. Suspended and revoked come only from operations. Revoked is final. Expired is final once the cleanup has run. A set is usable only when it is active.

- **Rationale**: One date rule answers "is this in force" for License Manager and for both gears. No background job can run late and leave a wrong status.
- **Actors**: `cpt-cf-license-manager-actor-support-auditor`, `cpt-cf-license-manager-actor-multi-tenant-admin`

### 5.4 Suspend, reinstate, revoke and expiry

#### Suspend and reinstate (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-set-suspend-reinstate`

The system **MUST** let the source suspend its set and reinstate it later. Suspend stops license checks for the set's capability and seat Entitlements. Reinstate restores them with the same seat bindings. A suspended set still expires at its end date. Suspending one set does not stop access that another active set of the tenant gives to the same feature. Suspend also blocks new use of the set's capacity. Usage is kept, and reinstate gives no fresh allowance.

- **Rationale**: An overdue invoice must stop access without destroying it. With revoke as the only tool, the customer would need a new purchase after payment and would lose its seat bindings. Capacity is blocked with the Quota updates that quota-enforcement has today. A native suspend is requested as QE-U07.
- **Actors**: `cpt-cf-license-manager-actor-bss-license-adapter`, `cpt-cf-license-manager-actor-multi-tenant-admin`

#### Revoke (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-set-revoke`

The system **MUST** revoke an Entitlement set as an emergency stop, whatever its status. A revoke is accepted at once. It does not wait for a change that is still running; that change stops. The set's Grants are revoked, its Quotas are deactivated, and leases under those Quotas end. A revoke is final, and none of its steps is undone. The source revokes its own set. An administrator with the issue permission may also revoke a BSS set, which closes its source. After the bound of `cpt-cf-license-manager-nfr-set-latency`, no license check and no new debit succeeds under the set. That bound holds when both gears accept the steps; otherwise the alert rule applies.

- **Rationale**: Fraud, a contract breach or a wrong issue need a stop that no other work can delay.
- **Actors**: `cpt-cf-license-manager-actor-multi-tenant-admin`, `cpt-cf-license-manager-actor-bss-license-adapter`

#### Expiry cutoff (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-expiry-cutoff`

The system **MUST** give both gears the same cutoff. At `effective_until` and after, no license check passes and no new debit or lease is admitted under the set. License Manager makes no call at that instant, because the Grants and Quotas carry the set's dates. Grants are issued without grace. In the same way, a set with a future start becomes usable at its start with no call. A lease taken before the cutoff can still be committed after it, up to its reserved amount.

**Phase 1 precondition**: no CEL policy is set on a licensed Metric. Today only the default policy of quota-enforcement applies a Quota's validity window. A CEL policy cannot see the window. With such a policy an expired Quota, or the Quota of a suspended set, would admit use again, for every tenant on that Metric.

- **Rationale**: A paid period must end on time in both gears, even when License Manager is down at that moment.
- **Actors**: `cpt-cf-license-manager-actor-bss-license-adapter`, `cpt-cf-license-manager-actor-multi-tenant-admin`

#### Cleanup after expiry (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-expiry-cleanup`

After a retention period that follows expiry, the system **MUST** revoke the expired set's Grants and deactivate its Quotas. The default period is 30 days, and each deployment can set it. Until cleanup, those Grants and Quotas stay linked to the expired set. They admit nothing, and seat bindings on them authorize nothing. They are never treated as duplicates, and they never block a new set for the tenant. The source may revoke an expired set earlier, and the cleanup then runs at once. The source may also extend an expired set before the cleanup, which makes it active again. After cleanup, the periodic check no longer reads the set.

- **Rationale**: Expired state must not grow without limit, and its removal needs an owner and a time limit. The retention period keeps recent data readable for support.
- **Actors**: `cpt-cf-license-manager-actor-support-auditor`

### 5.5 Keeping both gears in step

#### Turn an Entitlement set into a Pack and Quotas (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-apply-to-gears`

For each Entitlement set that holds a capability or seat Entitlement, the system **MUST** keep exactly one Pack in force in license-enforcement. A set with capacity only has no Pack. The system **MUST** keep one licensing Quota of the tenant in quota-enforcement for each capacity Entitlement. The Pack holds one tenant-wide Grant per capability Entitlement and one unbound Grant per seat. The tenant administrator can bind the seat Grants. Grants and Quotas carry the set's dates. Every Grant and Quota can be traced to its set and its Entitlement, and a repeated request never creates a second one. License Manager never adopts or changes a Grant or Quota that it did not create.

- **Rationale**: Grants and Quotas are what applications check. One Pack per set and one Quota per capacity right keep the path from sale to enforcement easy to follow.
- **Actors**: `cpt-cf-license-manager-actor-bss-license-adapter`, `cpt-cf-license-manager-actor-multi-tenant-admin`

#### Every accepted change finishes (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-unfinished-changes`

Every accepted change **MUST** end as applied or rejected. Only a named business rejection from a gear rejects a change. License Manager then restores the earlier state in both gears, and reports the rejection once nothing of the change remains. Every other failure is retried, and retries never stop: timeouts, unavailable gears, authorization failures and unknown errors. Revoke, suspend, cleanup and system work never end as rejected.

- No person resolves a failed step by hand. When a change stays unfinished past the limit in `cpt-cf-license-manager-nfr-unfinished-change-alerts`, License Manager raises an alert. The alert goes to the on-call of the gear that owns the failing step. That on-call is the named owner until the step succeeds.
- An unfinished change is visible. Reads name each Grant and Quota that is not yet at its target.
- While a revoke is unfinished, the set reads "revoke in progress". Only that set is blocked for new changes. The tenant's other sets are unaffected.
- Until an unfinished revoke step succeeds, the right it should remove may still work in that gear. The alert limit bounds how long nobody is told.

- **Rationale**: A change across two gears can fail halfway. Automatic retries with a named on-call owner fit how the platform is run. They also recover without help when the cause goes away.
- **Actors**: `cpt-cf-license-manager-actor-support-auditor`, `cpt-cf-license-manager-actor-bss-license-adapter`

#### Periodic check and repair (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-reconciliation`

On a regular interval, and after any restore, the system **MUST** compare each Entitlement set with its Pack and Quotas. The check compares the number of Grants per Entitlement, and the amount and dates of each Quota. It does not read every seat Grant. In each interval it covers tenant status and every set that was changed through License Manager or has unfinished work. The default interval is 15 minutes. A full pass over all sets finishes within 24 hours. Someone may change a Grant or Quota directly in a gear, in a set that License Manager did not touch. The full pass finds such a change. It **MUST** repair what differs. It creates what is missing, removes leftovers of revoked or cleaned-up sets, and resets an amount that no longer matches its set. Each repair is audited as a system action. A repair restores the state that License Manager recorded, also when someone changed a Grant or Quota by hand. A difference in a covered set is visible in reads within one interval, at the volumes in `cpt-cf-license-manager-nfr-volumes`. Seat bindings that the tenant administrator makes in license-enforcement are expected in Phase 1 and are not differences. A licensing Quota that License Manager did not create is reported and never touched.

- **Rationale**: Lost replies and late writes cannot be avoided between gears. A regular check finds and fixes them without a person looking.
- **Actors**: `cpt-cf-license-manager-actor-support-auditor`

#### Tenant deletion and record retention (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-data-lifecycle`

When the account-management gear reports a tenant as `deleted`, the system **MUST** revoke all Entitlement sets of that tenant and close its BSS sources. Only that status starts the work. A not-found answer or a failed read starts nothing. Until a tenant-deleted event exists, the periodic check reads the tenant status. A deletion is therefore detected, and its revokes are started, within one check interval. Their completion follows the retry and alert rule (`cpt-cf-license-manager-fr-unfinished-changes`). License Manager keeps its records for the life of the set plus the audit retention. Records about users hold only opaque user ids, and those ids can be erased.

- **Rationale**: A deleted tenant must not keep working Grants or Quotas. Nobody should have to remember to revoke them.
- **Actors**: `cpt-cf-license-manager-actor-support-auditor`

### 5.6 Reads

#### What a tenant holds (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-read-views`

The system **MUST** show what a tenant holds. The read lists each Entitlement set with its source, dates, status, revision and Entitlements. For each Entitlement it adds the live state from the gears: seats in total, bound and free, and for capacity the amount, used and remaining. Every total carries the time at which it was read, and a total older than 5 minutes is labelled stale. The read shows no prices. It lists unfinished changes, the differences that the periodic check found, and unmet feature dependencies. When a gear cannot be read, the result is marked as partial, and nothing is guessed. When a tenant holds no active set, the read says so.

- **Rationale**: Support must explain from one read why a tenant or a user has or lacks a right.
- **Actors**: `cpt-cf-license-manager-actor-support-auditor`, `cpt-cf-license-manager-actor-tenant-admin`, `cpt-cf-license-manager-actor-multi-tenant-admin`

#### Visibility limits (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-visibility`

A caller **MUST** see only what its tenant scope allows. A tenant administrator sees its own tenant. BSS sees only the sets of its own assignment sources. An end user sees only their own seats and share. From Phase 4, a parent sees per-child totals only, and never a user id from a child. No read exposes commerce data beyond a source reference and the vendor attributes that are marked as visible to the tenant.

- **Rationale**: This prevents the exposure of users and purchases across tenants.
- **Actors**: `cpt-cf-license-manager-actor-tenant-admin`, `cpt-cf-license-manager-actor-multi-tenant-admin`, `cpt-cf-license-manager-actor-end-user`

### 5.7 Authorization and audit

#### Authorization (Phase 1, extended in later phases)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-authorization`

The system **MUST** check every operation with the platform PDP. It takes the tenant scope from trusted server context, never from the request body. A request that the PDP rejects or cannot decide fails.

| Caller                                             | May do                                                                     | Tenant scope                                     |
| -------------------------------------------------- | -------------------------------------------------------------------------- | ------------------------------------------------ |
| Multi-tenant administrator, as issuer              | Issue, change, suspend, reinstate and revoke sets; read                    | Tenants the PDP grants                           |
| Multi-tenant administrator, for a parent (Phase 4) | Delegate, decrease and end delegations; read per-child totals              | The parent tenant and its direct children        |
| Tenant administrator                               | Read; assign seats (Phase 2); set shares (Phase 3)                         | Own tenant                                       |
| End user                                           | Read own seats and share                                                   | Own records                                      |
| Support                                            | Read sets, live state and audit entries                                    | Tenants the PDP grants                           |
| BSS                                                | Apply, suspend, reinstate, revoke and read, for its own assignment sources | One resource tenant per call                     |
| License Manager itself                             | Retries, the periodic check, cleanup and lifecycle work                    | The tenant of the trigger, authorized by the PDP |

System work runs as License Manager's service identity, and the PDP authorizes it for the tenant of the trigger. A lifecycle event starts work only when it comes from an authenticated platform source. Tenant administrators and end users cannot issue or change Entitlement sets.

- **Rationale**: Callers and background work use the same authorization path, as the platform requires of every gear.
- **Actors**: `cpt-cf-license-manager-actor-multi-tenant-admin`, `cpt-cf-license-manager-actor-tenant-admin`, `cpt-cf-license-manager-actor-end-user`, `cpt-cf-license-manager-actor-support-auditor`, `cpt-cf-license-manager-actor-bss-license-adapter`

#### Idempotency and audit (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-fr-idempotency-audit`

Every change **MUST** be idempotent. The same key and content return the same result, and the same key with other content is rejected. The system **MUST** write an audit entry for every accepted change and every rejected attempt, including its own system actions. An entry names the actor, tenant, set, revisions, reason and outcome, and the state before and after. No accepted change exists without its audit entry. If the entry of a rejected attempt cannot be written, the request fails with a retryable error. Entries go through the platform audit pipeline, which owns storage, tamper evidence and retention. License Manager keeps no audit store. User ids in entries are opaque and can be erased.

- **Rationale**: Complete audit is a goal of this gear. The audit log is also the change history of every Entitlement set.
- **Actors**: `cpt-cf-license-manager-actor-support-auditor`

### 5.8 Named seats

#### Assign and unassign seats (Phase 2)

- [ ] `p2` - **ID**: `cpt-cf-license-manager-fr-seat-assign`

The system **MUST** let a tenant administrator assign a seat to an active user of the tenant, and unassign it. A seat is assigned only under an active seat Entitlement. The administrator picks a user and a feature, and License Manager picks a free seat. A user holds at most one seat per feature in a tenant. When several seat Entitlements cover the feature, the seat comes from the one that ends latest. Of concurrent requests for the last free seat, at most one succeeds. Unassign frees the seat for another user. From Phase 2, seat changes go through License Manager. The platform policy then grants direct binds on its Grants to License Manager only.

**Existing bindings.** When Phase 2 starts, the system **MUST** check each binding that was made directly in license-enforcement against these rules, once. A binding that meets them continues, with an audit entry. A binding that breaks a rule is reported to the tenant administrator and left unchanged.

- **Rationale**: This prevents double seats and over-assignment, and gives seat changes one audited path.
- **Actors**: `cpt-cf-license-manager-actor-tenant-admin`

#### Bulk seat changes (Phase 2)

- [ ] `p2` - **ID**: `cpt-cf-license-manager-fr-seat-bulk`

The system **MUST** preview a bulk assign or unassign before the administrator confirms it. The preview lists the users it will change, the users it leaves out with a reason, and the free seats it needs. A user outside the tenant and an unknown id get the same reason. On confirmation the system checks the users again. Too few free seats rejects the change before any seat is assigned. Each user ends either changed or unchanged, and the result lists every user's outcome.

- **Rationale**: Onboarding a class or a department one user at a time is not practical. A half-applied bulk change must be visible per user.
- **Actors**: `cpt-cf-license-manager-actor-tenant-admin`

#### Users who leave (Phase 2 for seats, Phase 3 for shares)

- [ ] `p2` - **ID**: `cpt-cf-license-manager-fr-user-lifecycle-cascade`

When a user is suspended, deactivated or deleted, the system **MUST** unassign the user's seats. From Phase 3 it also removes the user's share. It blocks new seats and shares for that user. This work never ends as rejected (`cpt-cf-license-manager-fr-unfinished-changes`). Reactivating the user restores nothing.

- **Rationale**: This frees paid seats that nobody can use.
- **Actors**: `cpt-cf-license-manager-actor-tenant-admin`

#### Seat views and low-seat warning (Phase 2)

- [ ] `p2` - **ID**: `cpt-cf-license-manager-fr-seat-views`

The system **MUST** show the tenant administrator the seats per feature: total, assigned, free and delegated, with the dates of their Entitlements. It also shows each user's seats. An end user sees only their own seats. The system **MUST** warn the tenant administrator when free seats fall to a threshold, 10% by default.

- **Rationale**: Administrators and users can see seat state without support. The warning gives time to buy or free seats.
- **Actors**: `cpt-cf-license-manager-actor-tenant-admin`, `cpt-cf-license-manager-actor-end-user`

### 5.9 Vendor attributes, lifecycle events and cross-tenant list

#### Vendor attributes (Phase 2; rules valid from Phase 1)

- [ ] `p2` - **ID**: `cpt-cf-license-manager-fr-vendor-attributes`

The system **MUST** let a vendor attach its own typed attributes to an Entitlement set and to an Entitlement. Examples are a contract number, a SKU, a reseller id and a support tier. The vendor derives its type from License Manager's base type and registers it in Types Registry. License Manager validates the attributes against that type on issue and change. It stores them and writes them to audit. It never interprets them. Callers with the issue permission, support, and BSS for its own sources can read them. Tenant administrators and end users see only the attributes that the derived type marks as visible to the tenant.

- **Extension rule, valid from Phase 1**: the Entitlement set and Entitlement types are GTS base types that vendors may derive. A derived type only adds attributes. It cannot change or remove a base attribute, and Types Registry enforces this at registration.
- **Compatibility rule, valid from Phase 1**: within one major version a base type gains only optional attributes. Any other change is a new major version, and existing derived types keep working on the old one.

- **Rationale**: Without typed attributes, vendors keep side tables that audit, reads and visibility rules do not cover. Stating the rules now keeps the Phase 1 types from blocking this later.
- **Actors**: `cpt-cf-license-manager-actor-bss-license-adapter`, `cpt-cf-license-manager-actor-multi-tenant-admin`

#### Lifecycle events (Phase 2)

- [ ] `p2` - **ID**: `cpt-cf-license-manager-fr-lifecycle-events`

The system **MUST** publish an event when an Entitlement set is issued, changed, suspended, reinstated, revoked or expired. It **MUST** also publish an event N days before a set expires, where the vendor sets N. A further event tells when free seats cross a configured threshold. Warnings about remaining capacity come from quota-enforcement, which emits its own threshold events. License Manager sets those thresholds on the Quotas it creates. Events are delivered through event-broker, which scopes them by tenant, and they carry no user ids.

- **Rationale**: Vendors drive renewals, CRM updates and customer emails from license state. Without events they must poll, and a customer loses access at the end date with no warning.
- **Actors**: `cpt-cf-license-manager-actor-vendor-system`

#### Cross-tenant list and export (Phase 2)

- [ ] `p2` - **ID**: `cpt-cf-license-manager-fr-cross-tenant-list`

The system **MUST** let a multi-tenant administrator or support list and filter Entitlement sets across the tenants in their PDP scope. Filters are status, expiry window, feature and source. Results are returned in pages. The same result **MUST** be available as a bulk export. No filter on usage is offered, because License Manager holds no usage.

- **Rationale**: A vendor with thousands of tenants must find expiring or suspended customers without building its own copy of the data.
- **Actors**: `cpt-cf-license-manager-actor-multi-tenant-admin`, `cpt-cf-license-manager-actor-support-auditor`

### 5.10 User shares

#### Set a user's share (Phase 3)

- [ ] `p2` - **ID**: `cpt-cf-license-manager-fr-user-share`

The system **MUST** let a tenant administrator set, change and remove a user's share of a capacity Entitlement. A share is a hard limit: the user cannot consume more than it in the period. A share reserves nothing. The tenant Quota stays at the Entitlement's amount and bounds the total, so shares may add up to more than the Entitlement. A user with no share has no personal limit and uses the tenant's amount. A share cannot be set below what the user has already used in the period, or above the Entitlement's amount. A user's limit carries the set's dates and follows the set's suspend, reinstate, revoke, expiry and cleanup. A share or a per-seat default on a Metric that cannot be counted per user is rejected with a typed reason. The end user can read their own limit, used and remaining amounts.

- **Rationale**: Administrators want to stop one user from consuming everything. They do not want to split the pool into fixed parts that then sit unused.
- **Actors**: `cpt-cf-license-manager-actor-tenant-admin`, `cpt-cf-license-manager-actor-end-user`

#### Bulk share changes (Phase 3)

- [ ] `p2` - **ID**: `cpt-cf-license-manager-fr-share-bulk`

The system **MUST** let a tenant administrator set or remove shares for many users in one change. It gives the same preview and per-user result as a bulk seat change. One share below a user's usage rejects the change and names the users concerned.

- **Rationale**: Setting limits for a whole class or department one user at a time is not practical.
- **Actors**: `cpt-cf-license-manager-actor-tenant-admin`

#### Per-seat default share (Phase 3)

- [ ] `p2` - **ID**: `cpt-cf-license-manager-fr-per-seat-default`

The system **MUST** support a per-seat default on a capacity Entitlement: an amount, and the seat feature it applies to. The source of the set defines it, and a change to the set can change it. Each user who holds a seat of that feature gets the default as their share. A share that an administrator sets replaces the default for that user. When the user loses the seat, the default share ends with it.

- **Rationale**: "Every seat holder gets 100 sessions a month" must not need one manual share per user.
- **Actors**: `cpt-cf-license-manager-actor-bss-license-adapter`, `cpt-cf-license-manager-actor-multi-tenant-admin`, `cpt-cf-license-manager-actor-tenant-admin`

### 5.11 Delegation to direct child tenants

#### Delegate, decrease and end (Phase 4)

- [ ] `p3` - **ID**: `cpt-cf-license-manager-fr-child-delegation`

The system **MUST** let a multi-tenant administrator, acting for a parent tenant, hand part of a seat or capacity Entitlement to a direct child tenant. The administrator can later decrease or end the delegation. tenant-resolver must confirm that the target is a direct child. A self-managed child is refused with a typed reason until LE-U03 and AZ-U03 of §10.2 are met.

- A delegation is a carve-out: the amount leaves the parent's pool and becomes the child's own.
- Delegated seats become sub-grants in license-enforcement. Each seat exists once across parent and child.
- Delegated capacity becomes the child's own Quota. The parent's Quota is lowered by the same amount.
- Delegated seats carry the parent's dates. A child's Quota can end earlier, but never later than the parent's.
- For the child, a delegation appears as an Entitlement set whose source is the parent. The child's administrator works inside it and cannot change it.
- A child that receives seats also receives the capabilities those seats depend on, as a Pack of its own. It keeps them for as long as it holds the seats.
- A decrease never goes below what the child uses or has handed on to its users.
- Ending a delegation is blocked while the child has bound seats, usage or leases. This also holds when the delegation carries capacity only.

A delegation differs from a user share on purpose. A child is a separate tenant with its own Quota and its own administrator, so its amount must be guaranteed. A share only limits one user inside the tenant's own pool.

- **Rationale**: Resellers and large organizations buy once and distribute to their units. Each unit must be able to rely on what it received.
- **Actors**: `cpt-cf-license-manager-actor-multi-tenant-admin`, `cpt-cf-license-manager-actor-tenant-admin`

#### Delegated amounts stay within the Entitlement (Phase 4)

- [ ] `p3` - **ID**: `cpt-cf-license-manager-fr-split-cap`

For each Entitlement, the delegations to all children **MUST** never add up to more than the Entitlement's amount. This rule covers only the amounts that License Manager assigns. The Quotas bound consumption: the parent's Quota is its amount minus all delegations, and each child's Quota is its delegated amount. A delegation is given only from seats that are not bound and from capacity that the parent has not used. A delegated amount returns to the parent only after the child's side is switched off. That means the child's Quota is deactivated and its sub-grants are recalled. If that step stays unfinished, the owning on-call is alerted and the parent waits. No time limit releases the amount early.

- **Rationale**: Total use can then never exceed the Entitlement at any moment. The rule does not depend on a value that grows at run time without a License Manager call.
- **Actors**: `cpt-cf-license-manager-actor-multi-tenant-admin`

#### Child disable and deletion (Phase 4)

- [ ] `p3` - **ID**: `cpt-cf-license-manager-fr-child-disable`

When a child with a delegation is disabled, the system **MUST** take the administrator's choice. Preserve leaves the delegation unchanged. Reclaim takes back only the part that the child does not use. When a child is deleted, the system **MUST** end its delegations as part of the tenant deletion, without a check of the child's usage. The parent's capacity is restored exactly once, after the child's side is switched off. It is never restored after the parent's own set was revoked.

- **Rationale**: A parent should get unused capacity back, but never while the child can still use it.
- **Actors**: `cpt-cf-license-manager-actor-multi-tenant-admin`

#### Parent changes reach the children (Phase 4)

- [ ] `p3` - **ID**: `cpt-cf-license-manager-fr-parent-cascade`

A change to the parent's set **MUST** carry each delegation over, or be rejected as a whole. Suspend and reinstate of the parent's set apply to everything delegated from it. When the parent's set expires, the delegated rights stop by date, with no call. Revoke and cleanup of the parent's set end its delegations. If the source extends the set before cleanup, the delegations work again.

- **Rationale**: A child's rights come from the parent's rights and cannot outlive them.
- **Actors**: `cpt-cf-license-manager-actor-multi-tenant-admin`

### 5.12 Scheduled changes

#### Scheduled change with version records (Phase 5)

- [ ] `p3` - **ID**: `cpt-cf-license-manager-fr-scheduled-replace`

The system **MUST** accept a change to an active set with a later start. Both gears switch to the new state at that instant by clock, with no License Manager action. From this phase, License Manager keeps each state of a set as a version record with its dates. A set has at most one scheduled change, and a revoke cancels it. The start lies before the current end date, so no instant is left uncovered.

- **Rationale**: A plan change at a renewal date is agreed in advance. It must take effect at one instant in both gears.
- **Actors**: `cpt-cf-license-manager-actor-multi-tenant-admin`, `cpt-cf-license-manager-actor-bss-license-adapter`

## 6. Non-Functional Requirements

> **Global baselines**: Project-wide NFRs are defined in [docs/ARCHITECTURE_MANIFEST.md](../../../../docs/ARCHITECTURE_MANIFEST.md) and [guidelines/](../../../../guidelines/). Only gear-specific NFRs are listed here. They state outcomes; the mechanisms that DESIGN may use are collected in [design-inputs.md](./design-inputs.md).

### 6.1 Gear-Specific NFRs

#### One outcome per change (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-nfr-correlated-outcome`

Each change **MUST** have one correlation id and exactly one outcome: applied or rejected. A retry returns the recorded outcome and applies the change at most once. Each Grant and Quota holds its earlier or its new value at every instant, and never a third value. A rejected change leaves nothing behind in either gear.

- **Threshold**: 0 changes with two outcomes or applied twice; 0 Grants or Quotas with a value that neither state allows; 0 unfinished changes missing from reads.
- **Rationale**: One change spans two gears that cannot apply it together. Callers still need a single, reliable answer.

#### Alerts for unfinished changes (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-nfr-unfinished-change-alerts`

A change that stays unfinished **MUST** raise an alert to the on-call of the gear that owns the failing step. The alert names the tenant, the set and the step. It is exposed as a health signal that platform alerting routes.

- **Threshold**: an alert within 15 minutes for an unfinished revoke or suspend, and within 1 hour for any other change; 0 changes unfinished after 24 hours; 0 unfinished changes past their limit without an alert.
- **Conditions**: work in a tenant reported as `deleted` can finish only when QE-U05, LE-U02 and AZ-U02 of §10.2 are met. Until then, a change that waits only on such a refusal is counted separately as blocked by a sibling gear. It still raises its alert, and it does not count toward the 24-hour threshold. A set with a future start is not an unfinished change.
- **Rationale**: A revoke is an emergency stop, so its owner must be told fast. The 24-hour bound makes "every change finishes" measurable.

#### No over-allocation under concurrency (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-nfr-concurrency-safety`

The amounts that License Manager assigns **MUST** stay within each Entitlement under any mix of concurrent requests. Assigned seats never exceed the seats, and delegations never exceed the amount. Two requests never both pass the one-capacity rule. Accepted changes that are not yet applied already count. A revoke is never delayed by another request.

- **Threshold**: 0 instants at which assigned seats or delegated amounts exceed an Entitlement.
- **Rationale**: Administrators, BSS and system work can act on one Entitlement at the same time.

#### Latency of set changes (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-nfr-set-latency`

Issue and change **MUST** end as applied within the threshold, counted from the accepted request to the last step in the gears. After a revoke or suspend request, license checks under the set **MUST** fail once the bound has passed. After a revoke or a suspend, new debits and leases fail too. The targets hold when both gears answer within their own latency budgets and accept the steps. Otherwise the alert rule applies.

- **Threshold**: for a set of up to 50 Entitlements and 1,000 Grants and Quotas: issue and change applied within p95 1 minute; revoke and suspend effective within p99 1 minute and never later than 5 minutes.
- **Rationale**: Routine provisioning must take minutes, not a ticket. A revoke is an emergency stop.

#### Latency of seat, share and delegation changes (Phase 2 onward)

- [ ] `p2` - **ID**: `cpt-cf-license-manager-nfr-change-latency`

Seat, share and delegation changes, and the work for users who leave, **MUST** end as applied within the threshold.

- **Threshold**: one seat or share change within p95 1 minute; a bulk change of up to 1,000 users within p95 5 minutes; a delegation change of up to 1,000 seats within p95 5 minutes; a departed user's seats freed within 5 minutes of the lifecycle event.
- **Rationale**: Administrators expect a change to work almost at once.

#### Safe reductions (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-nfr-reduction-safety`

Every reduction **MUST** be decided on state read from the gears at decision time, never on cached data. A reduction fails if that state cannot be read. No reduction ends below what is already used or bound. A revoke is not a reduction.

- **Threshold**: 0 reductions that end below current usage, bound seats or what a child uses.
- **Rationale**: Cached data could allow a cut below real use, which strands users in the middle of their work.

#### Recovery (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-nfr-recovery`

The system **MUST NOT** lose an accepted change or an accepted source revision. After a restore to an earlier point, it **MUST** check a set against both gears before it accepts a new change to that set. Revokes are never held back.

- **Threshold**: RPO 0 for accepted changes and source revisions; RTO per the platform baseline; after a restore, the full pass over all sets finishes within 24 hours at the planning volumes.
- **Rationale**: License Manager holds the source revisions and the links that the gears do not hold. A restore would otherwise drift from the gears without anyone noticing.

#### Behavior when a dependency is down (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-nfr-dependency-outage`

When a dependency is unavailable, the system **MUST** behave as below and say so in the operation result.

| Dependency down                          | Effect                                                                                                               |
| ---------------------------------------- | -------------------------------------------------------------------------------------------------------------------- |
| Platform PDP                             | New requests are rejected. Accepted work continues to be retried.                                                    |
| license-enforcement or quota-enforcement | New changes other than revoke are rejected. A revoke is accepted, applies what it can and retries the rest.          |
| Types Registry                           | Issue and change are rejected. Revoke, suspend and reads are unaffected.                                             |
| account-management gear                  | Issue is rejected. A tenant deletion is detected at the next successful status read.                                 |
| Platform audit pipeline                  | Accepted changes proceed, and their entries are delivered when the pipeline is back. Audit reads are marked partial. |

- **Threshold**: 100% of operations during an outage end with the stated effect.
- **Rationale**: An accepted revoke must complete during an incident. Everything else fails safely.

#### Planning volumes (Phase 1)

- [ ] `p1` - **ID**: `cpt-cf-license-manager-nfr-volumes`

The time targets in this section **MUST** hold at the planning volumes of one deployment.

- **Threshold**: 10,000 tenants; up to 10 Entitlement sets per tenant; up to 50 Entitlements per set; up to 10,000 seats per tenant; up to 1,000 users in one bulk change.
- **Rationale**: Targets without volumes cannot be tested. These numbers are a starting proposal and are confirmed with the first deployments.

### 6.2 NFR Exclusions

- **Check latency and throughput**: License Manager is not on the check path.
- **Availability**: platform baseline. A License Manager outage stops administration, not checks.
- **Privacy**: License Manager holds no payment, health or financial data. User ids are opaque and erasable (`cpt-cf-license-manager-fr-data-lifecycle`).
- **Safety, accessibility, localization and devices**: not applicable to this gear; the administration UI owns the last three.

## 7. Public Library Interfaces

### 7.1 Public API Surface

#### Management API

- [ ] `p1` - **ID**: `cpt-cf-license-manager-interface-management`

One API serves administrators, the administration UI and BSS. It is unstable until Phase 1 closes; after that a breaking change needs a new major version.

| Operation                                                    | Caller                                   | Purpose                                                             | Phase |
| ------------------------------------------------------------ | ---------------------------------------- | ------------------------------------------------------------------- | ----- |
| Apply desired grants (E-U02) and quota amounts (E-U01)       | BSS                                      | Provision, change, suspend, reinstate or revoke what was sold       | 1     |
| Read the result or the readiness of an operation             | BSS                                      | Learn `pending`, `applied` or `refused`; recover after a lost reply | 1     |
| Issue, change, suspend, reinstate, revoke an Entitlement set | Multi-tenant administrator               | Provision and manage a tenant without BSS                           | 1     |
| Read what a tenant holds                                     | Administrators, support                  | Sets, live state, unfinished changes                                | 1     |
| Read what a feature needs                                    | Administrators, BSS                      | Dependencies and Metric link before a set is submitted              | 1     |
| Assign, unassign and bulk-change seats                       | Tenant administrator                     | Give seats to users                                                 | 2     |
| Read own seats and share                                     | End user                                 | See own rights and remaining capacity                               | 2, 3  |
| List, filter and export sets across tenants                  | Multi-tenant administrator, support      | Find expiring or suspended tenants                                  | 2     |
| Lifecycle events                                             | Vendor systems, through event-broker     | React to issue, change, suspend, revoke, expiry and thresholds      | 2     |
| Set, change, remove and bulk-change user shares              | Tenant administrator                     | Limit what one user may consume                                     | 3     |
| Delegate, decrease, end; preserve or reclaim                 | Multi-tenant administrator, for a parent | Hand seats and capacity to direct children                          | 4     |
| Read per-child totals                                        | Multi-tenant administrator, for a parent | See what each child received and uses, with no user data            | 4     |
| Schedule a change                                            | Multi-tenant administrator, BSS          | Change a set at a later instant                                     | 5     |

#### Licensing types

- [ ] `p1` - **ID**: `cpt-cf-license-manager-interface-types`

- **Type**: Data format (GTS types registered in Types Registry)
- **Stability**: unstable until Phase 1 closes
- **Description**: The Entitlement set and Entitlement base types, the feature dependency type and the Resource-to-Metric link type. Subject, Resource and Metric base types are reused from license-resolver and quota-resolver.
- **Breaking Change Policy**: The extension and compatibility rules of `cpt-cf-license-manager-fr-vendor-attributes` apply from Phase 1.

### 7.2 External Integration Contracts

#### Calls to other gears

- [ ] `p1` - **ID**: `cpt-cf-license-manager-contract-gear-calls`

| Gear                                                            | What License Manager calls                                                            | Why                                                        | Phase |
| --------------------------------------------------------------- | ------------------------------------------------------------------------------------- | ---------------------------------------------------------- | ----- |
| license-enforcement                                             | Issue, replace, suspend, reinstate and revoke a Pack; read Packs, Grants and bindings | Turn capability and seat Entitlements into Grants          | 1     |
| license-enforcement                                             | Bind and unbind a seat Grant                                                          | Assign and unassign seats                                  | 2     |
| license-enforcement                                             | Delegate and recall sub-grants; issue a Pack to the child                             | Hand seats to a child, with the capabilities they need     | 4     |
| quota-enforcement                                               | Create, update and deactivate a Quota; read amount and usage                          | Turn capacity Entitlements into tenant Quotas              | 1     |
| quota-enforcement                                               | The same for user Quotas and child Quotas                                             | Shares and delegated capacity                              | 3, 4  |
| Types Registry                                                  | Resolve types and read dependency and link instances                                  | Validate a set; validate vendor attributes from Phase 2    | 1     |
| account-management gear                                         | Read tenant status; read user status from Phase 2                                     | Refuse inactive tenants; detect deletions; users who leave | 1, 2  |
| Platform PDP ([authz-resolver](../../authz-resolver/README.md)) | Authorize callers and License Manager's own system work                               | One authorization path for all work                        | 1     |
| Platform audit pipeline                                         | Emit audit entries                                                                    | Complete audit without an own store                        | 1     |
| event-broker                                                    | Publish lifecycle events                                                              | Vendor integrations                                        | 2     |
| Resource Group                                                  | Read group membership                                                                 | Select users for a bulk change                             | 2     |
| tenant-resolver                                                 | Confirm that a tenant is a direct child                                               | Delegation target check                                    | 4     |

## 8. Use Cases

Each use case names its actor, its starting point, the main steps and the result.

### 8.1 Phase 1

#### Provision a purchase from BSS

- [ ] `p1` - **ID**: `cpt-cf-license-manager-usecase-bss-apply`
- **Actor**: `cpt-cf-license-manager-actor-bss-license-adapter`
- **Preconditions**: A customer bought a plan with one capability, 10 seats and 500 GB. BSS is authorized for the customer's tenant.
- **Main Flow**: (1) BSS sends three assignment sources, each with a revision: the capability, the 10 seats and the quota set. (2) For each source, License Manager checks the revision, validates the references and records one Entitlement set. (3) It issues one Pack for each license source and creates the storage Quota. (4) BSS reads each result: `pending` while steps run, then `applied`.
- **Postconditions**: Both gears enforce the purchase. A repeat of the request changes nothing, and a lost reply is recovered by a read.

#### BSS sells a second product to the same tenant

- [ ] `p1` - **ID**: `cpt-cf-license-manager-usecase-bss-second-purchase`
- **Actor**: `cpt-cf-license-manager-actor-bss-license-adapter`
- **Preconditions**: The tenant already holds a set for app A. The customer now buys app B.
- **Main Flow**: (1) BSS sends the rights of app B under new assignment sources. (2) License Manager records a new Entitlement set and issues a new Pack for each. (3) Later the customer cancels app A, and BSS sends Revoked for the sources of app A.
- **Postconditions**: The sets for app A are revoked. The sets for app B, their seats and their bindings are untouched.

#### Suspend on an overdue invoice and reinstate after payment

- [ ] `p1` - **ID**: `cpt-cf-license-manager-usecase-suspend-reinstate`
- **Actor**: `cpt-cf-license-manager-actor-bss-license-adapter`
- **Preconditions**: The tenant holds an active set with seats. Its invoice is overdue.
- **Main Flow**: (1) BSS sends posture Restricted for each assignment source of the plan. (2) License Manager suspends the Packs, so license checks fail, and blocks new use of the capacity. Seat bindings and usage stay. (3) The customer pays, and BSS sends posture Granted. (4) License Manager reinstates the Packs and the capacity.
- **Postconditions**: The same users hold the same seats again. No new purchase was needed.

#### Issue an Entitlement set

- [ ] `p1` - **ID**: `cpt-cf-license-manager-usecase-issue-set`
- **Actor**: `cpt-cf-license-manager-actor-multi-tenant-admin`
- **Preconditions**: The administrator holds the issue permission, and the tenant is active.
- **Main Flow**: (1) The administrator picks features, reads what they need, and enters amounts and dates. (2) License Manager validates the set and records it. (3) It issues the Pack and creates the Quotas with the set's dates.
- **Postconditions**: The set is usable from its start date with no further call. If a gear rejects it for a business reason, nothing remains.

#### Change an Entitlement set

- [ ] `p1` - **ID**: `cpt-cf-license-manager-usecase-change-set`
- **Actor**: `cpt-cf-license-manager-actor-multi-tenant-admin`
- **Preconditions**: The set is scheduled, active or suspended, and the administrator read its current revision.
- **Main Flow**: (1) The administrator submits the new Entitlements, based on that revision. (2) License Manager reads current usage and bindings, and rejects a shortfall by name. (3) It applies the change in both gears. Kept Entitlements keep their bindings and usage.
- **Postconditions**: The set has a new revision. The audit entry holds the state before and after.

#### Revoke an Entitlement set

- [ ] `p1` - **ID**: `cpt-cf-license-manager-usecase-revoke-set`
- **Actor**: `cpt-cf-license-manager-actor-multi-tenant-admin`
- **Preconditions**: The set is not yet revoked.
- **Main Flow**: (1) The administrator revokes the set with a reason. (2) License Manager accepts at once and stops any running change of the set. (3) It revokes the Grants and deactivates the Quotas, and retries each step until it succeeds.
- **Postconditions**: No check or new debit succeeds under the set within the latency bound. If a step stays unfinished, the owning on-call is alerted.

#### Review what a tenant holds

- [ ] `p1` - **ID**: `cpt-cf-license-manager-usecase-review-tenant`
- **Actor**: `cpt-cf-license-manager-actor-support-auditor`
- **Preconditions**: A customer asks why a user cannot open an app. The tenant is in the actor's PDP scope.
- **Main Flow**: (1) Support opens the tenant's Entitlement sets. (2) License Manager shows each set with its status, and the live seats, bindings and usage. (3) Support reads the audit entries of the set that covers the app.
- **Postconditions**: Support can say whether the right is missing, suspended, expired, used up or not assigned.

### 8.2 Phases 2 and 3

#### Assign a seat

- [ ] `p2` - **ID**: `cpt-cf-license-manager-usecase-assign-seat`
- **Actor**: `cpt-cf-license-manager-actor-tenant-admin`
- **Preconditions**: An active seat Entitlement has a free seat, and the user is active in the tenant.
- **Main Flow**: (1) The administrator picks a user and a feature. (2) License Manager checks that the user has no seat for that feature. (3) It binds a free seat Grant to the user. From Phase 3 it also applies the per-seat default share.
- **Postconditions**: The user holds the seat, and the low-seat warning is evaluated.

#### Unassign a seat

- [ ] `p2` - **ID**: `cpt-cf-license-manager-usecase-unassign-seat`
- **Actor**: `cpt-cf-license-manager-actor-tenant-admin`
- **Preconditions**: A user holds a seat for a feature.
- **Main Flow**: (1) The administrator picks the user and the feature, and unassigns the seat. (2) License Manager removes the binding. From Phase 3 it also ends the per-seat default share.
- **Postconditions**: The seat is free for another user. A share that the administrator set by hand stays.

#### Bulk seat change

- [ ] `p2` - **ID**: `cpt-cf-license-manager-usecase-bulk-seats`
- **Actor**: `cpt-cf-license-manager-actor-tenant-admin`
- **Preconditions**: An active seat Entitlement exists. The administrator selected users by hand or through a group.
- **Main Flow**: (1) License Manager previews the users it will change and the users it leaves out, with reasons. (2) The administrator confirms. (3) License Manager checks the users again and applies the change.
- **Postconditions**: Every user ends changed or unchanged, and the result lists each outcome.

#### Check existing bindings when Phase 2 starts

- [ ] `p2` - **ID**: `cpt-cf-license-manager-usecase-adopt-bindings`
- **Actor**: `cpt-cf-license-manager-actor-tenant-admin`
- **Preconditions**: In Phase 1 the tenant administrator bound seats directly in license-enforcement. Phase 2 is now enabled.
- **Main Flow**: (1) License Manager reads every binding on its seat Grants, once. (2) A binding that meets the seat rules continues, with an audit entry. (3) A binding that breaks a rule, such as a second seat for one feature, is reported to the administrator.
- **Postconditions**: All seats are visible in License Manager. The administrator resolves the reported bindings.

#### A user leaves

- [ ] `p2` - **ID**: `cpt-cf-license-manager-usecase-user-cascade`
- **Actor**: `cpt-cf-license-manager-actor-tenant-admin`
- **Preconditions**: A trusted lifecycle event reports that a user was suspended, deactivated or deleted.
- **Main Flow**: (1) License Manager unassigns the user's seats. (2) From Phase 3 it removes the user's share. (3) It writes one audit entry per seat and share.
- **Postconditions**: The user holds no seat, and the seats are free. Reactivating the user restores nothing.

#### Set a user's share

- [ ] `p2` - **ID**: `cpt-cf-license-manager-usecase-adjust-share`
- **Actor**: `cpt-cf-license-manager-actor-tenant-admin`
- **Preconditions**: The tenant holds an active capacity Entitlement of 1,000 sessions a month.
- **Main Flow**: (1) The administrator sets a share of 100 sessions for a user. (2) License Manager checks that the user has not already used more than 100. (3) It creates or updates the user's Quota.
- **Postconditions**: The user cannot use more than 100 sessions in the month. The tenant's total stays bounded at 1,000.

#### Bulk share change

- [ ] `p2` - **ID**: `cpt-cf-license-manager-usecase-bulk-shares`
- **Actor**: `cpt-cf-license-manager-actor-tenant-admin`
- **Preconditions**: The administrator selected a group of users and one capacity Entitlement.
- **Main Flow**: (1) The administrator enters one share for all selected users. (2) License Manager previews the change and names any user whose usage is above the share. (3) The administrator confirms, and License Manager applies the shares.
- **Postconditions**: Each selected user has the new limit, or the whole change was rejected with the users named.

#### An end user reads their own seats and share

- [ ] `p2` - **ID**: `cpt-cf-license-manager-usecase-end-user-read`
- **Actor**: `cpt-cf-license-manager-actor-end-user`
- **Preconditions**: The user is signed in to their tenant.
- **Main Flow**: (1) The user opens their own licensing page. (2) License Manager shows the user's seats and, from Phase 3, their limit, used and remaining amounts.
- **Postconditions**: The user knows what they may use before a check is denied. They see no other user's data.

### 8.3 Phases 4 and 5

#### Delegate to a direct child

- [ ] `p3` - **ID**: `cpt-cf-license-manager-usecase-delegate-child`
- **Actor**: `cpt-cf-license-manager-actor-multi-tenant-admin`
- **Preconditions**: The administrator acts for a parent tenant that has free seats and unused capacity.
- **Main Flow**: (1) The administrator selects a direct child and the amounts. (2) License Manager confirms the child through tenant-resolver. (3) It delegates the seats and the capabilities they depend on. (4) It lowers the parent's Quota and creates the child's Quota.
- **Postconditions**: Parent and child amounts add up to the Entitlement. The child holds its part as its own.

#### A child tenant administrator works inside delegated amounts

- [ ] `p3` - **ID**: `cpt-cf-license-manager-usecase-child-admin`
- **Actor**: `cpt-cf-license-manager-actor-tenant-admin`
- **Preconditions**: The child tenant received 20 seats and 200 sessions a month from its parent.
- **Main Flow**: (1) The child's administrator reads the delegated set, whose source is the parent. (2) The administrator assigns the delegated seats to the child's users and sets their shares. (3) A request to change the delegated set itself is rejected.
- **Postconditions**: The child uses only what it received. The parent sees the child's totals and no user data.

#### Reclaim or preserve when a child is disabled

- [ ] `p3` - **ID**: `cpt-cf-license-manager-usecase-recall-preserve`
- **Actor**: `cpt-cf-license-manager-actor-multi-tenant-admin`
- **Preconditions**: A child with a delegation is disabled, or the parent wants part of the amount back.
- **Main Flow**: (1) The administrator chooses Preserve or Reclaim, or enters a lower amount. (2) For Reclaim or a decrease, License Manager reads what the child uses and takes back only the unused part. (3) It switches off that part on the child's side, and then raises the parent's Quota.
- **Postconditions**: The parent can use the returned amount only after the child no longer can.

#### Schedule a change

- [ ] `p3` - **ID**: `cpt-cf-license-manager-usecase-scheduled-replace`
- **Actor**: `cpt-cf-license-manager-actor-multi-tenant-admin`
- **Preconditions**: The set is active, and both gears can hold a change for a later instant.
- **Main Flow**: (1) The administrator submits a change with a start at the renewal date. (2) License Manager checks it and places it in both gears. (3) At the start, both gears switch by clock.
- **Postconditions**: No instant has the change applied in one gear and not in the other.

## 9. Acceptance Criteria

Per-requirement checks are in [acceptance-test-plan.md](acceptance-test-plan.md). Each criterion below is checked at the exit of the phase it names.

- [ ] **Phase 1, provisioning from BSS.** BSS sends a purchase as separate assignment sources for a capability, seats and a quota set. Both gears enforce it, and BSS reads `applied` for each source. A right whose feature dependency is not yet met is still applied. A repeat and an older revision have no effect.
- [ ] **Phase 1, second purchase.** A second assignment source for the same tenant creates a second set. Revoking the first set leaves the second untouched.
- [ ] **Phase 1, suspend and reinstate.** After posture Restricted, license checks under the set fail. New use of capacity is blocked too. After a return to Granted, the same seat bindings work again and usage is unchanged.
- [ ] **Phase 1, administrator path.** An administrator issues, changes and revokes a set without BSS. A set of 50 Entitlements is applied within p95 1 minute.
- [ ] **Phase 1, emergency stop.** After a revoke request, no check or new debit succeeds past p99 1 minute, and never past 5 minutes. This holds when both gears accept the steps.
- [ ] **Phase 1, expiry.** At the end date both gears refuse new use with no License Manager action. A new set issued before cleanup is not blocked. A renewal that arrives before cleanup makes the set active again. After the retention period, the expired Grants and Quotas are gone.
- [ ] **Phase 1, both gears in step.** Under gear failures and restarts, every change ends applied or rejected, and a rejected change leaves nothing. An unfinished revoke alerts the owning on-call within 15 minutes. No change is unfinished after 24 hours, apart from changes blocked by a sibling gear.
- [ ] **Phase 1, tenant deletion.** For a tenant reported as `deleted`, the revokes are started within one check interval. A not-found answer alone starts nothing.
- [ ] **Phase 1, authorization and audit.** Every operation, system work included, passes a PDP check. A test run holds one audit entry per accepted or rejected attempt.
- [ ] **Phase 2, named seats.** The last free seat goes to at most one user. Existing bindings are checked once. A user who leaves keeps no seat after 5 minutes.
- [ ] **Phase 2, vendor data and events.** Vendor attributes are validated, returned and audited. An "expires in N days" event arrives, and a cross-tenant list honours the PDP scope.
- [ ] **Phase 3 gate, validity window.** With a CEL policy on the Metric, a Quota outside its validity window admits no debit and no lease.
- [ ] **Phase 3, user shares.** A user cannot consume more than their share. Total use never exceeds the Entitlement, also when the shares add up to more.
- [ ] **Phase 4, delegation.** Delegations never add up to more than the Entitlement. The parent gets an amount back only after the child's side is switched off. A parent read returns no user id of a child.
- [ ] **Phase 5, scheduled change.** A change with a later start takes effect in both gears at that instant with no License Manager action.

## 10. Dependencies

### 10.1 Dependencies

| Dependency                                                                                                    | What License Manager uses                                               | Criticality |
| ------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------- | ----------- |
| [license-enforcement](../../license-enforcement/docs/PRD.md)                                                  | Packs and Grants with their lifecycle; seat bindings; sub-grants        | p1          |
| [quota-enforcement](../../quota-enforcement/docs/PRD.md)                                                      | Licensing Quotas with validity windows; usage reads                     | p1          |
| [license-resolver](../../license-resolver/docs/PRD.md) and [quota-resolver](../../quota-resolver/docs/PRD.md) | The base types for Resources, Subjects and Metrics                      | p1          |
| [Types Registry](../../types-registry/docs/PRD.md)                                                            | Registered types and instances, their versions and tenant availability  | p1          |
| [BSS Entitlements](../../../bss/entitlements/docs/PRD.md)                                                     | The machine caller, under contracts E-U01 and E-U02                     | p1          |
| The [account-management](../../account-management/docs/PRD.md) gear                                           | Tenant status in Phase 1; user status and lifecycle events from Phase 2 | p1, p2      |
| Platform PDP ([authz-resolver](../../authz-resolver/README.md))                                               | Authorization of callers and of License Manager's service identity      | p1          |
| Platform audit pipeline                                                                                       | Delivery and storage of audit entries                                   | p1          |
| Platform alerting                                                                                             | Routing of health signals to the on-call of the owning gear             | p1          |
| [event-broker](../../event-broker/docs/PRD.md)                                                                | Delivery of lifecycle events                                            | p2          |
| [Resource Group](../../resource-group/docs/PRD.md)                                                            | Group membership for bulk changes                                       | p2          |
| [tenant-resolver](../../tenant-resolver/README.md)                                                            | The direct-child check for delegation                                   | p3          |

### 10.2 Requirements on sibling gears

License Manager needs changes in sibling gears. Each need is filed as a requirement in that gear's `UPSTREAM_REQS.md`, with the status "proposed" until the gear's owner accepts it. The table lists each requirement, the phase it blocks and what License Manager does meanwhile.

| ID | Gear | What the gear must do | Blocks | Meanwhile |
| --- | --- | --- | --- | --- |
| QE-U01 | [quota-enforcement](../../quota-enforcement/docs/UPSTREAM_REQS.md) | Accept Quota writes and reads from License Manager's service identity when the PDP grants it. | Phase 1 | None. Phase 1 needs it. |
| QE-U02 | [quota-enforcement](../../quota-enforcement/docs/UPSTREAM_REQS.md) | Name License Manager as its "Quota Manager" for licensing Quotas, without plan templates. | Approval of this PRD | §1.1 states the mapping. |
| QE-U03 | [quota-enforcement](../../quota-enforcement/docs/UPSTREAM_REQS.md) | Let only License Manager write licensing Quotas. | Nothing in Phase 1 | License Manager changes only its own Quotas and reports any other. |
| QE-U04 | [quota-enforcement](../../quota-enforcement/docs/UPSTREAM_REQS.md) | Exclude a Quota outside its validity window before any policy runs, with an exclusive end. | Phase 3 | No CEL policy on a licensed Metric. License Manager writes the window end so that the end instant is excluded. |
| QE-U05 | [quota-enforcement](../../quota-enforcement/docs/UPSTREAM_REQS.md) | Allow deactivate and read of Quotas in a tenant reported as `deleted`. | Completion of a tenant deletion (Phase 1) | Retries and an alert to the on-call. |
| QE-U06 | [quota-enforcement](../../quota-enforcement/docs/UPSTREAM_REQS.md) | Make a user Quota a hard limit: a debit must fit the user Quota and the tenant Quota. | Phase 3 | None. |
| QE-U07 | [quota-enforcement](../../quota-enforcement/docs/UPSTREAM_REQS.md) | Suspend and reinstate a Quota and keep its usage and leases. | Nothing | License Manager blocks new use with the Quota updates that exist today. |
| QE-U08 | [quota-enforcement](../../quota-enforcement/docs/UPSTREAM_REQS.md) | Hold a Quota change for a stated later instant. | Phase 5 | Changes take effect at once. |
| LE-U01 | [license-enforcement](../../license-enforcement/docs/UPSTREAM_REQS.md) | Accept issue, replace, suspend, reinstate, revoke and renew of Packs from License Manager's service identity, and name it as the issuer. | Phase 1 | None. Phase 1 needs it. |
| LE-U02 | [license-enforcement](../../license-enforcement/docs/UPSTREAM_REQS.md) | Allow revoke and read in a tenant reported as `deleted`. | Completion of a tenant deletion (Phase 1) | Retries and an alert to the on-call. |
| LE-U03 | [license-enforcement](../../license-enforcement/docs/UPSTREAM_REQS.md) | Accept a self-managed (barrier) tenant as a holder, and keep suspend and revoke working when a tenant becomes self-managed. | Serving self-managed tenants, after Phase 1 | An issue to such a tenant is refused with a typed reason. |
| LE-U04 | [license-enforcement](../../license-enforcement/docs/UPSTREAM_REQS.md) | Accept unbind and recall from License Manager's service identity when no user started the work. | Users who leave (Phase 2); deletion of a child (Phase 4) | None for this system work. |
| LE-U05 | [license-enforcement](../../license-enforcement/docs/UPSTREAM_REQS.md) | Refuse a recall of several sub-grants when one of them is bound. | Nothing | License Manager recalls seats one at a time. |
| LE-U06 | [license-enforcement](../../license-enforcement/docs/UPSTREAM_REQS.md) | Hold a Pack replacement for a stated later instant. | Phase 5 | Changes take effect at once. |
| AM-U01 | [account-management](../../account-management/docs/UPSTREAM_REQS.md) | Confirm that a tenant reported as `deleted` never becomes active again. | Nothing | Deletion work starts only from the status `deleted`. |
| AM-U02 | [account-management](../../account-management/docs/UPSTREAM_REQS.md) | Publish an event when the status of a tenant changes. | Nothing | The periodic check reads the tenant status. |
| AM-U03 | [account-management](../../account-management/docs/UPSTREAM_REQS.md) | Tell when a user leaves a tenant, by an event or a read. | The 5-minute target for users who leave (Phase 2) | A periodic comparison with the tenant's user list. |
| AZ-U01 | [authz-resolver](../../authz-resolver/docs/UPSTREAM_REQS.md) | Let platform policy grant License Manager's service identity the named operations for each tenant. | Phase 1 | None. Phase 1 needs it. |
| AZ-U02 | [authz-resolver](../../authz-resolver/docs/UPSTREAM_REQS.md) | Keep that grant valid for a tenant reported as `deleted`. | Completion of a tenant deletion (Phase 1) | Retries and an alert to the on-call. |
| AZ-U03 | [authz-resolver](../../authz-resolver/docs/UPSTREAM_REQS.md) | Let the grant reach a direct child tenant and a self-managed tenant. | Users who leave (Phase 2); Phase 4; self-managed tenants | A typed refusal. Work that an administrator starts uses the administrator's own context. |

No requirement is filed for Types Registry, tenant-resolver or event-broker. They already provide what License Manager uses. The questions to BSS Entitlements are in §13.

## 11. Assumptions

- BSS sends one assignment source for each license right and one for each quota set, as its design states.
- BSS sends final amounts. A top-up of a Metric arrives as a new revision of the same assignment source.
- No other caller writes licensing Quotas for the tenants that License Manager manages.
- BSS Products owns plans and editions, and sends Entitlements that are already expanded.
- A platform audit target is available for Phase 1 and owns storage, tamper evidence and retention.
- Platform alerting can route a health signal to the on-call of the gear that owns a failing step.
- A tenant that the account-management gear reports as `deleted` does not come back.
- The planning volumes in `cpt-cf-license-manager-nfr-volumes` are a starting proposal, not measured data.

## 12. Risks

| Risk                                                                      | Impact                                                              | Mitigation                                                                                      |
| ------------------------------------------------------------------------- | ------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------- |
| A sibling owner does not accept the owner-per-fact split of §1.1          | Phase 1 cannot issue Packs or write licensing Quotas                | Agree it before Phase 1 DESIGN (§13); the requirements are filed in the siblings' own documents |
| A change is applied step by step across two gears                         | Between steps, checks see some Grants or Quotas at their new values | Each value is the earlier or the new one; unfinished changes are visible and alerted            |
| A CEL policy is set on a licensed Metric                                  | Expired and suspended Quotas admit use again for every tenant on that Metric      | Phase 1 precondition; the quota-enforcement requirement closes it before Phase 3                |
| BSS and another quota adapter both write Quotas for one tenant and Metric | Double capacity                                                     | License Manager is the single BSS target for quotas; foreign licensing Quotas block an issue    |
| A gear keeps rejecting a revoke step                                      | Access continues in that gear after a revoke                        | Alert to the owning on-call within 15 minutes; retries never stop                               |
| No platform audit target exists for Phase 1                               | The audit goal cannot be met                                        | Confirm the target with platform architecture before Phase 1 DESIGN                             |

## 13. Open Questions

| No. | Question | Owner | Target date | Blocks |
| --- | --- | --- | --- | --- |
| 1 | Does license-enforcement accept the owner-per-fact split of §1.1, and the requirements LE-U01 and LE-U02? | license-enforcement owner | 18 December 2026 | Phase 1 |
| 2 | Does quota-enforcement accept the requirements QE-U01 to QE-U05? | quota-enforcement owner | 18 December 2026 | Phase 1 |
| 3 | How does platform policy grant License Manager's service identity its permissions per tenant, also for a tenant reported as `deleted` (AZ-U01, AZ-U02)? | authz-resolver owner, `@aviator5` | 18 December 2026 | Phase 1 |
| 4 | Is a top-up of the same Metric a new revision of the same assignment source, as §11 assumes? Does a renewal after the end date keep the assignment source? | BSS Entitlements, `@diffora` | 18 December 2026 | Phase 1 |
| 5 | Do Phase 1 plans use rights for a scope smaller than the tenant: a grant held by a `logical_scope`, or a quota member for another subject? Which refusal reasons must License Manager register with BSS? | BSS Entitlements, `@diffora` | 18 December 2026 | Phase 1 |
| 6 | License Manager blocks capacity on suspend by closing the validity window of a Quota, and reopens it on reinstate. Do usage and open leases stay intact? Can a window that has ended be reopened for a late renewal? | quota-enforcement owner | 18 December 2026 | Phase 1 |
| 7 | Which audit target does Phase 1 use, and which retention applies to License Manager's records and audit entries? | Platform architecture | 18 December 2026 | Phase 1 |
| 8 | Which GTS namespace do License Manager's types use? | Types Registry owner, `@aviator5` | 18 December 2026 | Phase 1 |
| 9 | Who owns the issuer for on-premise and other off-site installations, and in which phase does it arrive? | License Manager product owner, license-enforcement owner | 30 January 2027 | No phase |
| 10 | Do vendors need grace after expiry as a policy? It would need the same cutoff rule in both enforcement gears. | License Manager product owner | 30 January 2027 | No phase |

## 14. Traceability

- **Design**: DESIGN.md (planned); design inputs gathered so far: [design-inputs.md](./design-inputs.md)
- **ADRs**: ADR/ (planned)
- **Features**: features/ (planned)
- **Acceptance test plan**: [acceptance-test-plan.md](./acceptance-test-plan.md)
- **Sibling PRDs**: [license-enforcement](../../license-enforcement/docs/PRD.md), [quota-enforcement](../../quota-enforcement/docs/PRD.md), [license-resolver](../../license-resolver/docs/PRD.md), [quota-resolver](../../quota-resolver/docs/PRD.md), [Types Registry](../../types-registry/docs/PRD.md), [account-management](../../account-management/docs/PRD.md), [Resource Group](../../resource-group/docs/PRD.md), [event-broker](../../event-broker/docs/PRD.md)
- **BSS contracts**: [BSS Entitlements PRD](../../../bss/entitlements/docs/PRD.md), its [UPSTREAM_REQS.md](../../../bss/entitlements/docs/UPSTREAM_REQS.md) (E-U01, E-U02) and its [decisions](../../../bss/entitlements/docs/DECISIONS.md)
- **Other sources**: [tenant-resolver](../../tenant-resolver/README.md), [authz-resolver](../../authz-resolver/README.md)
