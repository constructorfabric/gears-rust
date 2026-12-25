---
description: "Records why the Audit gear searches common fields with OData and leaves payload search to storage plugins."
status: accepted
date: 2026-12-22
---

# Search common fields with OData and leave payload search to plugins

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [OData for common fields, plugin capabilities for all other search](#odata-for-common-fields-plugin-capabilities-for-all-other-search)
  - [OData for common fields and for the payload in every plugin](#odata-for-common-fields-and-for-the-payload-in-every-plugin)
  - [The native query language of each database](#the-native-query-language-of-each-database)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-audit-adr-search-model`

## Context and Problem Statement

Auditors need to search audit events. All events have the same common fields, but every event type has a different payload. Databases also search payloads in very different ways. Which search must every storage plugin support, and which search is optional?

## Decision Drivers

* The basic search works the same way with every plugin (`cpt-cf-audit-fr-search-common`).
* A vendor can offer the best search of its own database (`cpt-cf-audit-fr-search-capabilities`).
* A search can cover the whole retention period (`cpt-cf-audit-fr-search-full-period`).
* A plugin must not be too hard to write.
* Every search respects the permissions of the caller (`cpt-cf-audit-fr-access-control`).

## Considered Options

* OData for common fields, plugin capabilities for all other search
* OData for common fields and for the payload in every plugin
* The native query language of each database

## Decision Outcome

Chosen option: "OData for common fields, plugin capabilities for all other search", because it gives one simple search everywhere and does not limit what a plugin can offer.

### Consequences

* Every plugin must support the same list of common fields and operators.
* A time range is optional. Every plugin must search all stored events, and return a cursor when one request takes too long.
* A plugin publishes each extra search as a capability with a registered schema. The Audit gear checks the query against this schema. This part is `p2` and not implemented: today a plugin only returns the list of its capabilities, and the list is empty.
* A client that uses a capability depends on plugins that offer it. A client that uses only common fields works with every plugin.
* Gears and enrichers use tags for important values. This makes payload search less necessary.
* `toolkit-odata` must learn to search inside a list, because tags are a list.

### Confirmation

* The shared plugin tests cover every common field and operator, with and without a time range.
* With `p2`: A test calls a capability that the plugin does not have and checks the error.
* With `p2`: A test checks that a capability never returns events of another tenant.

## Pros and Cons of the Options

### OData for common fields, plugin capabilities for all other search

* Good, because the platform already uses OData.
* Good, because a new plugin can start without payload search.
* Bad, because payload search can work differently in each installation.

### OData for common fields and for the payload in every plugin

* Good, because all searches look the same.
* Bad, because every plugin must build payload indexes, even if its database is not good at it.
* Bad, because the same payload field name can have different meanings in different event types.

### The native query language of each database

* Good, because all database features are available.
* Bad, because API clients break when the operator changes the plugin.
* Bad, because it is hard to make sure that a free query cannot read data of another tenant.

## More Information

Review this decision if several plugins offer the same payload search. Then it can become a common search.

## Traceability

- **PRD**: [PRD.md](../PRD.md)
- **DESIGN**: [DESIGN.md](../DESIGN.md)

This decision directly addresses the following requirements or design elements:

* `cpt-cf-audit-fr-search-common` — OData search over common fields
* `cpt-cf-audit-fr-search-capabilities` — extra search offered by plugins
* `cpt-cf-audit-fr-search-full-period` — applies to both kinds of search
* `cpt-cf-audit-fr-tags` — tags reduce the need for payload search
