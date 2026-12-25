---
description: "Records why the Audit SDK keeps the outbox and delivers events through one replaceable client, chosen when the application is built."
status: accepted
date: 2026-12-22
---

# Deliver audit events through one replaceable client in the Audit SDK

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [One delivery client in ClientHub, linked at build time](#one-delivery-client-in-clienthub-linked-at-build-time)
  - [Scoped plugins, selected by vendor through Types Registry](#scoped-plugins-selected-by-vendor-through-types-registry)
  - [Replace the whole audit-service-sdk crate with a Cargo patch](#replace-the-whole-audit-service-sdk-crate-with-a-cargo-patch)
  - [Cargo features in audit-service-sdk](#cargo-features-in-audit-service-sdk)
  - [Generic parameter in each gear](#generic-parameter-in-each-gear)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-audit-adr-pluggable-delivery`

## Context and Problem Statement

Different vendors build applications from the same gears, for example Settings Service. Some want to send audit events through Event Broker to the Audit gear. Others already have an audit system, or do not want Event Broker as the audit transport. How can each vendor choose where audit events go, without changing the gears?

## Decision Drivers

* Producing gears stay the same in every application (`cpt-cf-audit-fr-pluggable-delivery`).
* A gear saves a business change and its audit event together, with every vendor (`cpt-cf-audit-fr-record-with-change`).
* The actor always comes from the verified identity (`cpt-cf-audit-fr-trusted-actor`).
* A wrong build must not make audit events disappear silently.
* The first version must stay simple and use existing ToolKit mechanisms.

## Considered Options

* One delivery client in ClientHub, linked at build time
* Scoped plugins, selected by vendor through Types Registry
* Replace the whole audit-service-sdk crate with a Cargo patch
* Cargo features in audit-service-sdk
* Generic parameter in each gear

## Decision Outcome

Chosen option: "One delivery client in ClientHub, linked at build time", because the vendor already builds the application, and the gears need no changes.

Only the delivery is replaceable. `audit-service-sdk` itself builds and checks events, writes the outbox, and repeats after failures. The outbox table is in the database of the producing gear, so the gear must include its migrations. A gear without a database has no outbox: the SDK calls the delivery client directly, and the gear gets every refusal and failure as an error. If each delivery client had its own tables, the gear would depend on the client.

### Consequences

* Rust gears record events with the Audit SDK and no longer use the producer library of Event Broker for this.
* The platform includes a delivery client for Event Broker as the default. It is a separate crate.
* The default client cannot use `OutboxProducer` of Event Broker, because this producer has an outbox of its own. It publishes in the stateless mode, without a producer ID. Duplicates are removed by the audit event ID.
* `audit-service-sdk` must check the payload and the event size before the transaction is committed, because it cannot rely on Event Broker for this. It takes the schemas from the type declarations in the code of the gear, once at startup, so it does not need Types Registry for this.
* A delivery client tells a correct event that cannot be accepted now (`Denied`: a permission is missing, or the system does not know the event type yet) apart from an event that can never be accepted (`Rejected`). In both cases, the event of a gear with a database stays in this database and does not stop the next events. The SDK sends a denied event again until it is accepted.
* A process with a producing gear does not start if it has no delivery client or more than one. `ClientHub` replaces an earlier registration without an error, so `audit-service-sdk` needs a helper function that detects this.
* Changing the delivery client needs a new build of the application.
* If a client does not send events to the raw topic, the storage, search, and enrichment of the Audit gear do not apply to them. The vendor is responsible for the events that its client accepted.
* All gears and the delivery client must use the same compatible version of `audit-service-sdk`.
* In an application without the `event-broker` gear, the gear of the delivery client publishes the base event type, if Types Registry runs in its own process. It uses the declaration from `event-broker-sdk`.

### Confirmation

* The shared delivery client tests run for the default client. Another delivery client runs the same suite in its own tests.
* A test runs the same producing gear, without changes, with the default client and with a test client without Event Broker.
* A test checks that startup fails with no client and with two clients.
* A code review checks that producing gears and `audit-service-sdk` do not depend on any delivery client crate.

## Pros and Cons of the Options

### One delivery client in ClientHub, linked at build time

* Good, because it uses mechanisms that ToolKit already has.
* Good, because a delivery client is small: it only takes finished events and saves them.
* Good, because a vendor cannot break the transaction guarantee or the rules for the actor by mistake.
* Bad, because the operator cannot change the client in the configuration.
* Bad, because a missing client is found at startup, not by the compiler.

### Scoped plugins, selected by vendor through Types Registry

* Good, because the platform already uses this pattern, for example for audit storage.
* Good, because one binary can contain several clients, and the operator chooses one.
* Bad, because every process with a producing gear then needs the selection and its configuration.
* Bad, because it solves a problem that we do not have: the vendor builds the binary and needs only one client.

### Replace the whole audit-service-sdk crate with a Cargo patch

* Good, because the vendor can change everything, and no new interface is needed.
* Bad, because the vendor must copy the full SDK and follow every change.
* Bad, because the rules for the actor and the outbox could differ between vendors.

### Cargo features in audit-service-sdk

* Good, because the choice is made by the compiler.
* Bad, because Cargo combines the features of all crates in a build, so features cannot express "exactly one".
* Bad, because a vendor would have to change our crate to add a client.

### Generic parameter in each gear

* Good, because the compiler finds a missing client.
* Bad, because the type spreads through all gears.
* Bad, because ToolKit creates the gears without knowing the vendor.

## More Information

Review this decision when one application needs several delivery clients at the same time, or when an operator must change the client without a new build. Selection by vendor can then be added behind the same trait.

- [ClientHub and plugins](../../../../docs/toolkit_unified_system/03_clienthub_and_plugins.md)
- Version each crate by the contract it exposes

## Traceability

- **PRD**: [PRD.md](../PRD.md)
- **DESIGN**: [DESIGN.md](../DESIGN.md)

This decision directly addresses the following requirements or design elements:

* `cpt-cf-audit-fr-pluggable-delivery` — the vendor chooses the delivery client, and the gears do not change
* `cpt-cf-audit-fr-record-with-change` — the SDK owns the outbox, so the guarantee is the same with every client
* `cpt-cf-audit-interface-delivery-client` — the trait that every delivery client implements
* `cpt-cf-audit-principle-neutral-sdk` — gears do not know where audit events go
