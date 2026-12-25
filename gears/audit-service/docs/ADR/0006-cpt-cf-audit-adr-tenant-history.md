---
description: "Records why today's tenant tree decides who can read an event, and the stored tree decides which people a reader sees."
status: accepted
date: 2026-12-22
---

# Use the tree of today for access and the stored tree for people

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [Tree of today for access, stored tree for people](#tree-of-today-for-access-stored-tree-for-people)
  - [Tree of today for both](#tree-of-today-for-both)
  - [Stored tree for both](#stored-tree-for-both)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-audit-adr-tenant-history`

## Context and Problem Statement

The tenant tree changes. A tenant can become self-managed, get another parent, or be deleted. Audit events are kept for years. Which tree decides who can read an old event, and which tree decides if a reader sees the person who acted?

## Decision Drivers

* One tenant must never see the events of another tenant (`cpt-cf-audit-fr-access-control`).
* A customer becomes self-managed to keep its provider out (`cpt-cf-audit-fr-barriers`).
* The history belongs to the customer, also after a move (`cpt-cf-audit-fr-moved-tenant`).
* An old event must still explain who had which role at that time (`cpt-cf-audit-fr-event-context`).
* People from a parent tenant are not shown by default (`cpt-cf-audit-fr-outside-actor`).
* The events of a deleted tenant must stay useful (`cpt-cf-audit-fr-deleted-tenant`).

## Considered Options

* Tree of today for access, stored tree for people
* Tree of today for both
* Stored tree for both

## Decision Outcome

Chosen option: "Tree of today for access, stored tree for people", because access must follow the current relations, while an old event can only be explained with the relations of its time.

### Consequences

* Every event stores the complete path from the root tenant to the affected tenant. The Audit SDK reads it across barriers. If Tenant Resolver does not answer, the event is recorded with the path `null`, because a missing path is better than a missing event.
* A gear that creates a tenant gives the path itself.
* An actor is inside if its tenant is on the path between the reader and the affected tenant. An actor from another branch below the reader is outside, except for a reader from the root tenant. An actor from the tenant of the reader is always inside. If the reader is not on the path, or the path is `null`, only an actor from the affected tenant is inside. Services and the system are never hidden. DESIGN.md has the complete list of rules. This shows less than a rule with the whole subtree, and it is close to the rule of Settings Service.
* After a move, the Audit gear and Settings Service can give different answers about a person, because Settings Service uses the tree of today.
* The stored path also shows which events are from before a move. The operator can therefore hide their payload, object name, and attributes of enrichments from a new parent (`p2`). By default, they are visible.
* The path contains no information about barriers. The event therefore also stores the nearest self-managed tenant of the actor and of the affected tenant. With `inside_scope=self_managed`, people below the same self-managed tenant are inside for each other.
* After a tenant is removed from the tree, no access filter contains it. An administrator of the root tenant can then read its events with a separate permission, together with the normal permission to read, one tenant at a time. The operator must allow this in the settings.
* This is also true for a tenant that was self-managed. The operator must give the permission with care.
* A reader who crosses a barrier leaves an event in the tenant behind it.

### Confirmation

* A test checks that the path of a self-managed tenant starts at the root tenant.
* A test checks an event whose path does not contain the reader, as after a move: the reader sees actors from the affected tenant, and does not see the former actors. Who can read the event is decided by AuthZ Resolver with the tree of today, so it needs no test here.
* A test removes a tenant and checks that access needs both the setting and the separate permission.
* A test checks that an actor from another branch below the reader is hidden.

## Pros and Cons of the Options

### Tree of today for access, stored tree for people

* Good, because access follows the same rules as in all other gears.
* Good, because old events stay easy to understand.
* Good, because a new parent does not see who acted for the former one.
* Bad, because two trees are harder to explain than one.
* Bad, because a deleted tenant needs its own rule.

### Tree of today for both

* Good, because there is only one rule, and it is the rule of Settings Service.
* Bad, because after a move nobody can tell what an old actor had to do with the tenant.
* Bad, because Query Service must ask for the position of every actor in every search.

### Stored tree for both

* Good, because an event always has the same readers, also after its tenant is deleted.
* Bad, because a former parent keeps access after a move or a new barrier.
* Bad, because AuthZ Resolver cannot check it, so the Audit gear needs its own access rules.

## More Information

Review this decision when Account Management supports the move of a tenant.

## Traceability

- **PRD**: [PRD.md](../PRD.md)
- **DESIGN**: [DESIGN.md](../DESIGN.md)

This decision directly addresses the following requirements or design elements:

* `cpt-cf-audit-fr-event-context` — the event stores the path
* `cpt-cf-audit-fr-barriers` — the barriers of today decide
* `cpt-cf-audit-fr-moved-tenant` — the events stay with the tenant
* `cpt-cf-audit-fr-deleted-tenant` — a separate permission replaces the missing tree
* `cpt-cf-audit-fr-outside-actor` — the stored path decides who is outside
