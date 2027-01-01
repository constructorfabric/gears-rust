---
description: "Records why a trait of the event type names the fields with personal data, and why the Audit gear hides them only when an event is read."
status: superseded
date: 2026-12-22
---

# Name personal data in a trait of the event type and hide it when an event is read

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [General trait of the event type, hidden when an event is read](#general-trait-of-the-event-type-hidden-when-an-event-is-read)
  - [Annotation at each payload field in the schema](#annotation-at-each-payload-field-in-the-schema)
  - [Marks in each event](#marks-in-each-event)
  - [The gear removes personal data before it sends the event](#the-gear-removes-personal-data-before-it-sends-the-event)
  - [The Audit gear searches for personal data itself](#the-audit-gear-searches-for-personal-data-itself)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-audit-adr-personal-data`

**Replaced by [ADR 0008](./0008-cpt-cf-audit-adr-data-classification.md).** The trait `personal_data` is not used, because Event Broker must not change for the Audit gear. These rules stay valid: the stored event is complete, fields are hidden when an event is read, and personal data needs its own permission. All of this is `p2`.

## Context and Problem Statement

An audit event contains personal data: the ID and the IP address of the actor, and sometimes also values in the payload, for example an email address in a setting. Not every auditor may see it. How does the Audit gear know which fields contain personal data, and when does it hide them?

## Decision Drivers

* A reader needs a separate permission for personal data (`cpt-cf-audit-fr-personal-data`).
* The stored event is evidence and must stay complete (`cpt-cf-audit-fr-immutable`).
* The Audit gear does not know the meaning of a payload.
* One way must work for all fields and all gears.
* Settings Service must be able to use the Audit gear for its history.

## Considered Options

* General trait of the event type, hidden when an event is read
* Annotation at each payload field in the schema
* Marks in each event
* The gear removes personal data before it sends the event
* The Audit gear searches for personal data itself

## Decision Outcome

Chosen option: "General trait of the event type, hidden when an event is read", because one mechanism that GTS already has works for the actor and for the payload, the evidence stays complete, and a mistake can be corrected later.

### Consequences

* The base audit event names the ID of the actor, the client ID, the ID in `on_behalf_of`, the IP address, and the user agent. A gear adds its payload fields.
* The trait is an object with JSON Pointers as names, because GTS merges objects along the type chain, but replaces lists.
* A reader without the permission sees what happened, but not who did it, and cannot search by a user. Tenant administrators therefore normally get both permissions.
* Services and system processes are not people, so their own ID is always shown. The person on whose behalf they work is hidden.
* The SDK checks at startup that every marked field exists, because Types Registry does not find a wrong pointer.
* A gear uses two fields if only some values of a field are personal data.
* Query Service asks AuthZ Resolver for a second access filter, for the permission `read_personal_data`.
* If the event type is not available, the whole payload is hidden.
* A hidden field counts as `null` in every search, so every plugin must know the access filter for personal data.
* The trait does not protect the raw topic or the database. Enrichers and operators with access to them see everything.
* Event Broker must add the optional trait `personal_data` to its base event type, because the list of traits there is closed.

### Confirmation

* A test reads an event with and without the permission, and searches by the actor ID in both cases.
* A test registers an event type that removes the actor ID from the trait, and checks that Types Registry rejects it.
* A test marks a field that does not exist, and checks that the gear does not start.
* A test adds a field in a later revision of the type and checks an old event.
* A test searches for a hidden value with a plugin capability and gets no result.
* A test makes the event type unavailable and checks that the whole payload is hidden.

## Pros and Cons of the Options

### General trait of the event type, hidden when an event is read

* Good, because the stored event stays complete.
* Good, because a mark that was forgotten can be added later and also works for old events.
* Good, because the event itself does not become larger.
* Good, because Types Registry checks the trait, and a gear cannot remove the common fields.
* Bad, because a trait belongs to a field and not to one value.
* Bad, because Query Service needs the type of every event.
* Bad, because Event Broker must first allow the trait in its base event type.

### Annotation at each payload field in the schema

* Good, because the mark is next to the field.
* Good, because Event Broker does not have to change.
* Bad, because it is a private keyword that GTS does not know and does not check.
* Bad, because it does not work in the same way for the common audit fields, which are declared in another type.

### Marks in each event

* Good, because each value can have its own mark.
* Bad, because a wrong mark in a stored event can never be corrected.
* Bad, because every gear must set the marks correctly each time.

### The gear removes personal data before it sends the event

* Good, because the Audit gear does not store the data at all.
* Bad, because nobody can see the data, also not an auditor with the permission.

### The Audit gear searches for personal data itself

* Good, because gears do nothing.
* Bad, because such a search is slow and makes mistakes in both directions.

## More Information

Review this decision if gears often need two fields for the same value.

## Traceability

- **PRD**: [PRD.md](../PRD.md)
- **DESIGN**: [DESIGN.md](../DESIGN.md)

This decision directly addresses the following requirements or design elements:

* `cpt-cf-audit-fr-personal-data` — the trait and the separate permission
* `cpt-cf-audit-fr-typed-payload` — the trait is a part of the declared type
* `cpt-cf-audit-fr-immutable` — the stored event does not change
