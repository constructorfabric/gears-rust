---
description: "Account Management owns native user groups so that every membership change follows the same access checks."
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
  - [Two permanent storage backends](#two-permanent-storage-backends)
- [More Information](#more-information)
  - [Affected decisions](#affected-decisions)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-account-management-adr-user-group-ownership`

## Context and Problem Statement

A role assigned to a user group reaches every member of the group. So whoever changes the group changes access. Today user groups are groups of Resource Group (RG), and clients change them [through RG](../features/feature-user-groups.md).

RG is a general service. It groups files, machines, projects and tenants, and it does not know that some of its groups give access. Since [#6411](https://github.com/constructorfabric/gears-rust/pull/6411) other gears can refuse an addition through [MembershipGuardV1](../../../resource-group/resource-group-sdk/src/membership_guard.rs). Three gaps are left. Without a registered guard RG admits every member. No guard can stop the deletion of a group that still has roles. No guard covers the removal of a member.

Which gear should own the groups that receive roles? [#6375](https://github.com/constructorfabric/gears-rust/issues/6375) asks the same question for Platform 1.0 and is open.

## Decision Drivers

- Every change of a group with roles passes the same checks: is the member a real user of the tenant, and may the editor give the roles of the group.
- A deleted user loses all group access in the step that confirms the deletion.
- A vendor that brings its own users can bring its own groups.
- An access check depends on as few running services as possible.
- Growth, load and faults of other resource groupings do not reach access checks.

Read speed is not a driver. The [SQL experiment](../user-groups/DESIGN.md#resource-group-sql-baseline) shows that one index or a type filter makes the lookup in RG fast.

## Considered Options

- RG with membership guards, a deletion guard and an index
- AM manages groups stored in RG
- Native AM storage
- Two permanent storage backends

## Decision Outcome

Chosen option: **native AM storage**. AM owns user groups, their direct members and every way to change them. Authorization reads group principals from this source alone. Existing RG integrations keep their source until an explicit transition.

The reasons, in the order of their weight:

1. **A user group says who gets access. A resource group says what access is given to.** The first is identity data and belongs to the owner of identities. Other platforms draw the same line: [user groups](https://docs.aws.amazon.com/IAM/latest/UserGuide/id_groups.html) and [resource groups](https://docs.aws.amazon.com/ARG/latest/userguide/resource-groups.html) in AWS, [Entra groups](https://learn.microsoft.com/en-us/entra/fundamentals/concept-learn-about-groups) and [resource groups](https://learn.microsoft.com/en-us/azure/azure-resource-manager/management/overview) in Azure.
2. **One owner of the lifecycle.** AM deletes users and tenants. With native groups the confirmation of a deleted user and the removal of the links are one transaction. With RG they are two commits in two services, and between them a deleted user is still a member. A crash makes that gap longer.
3. **No circle between services.** AM already asks RG whether a tenant still owns resources. If RG stored the groups, RG would have to ask AM whether a new member is a real user, because AM is the gear that looks up users in the identity provider.
4. **Replaceable by a vendor.** Platform 1.0 lets a vendor bring its identity provider, its tenant tree and its policy decision point. Groups usually live where the users live. The [Identity Resolver](https://github.com/constructorfabric/gears-rust/pull/6984) gives authorization one read contract with a provider behind it, which covers that case. Groups in RG would have to be copied there.
5. **Separate load and faults.** The [authorization design](../../../../../docs/arch/authorization/DESIGN.md) expects the membership table of RG to be ten times larger than the other tables or more. Its writes, migrations and incidents would share a table with the data of every access check.
6. **Simple rules stay simple.** User groups are [flat](0011-cpt-cf-account-management-adr-flat-user-groups.md), hold only users and have unique names. In RG each of these rules is an exception for one type.

The three real candidates compared:

| Question | RG with guards | AM in front of RG storage | Native AM |
|---|---|---|---|
| Who changes a group with roles | Every client of RG, held back by guards | AM, if RG closes its own API for this type | AM |
| New contracts | Required guard per type, guards for removal and deletion, group type in the policy request, guards that work from another service | Owner-only changes in RG, plus the group API of AM | Group API of AM, read contract for authorization, grant guard |
| Deletion of a user | Two commits in two services | Two commits in two services | One transaction |
| Access check in the 1.0 layout | RG runs in the service of the policy decision point | Same | Needs a reader in that service, see below |
| Call between services when a member is added | RG asks AM about the user | AM asks for the right to give roles, then writes to RG | AM asks for the right to give roles |
| Existing groups and clients | Stay as they are | Groups stay, clients move to the API of AM | Separate transition under [#6331](https://github.com/constructorfabric/gears-rust/issues/6331) |
| Use for other resource types | Most of the work helps them | Little | None |

### Consequences

**The reader must run beside the policy decision point.** Platform 1.0 puts authorization, tenant-resolver and RG into one service and AM into another ([#6289](https://github.com/constructorfabric/gears-rust/issues/6289), [#6283](https://github.com/constructorfabric/gears-rust/issues/6283)). The tenant tree of AM has the same problem, and [#6532](https://github.com/constructorfabric/gears-rust/issues/6532) plans to solve it with a plugin that reads the AM database through a read-only role. The group reader follows that way. An access check then needs the database of AM and not its process. The price is that the tables become a contract between two services. Until this reader exists, group roles need AM and the policy decision point in one process.

**The grant check crosses services too.** AM asks another gear whether the editor may give the roles of the group. Today that works in one process. The remote form is open in [#6375](https://github.com/constructorfabric/gears-rust/issues/6375). It is used only when a member is added or a group is deleted, never during an access check.

**Two kinds of groups exist for a time.** RG stays the place for grouping users as resources, for example classes or departments. In a deployment with native groups such a group cannot receive a role. The RG type of AM is deprecated and goes away after the transition.

**Other documents have to change.** The authorization design and the RBAC proposal [#4736](https://github.com/constructorfabric/gears-rust/pull/4736) name RG as the source of groups. The result of this decision goes into [#6375](https://github.com/constructorfabric/gears-rust/issues/6375) and from there into both.

**RG keeps its gaps for other resource types.** Required guards, a guard for deletions and change events would help every group that matters, not only user groups. This decision does not replace that work.

AM also takes on group identity, revocation and cleanup. RG remains involved in resource scopes and tenant deletion. [ADR-0004](0004-cpt-cf-account-management-adr-resource-group-tenant-hierarchy-source.md) continues to govern the tenant hierarchy.

### Confirmation

Confirm that no generic RG mutation can change native membership and that revocation takes effect on the next authorization check. See the [deployment rules](../user-groups/DESIGN.md#resource-group-and-vendors), [dependency boundaries](../user-groups/DESIGN.md#dependencies-and-failure-boundaries) and [verification matrix](../user-groups/DESIGN.md#native-release-checks).

## Pros and Cons of the Options

### RG with membership guards, a deletion guard and an index

- Good, because existing clients keep their API and stored groups stay where they are.
- Good, because RG runs beside the policy decision point in the 1.0 layout, so an access check stays in one process.
- Good, because most of the work is not specific to user groups. Required guards per type, a guard for deletions, the group type in the policy request and change events help every resource type.
- Bad, because the guards run only in the process of RG. AM runs in another service in the 1.0 layout, and AM is the gear that can tell a real user from a wrong ID.
- Bad, because every deployment has to register the right guards. A missing one admits everybody until RG can require it.
- Bad, because the deletion of a user and the removal of the links stay two commits in two services.

### AM manages groups stored in RG

- Good, because RG already implements storage, and clients get the checks of AM.
- Bad, because RG has to reserve changes of one type for one owner, including deletion and cleanup.
- Bad, because every change needs both services and still has two commits.

### Native AM storage

- Good, because AM checks and commits group state, links and audit intent together.
- Good, because a vendor can put its own source of groups behind the same read contract.
- Bad, because AM must maintain its own store, API and recovery, although RG has a store for groups already.
- Bad, because the reader for the authorization service has to be built, and the RBAC proposal has to switch its source.

### Two permanent storage backends

- Good, because deployments could choose which store to use.
- Bad, because both stores would have to provide identical revocation, lifecycle and failure behavior in every topology. This doubles the integration burden without a second confirmed deployment need.

## More Information

### Affected decisions

Agree these exceptions with the corresponding owners before accepting this ADR. Legacy RG integrations keep their existing rules.

| Existing rule | Proposed exception | Owner and risk |
|---|---|---|
| [AM design](../DESIGN.md), [ADR-0005](0005-cpt-cf-account-management-adr-idp-user-identity-source-of-truth.md) and [ADR-0006](0006-cpt-cf-account-management-adr-idp-user-tenant-binding.md) prohibit local user storage and user–tenant mappings | AM may retain IdP references for membership and lifecycle. The IdP remains authoritative for identity and tenant binding. | AM owns orphan cleanup. A stale reference must never establish identity or tenant ownership. |
| [AM PRD §3.1](../PRD.md#31-core-boundary) excludes user-group storage and [§3.4](../PRD.md#34-user-data-ownership) assigns hierarchy and membership to RG | AM stores native groups and direct links. User profiles and tenant binding stay with the IdP. | AM owns integrity and cleanup of these references. |
| [AM PRD §5.6](../PRD.md#56-user-groups-management) requires AM to publish the RG type and delegates lifecycle, membership and nesting to RG | Keep the RG type for legacy clients. Native clients use AM for lifecycle and membership. Native groups have no nesting under [ADR-0011](0011-cpt-cf-account-management-adr-flat-user-groups.md). | AM and RG owners must prevent mixed sources of group grants. |
| [AM delegation principle](../DESIGN.md#delegation-to-resource-group) and [current feature](../features/feature-user-groups.md) delegate storage, routes and member writes to RG | AM owns native storage, routes and membership changes. | AM owns mutation controls. Mixing principal sources could bypass them. |
| [Review criterion C3](../../../../../guidelines/DESIGN_REVIEW.md) assigns resource grouping to RG | AM owns native user groups as flat lists of users. | AM and Fabric architecture owners keep resource scopes and resource hierarchies in RG. |

The affected parent requirements are `cpt-cf-account-management-fr-user-group-rg-type`, `cpt-cf-account-management-fr-user-group-lifecycle`, `cpt-cf-account-management-fr-user-group-membership` and `cpt-cf-account-management-fr-nested-user-groups`. The corresponding design principle is `cpt-cf-account-management-principle-delegation-to-rg`.

Revisit the decision if RG lets one gear own all changes of a group type, takes part in the deletion of a user without a gap, and accepts checks from another service. Switching an active deployment requires a verified transition for memberships and assignments.

## Traceability

- **PRD**: [User Groups](../user-groups/PRD.md)
- **DESIGN**: [Technical design](../user-groups/DESIGN.md) and [AM architecture](../DESIGN.md)

This decision affects the following requirements and design elements.

- `cpt-cf-user-groups-design-native-membership` — Native group ownership and lifecycle.
- `cpt-cf-user-groups-fr-ownership` — AM controls the write boundary.
- `cpt-cf-user-groups-fr-direct-membership` — Only direct links confer group roles.
- `cpt-cf-user-groups-fr-retirement` — AM coordinates deletion and recovery.
- `cpt-cf-user-groups-nfr-rg-independence` — Unrelated RG faults cannot affect a native membership read.
- `cpt-cf-user-groups-usecase-add-member` — Admission protects against unauthorized grants.
