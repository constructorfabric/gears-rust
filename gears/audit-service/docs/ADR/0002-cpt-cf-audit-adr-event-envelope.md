---
description: "Records why Audit gear events use a three-level event type with a common audit part and a separate payload."
status: proposed
date: 2026-12-22
---

# Use one common audit part and a separate payload in every event

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [Three-level event type with a common audit part and a payload](#three-level-event-type-with-a-common-audit-part-and-a-payload)
  - [Each gear defines its complete audit event type](#each-gear-defines-its-complete-audit-event-type)
  - [One event type for all gears with a free-form payload](#one-event-type-for-all-gears-with-a-free-form-payload)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-audit-adr-event-envelope`

## Context and Problem Statement

All audit events need the same basic fields, such as actor and outcome. Each event type also needs its own details. How do we combine both in one Event Broker event?

## Decision Drivers

* Auditors search all event types by the same fields (`cpt-cf-audit-fr-search-common`).
* Each gear defines its own details (`cpt-cf-audit-fr-typed-payload`).
* Event Broker checks events against a registered schema.
* An event type cannot change in an incompatible way after it is published.

## Considered Options

* Three-level event type with a common audit part and a payload
* Each gear defines its complete audit event type
* One event type for all gears with a free-form payload

## Decision Outcome

Chosen option: "Three-level event type with a common audit part and a payload", because it gives common fields to auditors and still checks the payload of each event type.

The levels are:

1. The Event Broker event. It has the event ID, time, tenant, sending gear, and target object.
2. The Audit event. It adds the actor, origin, action, outcome, who was refused, reason code, and tags.
3. The event type of the gear. It defines the payload.

### Consequences

* The audit level must not repeat fields from the Event Broker level.
* The audit level fixes the topic. A gear cannot send its audit events to another topic by mistake.
* An incompatible change of the audit part needs a new major version, and every gear must then move its event types to it. For this reason the audit part stays small.
* Tags are part of the common fields, so every storage plugin can search them. New search needs can often use a tag instead of a new common field.
* `denied_by` is a common field from the first version, because it has the same meaning in all gears. It separates a refused service from a refused person.
* `subject_label`, `subject_home_tenant_id`, and the `self_managed_id` fields are also in the first version, because an event that was stored without them never gets them.
* A complete event has at most 60 KiB, the limit of Event Broker. The payload contains complete values and never only a difference. Larger events are in the future scope of the PRD.
* With `p2`, the third level marks its payload fields with personal data in the schema. The personal data in the common fields is fixed in the Audit gear (see `cpt-cf-audit-adr-data-classification`).
* Fields that can be empty are always present with the value `null`, so readers see that the value is unknown.
* Enrichments use a different base type. They are not part of this decision (see `cpt-cf-audit-adr-enrichment-pipeline`).

### Confirmation

* A test registers an event type with another topic and checks that Types Registry rejects it.
* A test publishes an event with a wrong payload and checks that it is rejected.

## Pros and Cons of the Options

### Three-level event type with a common audit part and a payload

* Good, because common fields have the same name and meaning in all gears.
* Good, because the payload is checked for each event type.
* Bad, because a change of the common part affects all gears.

### Each gear defines its complete audit event type

This is close to what CredStore does today.

* Good, because each gear is fully independent.
* Bad, because field names differ and a common search is not possible.

### One event type for all gears with a free-form payload

* Good, because a gear does not register anything.
* Bad, because nobody checks the payload, so errors are found only when an auditor reads the event.
* Bad, because permissions for one event type are not possible.

## More Information

Review this decision before the first stable release of the event contract. After that, changes are expensive.

## Traceability

- **PRD**: [PRD.md](../PRD.md)
- **DESIGN**: [DESIGN.md](../DESIGN.md)

This decision directly addresses the following requirements or design elements:

* `cpt-cf-audit-fr-common-fields` — the second level holds these fields
* `cpt-cf-audit-fr-event-context` — the first level holds these fields
* `cpt-cf-audit-fr-typed-payload` — the third level defines the payload
* `cpt-cf-audit-fr-tags` — tags are part of the second level
