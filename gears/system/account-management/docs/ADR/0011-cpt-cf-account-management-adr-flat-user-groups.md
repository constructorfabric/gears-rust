---
description: "Account Management keeps native user groups flat, so a role reaches exactly the members of the group that holds it."
status: proposed
date: 2026-12-25
---

# ADR-0011 — Native user groups are flat


<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [Flat groups](#flat-groups)
  - [A tree that only organizes groups](#a-tree-that-only-organizes-groups)
  - [A tree that passes roles from a parent to its subgroups](#a-tree-that-passes-roles-from-a-parent-to-its-subgroups)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-account-management-adr-flat-user-groups`

## Context and Problem Statement

[ADR-0009](0009-cpt-cf-account-management-adr-user-group-ownership.md) gives Account Management (AM) its own store for user groups. The current requirement asks for nested groups. Its stated reason is that Resource Group (RG) already provides a tree. With a native store AM has to build and protect that tree itself.

Today a role assigned to a group reaches only the direct members of that group. A tree on top of this rule misleads people. Suppose `Backend` sits inside `Engineering` and Anna is a member of `Backend`. A role assigned to `Engineering` does not reach her. To hold the roles of both groups she has to be a member of both, although the tree suggests otherwise.

Should native groups have a tree, and if so, should roles follow it?

## Decision Drivers

- An administrator can tell who receives a role by looking at one group.
- No change to the structure of groups gives or removes access by surprise.
- Every way to confer a role passes one check of the editor's authority.
- The authorization read stays one simple query.
- The first version stays small and leaves room for a later extension.

## Considered Options

- Flat groups
- A tree that only organizes groups
- A tree that passes roles from a parent to its subgroups

## Decision Outcome

Chosen option: **flat groups**, because the group itself then shows who receives access. A native group has members and roles. It has no parent and contains no other group.

There is no common industry rule to follow. [AWS IAM](https://docs.aws.amazon.com/IAM/latest/UserGuide/id_groups.html) and [AWS IAM Identity Center](https://docs.aws.amazon.com/singlesignon/latest/userguide/users-groups-provisioning.html) have no nested groups. [Microsoft Entra](https://learn.microsoft.com/en-us/entra/identity/role-based-access-control/groups-concept) forbids nesting for groups that hold directory roles. [Azure RBAC](https://learn.microsoft.com/en-us/azure/role-based-access-control/overview), [Keycloak](https://docs.redhat.com/en/documentation/red_hat_build_of_keycloak/26.0/html/server_administration_guide/assigning_permissions_using_roles_and_groups) and [GitHub teams](https://github.blog/news-insights/product-news/nested-teams-add-depth-to-your-team-structure/) pass access through nesting. [Google Cloud](https://docs.cloud.google.com/iam/docs/groups-best-practices) advises against nesting groups that grant access, because it becomes hard to see who has it. In these systems a visible tree of teams or groups also carries access. A tree without inheritance would be the unusual choice.

### Consequences

- To give one role to several groups, an administrator assigns it to each of them. To give a person the roles of two groups, the administrator adds the person to both.
- A name has to identify a group in a list. Names are unique in a tenant, without regard to letter case.
- AM needs no rules for placement, moves, cycles and depth. A subgroup can no longer block a deletion.
- Native groups do not carry over `cpt-cf-account-management-fr-nested-user-groups`. The requirement stays in force for RG-backed groups.
- Clients that offer a parent for a user group must hide it for native groups.
- The transition of existing installations under [#6331](https://github.com/constructorfabric/gears-rust/issues/6331) has to turn nested RG groups into flat ones. Direct memberships and assignments stay as they are, so nobody gains or loses access. Equal names in one tenant must be resolved first.

### Confirmation

The native API and store have no parent of a group. Tests confirm that a role reaches the members of its group and nobody else, and that a tenant cannot have two groups with one name. See the [verification matrix](../user-groups/DESIGN.md#native-release-checks).

## Pros and Cons of the Options

### Flat groups

- Good, because the list of members is the list of people who receive the role.
- Good, because adding a member needs a check of the roles of one group.
- Good, because a tree can be added later without changing the meaning of existing groups.
- Bad, because a large organization assigns the same role to several groups.
- Bad, because clients lose a way to arrange many groups. Search and filters have to cover that.

### A tree that only organizes groups

- Good, because it matches the behavior of RG-backed groups today.
- Good, because moving a group never changes access.
- Bad, because the tree suggests an inheritance that does not exist.
- Bad, because AM pays for cycles, depth, moves and blocked deletions and gets no effect on access.

### A tree that passes roles from a parent to its subgroups

- Good, because one assignment covers a department with all its teams.
- Good, because it matches what users of Keycloak and GitHub expect.
- Bad, because moving a group gives and removes roles for everyone below it. Each move needs a check of the editor's authority over the roles of all new ancestors.
- Bad, because adding a member needs the same check for every ancestor, and the authorization read has to walk the tree.
- Bad, because the origin of a role is harder to see and to audit.

## More Information

Revisit this decision if customers need to assign a role to a department with all its teams. Such a tree has to pass roles to subgroups. It needs a check of the editor's authority on every move, a view that shows where a role comes from, and an explicit opt-in for tenants that already have groups. A tree that only organizes groups stays rejected.

## Traceability

- **PRD**: [User Groups](../user-groups/PRD.md)
- **DESIGN**: [Technical design](../user-groups/DESIGN.md) and [AM architecture](../DESIGN.md)

This decision affects the following requirements and design elements.

- `cpt-cf-user-groups-fr-group-identity` — Groups are flat and have a unique name in their tenant.
- `cpt-cf-user-groups-fr-direct-membership` — Only a direct link confers the roles of a group.
- `cpt-cf-user-groups-fr-delegation` — The check covers the roles of one group.
- `cpt-cf-user-groups-fr-retirement` — No subgroup can block a deletion.
- `cpt-cf-user-groups-nfr-query-bound` — The authorization read has no tree to walk.
