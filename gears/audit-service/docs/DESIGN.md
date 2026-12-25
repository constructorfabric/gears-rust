---
description: "Technical design of the Audit gear: event format, enrichment pipeline, storage plugins, and search."
---

# Technical Design — Audit

<!-- toc -->

- [1. Architecture Overview](#1-architecture-overview)
  - [1.1 Architectural Vision](#11-architectural-vision)
  - [1.2 Architecture Drivers](#12-architecture-drivers)
  - [1.3 Architecture Layers](#13-architecture-layers)
- [2. Principles & Constraints](#2-principles--constraints)
  - [2.1 Design Principles](#21-design-principles)
  - [2.2 Constraints](#22-constraints)
- [3. Technical Architecture](#3-technical-architecture)
  - [3.1 Domain Model](#31-domain-model)
  - [3.2 Component Model](#32-component-model)
  - [3.3 API Contracts](#33-api-contracts)
  - [3.4 Internal Dependencies](#34-internal-dependencies)
  - [3.5 External Dependencies](#35-external-dependencies)
  - [3.6 Interactions & Sequences](#36-interactions--sequences)
  - [3.7 Database schemas & tables](#37-database-schemas--tables)
  - [3.8 Deployment Topology](#38-deployment-topology)
- [4. Additional context](#4-additional-context)
  - [4.1 Request Origin: a Later Task](#41-request-origin-a-later-task)
  - [4.2 Failure Behavior](#42-failure-behavior)
  - [4.3 Security and Privacy](#43-security-and-privacy)
  - [4.4 Metrics](#44-metrics)
  - [4.5 Not Applicable](#45-not-applicable)
  - [4.6 Testing](#46-testing)
- [5. Traceability](#5-traceability)

<!-- /toc -->

- [ ] `p3` - **ID**: `cpt-cf-audit-design-gear`

## 1. Architecture Overview

### 1.1 Architectural Vision

The Audit gear is made for end users, mostly tenant administrators, and not for the operations team. In this document, "auditor" means such a user.

An audit event moves through three steps:

1. **Record.** A gear records an original event with the Audit SDK. By default, the SDK sends it to the raw topic of Event Broker. A program without the SDK sends a direct POST request to Event Broker. The Audit gear itself has no endpoint for sending.
2. **Store.** The Audit gear reads the event and saves it with the active storage plugin. The event is now searchable.
3. **Search.** The Audit gear checks permissions and searches with the same storage plugin.

Enrichment runs next to these steps, outside of the Audit gear. An enricher is another gear, a serverless function, or a workflow. It reads the raw topic and sends its tags and attributes to the enrichment topic. The Audit gear only defines the format of enrichments, reads them, and saves them next to the original event. The original event never waits for an enricher and never changes.

If the storage is down, data waits in the two topics, and gears can still record new events.

Event Broker is only the default way to deliver events. The Audit SDK has a pluggable delivery client, so a platform vendor can build the same gears with another one and send the audit events to its own audit system (section 3.3, Pluggable Delivery Client). Unless the text says otherwise, the rest of this document describes the default delivery.

The `p1` items of this document are implemented. DECOMPOSITION.md shows what is done and what still needs a load test. The `p2` and `p3` items are not implemented.

### 1.2 Architecture Drivers

#### Functional Drivers

| Requirement | Design Response |
|-------------|------------------|
| `cpt-cf-audit-fr-common-fields` | The base audit event type defines the fields. Event Broker checks them (section 3.1) |
| `cpt-cf-audit-fr-event-context` | These fields are in the event header. The tenant tree is in the audit field `subject_tenant_path`. Section 3.1 shows where each field comes from |
| `cpt-cf-audit-fr-typed-payload` | Each gear registers an event type below the base audit type. The SDK checks the payload and the size before the transaction is committed (sections 2.2 and 3.1) |
| `cpt-cf-audit-fr-personal-data` | `p2`: The library `toolkit-data-classification` marks the fields in the event type (section 3.1). Query Service hides them from a reader without the permission `read_personal_data` (section 3.3) |
| `cpt-cf-audit-fr-no-secret-types` | The SDK takes the payload as a typed Rust value that must implement `Serialize`. `SecretString` does not implement it, so such a payload does not compile. A later task lets a payload show *that* a secret changed, still without its value (`cpt-cf-audit-design-secret-string`, section 4.3) |
| `cpt-cf-audit-fr-tags` | `tags` is a common field of events and of enrichments. The event schemas check the limits. Search uses the tags of both |
| `cpt-cf-audit-fr-send-ways` | The raw topic of Event Broker is the only entrance of the Audit gear. The Audit SDK with its default delivery client and `POST /event-broker/v1/events` both lead to it (section 3.3) |
| `cpt-cf-audit-fr-pluggable-delivery` | Delivery goes through the trait `AuditDeliveryClient`. The application links one implementation, and the SDK finds it through `ClientHub` (section 3.3) |
| `cpt-cf-audit-fr-record-with-change` | The Audit SDK writes the event to an outbox table in the transaction of the caller. This does not depend on the delivery client |
| `cpt-cf-audit-fr-record-standalone` | The Audit SDK and the POST request return success only after the event is durably saved: in the outbox of the gear, or by the delivery client if the gear has no database (section 3.3) |
| `cpt-cf-audit-fr-trusted-actor` | The SDK reads the actor from `SecurityContext`. A sender without the SDK must do the same |
| `cpt-cf-audit-fr-enrich` | Enrichers publish enrichment events. The storage keeps one enrichment for each event and enricher |
| `cpt-cf-audit-fr-enrich-failure` | Storage Writer saves original events directly from the raw topic. It does not wait for enrichers |
| `cpt-cf-audit-fr-enrich-result` | Each enrichment has the status `done` or `failed`. Search has one field for each status |
| `cpt-cf-audit-fr-enrich-order` | The storage accepts an enrichment without its event. Search returns only original events, together with their enrichments |
| `cpt-cf-audit-fr-pluggable-storage` | All storage work goes through the storage plugin interface |
| `cpt-cf-audit-fr-postgres-plugin` | PostgreSQL plugin (sections 3.2 and 3.7) |
| `cpt-cf-audit-fr-sqlite-plugin` | Separate small plugin for development and tests. It uses the same interface and shared tests |
| `cpt-cf-audit-fr-clickhouse-plugin` | Separate plugin with its own design. It uses the same interface and shared tests |
| `cpt-cf-audit-fr-search-engine-plugin` | Separate plugin with its own design. It uses the same interface and shared tests |
| `cpt-cf-audit-fr-no-duplicates` | The plugin saves each event once, based on a unique key |
| `cpt-cf-audit-fr-immutable` | The storage plugin interface has no update operation |
| `cpt-cf-audit-fr-retention` | A daily job asks the plugin to delete events that are older than the configured period. The default is 7 years. A shorter period starts to work after 7 days (section 3.8) |
| `cpt-cf-audit-fr-tenant-retention` | The retention job uses a period for each tenant (`p2`, section 3.8) |
| `cpt-cf-audit-fr-tamper-evidence` | Signed digests of the stored events, kept outside of the audit storage (`p2`, section 3.8) |
| `cpt-cf-audit-fr-delete-events` | A separate operation of the REST API and of the storage plugin interface deletes the events of one tenant or single events (`p2`, section 3.3) |
| `cpt-cf-audit-fr-delete-person` | The deletion request can also name a person. The setting `person_deletion` must allow it (`p2`, section 3.3) |
| `cpt-cf-audit-fr-rejected-event` | Storage Writer retries temporary problems without a limit. It skips an event that the plugin rejects, with an error log, a metric, and an alert. An event that the delivery client refuses stays in the dead-letter table of the gear (sections 3.3 and 4.2) |
| `cpt-cf-audit-fr-search-common` | OData filter over a fixed list of fields (section 3.3) |
| `cpt-cf-audit-fr-search-full-period` | The time range is optional. The plugin searches month by month and continues on the next page if a search takes too long (section 3.3) |
| `cpt-cf-audit-fr-get-event` | REST endpoint that reads one event by ID |
| `cpt-cf-audit-fr-search-capabilities` | `p2`: The plugin lists its capabilities. Query Service checks each query against the capability schema |
| `cpt-cf-audit-fr-names` | Query Service asks Tenant Resolver for the names of tenants. Names of people come from the client or from an enricher (section 3.3) |
| `cpt-cf-audit-fr-access-control` | Query Service gets an access filter from AuthZ Resolver, and checks the results again |
| `cpt-cf-audit-fr-barriers` | Query Service asks AuthZ Resolver with `barrier_mode: respect`. Only an explicit request uses `ignore`. It needs the separate permission `read_ignore_barrier` and the setting `allow_ignore_barriers` (section 3.3) |
| `cpt-cf-audit-fr-moved-tenant` | AuthZ Resolver uses the tree of today. The stored path shows the tree at the time of the action (section 3.1). The setting `payload_before_move` can hide the payload from a new parent (`p2`, section 3.3) |
| `cpt-cf-audit-fr-deleted-tenant` | The parameter `deleted_tenant` with the separate permission `read_deleted_tenant` and the setting `allow_deleted_tenants` (section 3.3) |
| `cpt-cf-audit-fr-former-parent` | Needs a second kind of access filter (`p3`, section 3.3) |
| `cpt-cf-audit-fr-outside-actor` | Query Service hides fields in the answer. The settings `inside_scope` and `outside_actor_visibility` say for whom and which ones (section 3.3) |
| `cpt-cf-audit-fr-audit-access` | Query Service records its own audit events with the Audit SDK (section 3.3, Events about access to audit data) |
| `cpt-cf-audit-fr-audit-config` | The gear compares its settings with the last known ones at startup and records each change (section 3.8) |
| `cpt-cf-audit-fr-incremental-read` | Search can sort by `stored_at` and continue from a saved cursor (`p2`, section 3.3) |

#### NFR Allocation

| NFR ID | NFR Summary | Allocated To | Design Response | Verification Approach |
|--------|-------------|--------------|-----------------|----------------------|
| `cpt-cf-audit-nfr-no-loss` | No lost events or enrichments | Audit SDK outbox, delivery client, Storage Writer | Every step saves its result before it moves on. The topics keep data longer than 72 hours. Refused events stay in the dead-letter table | Test that kills processes and stops the storage |
| `cpt-cf-audit-nfr-storage-isolation` | Recording works while the storage is down | Raw and enrichment topics | The storage is used only by Storage Writer and Query Service | Test with the storage stopped |
| `cpt-cf-audit-nfr-throughput` | 1,000 events and 1,000 enrichments per second (`p2`) | Topic partitions, Storage Writer | 32 partitions for each topic. With `p2`, Storage Writer saves data in batches | Load test for 1 hour |
| `cpt-cf-audit-nfr-freshness` | Searchable in 10 seconds (95%) | Storage Writer | Storage Writer saves an event as soon as it arrives. With `p2`, small batches with a short wait. Measured from the moment when Event Broker accepts the event or enrichment | Load test that measures the delay |
| `cpt-cf-audit-nfr-search-latency` | Search in 1 second for 7 days, and in 5 seconds without a time range (95%) | Storage plugin | Monthly partitions and indexes for common searches. The search stops when the page is full | Load test with 1 billion events over 7 years, 100 million of them in the tested tenant. Larger installations need a plugin for large volumes |
| `cpt-cf-audit-nfr-multi-tenant-search` | Search by one actor across 500 tenants in 2 seconds for 7 days, and in 5 seconds without a time range (95%, `p2`) | Storage plugin | Indexes that start with the actor and not with the tenant (section 3.7) | Load test with 1 billion events, 100 million of them in the 500 tenants of the reader |

#### Key ADRs

| ADR ID | Decision Summary |
|--------|-----------------|
| `cpt-cf-audit-adr-enrichment-pipeline` | Enrichers send small enrichment events to a second topic. The Audit gear stores them next to the original event |
| `cpt-cf-audit-adr-event-envelope` | Three-level event type: broker fields, common audit fields, payload |
| `cpt-cf-audit-adr-pluggable-storage` | One active storage plugin for each installation |
| `cpt-cf-audit-adr-pluggable-delivery` | The Audit SDK owns the outbox and delivers events through one replaceable client, chosen at build time |
| `cpt-cf-audit-adr-search-model` | OData for common fields. Payload search is a plugin capability |
| `cpt-cf-audit-adr-tenant-history` | The tree of today decides who can read an event. The tree at the time of the action decides which people a reader sees |
| `cpt-cf-audit-adr-personal-data` | Replaced by the next one. It proposed a trait of the event type, which needs a change in Event Broker |
| `cpt-cf-audit-adr-data-classification` | `p2`: The class of a personal field is next to the field in the schema of the event type. An operator can make it stricter in the configuration |

### 1.3 Architecture Layers

- [ ] `p3` - **ID**: `cpt-cf-audit-tech-layers`

```mermaid
flowchart LR
    subgraph EB[Event Broker]
        R[(Raw topic)]
        T[(Enrichment topic)]
    end
    subgraph AG[Audit gear]
        W[Storage Writer]
        Q[Query Service]
        S[Storage plugin]
    end
    G[Producing gear] -->|Audit SDK or POST| R
    E[Enrichers: gears, functions, workflows] -->|read| R
    E -->|publish| T
    W -->|read| R
    W -->|read| T
    W -->|save| S
    U[Auditor / API client] -->|search| Q
    Q --> S
    S --> D[(Audit storage)]
```

Each arrow starts at the component that makes the request. Readers connect to Event Broker, so these arrows point to the topics.

| Layer | Responsibility | Technology |
|-------|---------------|------------|
| Presentation | REST API | `OperationBuilder`, Axum |
| Application | Storage Writer and Query Service | ToolKit lifecycle tasks |
| Domain | Audit fields, tags, enrichment rules, search rules | Rust, GTS event types |
| Infrastructure | Topics, work state, plugins | Event Broker SDK, `toolkit-db`, ToolKit plugins |

## 2. Principles & Constraints

### 2.1 Design Principles

#### Keep the Original Event

- [x] `p1` - **ID**: `cpt-cf-audit-principle-keep-original`

The original event is evidence. Enrichers and plugins never change it. Added data is stored next to it. A rule about who may see which field changes only the answer to a reader, never the stored event.

**ADRs**: `cpt-cf-audit-adr-enrichment-pipeline`

#### Save First, Then Move On

- [x] `p1` - **ID**: `cpt-cf-audit-principle-save-first`

A component saves the result of its step first. Only then does it mark the event as done. After a crash, the component can process the same event again, so every step must give the same result when it runs twice.

**ADRs**: `cpt-cf-audit-adr-enrichment-pipeline`

#### Same Basic Search Everywhere

- [x] `p1` - **ID**: `cpt-cf-audit-principle-same-search`

Every storage plugin supports the same common fields and operators. All other search is an optional capability.

**ADRs**: `cpt-cf-audit-adr-search-model`

#### Gears Do Not Know Where Audit Events Go

- [x] `p1` - **ID**: `cpt-cf-audit-principle-neutral-sdk`

A Rust gear depends only on `audit-service-sdk`. It does not use Event Broker or a delivery client directly to record audit events. The application builder chooses the delivery client, and the code of the gear stays the same.

**ADRs**: `cpt-cf-audit-adr-pluggable-delivery`

### 2.2 Constraints

#### Event Size

- [x] `p1` - **ID**: `cpt-cf-audit-constraint-event-size`

Event Broker accepts events up to 60 KiB. This is the limit for an original event. An enrichment event has a smaller limit of 32 KiB, because it contains only added data. The largest allowed list of tags needs about 17 KiB, and the rest is for attributes. The SDK and Event Broker check the first limit. The reader of the SDK for enrichments checks the second one. Both SQL storage plugins read an enrichment with it, so an enrichment above the limit is rejected when it is saved.

An event above the limit is rejected before the transaction is committed, so the business change is not saved either. The SDK does not cut an event and does not split it. A gear must not send only the difference between two values to stay below the limit. Larger payloads are in the future scope of the PRD.

**ADRs**: `cpt-cf-audit-adr-enrichment-pipeline`

#### One Topic for Each Event Type

- [x] `p1` - **ID**: `cpt-cf-audit-constraint-one-topic`

In Event Broker, an event type belongs to exactly one topic. Original events and enrichments therefore have different types.

**ADRs**: `cpt-cf-audit-adr-enrichment-pipeline`, `cpt-cf-audit-adr-event-envelope`

#### Current Event Broker Limits

- [ ] `p2` - **ID**: `cpt-cf-audit-constraint-broker-limits`

- Named consumer groups do not exist yet ([constructorfabric/gears-rust#5702](https://github.com/constructorfabric/gears-rust/issues/5702)). The Audit gear creates one group for each topic and saves the group ID in its database. All instances use the same service identity and the same group ID. Each enricher must do the same for its own group.
- The consumer runtime gives a handler one event at a time, even if batches are configured ([constructorfabric/gears-rust#5814](https://github.com/constructorfabric/gears-rust/issues/5814)). In `p1`, Storage Writer therefore saves events one by one. Batches and the throughput target are `p2` and need a fix of this issue.

**ADRs**: `cpt-cf-audit-adr-enrichment-pipeline`

## 3. Technical Architecture

### 3.1 Domain Model

**Technology**: GTS event types, Rust structs

**Location**: `gears/audit-service/audit-service-sdk`

**Schemas**: [schemas/](./schemas/), described in the section GTS Schemas below

**Core Entities**:

- [x] `p1` - **ID**: `cpt-cf-audit-entity-model`

| Entity | Description | GTS ID |
|--------|-------------|--------|
| Raw topic | Carries original events. Keeps them for 30 days | `gts.cf.core.events.topic.v1~cf.core.audit.raw.v1` |
| Enrichment topic | Carries enrichments. Keeps them for 30 days, the same as the raw topic, so a long failure of the storage loses neither events nor enrichments | `gts.cf.core.events.topic.v1~cf.core.audit.enrichment.v1` |
| Base audit event | Abstract base type with the common audit fields | `gts.cf.core.events.event.v1~cf.core.audit.event.v1~` |
| Gear audit event | Event type of one gear. Defines the payload | Base audit event ID + the segment of the gear |
| Base enrichment | Abstract base type with tags and attributes | `gts.cf.core.events.event.v1~cf.core.audit.enrichment.v1~` |
| Enricher type | Enrichment type of one enricher. It also identifies the enricher | Base enrichment ID + the segment of the enricher |
| Audit record | The original event with all its enrichments | `gts.cf.core.audit.record.v1~` |
| Audit access event | Event type of the Audit gear for searches and reads | Base audit event ID + `cf.core.audit.access.v1~` |
| Audit query | The object of an access event: one search, or one reading of new events | `gts.cf.core.audit.query.v1~` |
| Audit settings event | Event type of the Audit gear for changed settings (section 3.8). The payload is a list of changes, each with the name, the old value, and the new value | Base audit event ID + `cf.core.audit.settings_changed.v1~` |
| Audit settings | The object of a settings event | `gts.cf.core.audit.settings.v1~` |
| Storage plugin | Plugin type for storage | `gts.cf.toolkit.plugins.plugin.v1~cf.core.audit.storage_plugin.v1~` |
| Search capability (`p2`) | Base type for extra search. The schema of a derived type describes the query | `gts.cf.core.audit.search_capability.v1~` |

**Relationships**:

- Base audit event → Gear audit event: one base type has many gear types
- Gear audit event → Enricher type: one event has zero or one enrichment from each enricher
- Storage plugin → Search capability (`p2`): one plugin has zero or more capabilities

#### GTS Schemas

The folder [schemas/](./schemas/) has the JSON Schemas of these types. Start with the [base audit event](<./schemas/types/gts.cf.core.events.event.v1~cf.core.audit.event.v1~.schema.json>). It is derived from the [base event of Event Broker](<../../system/event-broker/docs/schemas/gts.cf.core.events.event.v1~.schema.json>), which defines the event header.

| Folder | Content |
|--------|---------|
| [types/](./schemas/types/) | Types of the gear: the base audit event, the base enrichment, the access event, the settings event, and the storage plugin |
| [instances/](./schemas/instances/) | The raw topic and the enrichment topic |
| [examples/](./schemas/examples/) | Derived types, only as illustrations. The gear does not register them |
| [examples/events/](./schemas/examples/events/) | One event of each example type, as the sender publishes it |

| Example type | Shows | Example event |
|--------------|-------|---------------|
| [Setting changed](<./schemas/examples/gts.cf.core.events.event.v1~cf.core.audit.event.v1~cf.core.settings.setting_changed.v1~.schema.json>) | Audit event type of a platform gear | [A successful change](./schemas/examples/events/setting_changed.json) |
| [Order changed](<./schemas/examples/gts.cf.core.events.event.v1~cf.core.audit.event.v1~acme.shop.orders.changed.v1~.schema.json>) | Audit event type of another vendor | [A denied change](./schemas/examples/events/order_change_denied.json) |
| [Risk score](<./schemas/examples/gts.cf.core.events.event.v1~cf.core.audit.enrichment.v1~acme.security.risk.score.v1~.schema.json>) | Enricher type | [A finished enrichment](./schemas/examples/events/risk_score_done.json) |
| [IP location](<./schemas/examples/gts.cf.core.events.event.v1~cf.core.audit.enrichment.v1~acme.network.ip.location.v1~.schema.json>) | Enricher type | [A failed enrichment](./schemas/examples/events/ip_location_failed.json) |

The schemas are generated from the Rust types, and a test of the SDK compares them. The audit record, the audit query, and the audit settings have only a GTS ID and no schema: they name the object of an event or of a permission.

#### Original Event

This is an example of an original event. A user turned off the two-factor sign-in requirement of a tenant. The Settings Service event type and the setting name in it are only illustrations.

```json
{
  "id": "6f0c2f0e-6a55-4d0b-9d5e-0c7f6f1f2a11",
  "type": "gts.cf.core.events.event.v1~cf.core.audit.event.v1~cf.core.settings.setting_changed.v1~",
  "occurred_at": "2026-12-22T10:15:30Z",
  "source": "settings-service",
  "subject_tenant": "11111111-1111-4111-8111-111111111111",
  "subject": "two-factor-required",
  "subject_type": "gts.cf.core.settings.value.v1~",
  "trace_parent": null,
  "data": {
    "actor": {
      "kind": "user",
      "id": "22222222-2222-4222-8222-222222222222",
      "tenant_id": "11111111-1111-4111-8111-111111111111",
      "self_managed_id": null,
      "client_id": null,
      "auth_method": null
    },
    "on_behalf_of": null,
    "subject_tenant_path": [
      "00000000-0000-4000-8000-000000000001",
      "11111111-1111-4111-8111-111111111111"
    ],
    "subject_self_managed_id": null,
    "subject_label": "Two-factor sign-in required",
    "subject_home_tenant_id": null,
    "origin": {
      "kind": "http",
      "ip": "203.0.113.7",
      "user_agent": "Mozilla/5.0",
      "request_id": "req-81"
    },
    "action": "setting.update",
    "outcome": "success",
    "denied_by": null,
    "reason_code": null,
    "correlation_id": null,
    "tags": ["security"],
    "payload": { "old_value": true, "new_value": false }
  }
}
```

The fields outside `data` belong to every Event Broker event. We call them the event header. The fields inside `data` are added by audit. The Audit gear must not copy a header field into `data`.

#### Where Each Field Comes From

| Required in the PRD | Field | Part | Who sets the value |
|---------------------|-------|------|--------------------|
| Time of the action | `occurred_at` | Header | Audit SDK |
| Sending gear | `source` | Header | Audit SDK, from the gear name |
| Affected tenant | `subject_tenant` | Header | Gear |
| Place of the affected tenant in the tenant tree | `subject_tenant_path` | Audit | Audit SDK, from Tenant Resolver |
| Affected object | `subject`, `subject_type` | Header | Gear |
| Name of the affected object | `subject_label` | Audit | Gear. The SDK cuts it after 256 characters |
| Home tenant of an affected person | `subject_home_tenant_id` | Audit | Gear. `null` if the object is not a person |
| Nearest self-managed tenant | `subject_self_managed_id`, `actor.self_managed_id`, `on_behalf_of.self_managed_id` | Audit | Audit SDK, from Tenant Resolver |
| Actor kind, ID, tenant | `actor.kind`, `actor.id`, `actor.tenant_id` | Audit | Audit SDK, from `SecurityContext`. For a program that works on behalf of a person, from the verified token after a later task is done (section 4.1) |
| Client ID, login method, on behalf of | `actor.client_id`, `actor.auth_method`, `on_behalf_of.kind`, `on_behalf_of.id`, `on_behalf_of.tenant_id` | Audit | Audit SDK, from the verified token. `null` until a later task is done (section 4.1) |
| Origin kind, client IP address, user agent | `origin.kind`, `origin.ip`, `origin.user_agent` | Audit | Audit SDK, from `RequestOrigin` (section 4.1). Until then, the gear gives them. `origin.kind` is `http`, `grpc`, `job`, or `internal`. The SDK cuts the user agent after 512 characters, which is also the limit in the schema |
| Request ID | `origin.request_id` | Audit | Gear, from the current request, for example with `extract_request_id` of ToolKit. The SDK cuts it after 256 characters |
| Action, outcome, denied by, reason code | `action`, `outcome`, `denied_by`, `reason_code` | Audit | Gear |
| Correlation ID | `correlation_id` | Audit | Gear. `null` if the action is not part of a bigger change |
| Tags | `tags` | Audit | Gear. The SDK sends an empty list if the gear sets none |
| Payload | `payload` | Audit | Gear |

The table describes a gear that builds the event with the Audit SDK. A sender without the SDK sets all these fields itself, with the same meaning. It must take the actor from the verified identity of the caller.

**Actor kinds**

| `actor.kind` | Who did the action | Example |
|--------------|--------------------|---------|
| `user` | A person who signed in and did the action, for example in the browser | A tenant administrator changes a setting |
| `api_client` | A program outside of the platform. It works for itself, or on behalf of a person | The HR program of a company deletes a user. A script changes a setting with the API key of a person |
| `service` | Another gear or platform service that calls with its service identity | A workflow starts a virtual machine |
| `system` | The gear itself, without a caller | A nightly job deletes expired files |
| `anonymous` | A caller without a verified identity | Somebody tries to sign in with a wrong password |
| `unknown` | The SDK does not know the type of the identity | |

**Who was refused**

`denied_by` says which check refused the request. Example: a workflow asks File Storage to delete a file for Maria.

| `denied_by` | Meaning | Example |
|-------------|---------|---------|
| `workload` | The calling service may not call this gear | The workflow may not use File Storage |
| `actor` | The actor, or the person in `on_behalf_of`, may not do this action | Maria may not delete this file |
| `null` | Another rule refused it, or `outcome` is not `denied` | A wrong password |

- The gear sets the value. If both checks would refuse the request, the first one counts.
- The platform does not tell a gear yet which service is calling with the token of a tenant. Until then, `workload` works only if the installation provides this identity in another way.
- The [security guide](../../../docs/security/SECURITY.md) asks for both decisions as separate fields. A successful event does not show that the service was checked.

**A program that works on behalf of a person**

Maria is a tenant administrator. She creates an API key, and her script uses it to change a setting. The script did the action, but with the rights of Maria. The event shows both:

| Field | Maria in the browser | Script with the API key of Maria | HR program with its own identity |
|-------|----------------------|----------------------------------|----------------------------------|
| `actor.kind` | `user` | `api_client` | `api_client` |
| `actor.id` | Maria | ID of the API key | ID of the HR program |
| `actor.client_id` | ID of the web application | ID of the API key | ID of the HR program |
| `actor.auth_method` | `null` until its value is decided | `api_key` | `null` until its value is decided |
| `on_behalf_of` | `null` | `kind` is `user`, `id` is Maria, `tenant_id` is her home tenant | `null` |

For the script, this part of `data` looks like this:

```json
{
  "actor": {
    "kind": "api_client",
    "id": "33333333-3333-4333-8333-333333333333",
    "tenant_id": "11111111-1111-4111-8111-111111111111",
    "self_managed_id": null,
    "client_id": "33333333-3333-4333-8333-333333333333",
    "auth_method": "api_key"
  },
  "on_behalf_of": {
    "kind": "user",
    "id": "22222222-2222-4222-8222-222222222222",
    "tenant_id": "11111111-1111-4111-8111-111111111111",
    "self_managed_id": null
  }
}
```

- To find everything that was done by Maria or with her rights, search in both fields: `actor/id eq <Maria> or on_behalf_of/id eq <Maria>`.
- The API key itself is never recorded, only its ID.
- This needs the client identity task (section 4.1). Until it is done, the SDK sees only the identity of Maria. An action of her script is then recorded as `user` with the ID of Maria, and `on_behalf_of` is `null`. Such old events are not corrected later.

Some fields look similar but have different meanings:

| Audit field | Similar header field | Difference |
|-------------|----------------------|------------|
| `actor.id` | `subject` | The actor did the action. The subject is the object that the action was done to |
| `actor.tenant_id` | `subject_tenant` | They differ when a user of one tenant changes something in another tenant |
| `origin` | `source` | `origin` describes the caller. `source` is the gear that sent the event |
| `origin.request_id` | `trace_parent` | The request ID is returned to the client, who can give it to support. `trace_parent` is for tracing tools and can be missing |
| `action` | `type` | One event type can have several actions, for example create and delete. The action also stays the same when the type gets a new version |

Rules:

- If the SDK does not know the subject type in `SecurityContext`, `actor.kind` is `unknown`. It knows `user` and `service`, also as the GTS IDs `gts.cf.core.security.subject_user.v1~` and `gts.cf.core.security.subject_service.v1~`. A subject type that ends with `.system`, for example `am.system`, is a background job of a platform gear and counts as `service`.
- A background job without a caller uses the service identity of its gear, and `actor.kind` is `system`.
- `actor`, `origin`, and `on_behalf_of` are objects with several fields. Only `on_behalf_of` can be `null` as a whole.
- `on_behalf_of` is the user whose rights are used, if this user is not the actor. Its fields have the same meaning as in `actor`. `kind` is always `user` today. The tenant is needed because the user and the actor can be from different tenants, for example when a support engineer works for a customer. The actor is always the one who really did the action.
- `actor.auth_method` says how the actor proved the identity. The only value today is `api_key`. New values can be added, so a reader must accept a value that it does not know. If the platform does not know the method, the field is `null`.
- `correlation_id` is a UUID that connects several audit events of one bigger change, also from different gears. Example: an administrator changes ten settings at once, and all ten events have the same ID. The gear that starts the change creates the ID and gives it to other gears. `origin.request_id` is different: it belongs to one request.
- For an `api_client`, `actor.client_id` has the same value as `actor.id`. For a `user`, it is the application that the person used.
- If a caller has no identity and nobody can know the affected tenant, for example after a sign-in with a wrong name, `subject_tenant` is the root tenant. For `anonymous`, the SDK sends `actor.id` and `actor.tenant_id` as `null`, not as the empty UUID from `SecurityContext`.
- If an event shows a changed value, the payload contains the complete old and the complete new value, never only the difference.
- An action about a person, for example a new role, has this person as `subject`, and `subject_label` is `null`. `subject_home_tenant_id` is the home tenant of this person. A client needs it to look up the name, because a user can be found only in a given tenant. Example: a user from tenant A gets a role in tenant B. `subject_tenant` is B, and `subject_home_tenant_id` is A. This field cannot be used in `$filter`.
- Every ID in the audit fields is a UUID with hyphens. Event Broker does not check the keyword `format`, so the schema of the base type also has a `pattern`. Only an `anonymous` actor can have `null` in `actor.id` and `actor.tenant_id`.
- `tags` is never `null`. An empty list already means "no tags", and two ways to say the same would make search harder.
- The base type fixes the topic with `const` and `default` in its trait schema. A gear type with another topic is rejected at registration.
- The partition key is `/id`. Events do not need an order, because search sorts them by time. This key also spreads the events of one large tenant over all partitions.

#### Personal Data

This part is `p2`. In `p1`, the event types have no marks, and every reader with the permission `read` sees all fields. Only the rule for actors from outside (section 3.3) hides something.

The library `toolkit-data-classification` marks personal data next to the field, with the keyword `x-cf-data-classification`. It works with Event Broker and Types Registry as they are. The rules of the classes are in ADR 0007 of ToolKit, and the reasons for this choice in [ADR 0008](./ADR/0008-cpt-cf-audit-adr-data-classification.md).

A gear marks only its personal fields:

```rust
pub new_value: Option<String>,
#[schemars(transform = classify::pii)]
pub new_personal_value: Option<String>,
```

```json
"new_personal_value": { "type": ["string", "null"], "x-cf-data-classification": "pii" }
```

- The personal data in the common fields is fixed in the code of the Audit gear: `actor.id`, `actor.client_id`, `on_behalf_of.id`, `origin.ip`, and `origin.user_agent`. No event type and no setting can make them visible.
- An actor of the kind `service` or `system` is not a person, so its `actor.id` and `actor.client_id` are not hidden. `origin.ip` and `origin.user_agent` are not hidden either, but only if `on_behalf_of` is `null`. If not, they can belong to the person. `on_behalf_of.id` is always hidden.
- A gear can also mark `subject` and `subject_label` in its event type. **If the subject of an event type can be a person, the gear marks `subject` as `pii`.** It marks `subject_label`, for example, if a title can name a person.
- **A field without a mark is public.** The Audit gear does not report it.
- A mark with a typing error counts as `secret`, so the field is hidden. This is true for a wrong class, for a keyword that looks like `x-cf-data-classification`, and for every unknown keyword that starts with `x-cf-`. Other unknown keywords can belong to other vendors and are ignored.
- **A mark must not be directly next to a `$ref`**, because it gets lost when the schema is resolved. The `$ref` must be inside `allOf`. The Rust functions do this. For a schema that is written by hand, Query Service also checks every schema of the event type as its author wrote it, and a field with a mark next to a `$ref` counts as `secret`.
- If a vendor forgot a mark, the operator can set the class in the configuration of the Audit gear, for an event type and a field. This also works for `subject` and `subject_label`. It can only make a field stricter.
- Query Service hides `pii` from a reader without the permission `read_personal_data`, and `secret` from everybody. The stored event stays complete, so a mark that is added later also works for old events.
- A mark that is removed later shows the field in old events too. The gear therefore saves the last known classes of each event type and raises an alert if a new version removes a class or makes it weaker.
- If only some values of a payload field are personal data, the gear uses two fields, for example `new_value` and `new_personal_value`. The other one is `null`.
- If the event type cannot be read, the whole payload, `subject`, and `subject_label` are hidden. If `subject` is hidden for any reason, `subject_home_tenant_id` and the attributes of enrichments are hidden too. This is true for every reader, also with `read_personal_data`.
- Tags are never hidden, so a gear must not put personal data into them, also not the ID of a user. This rule is `p1`.

#### Tenant Tree at the Time of the Action

A tenant can get another parent. Account Management does not support this in its first version, but it is planned. Then the tree of today does not explain the events of yesterday. Example:

1. Tenant B is below tenant A. John from tenant A changes a setting in tenant B.
2. Later, tenant B is moved below tenant C.
3. An auditor opens the old event. In the tree of today, tenant A has nothing to do with tenant B. John looks like an intruder, or tenant C looks responsible.

So every event stores the tree of that moment in `subject_tenant_path`. This is a list of tenant IDs. It starts with the root tenant and ends with the affected tenant. In the example, it is root, A, B, and it never changes.

Rules:

- The Audit SDK asks Tenant Resolver for the path in `prepare` (section 3.3). The gear calls it before it opens its database transaction, so the transaction does not wait for another gear.
- The SDK calls `get_ancestors` with `BarrierMode::Ignore` and the service identity of the gear. The default mode stops at a self-managed tenant, and the path would then not start at the root tenant. This gives nobody more access: a reader sees the path only from the own tenant down (section 3.3).
- A gear can give the path itself, together with `subject_self_managed_id`. A gear that creates a tenant needs this, because the new tenant is in the tree only after the transaction. If the new tenant is self-managed, `subject_self_managed_id` is its own ID. If not, it is the value of its parent. The SDK then does not ask Tenant Resolver for the affected tenant.
- The SDK waits at most 2 seconds for Tenant Resolver. It keeps an answer for 5 seconds, for up to 1024 tenants, so a path can be 5 seconds old.
- If Tenant Resolver does not answer, the answer does not reach the root tenant, or the gear never had its service identity since the start, the event is recorded with the path `null`. A missing path is better than a missing event. Nothing fills it in later, because the tree can already be different.
- A sender without the SDK asks Tenant Resolver itself, or sends `null`.
- The Audit gear ignores a path that does not end with the affected tenant, together with `subject_self_managed_id`. The path decides who is an outsider, so a wrong one could show a hidden actor. The event then counts as an event without a path (section 4.2).
- The path contains only IDs. The name of a tenant can change and is not stored.
- `subject_tenant_path` cannot be used in `$filter`.
- The path explains the event and decides which fields a reader sees (section 3.3). It does not decide who can read the event. For this, AuthZ Resolver uses the tree of today. After the move, administrators of tenant C can read the old events of tenant B, and administrators of tenant A cannot. Barriers of self-managed tenants still apply (section 3.3).

**The nearest self-managed tenant.** The three fields `self_managed_id` contain the first self-managed tenant on the way up, starting with the tenant itself. They are `null` if there is none or if the tree is not available. Only the setting `inside_scope` uses them (section 3.3). They are stored from the first version, because old events cannot be changed later.

- The answer of `get_ancestors` already contains this information for the affected tenant. If the tenant of the actor is not on this path, or the gear gave the path itself, the SDK asks once more for the tenant of the actor.
- The REST API never returns these fields, because they would show the tree above the reader. They cannot be used in `$filter`.

#### Audit Event ID

Event Broker does not guarantee that the `id` of an event is unique. The Audit gear therefore uses its own ID. It is calculated from `subject_tenant`, `occurred_at`, and `id` of the original event. The result is always the same for the same event.

The calculation is a part of the public contract:

1. The input is the text `<subject_tenant>|<occurred_at>|<id>`, without spaces.
2. Both IDs are written as UUIDs with lowercase letters and hyphens.
3. `occurred_at` is written in UTC as `YYYY-MM-DDTHH:MM:SS.ffffffZ`, always with six digits for the fraction. More digits are cut, not rounded.
4. The audit event ID is the UUID version 5 (RFC 9562) of this text. The namespace is `431d8cf0-d991-5b56-81a7-03c76d27615e`, the UUID of the GTS ID `gts.cf.core.audit.record.v1~`.

For the event above, the text is:

```text
11111111-1111-4111-8111-111111111111|2026-12-22T10:15:30.000000Z|6f0c2f0e-6a55-4d0b-9d5e-0c7f6f1f2a11
```

The result is `efbf5f00-f856-57b6-90b5-9836223d9dd5`. The shared tests use this example. The Audit SDK sends `occurred_at` with microseconds, and a storage plugin must cut and not round it too.

This **audit event ID** is used in the REST API, in the storage, and in enrichments. The Audit SDK calculates it.

#### Enrichment

This is an example of an enrichment for the event above. The enricher in it is only an illustration.

```json
{
  "id": "9a1f4c52-3b7e-4c0a-8a53-5d2b8f0e7c31",
  "type": "gts.cf.core.events.event.v1~cf.core.audit.enrichment.v1~acme.security.risk.score.v1~",
  "occurred_at": "2026-12-22T10:15:31Z",
  "source": "risk-scoring",
  "subject_tenant": "11111111-1111-4111-8111-111111111111",
  "subject": "efbf5f00-f856-57b6-90b5-9836223d9dd5",
  "subject_type": "gts.cf.core.audit.record.v1~",
  "trace_parent": null,
  "data": {
    "event_occurred_at": "2026-12-22T10:15:30Z",
    "status": "done",
    "reason_code": null,
    "tags": ["risk:high"],
    "attributes": { "score": "87" }
  }
}
```

| Field | Meaning |
|-------|---------|
| `type` | Identifies the enricher |
| `occurred_at` | Time when the enrichment was created |
| `subject_tenant` | Must be the same as in the original event |
| `subject` | Audit event ID of the original event |
| `event_occurred_at` | `occurred_at` of the original event. The storage uses it to keep both parts in the same time period |
| `status` | `done` or `failed` |
| `reason_code` | Why the enricher gave up. Required for `failed`, null for `done` |
| `tags`, `attributes` | Added data. Attribute values are text. Both are empty for `failed` |

**How an auditor sees a failure**

The result is a part of the enrichment itself: the fields `status` and `reason_code`. The Audit gear does not detect failures of enrichers. It only stores and shows what an enricher sent.

1. The enricher cannot finish its work for one event, for example because a service that it needs is not available. It retries a limited number of times.
2. It publishes an enrichment with the status `failed` to the enrichment topic, in the same way as a successful one.
3. The Audit gear stores it next to the original event.
4. The auditor gets it in the `enrichments` list of the event (section 3.3, Result format).

This is the `data` part of a failed enrichment. It comes from another enricher, which finds the country of an IP address:

```json
{
  "event_occurred_at": "2026-12-22T10:15:30Z",
  "status": "failed",
  "reason_code": "address_db_unavailable",
  "tags": [],
  "attributes": {}
}
```

An auditor can meet three cases:

| What the enricher did | What it published | What the auditor sees in `enrichments` |
|-----------------------|-------------------|----------------------------------------|
| Finished its work | An enrichment with `done` | An entry with `done` and the added data. The data can be empty |
| Gave up | An enrichment with `failed` | An entry with `failed` and the reason code |
| Has not answered: it is slow, stopped, or not used here | Nothing | No entry for this enricher |

The Audit gear has no list of enrichers. It therefore cannot show that an answer is missing. A missing tag does not prove that an event was checked: only an entry with `done` proves this.

Rules:

- The storage keeps one enrichment for each audit event ID and enricher type. A `done` enrichment always wins over a `failed` one, so a failed repeat does not delete good data. If the status is the same, the later `occurred_at` wins. If the times are equal too, the higher `id` wins.
- A `done` enrichment without tags and attributes is allowed. It means that the enricher checked the event and had nothing to add. It also removes the older data of the same enricher.
- If there is no enrichment from an enricher, the Audit gear cannot tell why.
- If the tenant, the audit event ID, or the event time does not match an original event, the enrichment is never shown. Retention deletes it.
- The base type fixes the topic. The partition key is `/subject`.

### 3.2 Component Model

```mermaid
flowchart TB
    A[audit-service-sdk]
    C[Delivery client: Event Broker by default]
    G[Producing gears]
    N[Enrichers: other gears, functions, workflows]
    subgraph Gear[audit-service]
        W[Storage Writer]
        Q[Query Service]
    end
    P[PostgreSQL plugin]
    G -->|record| A
    Q -->|record own audit events| A
    A -->|deliver| C
    A -.->|event types| N
    C -->|raw topic| W
    C -->|raw topic| N
    N -->|enrichment topic| W
    W --> P
    Q --> P
```

#### Audit SDK

- [x] `p1` - **ID**: `cpt-cf-audit-component-sdk`

##### Why this component exists: Audit SDK

Every gear must build audit events in the same way. The SDK makes this simple and safe. Enrichers need the same for enrichments.

##### Responsibility scope: Audit SDK

- Defines the audit event types, plugin traits, and shared data types.
- Builds the actor from `SecurityContext` and checks all common fields, the payload, and the event size. It takes the schema of each event type from the code of the gear once at startup.
- Calculates the audit event ID.
- Gives gears one way to record events, `AuditRecorder`. It works for gears with and without a database. With a database, it owns the outbox, the retries, and the dead-letter table. It sends events from the dead-letter table again if the reason was a missing permission.
- Defines `AuditDeliveryClient`, the trait that a delivery client implements (section 3.3, Pluggable Delivery Client).

##### Responsibility boundaries: Audit SDK

- Does not know where events go. The delivery client does this. The crate contains no code that sends to Event Broker.
- Does not store or search events.
- Does not decide what an enricher adds.

##### Related components (by ID): Audit SDK

- `cpt-cf-audit-component-eb-delivery` — is called by the SDK to deliver events
- `cpt-cf-audit-component-storage-writer` — reads the events and enrichments that are built with the SDK

#### Event Broker Delivery Client

- [x] `p1` - **ID**: `cpt-cf-audit-component-eb-delivery`

##### Why this component exists: Event Broker Delivery Client

It is the default delivery client. It connects the Audit SDK with the Audit gear.

##### Responsibility scope: Event Broker Delivery Client

- Implements `AuditDeliveryClient` with the Event Broker SDK.
- Publishes original events to the raw topic with the service identity of the producing gear.
- Gets `EventBrokerApi` from `ClientHub`. It does not know where Event Broker runs.

##### Responsibility boundaries: Event Broker Delivery Client

- Does not build or change events, and has no outbox of its own.
- Is a separate crate. Only the application binary depends on it, never a producing gear or `audit-service-sdk`.

##### Related components (by ID): Event Broker Delivery Client

- `cpt-cf-audit-component-sdk` — calls it
- `cpt-cf-audit-component-storage-writer` — reads the events that it publishes

#### Storage Writer

- [x] `p1` - **ID**: `cpt-cf-audit-component-storage-writer`

##### Why this component exists: Storage Writer

It moves original events and enrichments to the audit storage.

##### Responsibility scope: Storage Writer

- Reads the raw topic and the enrichment topic of all tenants. The two topics are independent: a problem in one does not stop the other.
- Saves each event with the storage plugin. After that, it saves the reading position with the position store of the Event Broker SDK.
- `p2`: Reads and saves events in batches of up to 100 events, or after 1 second (`cpt-cf-audit-constraint-broker-limits`).
- If the plugin rejects an event or enrichment, skips it, writes an error log, and continues with the next one.
- The daily retention job runs beside it in the same instance of the gear. It starts after the settings are recorded (section 3.8).

##### Responsibility boundaries: Storage Writer

- Does not contain database-specific code for audit events.
- Does not run or call enrichers.

##### Related components (by ID): Storage Writer

- `cpt-cf-audit-component-sdk` — uses its event types
- `cpt-cf-audit-component-postgres-plugin` — calls it to save and delete events

#### Query Service

- [x] `p1` - **ID**: `cpt-cf-audit-component-query-service`

##### Why this component exists: Query Service

It gives safe access to stored events.

##### Responsibility scope: Query Service

- Provides the REST API.
- Checks permissions, filter fields, and page size.
- Hides actors from outside, and with `p2` also personal data.
- Refuses a caller who sends more requests in a minute than `requests_per_minute` (section 3.3).
- Records an audit event for every request within this limit.
- `p2`: Checks capability queries against the capability schema.
- Checks every event returned by a plugin against the access filter again. If one event is outside the filter, the whole request fails and an alert is raised.

##### Responsibility boundaries: Query Service

- Does not translate filters to a database query. The plugin does this.

##### Related components (by ID): Query Service

- `cpt-cf-audit-component-postgres-plugin` — calls it to search and read events
- `cpt-cf-audit-component-sdk` — builds the events about access to audit data with it

#### PostgreSQL Plugin

- [x] `p1` - **ID**: `cpt-cf-audit-component-postgres-plugin`

##### Why this component exists: PostgreSQL Plugin

It is the default audit storage.

##### Responsibility scope: PostgreSQL Plugin

- Implements the storage plugin interface for PostgreSQL.
- Owns its database connection, tables, partitions, indexes, and migrations.
- Shares the code for rows, filters, and search with the SQLite plugin, in the crate `audit-storage-sql`. Only partitions and the time limit of a statement are its own.

##### Responsibility boundaries: PostgreSQL Plugin

- Does not check permissions itself. It must apply the access filter that it receives.
- Offers no extra search capability in the first version.

##### Related components (by ID): PostgreSQL Plugin

- `cpt-cf-audit-component-storage-writer` — is called by it
- `cpt-cf-audit-component-query-service` — is called by it

### 3.3 API Contracts

#### Sending Audit Events

- [x] `p1` - **ID**: `cpt-cf-audit-interface-sending`

- **Contracts**: `cpt-cf-audit-contract-event`
- **Technology**: Audit SDK or Event Broker REST API

A Rust gear always uses the Audit SDK. A program that cannot use the SDK sends a direct POST request. With the default delivery client, both lead to the raw topic, and the Audit gear treats the events in the same way.

| Way | Who uses it | How it works | When it is a success |
|-----|-------------|--------------|----------------------|
| Audit SDK, `record_in_tx` | A Rust gear with a database | Writes the event to the outbox table of the gear, in the same transaction as the business change. The SDK gives it to the delivery client later and repeats after a failure | The transaction is committed |
| Audit SDK, `record`, gear with a database | A Rust gear, for an event without a business change | Writes the event to the same outbox table, in a short transaction of its own. The rest is the same as above | The event is saved in the outbox |
| Audit SDK, `record`, gear without a database | A Rust gear without a database | Gives the event to the delivery client at once. It does not repeat after a failure | The delivery client reports that the event is durably saved |
| Direct POST | A program in another language, a serverless function, a workflow | `POST /event-broker/v1/events` with the event as JSON | The answer is `202`, `201`, or `200` |

**Who decides what**

| Question | Who decides | How |
|----------|-------------|-----|
| Is there an outbox? | The gear, once at startup | It creates the recorder with its database, or without one |
| Does the event belong to a business change? | The gear, in each call | Yes: `record_in_tx`. No: `record` |

**One SDK, with or without a database**

| | Gear with a database | Gear without a database |
|---|---|---|
| `record_in_tx` | The event and the change are saved together, or neither is saved | Not possible, because there is no transaction. Returns an error and writes nothing |
| `record` | The event is saved in the outbox | The event is sent at once |
| Event Broker is down | The gear does not notice. The event waits in the outbox, and the SDK repeats | `record` returns an error, and the gear must handle it |
| The delivery client answers `Rejected`: the event can never be accepted | The event goes to the dead-letter table and stays there until the operator decides. An alert is raised | `record` returns an error |
| The delivery client answers `Denied`: a permission is missing, or the system does not know the event type yet | The event goes to the dead-letter table, so it does not stop the next events. An alert is raised. The SDK sends it again every 10 minutes until it is accepted. One run takes at most 5 minutes, and the next run continues behind the last event of the run before | `record` returns an error |

- With a database, `prepare` also works when the service identity of the gear is not available, for example during an outage of the identity provider. The SDK then uses the last known identity to find out if the gear itself is the actor. If there was none since the start, `actor.kind` of such an action is the kind of its subject type, for example `service`, and not `system`. The delivery needs the current identity and waits in the outbox. Without a database, `prepare` returns an error.
- With a database, every event goes through the outbox. `record` saves it separately from any business transaction. So a gear can record a denied or failed action, and the event stays also when the business transaction is rolled back.
- If the database is down, `record` returns an error. It does not try to send the event directly, so that there is only one way to understand a success.
- The gear says at startup which case it is: `with_database` or `without_database`. The SDK does not guess. If a gear forgot its database, it would lose the outbox, and nobody would notice until Event Broker is down.
- For the same reason, `record_in_tx` and `record` are two calls. If a gear forgot the transaction, the event could be saved for a change that is rolled back later.

**What the SDK uses from Event Broker**

Event Broker already supports both cases, but with two different types: `OutboxProducer` needs a database, and `DirectProducer` does not. The Audit SDK gives gears one type for both. It is a thin layer on parts that exist today:

| Part | Comes from |
|------|------------|
| Outbox: table, retries, dead-letter table | `toolkit-db`. `OutboxProducer` of Event Broker uses the same library |
| Publishing to Event Broker | `EventBrokerApi`, called by the default delivery client |
| Actor, common fields, checks, one type for both cases | New in `audit-service-sdk` |

The SDK does not use `OutboxProducer` itself. Then every gear would depend on Event Broker, and a vendor could not replace the delivery client ([ADR 0005](./ADR/0005-cpt-cf-audit-adr-pluggable-delivery.md)).

**Where Event Broker runs is not a question for the Audit SDK**

Event Broker can run in the same process as the gear or in its own process. `EventBrokerApi` and ToolKit hide this from every caller, also from the delivery client. The delivery client takes `EventBrokerApi` from `ClientHub` and publishes. The Audit SDK has no setting and no code for this choice.

Example of a direct POST request. The body is the original event from section 3.1.

```http
POST /event-broker/v1/events
Authorization: Bearer <token of the service>
Content-Type: application/json

{
  "id": "6f0c2f0e-6a55-4d0b-9d5e-0c7f6f1f2a11",
  "type": "gts.cf.core.events.event.v1~cf.core.audit.event.v1~cf.core.settings.setting_changed.v1~",
  "occurred_at": "2026-12-22T10:15:30Z",
  ...
}
```

Rules for a direct POST request:

- The request does not name the topic. Event Broker finds it by the event type, because every audit event type belongs to the raw topic.
- The sender needs the permission `produce` on the event type. If the affected tenant is behind a barrier, it also needs `produce_ignore_barrier`.
- `202` means that Event Broker has durably saved the event. The event becomes searchable a few seconds later.
- If there is no answer, or the answer is `503`, the sender repeats the request with the same `id`, `occurred_at`, and content. The Audit gear then stores the event only once. A new `id` would create a second event.
- An answer `400`, `403`, `404`, `413`, or `422` means that the event is wrong or not allowed. Repeating the same request does not help.
- It works only in an installation with Event Broker. The pluggable delivery client does not change it.
- Event Broker cannot compare two fields of an event. It therefore accepts a path that does not end with the affected tenant, and `denied_by` with an outcome that is not `denied`. The Audit gear stores such an event without a change, but the wrong field counts as `null` in every search and answer. With a wrong path, `subject_self_managed_id` is ignored too. The SDK never builds such an event.

Rules for all ways:

- To save a business change and its event together, a gear must use `record_in_tx`. With `record` or a POST request, a crash between the change and the event can lose the event.
- After a business transaction is rolled back, the gear sends an event about the failure separately.
- If sending fails, the gear decides what to do. For sensitive actions, the gear should stop the action.

#### Pluggable Delivery Client

- [x] `p1` - **ID**: `cpt-cf-audit-interface-delivery-client`

- **Realizes**: `cpt-cf-audit-interface-delivery`
- **Contracts**: `cpt-cf-audit-contract-event`
- **Technology**: Rust trait in `audit-service-sdk`, found through `ClientHub`

An application builder must be able to use the platform gears without Event Broker as the audit transport. For example, two vendors use the same Settings Service, which records its changes with the Audit SDK:

- Vendor A builds its application with the Event Broker delivery client. The events go to the Audit gear.
- Vendor B builds its application with its own delivery client. The events go to the audit system that this vendor already has.

The source code and the `Cargo.toml` of Settings Service are the same in both applications.

**Two parts of the SDK**

| Part | Who implements it | Can be replaced |
|------|-------------------|-----------------|
| `AuditRecorder`: builds and checks events, writes the outbox, repeats after failures | `audit-service-sdk`, once | No |
| `AuditDeliveryClient`: takes finished events and saves them durably somewhere | The default client, or a vendor | Yes |

This is a sketch, not the final signatures:

```rust
// Used by gears. The same in every application.
impl AuditRecorder {
    // Called once at startup. The settings contain the gear name and its service identity.
    pub async fn with_database(settings: RecorderSettings, db: Db) -> Result<Self, RecorderError>;
    pub fn without_database(settings: RecorderSettings) -> Result<Self, RecorderError>;

    // Called before the transaction. Adds the actor and the tenant path, and checks the event.
    pub async fn prepare(&self, ctx: &SecurityContext, event: NewAuditEvent)
        -> Result<PreparedAuditEvent, CanonicalError>;

    pub async fn record_in_tx(&self, tx: &impl DBRunner, event: &PreparedAuditEvent)
        -> Result<Wake, CanonicalError>;

    // Saves several prepared events in one transaction: all of them or none.
    pub async fn record_all(&self, events: &[PreparedAuditEvent]) -> Result<(), CanonicalError>;

    // Without a business change. Calls `prepare` itself.
    pub async fn record(&self, ctx: &SecurityContext, event: NewAuditEvent)
        -> Result<(), CanonicalError>;
}

// Implemented by a delivery client.
#[async_trait]
pub trait AuditDeliveryClient: Send + Sync {
    /// Returns one result for each event: `Accepted`, or `Rejected` or `Denied` with a reason.
    /// An error means a temporary problem with the whole batch.
    async fn deliver(&self, ctx: &SecurityContext, events: &[AuditEvent])
        -> Result<Vec<DeliveryResult>, CanonicalError>;
}
```

In `prepare` and `record`, `ctx` is the caller, and the SDK builds the actor from it. In `deliver`, `ctx` is always the service identity of the producing gear, because the outbox is sent later, without the caller.

`prepare` can ask Tenant Resolver, so it must not run inside the transaction. A prepared event cannot be changed. The gear sets the outcome before `prepare`, so an event about a failure is prepared separately.

The outbox is not a part of the delivery client for two reasons:

- The outbox table is in the database of the producing gear, so a gear with a database must include its migrations. If each delivery client had its own tables, the gear would depend on the client. With one outbox in the SDK, built on `toolkit-db`, the migrations are the same in every application.
- `cpt-cf-audit-fr-record-with-change` is then guaranteed by the SDK, and a vendor cannot break it by mistake.

**Rules for a delivery client**

- It reports `Accepted` only after the event is durably saved.
- It can get the same event again after a crash or a timeout. The audit event ID stays the same, and the client or the system behind it must remove duplicates.
- It does not change the event. If its audit system needs another format, it converts a copy.
- `Rejected` is only for an event that can never be accepted. The SDK moves it to the dead-letter table. A temporary problem is an error, and the SDK tries again.
- `Denied` is for a correct event that the system cannot accept now: a permission is missing, or the system does not know the event type yet. The SDK sends it again later. The default client uses it when Event Broker refuses the identity or the permission of the sender, and for an unknown event type or topic later than 5 minutes after the start (section 4.2).
- It is used only for original events. Enrichers work with the topics of Event Broker directly.

A shared test suite checks these rules. Every delivery client must pass it.

**How the client is selected**

The choice is made when the application is built, and `ClientHub` connects the parts at startup:

1. A delivery client is a separate crate with a small ToolKit gear. The application links exactly one, with a dependency and a line in `registered_gears.rs`. A Cargo feature can select it.
2. In `init`, this gear registers its implementation in `ClientHub` as `dyn AuditDeliveryClient`, without a scope. It belongs to the system gear group, so it is ready before the application gears start.
3. `AuditRecorder` gets the client from `ClientHub` in `post_init` of the producing gear, when all gears of its group have finished `init`.
4. If there is no client, startup fails with a clear error. Audit events must not disappear silently. An application that wants no audit must link a client that says so in its name and writes a warning at startup.
5. If there are two clients, startup fails too. `ClientHub` itself replaces the first registration without an error, so delivery clients register with a helper function of `audit-service-sdk` that checks this.

If gears run in several processes, each process with a producing gear links its own delivery client.

**Who registers the base event type**

All audit event types are built on the base event type of Event Broker. The `event-broker` gear publishes it. In an application without this gear:

- If Types Registry runs in the same process, nothing has to be done. It finds the type in the crate `event-broker-sdk`.
- If Types Registry runs in its own process, the gear of the delivery client publishes the type from `event-broker-sdk`.
- Types Registry accepts only one publisher for a type. If the `event-broker` gear is added later, the type must first move to it. Types Registry has no operation for this today.

The rejected options are in [ADR 0005](./ADR/0005-cpt-cf-audit-adr-pluggable-delivery.md).

**What changes with another delivery client**

- The Audit gear gets no events from it, unless the client also sends them to the raw topic. Without this, the storage, search, and enrichment of this document do not apply, and the application does not need the Audit gear.
- The vendor is responsible for storage, retention, access control, and immutability in its own system.
- The delivery client and all gears must use the same compatible version of `audit-service-sdk`. With two copies of the crate in one binary, `ClientHub` does not find the client (versioning ADR 0006).

**Open points**

- If Event Broker runs in its own process, something must register a remote `EventBrokerApi` in `ClientHub` for its callers. The REST client `RestBroker` exists, but today only the command line tool of Event Broker uses it. This is a task for Event Broker, not for the Audit SDK.
- The default client calls `EventBrokerApi` in the stateless mode. `OutboxProducer` does not fit, because it has an outbox of its own. `DirectProducer` does not fit well either: it sends one event after another for each topic, only 64 calls can wait by default, and all audit events use one topic. Event Broker does not remove duplicates in the stateless mode, but the Audit gear does this with the audit event ID. This is decided. The load test for the throughput target (`p2`) must confirm that it is fast enough.

#### REST API

- [x] `p1` - **ID**: `cpt-cf-audit-interface-rest`

- **Realizes**: `cpt-cf-audit-interface-rest-api`
- **Technology**: REST. `OperationBuilder` generates the OpenAPI description
- **Location**: `gears/audit-service/audit-service`

**Endpoints Overview**:

| Method | Path | Description | Stability |
|--------|------|-------------|-----------|
| `GET` | `/audit/v1/events` | Search by common fields | unstable |
| `GET` | `/audit/v1/events/{id}` | Get one event | unstable |
| `GET` | `/audit/v1/search-capabilities` | List capabilities of the active plugin (`p2`) | unstable |
| `POST` | `/audit/v1/events/search` | Search with a plugin capability (`p2`) | unstable |
| `POST` | `/audit/v1/deletions` | Delete the events of one tenant, single events, or the events about one person (`p2`) | unstable |

Both event lists use platform cursor pages. The default page has 50 items, and the maximum is 200. A larger `limit` counts as 200.

**Permissions**:

| Operation | Caller | Permission | Tenant scope |
|-----------|--------|------------|--------------|
| Search and get events | Auditor | `read` on `gts.cf.core.audit.record.v1~` | Affected tenants that AuthZ Resolver allows |
| See personal data: people in the common fields, and marked payload fields (`p2`) | Auditor | `read_personal_data` on `gts.cf.core.audit.record.v1~`, together with `read` | Affected tenants that AuthZ Resolver allows |
| Read events behind the barrier of a self-managed tenant | Auditor | `read_ignore_barrier` on `gts.cf.core.audit.record.v1~`, together with `read`. The operator must also set `allow_ignore_barriers` | Affected tenants that AuthZ Resolver allows for both permissions |
| Read events of a deleted tenant | Administrator of the root tenant | `read_deleted_tenant` on `gts.cf.core.audit.record.v1~`, together with `read`. The operator must also set `allow_deleted_tenants` | One tenant that no longer exists |
| List capabilities (`p2`) | Auditor | `read` on `gts.cf.core.audit.record.v1~` | No tenant data in the answer |
| Delete selected events (`p2`) | Platform operator | `delete` on `gts.cf.core.audit.record.v1~` | Tenants that AuthZ Resolver allows |
| Publish original events | Service identity of the gear | `produce` and `produce_ignore_barrier` on its event types | Tenants that the gear can write to, also behind barriers |
| Read the raw topic, publish enrichments | Service identity of the enricher | `consume` on the raw topic, `produce` on its own enricher type. For tenants behind barriers also `consume_ignore_barrier` and `produce_ignore_barrier` | Tenants that the operator allows |
| Read both topics | Service identity of the Audit gear | `consume` and `consume_ignore_barrier` on both topics | All tenants |

A gear without `produce_ignore_barrier` gets the answer 403 for every event about a self-managed tenant below it, and the event waits in the dead-letter table. The operator must therefore give both permissions to every producing gear, and also to the Audit gear for its own events. An enricher without the permissions for barriers never sees the events of self-managed tenants.

In `p1`, `read` shows everything, also personal data. The operator must give it only to people who may see this data. With `p2`, a tenant administrator normally gets both `read` and `read_personal_data`. With `read` alone, the reader then sees what happened, but not who did it, and cannot search by a user.

The access filter can use the affected tenant (`owner_tenant_id`), the actor ID (`actor_id`), and the event type (`event_type`). A filter with any other field is not supported, so the request is denied. The same applies to an answer without any condition, and to a condition with another operator than `eq` or `in`.

#### Access and Visibility

**Self-managed tenants**

A self-managed tenant creates a barrier between itself and its parents. The [tenant model](../../../docs/arch/authorization/TENANT_MODEL.md) lets each gear decide if barriers apply to its data. For audit events, they apply by default:

- Query Service sends `barrier_mode: respect` to AuthZ Resolver. The access filter then contains no tenant behind a barrier.
- The parameter `barrier_mode=ignore` of both searches and of the read of one event asks for events behind barriers too. The operator must set `allow_ignore_barriers` to `true`, and AuthZ Resolver must allow both `read_ignore_barrier` and `read` with `barrier_mode: ignore`. If not, the answer is `permission_denied`, and not a smaller result.
- `allow_ignore_barriers` is `false` by default, because not every plugin of AuthZ Resolver has a policy for each action. `tr-authz-plugin` allows every action, so every reader of a parent tenant could read the events of a self-managed tenant.
- The barriers of today decide, not the barriers at the time of the action. If a tenant becomes self-managed, its parent loses the old events too. If the tenant becomes managed again, the parent can read all its events, also from the self-managed time.
- Account Management audits this change, not the Audit gear. It should record one event for the tenant and one for its parent, because the parent can lose access to the first one.
- The audit event about the read contains the used `barrier_mode`. The tenants behind the barrier get an event too (see Events about access to audit data).
- A barrier works only from above. A self-managed tenant sees its own events and the events of the tenants below it, up to the next barrier. This includes actions of its parents in these tenants.

**Deleted tenants**

Account Management removes a deleted tenant from the tree, by default after 90 days. AuthZ Resolver then no longer knows this tenant, so no access filter contains it. The events stay in the storage until the end of the retention period. The parameter `deleted_tenant=<tenant ID>` of both searches and of the read of one event gives access to them:

1. The operator has set `allow_deleted_tenants` to `true`, the home tenant of the caller is the root tenant, and AuthZ Resolver allows `read_deleted_tenant`. The request to AuthZ Resolver contains the ID of the removed tenant as `owner_tenant_id`, so a policy can depend on it. If not, the answer is `permission_denied`.
2. Query Service asks Tenant Resolver for the tenant. If the tenant still exists, the answer is `invalid_argument`, because the normal rules apply to it. If Tenant Resolver is not available, the answer is `service_unavailable`.
3. The access filter then contains exactly this one tenant.
4. With `barrier_mode=ignore`, the conditions for self-managed tenants must be met too. No copy of the access event is recorded then, because a deleted tenant is not behind a barrier, and nobody there can read a copy.

- Before the removal, a soft-deleted tenant is still in the tree, and the normal rules apply.
- The barrier of a self-managed tenant is gone together with the tenant. The operator must give this permission with care.
- `allow_deleted_tenants` is `false` by default, because not every plugin of AuthZ Resolver has a policy for each action. `tr-authz-plugin` allows every action, so every user of the root tenant could read these events.
- The administrator must know the ID of the removed tenant. The Audit gear has no list of removed tenants.

**Own actions of a former parent (`p3`)**

After a move or a new barrier, the former parent cannot read any event of the tenant, not even about actions of its own people. For `cpt-cf-audit-fr-former-parent`, the access filter must also select events by the tenant of the actor, and only up to the time when the access ended. AuthZ Resolver and the storage plugin interface do not support this today. The details need a separate design. Until then, a parent that needs these events must read them before the move or the new barrier.

**Events about access to audit data**

Query Service records an event of the type `cf.core.audit.access.v1` for every request, also for a refused one. The only exception is a request above the request limit (see below). Every page of a search is a request. The event is saved before the answer is sent.

| Field | Value |
|-------|-------|
| `subject_tenant` | Home tenant of the reader |
| `subject`, `subject_type` | Read of one event: the audit event ID and `gts.cf.core.audit.record.v1~`. Search, or a read with an ID that is not a UUID: a new ID and `gts.cf.core.audit.query.v1~`. Reading of new events: the session ID and the same type |
| `action` | `audit.get`, `audit.search`, or `audit.read_new` |
| `outcome` | `success`, `denied`, or `failure`. An event that is not found is a `failure` with the reason code `not_found` |
| `denied_by` | `actor` if the outcome is `denied`, else `null` |
| `payload` | Filter, capability and its query, sort order, number of returned events, `barrier_mode`, and `deleted_tenant`. The filter and the query can contain user IDs, so with `p2` the event type marks both as personal data. A request that is denied or has a wrong argument is recorded without the filter: the caller chooses this text, and it would make the event of a request that returns nothing large. A filter above 16 KiB or with a control character, and an `$orderby` above 100 bytes, are never recorded |

**Copy for a tenant behind a barrier.** With `barrier_mode=ignore`, Query Service also gets the access filter for `respect` and compares every returned event with it. An event that only `ignore` allows is behind a barrier. For each such tenant in the answer, Query Service records one more event with this tenant as `subject_tenant`. It contains the number of returned events, but not the filter. The reader is an actor from outside for this tenant, so `outside_actor_visibility` applies. The event of the reader and all copies are saved in one transaction.

**Request limit.** Every recorded request creates an audit event, so one caller could fill the storage with requests alone. Each instance of the gear therefore counts the requests of each caller in periods of one minute. The setting `requests_per_minute` is the limit (section 3.8). It applies to search and to the read of one event, before any permission check. A request above the limit gets `resource_exhausted` (429) with the quota `requests_per_minute` and the number of seconds to wait. It is not recorded as an audit event, because the events are what the limit protects. The gear raises the alert `too_many_requests` and writes a warning with the tenant of the caller for the first such request of a caller in a minute, and the search metric counts all of them. The limit is for each instance, so with several instances a caller can send more.

**Reading of new events (`p2`).** A client can ask for new events every few seconds. If every request created an event, the next request would always find it, and the reading would never end. One reading is therefore a **session**:

- The first request without a cursor starts a session. The cursor contains the session ID.
- The access event is recorded at the start, and again when the last one of this session is older than 24 hours. The copies for tenants behind a barrier follow the same rule for each tenant.
- The table `audit__read_sessions` (section 3.7) keeps the time of the last event. An unknown session ID, or one of another caller, starts a new session.
- The answer leaves out the access events of its own session, which have the session ID as `subject`. The common search shows them.

**Hidden fields**

The next three rules hide fields from some readers. A field is hidden if one of the rules hides it. The same behavior applies to all of them:

- A hidden field is `null` in the answer, and `hidden_fields` contains its name, for example `actor.id`.
- In every search, common or with a plugin capability, a hidden field counts as `null`. A reader cannot find a value by trying.
- The stored event stays complete. A changed setting works at once, also for old events. Each setting has one value for the whole installation.

**Actors from outside the tenant of the reader**

John works in tenant A, a managed service provider (MSP). He changes a setting in tenant B, a customer below tenant A. Maria is an administrator of tenant B. She must learn that somebody from outside changed her tenant, but not necessarily who it was.

First, Query Service decides if the actor is **inside** or **outside** for this reader. The first rule that matches wins:

| Rule | Result |
|------|--------|
| The home tenant of the reader is the root tenant | Inside |
| The actor and the reader have the same home tenant | Inside |
| The home tenant of the reader is in `subject_tenant_path`, and the tenant of the actor comes after it | Inside |
| The home tenant of the reader is not in `subject_tenant_path`, for example because the affected tenant was moved, or the path is `null`, and the actor is from the affected tenant | Inside |
| `inside_scope` is `self_managed`, and the actor, the affected tenant, and the reader belong to the same self-managed tenant | Inside |
| All other cases | Outside |

- `on_behalf_of` is checked in the same way. If only this person is outside, `origin` is hidden too, but the actor is shown.
- Actors of the kinds `service` and `system` are always inside.
- Settings Service has a similar rule, but it uses the tree of today. After a tenant has moved, the two can give different answers.
- `inside_scope` is `path` by default, and the rule for `self_managed` is then not used. With `self_managed`, the stored `self_managed_id` of the actor and of the affected tenant are compared with the one of the reader today. If one of them is `null` or not known, the rule does not match. The rule only decides who is named, not which events a reader can open.
- Query Service asks Tenant Resolver if the home tenant of the reader is the root tenant, and for the self-managed tenant of the reader. Each instance keeps the answer for 30 seconds for each home tenant, so a change in the tree works for readers up to 30 seconds later. If Tenant Resolver does not answer, the reader counts as not from the root tenant and without a self-managed tenant. The reader then sees fewer actors, never more. Such an answer is not kept. A request with `deleted_tenant` always asks.

Then the setting `outside_actor_visibility` decides what the reader sees of an outside actor:

| Value | What the reader sees | Hidden fields |
|-------|----------------------|---------------|
| `full` | Everything. With `p2`, only what the rule for personal data allows | None |
| `organization` (default) | Kind and tenant of the actor, but not the person | `actor.id`, `actor.client_id`, `on_behalf_of.id`, `origin.ip`, `origin.user_agent`, and the attributes of enrichments |
| `hidden` | Only that the actor is from outside | The same fields, and also `actor.tenant_id`, `on_behalf_of.tenant_id`, and `subject_home_tenant_id` if that tenant is outside |

- For `subject_home_tenant_id`, the same table decides if that tenant is outside. Only the rule for `inside_scope` is not used, because the event has no `self_managed_id` for it.
- The field `outside` of the result lists who is from outside: `actor`, `on_behalf_of`, or both.
- `subject_tenant_path` always starts at the home tenant of the reader. If this tenant is not in the path, only the affected tenant is shown. So a reader never sees the tree above the own tenant.
- Attributes of enrichments are hidden because they can describe the person, for example the location of the IP address.
- A person can do something with the own account, for example change a role. Then `subject` is the same ID as `actor.id` or `on_behalf_of.id`. If this ID is hidden, `subject`, `subject_label`, and `subject_home_tenant_id` are hidden too. For a person, `subject_label` should be `null`, but a gear can put the name there by mistake. Upper and lower case and the hyphens of the UUID make no difference.
- A gear must not put the identity of the actor into the payload or the tags, because they stay visible.
- To learn who it was, the reader gives the audit event ID to the other organization. An administrator there sees the actor in the same event, but only if this administrator can still read the events of the affected tenant. If not, the other organization must find the person in its own records.

**Personal data (`p2`)**

Query Service asks AuthZ Resolver a second time, for the permission `read_personal_data`. The answer is a second access filter. In every event that does not match it, the personal data in the common fields and all fields with the class `pii` (section 3.1) are hidden, with the exceptions for services in section 3.1. The attributes of enrichments are hidden too, because they can describe the actor or the subject. They stay visible only if a `service` or `system` works for itself **and** `subject` is not hidden. If AuthZ Resolver is not available, the request is denied.

**Payload of events from before a move (`p2`)**

With `payload_before_move=hidden`, an administrator of a new parent does not see `payload`, `subject_label`, and the attributes of enrichments in old events. The default is `visible`.

- Query Service hides them if the home tenant of the reader is not in `subject_tenant_path`, or if the path is `null`. Readers from the affected tenant and from the root tenant always see them.
- This also affects a reader who can read the tenant only through a special policy.

**Names of tenants and people**

The field `tenant_names` of the result contains the current name for each tenant ID that is visible in the event.

- Query Service hides fields first. Then it asks Tenant Resolver once for all tenants on the page.
- The name of an organization from outside is left out, unless `outside_organization_name` is `true`.
- A tenant without a name is left out too, for example a deleted one. A failed lookup never fails the search.

The Audit gear does not look up the names of people. Account Management sends audit events, so the Audit gear must not depend on it. A platform can choose one of these ways:

| Way | How it works | Names are stored |
|-----|--------------|------------------|
| Client | The client asks Account Management for the visible IDs, with its own permission. If auditors may not list users, the backend of the application does it | No |
| Name enricher (optional, not part of the Audit gear) | It reads the raw topic, asks Account Management for the names, and adds the attributes `actor_name` and `on_behalf_of_name` | Yes, with every event |

- The name enricher needs the normal permissions of an enricher and the permission to read users. The Audit gear needs neither.
- Attributes are hidden together with the person, by the rules above.
- Do not use the name enricher if identity data must be removed together with a user, because the names stay until the event is deleted.
- The name of a deleted user can no longer be looked up. A gear that deletes users can put the name into the payload of its event and mark it as personal data (`p2`). This is the decision of that gear.

#### Search, Deletion, and Errors

**Search by common fields**

Search uses the platform parameters `$filter`, `$orderby`, `limit`, and `cursor`. `$top` and `$skiptoken` are accepted as other names for `limit` and `cursor`. A request with an unknown parameter, or with the same parameter twice, is refused.

| Field in `$filter` | Operators |
|--------------------|-----------|
| `occurred_at` | `gt`, `ge`, `lt`, `le` |
| `type`, `source`, `subject`, `subject_type`, `subject_tenant` | `eq`, `in` |
| `actor/kind`, `actor/id`, `actor/tenant_id`, `actor/client_id`, `actor/auth_method` | `eq`, `in` |
| `on_behalf_of/kind`, `on_behalf_of/id`, `on_behalf_of/tenant_id` | `eq`, `in` |
| `correlation_id` | `eq`, `in` |
| `origin/kind`, `origin/ip`, `origin/request_id` | `eq`, `in` |
| `origin/user_agent` | `eq`, `in`, `contains` |
| `action` | `eq`, `in`, `startswith` |
| `subject_label` | `eq`, `in`, `contains`. `eq` and `contains` ignore upper and lower case |
| `outcome`, `denied_by`, `reason_code` | `eq`, `in` |
| `tags` | `any` with `eq`. Finds tags of the original event and of enrichments |
| `enrichers` | `any` with `eq`. Finds events with a `done` enrichment of this enricher type |
| `failed_enrichers` | `any` with `eq`. Finds events with a `failed` enrichment of this enricher type |

Fields that can be null also support `eq null` and `ne null`. Conditions can be combined with `and`, `or`, and `not`.

Example: all risky settings that one user changed, in person or through a program, in the whole stored history. An enricher marked them with the tag `risk:high`. The request is shown without URL encoding.

```http
GET /audit/v1/events
    ?$filter=(actor/id eq 22222222-2222-4222-8222-222222222222
              or on_behalf_of/id eq 22222222-2222-4222-8222-222222222222)
             and action eq 'setting.update'
             and tags/any(t: t eq 'risk:high')
    &$orderby=occurred_at desc
    &limit=50
Authorization: Bearer <token of the user>
```

To search only one week, the client adds a time range to the filter:

```text
and occurred_at ge 2026-12-15T00:00:00Z and occurred_at lt 2026-12-22T00:00:00Z
```

Rules:

- The time range is optional, and there is no maximum. Without it, the search covers all stored events. A time range makes a search faster if it is at the top level of the filter and joined with `and`.
- The plugin searches in the order of `$orderby`, one time period after another, and stops when the page is full.
- A search request has a time limit. The plugin checks it after each time period. If the database needs too long for one period, the plugin reads this period in smaller parts. If the limit is reached, the answer contains the events that were found so far, even none, and `next_cursor`. The client continues with this cursor. The search is complete only when `next_cursor` is `null`. The order by `stored_at` is different (see Read new events).
- `$orderby` accepts only `occurred_at asc` and `occurred_at desc`, and with `p2` also `stored_at asc` (see Read new events). Upper and lower case do not matter, and `occurred_at` alone means `asc`. Without `$orderby`, the order is `desc`. Events with the same time are sorted by ID.
- Tags from enrichers appear later than the event. A repeated search can therefore return more events. The API description must say this.
- `toolkit-odata` parses `any` with every condition inside. The Audit gear accepts it only with one `eq`, for `tags`, `enrichers`, and `failed_enrichers`.
- `$filter` has at most 16 KiB, 2000 nodes, and 200 levels, and no control characters.
- A cursor works only with the same filter, order, `barrier_mode`, and `deleted_tenant` as the request that returned it.

**Result format**

Each result has the audit event ID, the time when the event was stored, the relation of the actor to the affected tenant, who is from outside for this reader, the names of hidden fields, the current names of tenants, the original event, and a list of enrichments. The event is the same as the stored one, except for hidden fields and for the `self_managed_id` fields, which are never returned (section 3.1). Each enrichment shows the enricher type, its creation time, its status, its reason code, its tags, and its attributes.

```json
{
  "items": [
    {
      "id": "efbf5f00-f856-57b6-90b5-9836223d9dd5",
      "stored_at": "2026-12-22T10:15:31Z",
      "actor_relation": "same_tenant",
      "outside": [],
      "hidden_fields": [],
      "tenant_names": { "11111111-1111-4111-8111-111111111111": "Contoso" },
      "event": { "...": "the original event from section 3.1" },
      "enrichments": [
        {
          "enricher": "gts.cf.core.events.event.v1~cf.core.audit.enrichment.v1~acme.security.risk.score.v1~",
          "created_at": "2026-12-22T10:15:31Z",
          "status": "done",
          "reason_code": null,
          "tags": ["risk:high"],
          "attributes": { "score": "87" }
        },
        {
          "enricher": "gts.cf.core.events.event.v1~cf.core.audit.enrichment.v1~acme.network.ip.location.v1~",
          "created_at": "2026-12-22T10:15:40Z",
          "status": "failed",
          "reason_code": "address_db_unavailable",
          "tags": [],
          "attributes": {}
        }
      ]
    }
  ],
  "page_info": { "next_cursor": "...", "prev_cursor": null, "limit": 50 }
}
```

`stored_at` is the time when the storage plugin saved the event for the first time. A duplicate does not change it. It is not a part of the original event, because the sender does not know it. `occurred_at` is only what the sender says. If the two times are far apart, the event was delayed, or the clock of the sender is wrong. `stored_at` cannot be used in `$filter` or `$orderby`, except to read new events (`p2`, see below).

`actor_relation` says where the actor came from at the time of the action. It is calculated from the stored path, not from the tree of today:

| Value | Meaning |
|-------|---------|
| `same_tenant` | The actor is from the affected tenant |
| `above` | The tenant of the actor was above the affected tenant, for example its parent |
| `other` | The tenant of the actor was in another place of the tree |
| `unknown` | The path or the tenant of the actor is `null`, or the tenant of the actor is hidden from the reader |

**Read new events (`p2`)**

A client that copies events to another system uses the common search with `$orderby=stored_at asc`. For the first request, it can add `stored_at ge <time>` to the filter. Then it saves `next_cursor` and continues with it later.

- In this order, the answer always contains `next_cursor`, also when there are no new events. The client then waits and asks again with the same cursor.
- An event becomes visible in this order only when no event with an earlier `stored_at` can still appear. If not, a client could miss an event of a slow transaction. The newest events are therefore about one minute late.
- How a plugin guarantees this is its own decision. The PostgreSQL plugin takes `stored_at` from the clock of the database at the start of the transaction, aborts a write transaction after 30 seconds, and returns only events that are at least 60 seconds old.
- Enrichments that arrive after the event was read do not return the event again.
- Access filter, hidden fields, and the time limit are the same as in the common search.
- The events about this reading itself are left out (see Events about access to audit data).

**Search with a plugin capability**

The request body has these fields:

| Field | Meaning |
|-------|---------|
| `capability` | GTS ID of the capability |
| `query` | JSON object that matches the schema of the capability. Maximum 16 KiB |
| `filter` | Same syntax and rules as `$filter`. The time range is optional. Maximum 16 KiB, so the access event stays below its size limit. The same maximum applies to `$filter` |
| `limit`, `cursor` | Same as in the common search |
| `barrier_mode`, `deleted_tenant` | Same as in the common search |

An event must match both `filter` and `query`. The answer has the same format as the common search.

**Delete selected events (`p2`)**

The request names a tenant, a list of audit event IDs, or a person, and a reason. This is a first sketch. The details are decided before the implementation.

- The Audit gear saves the request in its own database and deletes the events in the background, because a tenant can have many events. A repeated run gives the same result.
- The tenant can already be removed from the tree. The caller then also needs `read_deleted_tenant`, and Query Service checks the tenant as described in Deleted tenants.
- A selected tenant means only this tenant (`subject_tenant`), not the tenants below it. Events in other tenants that were caused by users of this tenant stay.
- Copies can still wait in an outbox or in the topics. The gear therefore keeps the request and does not store a matching event that arrives later. The copies in the topics disappear after 30 days, and the copies in backups are the job of the operator.
- The gear records the start and the result of the deletion as audit events of the root tenant, so the deletion of a tenant does not delete them. They contain the tenant ID or the event IDs, the reason, and the number of deleted events, but no deleted data.
- If the start cannot be recorded, nothing is deleted.
- The root tenant cannot be selected as a whole.

A person is selected by the user ID, if `person_deletion` is `enabled`. The default is `disabled`.

- The gear deletes the events with this ID in `actor.id`, `on_behalf_of.id`, or `subject`, in the tenants that the access filter of the caller allows, and only events from before the request.
- Audit events about deletions are never deleted, so the proof stays.
- A person who is only mentioned in a payload is not found.

**Errors**

All errors use the platform `Problem` format.

| Situation | Error category | HTTP status |
|-----------|----------------|-------------|
| Wrong filter, order, `limit`, or cursor, an unknown or repeated parameter, an event ID that is not a UUID, a query that does not match the schema, or `deleted_tenant` names a tenant that still exists | `invalid_argument` | 400 |
| A deletion names a person, but `person_deletion` is `disabled` | `failed_precondition` | 400 |
| The caller has no permission for the operation, for `barrier_mode=ignore`, or for `deleted_tenant` | `permission_denied` | 403 |
| The event does not exist or is not visible to the caller | `not_found` | 404 |
| The caller sent more requests in a minute than `requests_per_minute` | `resource_exhausted` | 429 |
| A stored event cannot be read, the storage returned an event outside the access filter, or the access event is wrong. All three need an operator or a fix | `internal` | 500 |
| The active plugin does not have this capability (`p2`) | `unimplemented` | 501 |
| The storage, the permission check, or Tenant Resolver (only for `deleted_tenant`) is not available, the storage does not answer in time, the access event cannot be saved, or the settings are not recorded yet | `service_unavailable` | 503 |

#### Storage Plugin Interface

- [x] `p1` - **ID**: `cpt-cf-audit-interface-storage-spi`

- **Realizes**: `cpt-cf-audit-interface-storage-plugin`
- **Technology**: Rust trait, found through `ClientHub`

| Operation | Rules |
|-----------|-------|
| Append original events | Sets `stored_at` when it saves a new event. Returns a result for each event: `stored`, `duplicate`, or `rejected` with a reason. A temporary problem is an error for the whole batch |
| Add enrichments | Returns a result for each enrichment: `stored`, `outdated` if the stored one is the same or wins by the rules in section 3.1, or `rejected` with a reason. Works also when the original event is not stored yet |
| Get one event | Receives the audit event ID and the access filter. Returns the complete event. The Query Service hides fields |
| Search | Receives the parsed filter, sort order, page, access filter, time limit, home tenant and self-managed tenant of the reader, and all settings that hide fields. With `p2`, also the access filter for personal data and the marked fields of each event type. The filter can have no time range. A field that is hidden from the reader counts as `null` in the filter (section 3.3). Returns complete events. With `p2`, it also supports the order by `stored_at` and its guarantee (section 3.3) |
| List capabilities | Returns the GTS IDs of the capabilities |
| Search with a capability (`p2`) | Receives the same data as Search, plus the capability and its query. A field that is marked as personal data counts as `null` in the query if the event does not match the access filter for personal data |
| Delete selected events (`p2`) | Receives a tenant ID, or a list of audit event IDs or a user ID with a latest event time, both with the access filter. Deletes these events and their enrichments and tags. Can delete less than asked and continue in the next call. Returns the number of deleted events |
| Delete old events | Receives a date, and with `p2` also a list of tenants with their own dates. Deletes only events older than this date, and enrichments whose original event is older than this date. Can delete less than asked and finish on a later day |

An event is a duplicate if the audit event ID is the same and the original event is equal. If the original event is different, the plugin returns `rejected`. The comparison ignores fields that Event Broker adds, such as `partition` and `sequence`. It uses canonical JSON (RFC 8785) and writes `occurred_at` as for the audit event ID, so a different order of fields or a different time format is not a difference.

A shared test suite checks all these rules. Every plugin must pass it.

#### Audit SDK and Event Contract

- [x] `p1` - **ID**: `cpt-cf-audit-interface-client-sdk`

- **Realizes**: `cpt-cf-audit-interface-sdk`
- **Contracts**: `cpt-cf-audit-contract-event`, `cpt-cf-audit-contract-enrichment`
- **Technology**: Rust crate and GTS event types

A gear registers its event type, builds an event with the SDK, and records it as described in Sending Audit Events. An enricher registers its enricher type, builds an enrichment with the SDK, and publishes it with the producer library of Event Broker or with a POST request. Both formats are described in section 3.1.

An enricher can get the same event twice, so its work must be safe to repeat. An enricher must not wait forever for one bad event. For a temporary problem, it retries a limited number of times. Then it sends a `failed` enrichment and continues with the next event. It marks an original event as done only after the enrichment, `done` or `failed`, is durably saved.

A serverless function, a workflow, or a program in another language does not have to use the Audit SDK. It can use Event Broker directly, with the same event types and the same rules. For this, the calculation of the audit event ID (section 3.1) is part of the public contract.

### 3.4 Internal Dependencies

| Dependency Gear | Interface Used | Purpose |
|-------------------|----------------|----------|
| `event-broker` | `event-broker-sdk` | Raw and enrichment topics. Used by the Audit gear and the default delivery client, not by producing gears. `audit-service-sdk` takes only the base event type from it |
| `types-registry` | `types-registry-sdk` | Plugin discovery. With `p2` also the event types with their marks of personal data, and the capability schemas |
| `authz-resolver` | `authz-resolver-sdk` | Permissions and access filters |
| `tenant-resolver` | `tenant-resolver-sdk` | Path of the affected tenant, used by `audit-service-sdk` in the producing gear. Query Service checks with it that a tenant was deleted, and gets names of tenants and the self-managed tenant of the reader |
| `api-gateway` | REST registration | Publishes the REST API |

**Dependency Rules** (per project conventions):

- No circular dependencies. If one of these gears wants to send audit events, it may depend on `audit-service-sdk`, but not on the `audit-service` gear.
- Producing gears and `audit-service-sdk` do not depend on a delivery client crate.
- Always use SDK modules for inter-gear communication
- `SecurityContext` must be propagated across all in-process calls

### 3.5 External Dependencies

#### Audit Storage Database

The database depends on the active storage plugin. For the first version, it is PostgreSQL.

| Dependency Gear | Interface Used | Purpose |
|-------------------|---------------|---------|
| PostgreSQL plugin | `toolkit-db` | Stores and searches audit events |

Only the plugin connects to this database.

### 3.6 Interactions & Sequences

#### Record, Store, and Enrich

**ID**: `cpt-cf-audit-seq-record`

**Use cases**: `cpt-cf-audit-usecase-record-change`

**Actors**: `cpt-cf-audit-actor-producing-gear`, `cpt-cf-audit-actor-enricher`

```mermaid
sequenceDiagram
    participant G as Producing gear
    participant B as Event Broker
    participant N as Enricher
    participant W as Audit gear (Storage Writer)
    participant P as Audit storage (plugin)
    G->>G: Save change and event in one transaction
    G->>B: Audit SDK delivers the original event (raw topic)
    par Store the event
        W->>B: Read the raw topic
        B-->>W: Original event
        W->>P: Append event
        P-->>W: Result
        W->>W: Save position
    and Enrich the event
        N->>B: Read the raw topic
        B-->>N: Original event
        N->>B: Publish the enrichment (enrichment topic)
        W->>B: Read the enrichment topic
        B-->>W: Enrichment
        W->>P: Add enrichment
        P-->>W: Result
        W->>W: Save position
    end
```

**Description**: The diagram shows a gear that uses `record_in_tx` with the default delivery client. With `record`, the first step contains only the event. A gear without a database and a POST request send the event without the first step. A solid arrow starts at the participant that makes the request. A dashed arrow is the answer. The two parts run at the same time, and either one can finish first. No event is lost if a process stops, because each reader saves its position only after its work is saved.

#### Search Events

**ID**: `cpt-cf-audit-seq-search`

**Use cases**: `cpt-cf-audit-usecase-search`

**Actors**: `cpt-cf-audit-actor-auditor`

```mermaid
sequenceDiagram
    participant U as Auditor
    participant Q as Query Service
    participant Z as AuthZ Resolver
    participant P as Storage plugin
    U->>Q: Search with a filter
    Q->>Q: Check filter fields
    Q->>Z: What can this caller read?
    Z-->>Q: Access filter
    Q->>P: Search with both filters
    P-->>Q: Page of events
    Q->>Q: Check each event against the access filter
    Q->>Q: Hide actors from outside
    Q->>Q: Record the access event
    Q-->>U: Page of events
```

**Description**: "Both filters" are the filter of the user and the access filter. The filter of the user can only reduce the result. It can never show more than the access filter allows.

### 3.7 Database schemas & tables

- [x] `p1` - **ID**: `cpt-cf-audit-db-main`

There are two separate databases:

- **Audit gear database.** Keeps the work state. It can be any database that `toolkit-db` supports.
- **Audit storage.** Keeps the audit events. The storage plugin owns it.

Two libraries add their own tables to the Audit gear database:

- The Audit SDK adds its outbox.
- The Event Broker SDK adds `evbk_consumer_offsets`, the table of its position store `LocalDbOffsetManager`. Storage Writer keeps its reading positions there, for each consumer group, topic, and partition. This store takes the newest value that is written, so a position can go back for a short time when a partition moves to another instance. Storage Writer then reads some events again, and the storage finds the duplicates.

#### Table: audit__consumer_groups

**ID**: `cpt-cf-audit-dbtable-consumer-groups`

**Schema**:

| Column | Type | Description |
|--------|------|-------------|
| `topic_id` | UUID | UUID of the topic GTS ID |
| `group_id` | UUID | Consumer group ID from Event Broker |

**PK**: `topic_id`

**Constraints**: All columns are NOT NULL

**Additional info**: If two instances start at the same time, the first insert wins. The other instance uses the saved group and deletes its own.

#### Table: audit__settings

**ID**: `cpt-cf-audit-dbtable-settings`

Used to find changed settings at startup (section 3.8).

**Schema**:

| Column | Type | Description |
|--------|------|-------------|
| `name` | text, up to 64 characters | Name of the setting |
| `version` | integer | Number of the change of this setting, from 1 |
| `value` | text | The value after the change |
| `recorded_at` | timestamp | Time when the change was recorded |

**PK**: `name`, `version`

**Constraints**: All columns are NOT NULL

**Additional info**: The rows and the audit event are saved in one transaction. If several instances start at the same time, the primary key lets only one of them record the change. The old rows stay, because the retention job needs the periods of the last 7 days.

#### Table: audit__read_sessions

**ID**: `cpt-cf-audit-dbtable-read-sessions`

Used for reading new events (`p2`).

**Schema**:

| Column | Type | Description |
|--------|------|-------------|
| `session_id` | UUID | Session ID from the cursor |
| `tenant_id` | UUID | Tenant that got the access event: the tenant of the reader, or a tenant behind a barrier |
| `reader_id` | UUID | ID of the reader. Another caller cannot use the session |
| `recorded_at` | timestamp | Time of the last access event for this tenant |

**PK**: `session_id`, `tenant_id`

**Constraints**: All columns are NOT NULL

**Additional info**: The row and the access event are saved in one transaction. A row that is older than 30 days is deleted. If the client continues later, a new session starts from the same place.

#### Table: audit_storage__events

**ID**: `cpt-cf-audit-dbtable-postgres-events`

This table belongs to the storage plugin. The PostgreSQL and the SQLite plugin have the same three tables. Partitions, the table `audit_storage__partitions`, and the time limit of a statement exist only in the PostgreSQL plugin. The SQLite plugin keeps all events in one period and deletes old events one by one. It contains original events and is never updated.

**Schema**:

| Column | Type | Description |
|--------|------|-------------|
| `tenant_id` | UUID | Affected tenant |
| `tenant_path` | text | Tenant tree at the time of the action, from the root tenant to the affected tenant, as `/<UUID>/<UUID>/` |
| `occurred_at` | timestamp | Time of the action |
| `id` | UUID | Audit event ID |
| `event_type_id`, `subject_type_id` | UUID | UUIDs of the GTS IDs |
| `source`, `subject` | text | Sending gear and affected object |
| `subject_label` | text | Name of the affected object in lowercase, for the search. The original text is in `record` |
| `subject_self_managed_id`, `actor_self_managed_id`, `on_behalf_of_self_managed_id` | UUID | Nearest self-managed tenants |
| `stored_at` | timestamp | Time when the event was saved for the first time |
| `actor_kind`, `actor_id`, `actor_tenant_id`, `client_id`, `auth_method` | text or UUID | Actor fields |
| `on_behalf_of_kind`, `on_behalf_of_id`, `on_behalf_of_tenant_id` | text or UUID | The user whose rights were used. All three are NULL if there is none |
| `actor_above`, `on_behalf_of_above` | text | Part of `tenant_path` above the tenant of the person. It shows if a reader sees this person as an outsider |
| `correlation_id` | UUID | Connects the events of one bigger change |
| `origin_kind`, `ip`, `user_agent`, `request_id` | text | Origin fields |
| `action`, `outcome`, `denied_by`, `reason_code` | text | Action and result |
| `event_hash` | bytes | SHA-256 of the original event in the canonical form from section 3.3. Used to tell a duplicate from a conflict |
| `record` | text | The complete original event as JSON |

**PK**: `tenant_id`, `occurred_at`, `id`

**Constraints**: Columns are NOT NULL, except for fields that can be null in the event

**Additional info**:

- In PostgreSQL, all three tables of the plugin have one partition for each month of `occurred_at`. With the default retention of 7 years, each table has about 85 partitions. The plugin creates partitions in advance, for 2 months ahead and 120 months back. A default partition takes events with another date. When the plugin later creates the partition of such a month, it moves these events there.
- The plugin is designed for 1 billion events. With 2 KiB for each event, this is about 2 TB, without enrichments and indexes, and about 12 million events for each month.
- Indexes start with `tenant_id` and end with `occurred_at`. They cover `actor_id`, `on_behalf_of_id`, `correlation_id`, `subject`, and `action`. There are two more indexes: on `id`, and on (`occurred_at`, `id`).
- `p2`: Two more indexes, on (`actor_id`, `occurred_at`, `id`) and on (`on_behalf_of_id`, `occurred_at`, `id`), support the search by one actor across many tenants. The plugin reads the events of the actor in time order and keeps those that the access filter allows. The indexes that start with `tenant_id` do not help here, because the plugin would have to read and merge every tenant. The planner of PostgreSQL chooses the index, so the load test must cover both cases: few tenants and many tenants.
- `p2`: An index on (`tenant_id`, `stored_at`, `id`) supports reading new events. The partitions follow `occurred_at`, so this read must look into every partition.
- A search without a time range reads the partitions one by one in the sort order, and stops when the page is full. In each partition it uses an index, if the filter has a condition on an indexed field. Other filters are slower, and the time limit of the search protects the database. PostgreSQL stops a statement that takes more than half of the time that is left, counted with 5 more seconds than the limit. With the default limit, the first statement has 7.5 seconds. The plugin then continues with one day at a time, and after that with one hour. The answer is an error only if not even the first hour can be read.
- `contains` on `subject_label` has no index. The plugin reads the events of the tenant by time, and the time limit applies. The column is in lowercase, so the search ignores upper and lower case.
- The plugin deletes a whole month when all its events are older than the retention date. In the default partition, it deletes single events.
- The table `audit_storage__partitions` lists the months that have a partition. The plugin changes it in the same transaction as the partitions.
- Reads and writes use Secure ORM. Partition management uses SQL in the plugin.

#### Table: audit_storage__enrichments

**ID**: `cpt-cf-audit-dbtable-postgres-enrichments`

This table belongs to the storage plugin.

**Schema**:

| Column | Type | Description |
|--------|------|-------------|
| `tenant_id` | UUID | Affected tenant |
| `occurred_at` | timestamp | Time of the original event |
| `event_id` | UUID | Audit event ID of the original event |
| `enricher_type_id` | UUID | UUID of the enricher type |
| `status` | text | `done` or `failed` |
| `created_at` | timestamp | Time when the enrichment was created |
| `enrichment_id` | UUID | `id` of the enrichment |
| `record` | text | The complete enrichment as JSON |

**PK**: `tenant_id`, `occurred_at`, `event_id`, `enricher_type_id`

**Constraints**: All columns are NOT NULL

**Additional info**: There is no foreign key to the events table, because an enrichment can arrive first. An enrichment that wins by the rules in section 3.1 replaces the row. The plugin deletes the old row and inserts the new one in one transaction, so it needs no `UPDATE`.

#### Table: audit_storage__tags

**ID**: `cpt-cf-audit-dbtable-postgres-tags`

This table belongs to the storage plugin. It makes the search by tag fast.

**Schema**:

| Column | Type | Description |
|--------|------|-------------|
| `tenant_id` | UUID | Affected tenant |
| `occurred_at` | timestamp | Time of the original event |
| `event_id` | UUID | Audit event ID of the original event |
| `added_by` | UUID | UUID of the event type or the enricher type that added the tag |
| `tag` | text | The tag |

**PK**: `tenant_id`, `tag`, `occurred_at`, `event_id`, `added_by`

**Constraints**: All columns are NOT NULL

**Additional info**: The plugin writes the tags in the same transaction as the event or the enrichment. When an enrichment is replaced, only the tags with the same `added_by` are replaced. There is an index on (`tenant_id`, `occurred_at`, `event_id`, `added_by`) for this. Search joins this table with the events table, so tags without an original event are never found.

#### Database Permissions for the Audit Storage

The three tables of the PostgreSQL plugin need only `SELECT`, `INSERT`, and `DELETE`. The plugin never uses `UPDATE`. The operator should not give `UPDATE` and `TRUNCATE` on these tables to the database role of the Audit gear.

This is a recommendation for operations, not a function of the gear:

- The gear does not check the permissions and does not set them.
- Migrations and monthly partitions need the owner of the tables. An owner can give itself every permission, so this work should use a separate role. For this, the plugin needs a setting for a second database connection. Without it, the plugin works with one role, and the recommendation has no real effect.
- The permissions do not protect against a database administrator, and `DELETE` stays possible. Stronger protection is also the job of the operator.
- The rule is only for the audit storage. The database of the Audit gear keeps work state, such as reading positions, and needs `UPDATE`.

### 3.8 Deployment Topology

- [ ] `p2` - **ID**: `cpt-cf-audit-topology-main`

- The application builder links one delivery client into each process with producing gears (section 3.3).
- Every instance of the Audit gear runs all components. Event Broker divides the partitions between instances.
- More instances give more speed, up to 32 instances for each topic.
- Enrichers are not part of the Audit gear and run separately. They are other gears, serverless functions, or workflows.
- The operator can use a separate database for each topic with `backend_routing` in Event Broker. This must be set before the first event is published, because Event Broker cannot move a topic yet.

The operator allows an enricher by giving it the permissions from section 3.3. The Audit gear has no list of enrichers.

Main settings:

| Setting | Default |
|---------|---------|
| Vendor of the storage plugin | none, required |
| Retention period | 7 years |
| Time limit of one search request | 10 seconds |
| `requests_per_minute`: requests of one caller to one instance in a minute, from 1 to 100000 (section 3.3) | 120 |
| `outside_actor_visibility`: `full`, `organization`, or `hidden` (section 3.3) | `organization` |
| `inside_scope`: `path` or `self_managed` (section 3.3) | `path` |
| `outside_organization_name`: `true` or `false` (section 3.3) | `false` |
| `allow_ignore_barriers`: `true` or `false` (section 3.3) | `false` |
| `allow_deleted_tenants`: `true` or `false` (section 3.3) | `false` |
| `payload_before_move` (`p2`): `visible` or `hidden` (section 3.3) | `visible` |
| `person_deletion` (`p2`): `enabled` or `disabled` (section 3.3) | `disabled` |
| Partitions for each topic (Event Broker setting) | 32 |

The gear saves the last known values of the storage vendor, of the storage plugin, and of all settings from the retention period to `person_deletion`, except for the time limit and the request limit, in its own database. These two cannot hide or remove an event. At startup, it compares them with the configuration. If a value is different, it records an audit event of the root tenant with the old and the new value, and only then uses the new value. The new value is saved in the same transaction as the event, so several instances record the change only once. The first start records the initial values. The actor is `system`, because the gear does not know who changed the configuration file.

**The active storage plugin.** One vendor can have several plugins, and each has its own events. So the gear records the GTS ID of the plugin that it uses, not only the vendor. This is a separate audit event, and no search is possible before it is recorded. If the vendor has several plugins, the one with the lowest `priority` is used. If two plugins share the lowest `priority`, none is used, because two instances of the gear could choose different ones. The gear does not notice if the same plugin gets another database.

**A shorter retention period.** The gear uses it only 7 days after it recorded the change, and raises an alert (`shorter_retention`) at once. Until then, the retention job uses the old period, and the gear raises the alert again at every start. So a crash directly after the change cannot hide it. If the operator sets the old value back in this time, nothing is deleted. A longer period works at once.

**Retention for one tenant (`p2`).** This is a first sketch. The settings contain a list of tenants with their own period, and all rules above apply to each entry. The PostgreSQL plugin deletes a whole month only when it is too old for every tenant. Before that, it deletes the events of tenants with a shorter period one by one. If one tenant has a longer period, the events of the other tenants are deleted one by one too, and the month stays for this tenant. This is slower, so the feature is for few tenants. The period stays valid after the tenant is deleted.

**Finding changed or removed events (`p2`).** This is a first sketch. The details need a separate design before the implementation:

- The Audit gear regularly calculates a digest from the hashes of all events that were stored in one period. Each digest contains the digest before it, so nobody can remove one from the middle.
- The gear signs each digest with a key from CredStore and saves it outside of the audit storage. Someone who can change only the audit storage cannot create a correct digest.
- The check reads the stored events again, calculates the hash from `record` and not from `event_hash`, and names every period that does not match.
- Retention and the deletion of selected events remove events on purpose. The hashes of these events stay in the digest data, so the check can tell the two cases apart.

## 4. Additional context

### 4.1 Request Origin: a Later Task

Today API Gateway knows the client IP address, but it gives it only to HTTP handlers. The address is lost when one gear calls another. Two platform tasks will fill the missing audit fields:

| Audit fields | Source | Decision |
|--------------|--------|----------|
| Origin kind, client IP address, user agent | `RequestOrigin`, created by API Gateway and carried by ToolKit | Proposed in ADR 0012 |
| Client ID, login method, on behalf of, and the actor when a program works on behalf of a person | The verified identity of the caller | For personal API keys, the draft [API Key intent](../../api-key/docs/INTENT.md) adds `auth_method` and `key_id` to `SecurityContext`. Other cases are not decided yet and need a separate ADR in the authorization area |

The Audit SDK will read `RequestOrigin` itself. Gears do not have to pass it. If there is no origin, the origin kind is `internal` and the other origin fields are `null`. The event format will not change.

Gears that run in separate processes get no client IP address until services can authenticate each other with mTLS. The Audit gear prefers an empty value to a false one.

The client identity task is `p1` and must be done before the first production release, because events with a wrong actor cannot be corrected later. Until then, `actor.auth_method` is `null`, and a reader must not conclude that a `user` did the action in person.

Until these tasks are done, an HTTP handler can give the SDK the data that it knows. All other values are `null`.

### 4.2 Failure Behavior

| Problem | What happens | Signal for the operator |
|---------|--------------|-------------------------|
| Event Broker, or the audit system behind another delivery client, is down | Gears with a database: events wait in the outbox. Gears without a database and POST requests get an error | Age of the oldest outbox event |
| The delivery client answers `Denied`, for example because the gear has no `produce_ignore_barrier` | The event waits in the dead-letter table of the producing gear, and the next events continue. The SDK sends it again every 10 minutes until it is accepted | Dead-letter count of that gear, and an error log of the SDK. The operator needs an alert rule for a count above zero |
| The delivery client answers `Rejected` for an event from an outbox | The event stays in the dead-letter table. The operator fixes the reason and sends it again, or removes it. The SDK never removes it | The same alert |
| A gear records an event above 60 KiB | `prepare` returns an error, and the business change is not saved | Number of events that are too large, for each gear |
| No delivery client is linked, or more than one | The process does not start | Startup error |
| The default delivery client finds no `EventBrokerApi` in `ClientHub` | Event Broker can start later than the gears, so this is a temporary problem. The events wait in the outbox | Age of the oldest outbox event |
| Event Broker does not know an event type, because it has not read the new types yet | In the first 5 minutes after a start, the event waits in the outbox. Later the answer is `Denied`, so the other events continue, and the event is sent again every 10 minutes | Age of the oldest outbox event, or the dead-letter count |
| An enricher gives up on one event | The event is searchable and shows a `failed` enrichment with a reason code | Number of `failed` enrichments for each enricher |
| An enricher is stopped or too slow | Events are stored and searchable without its data. After it starts again, it continues from its last position. The raw topic keeps events for 30 days | Backlog of the enricher in the raw topic |
| An enricher sends wrong data | The original event is safe. A newer enrichment replaces the wrong one. The operator can remove the permission of the enricher | Number of enrichments for each enricher |
| The storage is down, or does not save a batch within 1 minute | Storage Writer retries without a limit. The delay grows up to 1 minute. Events and enrichments wait in their topics for up to 30 days | Age of the oldest event and enrichment that are not stored |
| The storage reports an internal error, for example a missing table | The same. A retry alone does not help, so an operator must look at it | An alert (`storage_internal_error`) |
| The vendor has more than one storage plugin | The plugin with the lowest `priority` is used. If two plugins share it, none is used: events wait in their topics, and searches fail | An alert (`several_storage_plugins`), and the log names the plugins |
| A topic cannot be read, for example because Event Broker is down or the permission is missing | The gear starts the reading again without a limit. The delay grows up to 1 minute, with a random part | Number of failures, and the time since the reading worked. An alert (`consumer_down`) after 15 minutes |
| The plugin rejects an event or enrichment, for example because the ID is already used by an event with different content | Storage Writer skips it and continues. The error log has the reason, the audit event ID, and the topic, partition, and sequence. The event itself stays in its topic for up to 30 days, so its content can be examined there. An outage never causes a rejection | Number of rejected events. An alert (`rejected_event`) is raised for each one |
| AuthZ Resolver is down | Search and read requests return no data and get `service_unavailable`. The access event has the outcome `failure` | Number of failed requests |
| A caller sends more requests in a minute than `requests_per_minute` | The requests above the limit get `resource_exhausted` and are not recorded (section 3.3) | An alert (`too_many_requests`) for the first one of a caller in a minute, and the number of such requests |
| The storage returns an event that the access filter does not allow | The whole request fails with `internal`, and no event is returned | An alert (`storage_ignored_access_filter`) |
| The retention job fails, a delete step takes more than 10 minutes, or the storage deletes nothing although older events are left | The job runs again after 10 minutes, not after a day | An alert (`retention_failed`), and an error log |
| Types Registry is down | A running gear has already found its plugin and continues. After a start, Storage Writer and Query Service wait for it. With `p2`, Query Service uses the schemas that it already knows, and hides the whole payload of an unknown event type | Age of the oldest event that is not stored |
| A sender without the SDK sends a wrong tenant path | The event is stored, but the path is not used and not shown. Readers then see fewer actors, never more | A warning in the log with the audit event ID and the sending gear |
| Tenant Resolver is down | Events are recorded with the path `null`. Readers then see fewer actors, never more. Requests with `deleted_tenant` fail | Number of events without a path |

The operator must get an alert when the oldest waiting event is older than 24 hours. The gear raises it as `events_wait_too_long`. This leaves enough time before the topic deletes it.

### 4.3 Security and Privacy

- Audit events contain personal data, such as user IDs and IP addresses. Logs and metrics of the Audit gear contain only event and tenant IDs, reason codes, names of gears and types, and counts.
- The Audit gear stores the payload as it is. It checks the declared type, but it does not search for secrets or remove them. The sending gear is responsible for the content. The SDK only refuses the secret types of the platform: `SecretString` does not implement `Serialize`, so a payload with such a field does not compile. A gear can still go around this on purpose, for example with `expose()` or `serialize_option_exposed`. A direct POST request has no such check.
- In `p1`, every reader with the permission `read` sees the personal data in the events of the tenants that this reader may read. Only the rule for actors from outside hides something.
- With `p2`, a gear marks the payload fields with personal data in its event type (section 3.1). The Audit gear does not search for it. The marks protect only the answers of the REST API. Access to the raw topic, the database, or a backup is therefore access to personal data, and the operator must give it with the same care.
- `user_agent` comes from the client and can contain anything. API clients must show it as plain text. Every answer has `X-Content-Type-Options: nosniff`, and `Cache-Control: no-store`, because it has personal data for one reader.
- During an update, a newer gear can send a field that this version of the Audit gear does not know. The event is stored completely. The field is not shown, and its name is in `hidden_fields`, because nobody can tell yet who may see it.
- The SDK protects against mistakes, not against a malicious gear. Everyone who has permission to publish could create a false actor, also with a direct POST request. The Audit gear cannot detect this. Only trusted services get this permission, never end users.
- An enricher can read all audit events of the tenants that it is allowed to read. The operator must trust it as much as an auditor of these tenants.
- The type of an enrichment shows who created it. Event Broker checks that the enricher has permission for this type, so one enricher cannot act as another.
- The final configuration, encryption, network protection, and backup of the databases are the job of the operator. The gear adds nothing of its own. Section 3.7 says which database permissions the audit storage needs.
- If recording the access to audit data fails, the request fails too. The caller gets `service_unavailable`, or `internal` if the access event itself is wrong, which is a bug of the gear. Only a request above the request limit is answered without a record, and its answer has no audit data (section 3.3).

#### Secret Strings in the Payload: a Later Task

- [ ] `p2` - **ID**: `cpt-cf-audit-design-secret-string`

In `p1`, a payload with a field of the type `SecretString` (`toolkit-utils`) does not compile. This is safe, but it is not convenient. A gear that wants to record "the password of this connection was changed" must copy its data into another structure without the secret. Every such copy is a place for a mistake, for example a call of `expose()`.

In `p2` the Audit SDK integrates with `SecretString`:

- `SecretString` still does not implement `Serialize`. The gear must choose the audit form for each field: `#[serde(serialize_with = "audit_service_sdk::secret::redacted")]`, and `redacted_option` for an `Option<SecretString>`. A field without this attribute still does not compile.
- The helper writes the fixed marker `"***"`, or `null` if there is no secret. It never calls `expose()`. The marker does not depend on the value: the SDK does not record the length, a part, or a hash of the secret, because a short secret can be guessed from any of them.
- To record a change, the payload says with a separate boolean field, for example `password_changed`, that the secret is new. The gear compares the values itself, and the SDK never gets them.
- The event type declares such a field as a string with the only allowed value `"***"` (or `null`). Event Broker then rejects an event with a real value, also one from a direct POST request.
- The secret is removed when the payload is serialized, in `prepare`. So the value never gets into the outbox, a dead letter, a topic, the storage, an error text, or a log.
- No permission shows the value, because it is not stored. The field therefore needs no mark for personal data, and `read_personal_data` does not change it.

This does not weaken `cpt-cf-audit-fr-no-secret-types`: the SDK still does not accept a secret, only the information that there is one. The tests must check that a known secret value is not in the serialized event, the outbox row, the error texts, and the logs, and that a real value in such a field is rejected.

### 4.4 Metrics

| Metric | Labels |
|--------|--------|
| Number of processed events and enrichments | topic, result |
| Age of the oldest waiting event | topic |
| Number of stored enrichments | enricher, status |
| Storage batch time and failures | plugin (the value is the vendor of the storage) |
| Number of rejected events and enrichments | topic, reason |
| Number of stored events without a tenant path | source |
| Number of events with a hidden payload, because the schema is not known (`p2`) | event type |
| Number of events in the dead-letter table, and number of events that are too large (in the producing gear) | gear, reason |
| Time of search and read requests | operation, result. The result is `success` or the error category, also `resource_exhausted` |
| Number of alerts | reason |
| Number of failed readings of a topic, and time since the reading worked | topic |
| Number of delivered events (in the producing gear) | gear, result |
| Age of the oldest outbox event (in the producing gear) | gear, partition |

### 4.5 Not Applicable

- **User interface**: the gear has only an API.
- **Infrastructure code and cost planning**: the gear is part of the platform server. The operator plans these for the whole platform.

### 4.6 Testing

- **Unit tests**: common fields, `denied_by` with every outcome, tag limits, size limits, filter rules, and the audit event ID with the example from section 3.1.
- **Shared plugin tests**: every storage rule, every search field, tenant isolation, barriers of self-managed tenants, hidden fields in filters and in capability queries, search over the whole retention period, duplicates, and enrichments in any order.
- **Shared delivery client tests**: durable `Accepted`, repeated events, temporary and permanent errors, unchanged events. They run for the default client. Another delivery client runs the same suite in its own tests.
- **Delivery client test**: the same producing gear, without changes, works with the default client and with a test client without Event Broker.
- **Integration tests**: every row of the failure table, both ways to send, an event about a self-managed tenant, an event about a new tenant, a deleted tenant, a service that works on behalf of a person, an affected person from another tenant, the copy of an access event for a tenant behind a barrier, and with `p2` a reading of new events that ends.
- **Tests for personal data (`p2`)**: the cases from the section Confirmation of [ADR 0008](./ADR/0008-cpt-cf-audit-adr-data-classification.md).
- **Tests for settings that hide fields or allow deletion**: every value, also with a search for a hidden field, and with a path or a `self_managed_id` that is `null`.
- **End-to-end tests**: the use cases from the PRD.
- **Load tests**: throughput, delay, and search speed targets from the PRD.

## 5. Traceability

- **PRD**: [PRD.md](./PRD.md)
- **ADRs**: [ADR/](./ADR/)
- **GTS schemas**: [schemas/](./schemas/)
