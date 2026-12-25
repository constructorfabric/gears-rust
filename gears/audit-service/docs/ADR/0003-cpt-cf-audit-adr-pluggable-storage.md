---
description: "Records why the Audit gear stores events through one active storage plugin."
status: accepted
date: 2026-12-22
---

# Store audit events through one active storage plugin

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [One active storage plugin for the whole installation](#one-active-storage-plugin-for-the-whole-installation)
  - [Several active storage plugins, chosen by tenant or event type](#several-active-storage-plugins-chosen-by-tenant-or-event-type)
  - [PostgreSQL only, without plugins](#postgresql-only-without-plugins)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-audit-adr-pluggable-storage`

## Context and Problem Statement

A small installation wants to use PostgreSQL. A large one needs a database made for very many events. Platform vendors also want to use their own database. How does the Audit gear support all of them?

## Decision Drivers

* The operator chooses the database (`cpt-cf-audit-fr-pluggable-storage`).
* A vendor adds a database without changing the Audit gear.
* Search works the same way with every database (`cpt-cf-audit-fr-search-common`).
* The first version must stay simple.

## Considered Options

* One active storage plugin for the whole installation
* Several active storage plugins, chosen by tenant or event type
* PostgreSQL only, without plugins

## Decision Outcome

Chosen option: "One active storage plugin for the whole installation", because it lets the operator choose the database and keeps search simple.

### Consequences

* The Audit gear contains no database-specific code for audit events.
* The PostgreSQL plugin is designed for 1 billion stored events. Larger installations need another plugin.
* Every plugin must pass the same shared tests before it is supported.
* Each plugin owns its connection, tables, and migrations.
* Each plugin decides how to combine original events and enrichments in search. This needs careful design in databases where updates are slow.
* The Audit gear still needs a small database of its own for its work state, such as reading positions. This database does not depend on the plugin.
* When the operator changes the plugin, the new database starts empty, and a search no longer finds the events in the old one. The Audit gear records the change and continues to read the topics from its last position. It does not load anything again. The events and enrichments that are still in the two topics, which keep them for 30 days, could be loaded into the new database, but the gear has no operation for this today. Older data needs a separate migration.
* Several active plugins can be added later. The plugin interface does not change for this.

### Confirmation

* The shared tests run for every plugin in CI.
* A code review checks that the Audit gear does not depend on any plugin crate.

## Pros and Cons of the Options

### One active storage plugin for the whole installation

* Good, because one search goes to one database.
* Good, because the platform already uses this pattern, for example in Usage Collector.
* Bad, because one installation cannot keep different tenants in different databases.

### Several active storage plugins, chosen by tenant or event type

* Good, because data can be separated by tenant or region.
* Bad, because one search can go to several databases. Then we must merge, sort, and page the results ourselves.

### PostgreSQL only, without plugins

* Good, because it is the least work.
* Bad, because it does not fit very large installations, and vendors cannot use their own database.

## More Information

Review this decision when a customer must keep tenants in different databases.

## Traceability

- **PRD**: [PRD.md](../PRD.md)
- **DESIGN**: [DESIGN.md](../DESIGN.md)

This decision directly addresses the following requirements or design elements:

* `cpt-cf-audit-fr-pluggable-storage` — the operator chooses the plugin
* `cpt-cf-audit-fr-postgres-plugin` — PostgreSQL is the first plugin
* `cpt-cf-audit-fr-sqlite-plugin` — SQLite is for development and tests
* `cpt-cf-audit-fr-tenant-retention` — each plugin must support a different period for one tenant (`p2`)
* `cpt-cf-audit-fr-retention` — each plugin deletes old events in the best way for its database
