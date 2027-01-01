---
description: "RBAC owns native access groups, membership and role assignments while Account Management owns user and tenant lifecycle."
status: proposed
date: 2026-12-25
---

# ADR-0009 — Ownership and persistence of User Groups


<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [RG with membership guards, a deletion guard and an index](#rg-with-membership-guards-a-deletion-guard-and-an-index)
  - [AM manages groups stored in RG](#am-manages-groups-stored-in-rg)
  - [Native AM storage](#native-am-storage)
  - [Native RBAC access groups](#native-rbac-access-groups)
  - [Two permanent storage backends](#two-permanent-storage-backends)
- [More Information](#more-information)
  - [Uses beyond role assignment](#uses-beyond-role-assignment)
  - [Affected decisions](#affected-decisions)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-account-management-adr-user-group-ownership`

## Context and Problem Statement

A role assigned to a user group reaches every member of the group. So whoever changes the group changes access. Today user groups are groups of Resource Group (RG), and clients change them [through RG](../features/feature-user-groups.md).

RG is a general service. It groups files, machines, projects and tenants, and it does not know that some of its groups give access. Since [#6411](https://github.com/constructorfabric/gears-rust/pull/6411) other gears can refuse an addition through [MembershipGuardV1](../../../resource-group/resource-group-sdk/src/membership_guard.rs). Three gaps are left. Without a registered guard RG admits every member. No guard can stop the deletion of a group that still has roles. No guard covers the removal of a member.

A fourth gap is in the permissions. RG asks the policy about one resource type for the memberships of every group, and about the base group type for every group. So a role cannot give the right to group machines without the right to add a person to a group that gives access. A guard gets the caller and the type of the group and can check a second permission, but only for an addition.

Account Management (AM) manages users and tenants. Role-based access control (RBAC) manages roles and assignments. Which gear should own groups that act as authorization principals and the memberships that confer access? [#6375](https://github.com/constructorfabric/gears-rust/issues/6375) asks the same question for Platform 1.0 and is open.

## Decision Drivers

- The right to manage groups of resources is no right to give access.
- Every change of a group with roles passes the same checks: is the member a real user of the tenant, and may the editor give the roles of the group.
- An AM-managed deletion cannot leave access through an old token while cleanup is pending.
- Keep identity providers replaceable and make the cost of replacing authorization explicit.
- An access check depends on as few running services as possible.
- Growth, load and faults of other resource groupings do not reach access checks.

Read speed is not a driver. The [SQL experiment](../user-groups/DESIGN.md#resource-group-sql-baseline) shows that one index or a type filter makes the lookup in RG fast.

## Considered Options

- RG with membership guards, a deletion guard and an index
- AM manages groups stored in RG
- Native AM storage
- Native RBAC access groups

Running two permanent stores for the same groups is a separate deployment choice, evaluated [below](#two-permanent-storage-backends).

## Decision Outcome

Chosen option: **native RBAC access groups** for new deployments. This is a proposal to revise [#6331](https://github.com/constructorfabric/gears-rust/issues/6331). Existing deployments continue to use RG until a verified migration. AM owns user and tenant lifecycle, and the identity provider (IdP) remains authoritative for identity and home tenant.

**Adding a member can grant every role the group holds.** Suppose a team administrator can edit membership but cannot grant Owner. Adding a person to a group that already holds Owner must fail. Assigning Owner just as membership changes must obey the same delegation policy. RBAC can serialize these changes with role assignment, revocation and group deletion. Even an empty group or a group without assignments stays under those controls.

**The transaction boundary determines the trade-off.** Native AM storage can commit user deletion confirmation and link cleanup together after IdP success. It needs a grant check across services, coordination between group deletion and role assignment, and a membership reader for authorization. Native RBAC keeps those operations local. It moves the distributed protocol to user and tenant retirement. We choose this boundary because direct user grants already require coordination with RBAC on retirement and all native grant writers can share one store.

**The choice is specific to access groups.** An access group identifies who receives access. RG identifies which resources a grant covers. A department or class can exist independently of either. [ADR-0011](0011-cpt-cf-account-management-adr-flat-user-groups.md) keeps access groups flat. [Other uses](#uses-beyond-role-assignment) do not require one universal membership list.

| Decision | RG with guards | AM manages RG | Native AM | Native RBAC |
|---|---|---|---|---|
| Group and member writes | RG clients with mandatory guards | AM via exclusive RG writes | AM | RBAC |
| Admission | RG calls identity and grant checks | AM verifies user and grants before RG write | AM verifies user and asks grant authority | RBAC verifies user through AM and checks delegation locally |
| Group deletion vs. new grant | RG and grant authority coordinate | AM, RG and grant authority coordinate | AM and grant authority coordinate | One transaction if all grant writers participate |
| User retirement after IdP success | AM and RG | AM and RG | Confirmation and link removal together | AM and RBAC need durable coordination |
| Membership read in Platform 1.0 | Shared RG table beside authorization | Same RG table | Reader beside authorization accesses AM storage | Local to the built-in evaluator |
| Other uses | Generic resource collections | Retains RG hierarchy | Roster independent of RBAC | Access principals only |
| Existing clients | Keep RG API, add guards | Move writes to AM | Migrate groups and grants | Migrate groups and grants to RBAC |

### Consequences

- RBAC exposes the [management API](../user-groups/DESIGN.md#rbac-management-api) and owns permissions, migrations, audit and recovery. No RG edit can change a native grant recipient. All grant writers must enforce the same checks.
- The built-in evaluator reads memberships and grants from RBAC. Platform 1.0 needs no access to AM group tables and no remote grant guard. [Tenant hierarchy](0004-cpt-cf-account-management-adr-resource-group-tenant-hierarchy-source.md) and resource scopes retain their own dependencies.
- For AM-managed user deletion, RBAC must durably block access before AM calls the IdP. If the result is uncertain, a legitimate user may temporarily lose access. If RBAC is down, deletion cannot start. A tenant cannot retire with groups or grants left behind.
- A vendor replacing RBAC must provide equivalent controls or migrate the groups and assignments. An organization that requires a portable directory roster independently of its authorization system should reconsider native AM storage.

### Confirmation

Exercise both orders of addition and grant, a grant racing deletion, and revocation on another replica. Prove retirement works with old tokens, delayed requests, lost acknowledgements and restarts. Compare end-to-end authorization under the same load before claiming any performance gain. See [release checks](../user-groups/DESIGN.md#native-release-checks) and [deployment rules](../user-groups/DESIGN.md#resource-group-and-vendors).

## Pros and Cons of the Options

### RG with membership guards, a deletion guard and an index

- Good, because existing clients keep their API and stored groups stay where they are.
- Good, because RG runs beside the policy decision point in the 1.0 layout, so an access check stays in one process.
- Good, because most of the work is not specific to user groups. Required guards per type, a guard for deletions, the group type in the policy request and change events help every resource type.
- Bad, because the guards run only in the process of RG. AM runs in another service in the 1.0 layout, and AM is the gear that can tell a real user from a wrong ID.
- Bad, because the permission to change a group is the same for every group type. Only a guard can ask for more, and only for an addition.
- Bad, because access checks read the largest table of RG, and its migrations and maintenance reach them.
- Bad, because every deployment has to register the right guards. A missing one admits everybody until RG can require it.
- Bad, because every later way to change a group in RG has to apply the guards too. One missed way gives access.
- Bad, because the deletion of a user and the removal of the links stay two commits in two services.

### AM manages groups stored in RG

- Good, because RG already implements storage, and clients get the checks of AM.
- Bad, because RG has to reserve changes of one type for one owner, including deletion and cleanup.
- Bad, because every change needs both services and still has two commits.

### Native AM storage

- Good, because AM checks and commits group state, links and audit intent together.
- Good, because the groups have permissions of their own, which no role for resource groups includes.
- Good, because a vendor can put its own source of groups behind the same read contract.
- Bad, because AM must maintain its own store, API and recovery, although RG has a store for groups already.
- Bad, because the reader for the authorization service has to be built, and a remote grant check and reservation protocol must coordinate edits with RBAC.

### Native RBAC access groups

RBAC owns the management API, storage and lifecycle of a flat group of users that can receive roles. AM and the IdP retain user identity and tenant binding. RG retains resource scopes. A group that receives a role and a group of resources covered by that role are independent objects.

- Good, because adding a member and assigning a role can use the same [delegation checks](https://github.com/constructorfabric/gears-rust/issues/6338) at the actual grant scope. A group without roles today still requires controlled writes.
- Good, because a single transaction can reject deletion with live grants and prevent a racing assignment. The built-in evaluator can load links and grants from one snapshot without an AM membership reader. The gain in latency is unmeasured.
- Bad, because admission still needs authoritative identity checks. User and tenant retirement now cross services. A stale addition or an issued token must not restore access after retirement.
- Bad, because replacing RBAC can require moving groups as well as grants. An external directory needs its own integration. A separate policy engine may still need a reader and a protocol for coordinating writes.


### Two permanent storage backends

- Good, because deployments could choose which store to use.
- Bad, because both stores would have to provide identical revocation, lifecycle and failure behavior in every topology. This doubles the integration burden without a second confirmed deployment need.

## More Information

### Uses beyond role assignment

A finance department may have 100 employees but only five refund approvers. A department manager who changes the staff list should not thereby grant refund authority. Reuse a roster only when its owner may confer every resulting entitlement and its update and revocation rules fit every consumer.

| Possible use | What the consumer needs | Suitable source |
|---|---|---|
| Access policies, sharing and access reviews | A principal, effective rights and an audit trail | Access groups plus scoped grants. Include direct grants when asking who has a permission. |
| Approvals and notifications | Eligible approvers or recipients, availability and routing | A workflow or audience can reference an access group. Check authority again at approval time. |
| Licensing and subscriptions | Seat allocation, limits and release rules | A group can select candidates. Licensing decides who receives a seat and when it is released. |
| Quotas and billing | A department or cost center at the time of use | An organizational or resource hierarchy with explicit attribution. Multiple security memberships cannot identify the payer. |
| Settings and feature rollout | Targeting, precedence and conflict resolution | A product audience or segment, unless the setting is itself a permission. |
| Classes, project teams and directory sync | Enrollment, hierarchy, external ownership or invitations | The product, RG or the external directory owns the list. Joining it does not implicitly grant a native role. |

These examples do not establish a requirement for a shared roster. For example, [Quota Enforcement's P3 roadmap](https://github.com/constructorfabric/gears-rust/blob/455d4057fffc402107c5ddb555cac8c40879c5ac/gears/system/quota-enforcement/docs/PRD.md#L345-L354) contemplates departments through a resource hierarchy. A consumer that only displays a name needs only a permission-filtered lookup.

### Affected decisions

The current requirements remain in force for existing installations. Before enabling the native path, reconcile these decisions with their owners.

| Existing rule or proposal | Change required for native groups |
|---|---|
| [AM requirements](../PRD.md#56-user-groups-management), [AM design](../DESIGN.md#delegation-to-resource-group) and [RG delegation](../features/feature-user-groups.md) | Keep legacy publication, nesting and cleanup on RG. RBAC alone manages native groups. AM coordinates retirement with RBAC. |
| [Identity ownership](0005-cpt-cf-account-management-adr-idp-user-identity-source-of-truth.md) and [tenant binding](0006-cpt-cf-account-management-adr-idp-user-tenant-binding.md) | Preserve both. RBAC stores tenant-qualified references only. A link cannot establish identity or tenant ownership. |
| [RBAC #4736](https://github.com/constructorfabric/gears-rust/blob/d1f663c0c2bdef11fa89d619b0e378fc57f7cca9/gears/system/rbac/docs/PRD.md#L393-L398) assigns membership to AM | Add the RBAC management contract and typed group grant references. Replace RG subject lookups and validation together. Keep RG resource scopes. |
| [#6331](https://github.com/constructorfabric/gears-rust/issues/6331) and [#6375](https://github.com/constructorfabric/gears-rust/issues/6375) assume AM ownership | Revise the epic, authorization design, deployment rows and assignment schema together. Confirm the [retirement protocol](../user-groups/DESIGN.md#concurrent-changes-and-retirement) and migration gates before rollout. |

Revisit if another authority can issue group grants without participating in RBAC transactions, or if the deployment cannot enforce retirement before deletion. A switch of provider requires a verified transfer of effective grants and a rollback plan.

## Traceability

- **PRD**: [User Groups](../user-groups/PRD.md)
- **DESIGN**: [Technical design](../user-groups/DESIGN.md) and [AM architecture](../DESIGN.md)

This decision affects the following requirements and design elements.

- `cpt-cf-user-groups-design-native-membership` — Native group ownership and lifecycle.
- `cpt-cf-user-groups-fr-ownership` — RBAC controls the write boundary.
- `cpt-cf-user-groups-fr-direct-membership` — Only direct links confer group roles.
- `cpt-cf-user-groups-fr-retirement` — AM and RBAC coordinate retirement and recovery.
- `cpt-cf-user-groups-nfr-rg-independence` — Unrelated RG faults cannot affect a native membership read.
- `cpt-cf-user-groups-usecase-add-member` — Admission protects against unauthorized grants.
