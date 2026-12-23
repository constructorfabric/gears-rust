---
description: "Records why enrichers publish small enrichment events to a second topic, and why the Audit gear stores them next to the original event."
status: proposed
date: 2026-12-22
---

# Send enrichments as separate events on a second topic

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [Second topic with small enrichment events](#second-topic-with-small-enrichment-events)
  - [Second topic with full enriched copies of the event](#second-topic-with-full-enriched-copies-of-the-event)
  - [One topic, enrichers send additions with POST, and the Audit gear stores both parts](#one-topic-enrichers-send-additions-with-post-and-the-audit-gear-stores-both-parts)
  - [One topic, enrichers overwrite the stored event with POST](#one-topic-enrichers-overwrite-the-stored-event-with-post)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-audit-adr-enrichment-pipeline`

## Context and Problem Statement

Gears send audit events. Other gears, serverless functions, and workflows, called enrichers, want to add information to these events, for example a risk tag. How does this information reach the Audit gear, and how do we store it?

## Decision Drivers

* The original event is evidence and must never change (`cpt-cf-audit-fr-immutable`).
* A slow or broken enricher must not delay or hide an event (`cpt-cf-audit-fr-enrich-failure`).
* Several enrichers can work on the same event and must not overwrite each other (`cpt-cf-audit-fr-enrich`).
* No accepted event or enrichment can be lost (`cpt-cf-audit-nfr-no-loss`).

## Considered Options

* Second topic with small enrichment events
* Second topic with full enriched copies of the event
* One topic, enrichers send additions with POST, and the Audit gear stores both parts
* One topic, enrichers overwrite the stored event with POST

## Decision Outcome

Chosen option: "Second topic with small enrichment events", because the original event is safe and searchable at once, and Event Broker already gives us buffering, retries, and permissions.

### Consequences

* The Audit gear reads both topics. It stores the original event without waiting for enrichers.
* An enrichment event contains only the added tags and attributes, and a reference to the original event.
* Each enricher has its own event type. The operator allows an enricher by giving it permission to publish this type.
* The Audit gear keeps one enrichment for each original event and enricher. If an enricher sends a newer one, it replaces the older one. A failed result never replaces a successful one. Old enrichments are not kept.
* An enrichment can arrive before its original event. The storage must accept this.
* Tags from enrichers appear a short time after the event. A search by such a tag can miss a very new event.
* The Audit gear does not know which enrichers should answer. It shows only which enrichers have answered.
* An enricher that gives up on an event sends a failed result, so auditors can tell a failure from a missing answer.
* Every storage plugin must store enrichments and search tags in both parts.
* The Audit gear does not enrich events. It only defines the format of enrichments and stores them.
* An enricher that cannot use Event Broker is not supported now. A POST endpoint that publishes to the same topic can be added later.
* Data of other gears, for example names of people, can be added by an enricher. The Audit gear then does not depend on these gears.

### Confirmation

* A test stops all enrichers and checks that new events are still searchable.
* A test sends an enrichment before its original event and checks that both are shown together.
* A test sends enrichments from two enrichers and checks that both are kept.
* A test sends a failed result after a successful one and checks that the successful one is kept.
* A test compares the original event before and after enrichment.

## Pros and Cons of the Options

### Second topic with small enrichment events

* Good, because the original event and each enrichment are stored separately.
* Good, because enrichers can be separate services and can fail without effect on others.
* Good, because the topic keeps enrichments while the Audit gear or the storage is down.
* Good, because other systems can read enrichments too.
* Bad, because the storage must combine two parts in search.
* Bad, because search results can change for a short time after an event.

### Second topic with full enriched copies of the event

* Good, because the storage saves one complete record.
* Bad, because two enrichers create two copies, and nobody knows which one is final.
* Bad, because this is solved only if one component runs all enrichers. Then every event waits for them, and enrichers cannot be separate services.
* Bad, because each event is stored twice in Event Broker.

### One topic, enrichers send additions with POST, and the Audit gear stores both parts

* Good, because the original event is safe.
* Good, because an enricher does not need permission to publish events.
* Bad, because every enricher must handle retries when the Audit gear or the storage is down.
* Bad, because the Audit gear needs an extra write API.
* Bad, because other systems cannot read enrichments from a topic.

### One topic, enrichers overwrite the stored event with POST

* Good, because the storage keeps one simple record.
* Bad, because an enricher with an error or a stolen credential can change the evidence.
* Bad, because the last enricher can delete the work of the others.
* Bad, because an update is slow or difficult in some databases that fit audit data well.

## More Information

AWS CloudTrail uses a similar idea. It keeps added context in a separate block, and later information refers to the original event by its ID. See [CloudTrail record contents](https://docs.aws.amazon.com/awscloudtrail/latest/userguide/cloudtrail-event-reference-record-contents.html).

Review this decision if auditors need the history of all enrichments, or if many enrichers cannot use Event Broker.

## Traceability

- **PRD**: [PRD.md](../PRD.md)
- **DESIGN**: [DESIGN.md](../DESIGN.md)

This decision directly addresses the following requirements or design elements:

* `cpt-cf-audit-fr-enrich` — enrichers add data and cannot change the original event
* `cpt-cf-audit-fr-enrich-failure` — events do not wait for enrichers
* `cpt-cf-audit-fr-enrich-result` — failed results are visible
* `cpt-cf-audit-fr-enrich-order` — an enrichment can arrive before its original event
* `cpt-cf-audit-fr-immutable` — no component overwrites a stored event
* `cpt-cf-audit-nfr-no-loss` — the topics keep events and enrichments until they are stored
