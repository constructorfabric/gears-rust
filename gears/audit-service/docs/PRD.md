---
description: "Product requirements for the Audit gear: one common audit event format, enrichment, pluggable storage, and search."
---

# PRD — Audit

<!-- toc -->

- [1. Overview](#1-overview)
  - [1.1 Purpose](#11-purpose)
  - [1.2 Background / Problem Statement](#12-background--problem-statement)
  - [1.3 Goals (Business Outcomes)](#13-goals-business-outcomes)
  - [1.4 Glossary](#14-glossary)
- [2. Actors](#2-actors)
  - [2.1 Human Actors](#21-human-actors)
  - [2.2 System Actors](#22-system-actors)
- [3. Operational Concept & Environment](#3-operational-concept--environment)
  - [3.1 Gear-Specific Environment Constraints](#31-gear-specific-environment-constraints)
- [4. Scope](#4-scope)
  - [4.1 In Scope](#41-in-scope)
  - [4.2 Out of Scope](#42-out-of-scope)
  - [4.3 Future Scope](#43-future-scope)
- [5. Functional Requirements](#5-functional-requirements)
  - [5.1 Audit Event Format](#51-audit-event-format)
  - [5.2 Sending Events](#52-sending-events)
  - [5.3 Enrichment](#53-enrichment)
  - [5.4 Storage](#54-storage)
  - [5.5 Search](#55-search)
- [6. Non-Functional Requirements](#6-non-functional-requirements)
  - [6.1 Gear-Specific NFRs](#61-gear-specific-nfrs)
  - [6.2 NFR Exclusions](#62-nfr-exclusions)
- [7. Public Library Interfaces](#7-public-library-interfaces)
  - [7.1 Public API Surface](#71-public-api-surface)
  - [7.2 External Integration Contracts](#72-external-integration-contracts)
- [8. Use Cases](#8-use-cases)
  - [Record a Change](#record-a-change)
  - [Find Actions of One User](#find-actions-of-one-user)
- [9. Acceptance Criteria](#9-acceptance-criteria)
- [10. Dependencies](#10-dependencies)
- [11. Assumptions](#11-assumptions)
- [12. Risks](#12-risks)
- [13. Open Questions](#13-open-questions)
- [14. Traceability](#14-traceability)

<!-- /toc -->

## 1. Overview

### 1.1 Purpose

The Audit gear answers one question: **who did what, when, from where, and with what result?**

The Audit gear is made for the **end users of the platform**, mostly tenant administrators. They use it to see and investigate what happened in their own tenants. It is not a tool for the operations team: logs, metrics, and traces of the platform serve that purpose.

Other gears record audit events with the Audit SDK. By default, the events go through Event Broker to the Audit gear. The Audit gear stores them and lets authorized people search them.

A platform vendor can also build the same gears with another delivery client and send the audit events to its own audit system. Unless the text says otherwise, this document describes the default delivery.

The Audit gear does not enrich events itself. Other gears, serverless functions, and workflows can do that. We call them enrichers. The Audit gear defines the format of the added information and stores it next to the original event.

### 1.2 Background / Problem Statement

Many gears already require audit in their own PRDs. This table shows the main ones:

| Gear | What must be audited | Where the audit data goes today |
|------|----------------------|---------------------------------|
| [Account Management](../../system/account-management/docs/PRD.md) | Every change of a tenant and its configuration | Expects a platform audit service |
| [Settings Service](../../settings-service/docs/PRD.md) | Every change of a setting, with the old and the new value | Its own table |
| [CredStore](../../credstore/docs/PRD.md) | Every read and every change of a secret | Its own topic |
| [File Storage](../../file-storage/docs/PRD.md) | Uploads, changes, and deletions of files. Later also downloads | Its own table, which nobody can query |
| [Infrastructure Resource Manager](../../infrastructure-resource-manager/docs/PRD.md) | Every change of a resource, and every rejected change | Log lines |
| [License Enforcement](../../system/license-enforcement/docs/PRD.md) | Every change of a license grant or its assignment | Expects a separate audit module |
| [Serverless Runtime](../../serverless-runtime/docs/PRD.md) | Changes and runs of functions and workflows | Expects a platform audit service |
| [Model Registry](../../model-registry/docs/PRD.md) | Every change of an AI model or provider, readable by the tenant administrator | Its own table, which keeps only the last change |
| [Mini Chat](../../mini-chat/docs/PRD.md) | Finished chat turns and policy decisions | Log lines, through a plugin |
| [Billing Ledger](../../bss/ledger/docs/PRD.md) and other BSS gears | Financial changes and approvals | Their own tables |

Other gears with audit requirements are, for example, Policy Engine, Simple Resource Registry, and Construct.

As a result, a tenant administrator cannot search the actions of one user across the platform. Some of the data is only in log lines, which tenant administrators cannot see. And each new gear must build audit again.

### 1.3 Goals (Business Outcomes)

- A tenant administrator finds all recorded actions of one user, across all connected gears, with one search.
- A tenant administrator can investigate an incident without help from the operations team.
- A gear team records audit events with the Audit SDK and does not build its own audit storage or search.
- A tenant administrator can search the whole stored history, 7 years by default, and not only recent events.
- A platform vendor changes the audit storage without changing the gears that send events.
- A platform vendor sends audit events to its own audit system, without Event Broker as the transport and without changing the gears that send events.

### 1.4 Glossary

| Term | Definition |
|------|------------|
| Audit event | A record of one action: who did it, what they did, and the result |
| Actor | The user, service, or system process that did the action |
| Origin | Where the action came from, for example an IP address |
| Personal data | Data about a person, for example a user ID or an email address |
| Common audit fields | The fields that every audit event has. They are listed in `cpt-cf-audit-fr-common-fields` |
| Payload | Extra fields that only one type of audit event has |
| Tag | A short label on an audit event, for example `risk:high` |
| Original event | An audit event exactly as the gear sent it |
| Auditor | Any end user who reviews audit events, mostly a tenant administrator |
| Enricher | Another gear, a serverless function, or a workflow that adds information to audit events, for example a risk tag. It is not part of the Audit gear |
| Enrichment | The tags and attributes that one enricher added to one original event |
| Delivery client | The replaceable part of the Audit SDK that takes finished audit events and saves them durably. The default one sends them to Event Broker |
| Storage plugin | A plugin that saves and searches audit events in one kind of database |
| Search capability | An extra kind of search that a storage plugin offers, for example payload search |
| Self-managed tenant | A tenant that does not let its parent tenants access its data. The border around it and the tenants below it is called a barrier. See the [tenant model](../../../docs/arch/authorization/TENANT_MODEL.md) |

## 2. Actors

### 2.1 Human Actors

#### Auditor

**ID**: `cpt-cf-audit-actor-auditor`

- **Role**: The main user of this gear. Reviews what happened in the tenants they are allowed to see. Usually a tenant administrator. Can also be a security or compliance officer of the customer.
- **Needs**: Advanced search and filtering for investigations. Fast and complete results. No data from other tenants.

#### Platform Operator

**ID**: `cpt-cf-audit-actor-platform-operator`

- **Role**: Installs and runs the platform. Chooses the storage plugin, the allowed enrichers, and the retention period. Keeps the gear working, but is not the audience of the audit data.
- **Needs**: No lost events, and clear signals when something is wrong.

#### Platform Vendor

**ID**: `cpt-cf-audit-actor-platform-vendor`

- **Role**: Builds an application from the platform gears. Chooses the delivery client when the application is built, and can write its own delivery client or storage plugin.
- **Needs**: Use the platform gears without changing them, also with an audit system that the vendor already has.

### 2.2 System Actors

#### Producing Gear

**ID**: `cpt-cf-audit-actor-producing-gear`

- **Role**: Any gear that sends audit events.

#### Enricher

**ID**: `cpt-cf-audit-actor-enricher`

- **Role**: Adds tags and attributes to audit events. Can be another gear, a serverless function, or a workflow.

#### Storage Plugin

**ID**: `cpt-cf-audit-actor-storage-plugin`

- **Role**: Saves, searches, and deletes audit events in one kind of database.

## 3. Operational Concept & Environment

The project-wide rules are in the [Architecture Manifest](../../../docs/ARCHITECTURE_MANIFEST.md) and the [guidelines](../../../guidelines/README.md).

### 3.1 Gear-Specific Environment Constraints

- The Audit gear needs a running Event Broker with durable storage.
- The Audit gear needs exactly one active storage plugin.
- A producing gear needs exactly one delivery client in its process. It needs Event Broker for audit only with the default delivery client.

## 4. Scope

### 4.1 In Scope

- One common format for audit events
- Two ways to send audit events: the Audit SDK, or a direct POST request to Event Broker
- An SDK with the event types, which builds correct audit events and records them
- A pluggable delivery client in the SDK, with Event Broker as the default
- The format and the storage of enrichments (tags and attributes)
- Pluggable storage, with PostgreSQL as the first plugin, and SQLite for development and tests
- Search by common audit fields over the whole retention period
- Extra search, such as payload search, offered by storage plugins
- Retention, and protection against lost and duplicate events
- Deletion of selected events before the retention period ends (`p2`), and, if the operator allows it, of all events about one person (`p2`)
- Different retention periods for different tenants (`p2`)
- A check that finds stored events that somebody changed or removed (`p2`)
- Reading new events in the order in which they were stored, so that an external system can copy them (`p2`)

### 4.2 Out of Scope

- Moving existing gears to the Audit gear. Each gear plans this work itself.
- A user interface. The gear gives an API for it.
- Doing the enrichment. Other gears, serverless functions, and workflows do it. The Audit gear gives the format, the storage, and the rules for enrichments.
- Monitoring and troubleshooting of the platform by the operations team. Logs, metrics, and traces are used for this.
- Connectors that send stored events to external systems, such as a SIEM. The gear only gives an API to read new events (`cpt-cf-audit-fr-incremental-read`).
- Delivery clients for the audit systems of vendors. The platform gives the interface, the shared tests, and the default client.
- Search, enrichment, storage, and retention of events that a delivery client sends to another audit system instead of the Audit gear.
- The list of actions that must be audited. Each gear or service vendor decides which events its gear records, for example sign-ins, role changes, or changes of API keys. Each gear also decides when it starts to use the Audit gear. The Audit gear gives the format, the SDK, and the storage, and does not check that a gear records everything.
- The final configuration, protection, and backup of the database, for example database roles, encryption, and protection against changes by a database administrator. This is the job of the operator. DESIGN.md says which database permissions the gear needs. The gear can only detect such changes (`cpt-cf-audit-fr-tamper-evidence`, `p2`), not prevent them.
- Reports, counts, and charts.
- The content of the payload. The Audit gear checks only that the payload matches its declared type. The gear that sends the event is responsible for what is in it, for example that it contains no passwords, tokens, or keys, and, with `p2`, that personal data is marked (`cpt-cf-audit-fr-personal-data`).
- Collecting the IP address and user agent at the API Gateway. This is a separate platform task (see [Dependencies](#10-dependencies)).

### 4.3 Future Scope

The following may be added later and is not part of this PRD:

- Legal hold: selected events are kept until the hold ends. It must stop both retention and the deletion of selected events (`cpt-cf-audit-fr-delete-events`).
- Large payloads: events above the size limit of `cpt-cf-audit-fr-typed-payload` (60 KiB). Until then, a gear cannot record such an event. Simple Resource Registry needs this first: it allows resources of up to 64 KB and wants to record the complete resource before and after a change.

## 5. Functional Requirements

### 5.1 Audit Event Format

#### Common Audit Fields

- [x] `p1` - **ID**: `cpt-cf-audit-fr-common-fields`

Every audit event **MUST** contain all fields from this table. A field marked "can be null" **MUST** still be present.

| Field | Can be null | Meaning |
|-------|-------------|---------|
| Actor kind | No | `user`, `api_client`, `service`, `system`, `anonymous`, or `unknown` |
| Actor ID | Yes | ID of the one who really did the action: a person, a program, or a gear. For a program with an API key, it is the ID of the key. Null only for `anonymous` |
| Actor tenant | Yes | Home tenant of the actor. Null only for `anonymous`. The nearest self-managed tenant is stored too, if there is one |
| Client ID | Yes | ID of the application or API key that the actor used. Never the key itself |
| Login method | Yes | How the actor proved the identity, for example `api_key`. Null if the platform does not know it |
| On behalf of | Yes | Another user whose rights the actor used: kind, ID, and home tenant. Example: a script uses the API key of a person. The actor is the API client, and this field is the person |
| Origin kind | No | `http`, `grpc`, `job`, or `internal` |
| Client IP address | Yes | IP address of the caller |
| User agent | Yes | Program name that the caller reported, up to 512 characters |
| Request ID | Yes | ID of the request, used to find related logs |
| Action | No | What was done, for example `setting.update` |
| Outcome | No | `success`, `failure`, or `denied` |
| Denied by | Yes | Who was refused. `workload`: the calling service may not call this gear. `actor`: the actor, or the person on whose behalf it works, may not do this action. Null if the outcome is not `denied`, or if another rule refused the action |
| Reason code | Yes | Short machine-readable reason for a failure or denial |
| Correlation ID | Yes | Connects several events of one bigger change, also from different gears |
| Object name | Yes | Name of the affected object at the time of the action, up to 256 characters, for example `Student council 2027`. Null if the object is a person |
| Home tenant of the object | Yes | If the object is a person: the home tenant of this person, which can be different from the affected tenant. Null for all other objects, or if the gear does not know it |
| Tags | No | List of tags. The list is empty if the gear adds no tags |

The system **MUST** reject an event that breaks these rules and name the wrong field.

There is one exception. Event Broker cannot find two mistakes in a direct POST request: "Denied by" with an outcome that is not `denied`, and a place in the tenant tree that does not belong to the affected tenant. The Audit gear **MUST** then store the event without a change, **MUST NOT** use or show the wrong field, and **MUST** write a warning to the log.

An event contains only the IDs of people and tenants, not their names (see `cpt-cf-audit-fr-names`). The object name is different: a deleted object has no other place where its name can be found.

- **Rationale**: Auditors can search all gears in the same way only if all gears use the same fields. "Denied by" separates a service with a wrong configuration from a person who tried something forbidden.
- **Actors**: `cpt-cf-audit-actor-producing-gear`

#### Event Time, Tenant, and Target

- [x] `p1` - **ID**: `cpt-cf-audit-fr-event-context`

Every audit event **MUST** name the time of the action, the gear that sent it, the affected tenant, and the affected object (its ID and type). An action on the whole platform **MUST** name the root tenant.

The event **MUST** also store the place of the affected tenant in the tenant tree at the time of the action, from the root tenant down, and the nearest self-managed tenant. Both **MUST NOT** be calculated later. If the tree is not available, the event is recorded without it. These rules apply:

- The place **MUST** be complete, also when a tenant on the way is self-managed.
- A gear that creates a tenant **MUST** be able to give the place and the nearest self-managed tenant itself, because the new tenant is not in the tree yet.
- If an action is about a person, for example a new role, this person is the affected object. Only then can an auditor find everything that was done to one person.
- If nobody can know the affected tenant, for example after a sign-in with a wrong name, the event names the root tenant.
- An action on something that all tenants share, for example a new default value of a setting, also names the root tenant. Administrators of other tenants **MUST NOT** see this event. The gear can show the change to them in its own history, as Settings Service does.

- **Rationale**: The affected tenant can be different from the tenant of the actor. Both are needed. A tenant can get another parent later. With the tree of today, an old event would show the wrong relation between the actor and the tenant.
- **Actors**: `cpt-cf-audit-actor-producing-gear`

#### Payload for Each Event Type

- [x] `p1` - **ID**: `cpt-cf-audit-fr-typed-payload`

A producing gear **MUST** be able to define its own audit event types with their own payload fields. The system **MUST** reject an event if its payload does not match the declared type. These rules apply:

- If an event shows a changed value, the payload **MUST** contain the complete old value and the complete new value. An event **MUST NOT** contain only the difference between them.
- A complete event has at most 60 KiB. The SDK **MUST** reject a larger event with a clear error before the business change is saved. It **MUST NOT** cut the event. Larger events are in the [Future Scope](#43-future-scope).

- **Rationale**: Different actions need different details.
- **Actors**: `cpt-cf-audit-actor-producing-gear`

#### No Secret Types in the Payload

- [x] `p1` - **ID**: `cpt-cf-audit-fr-no-secret-types`

The Audit SDK **MUST NOT** accept the secret types of the platform, for example `SecretString`, in a payload. It does not search for secrets in normal text fields. The producing gear is still responsible for these.

- **Rationale**: This stops the most likely mistakes when the gear is built. A search for secrets in text is slow and not reliable.
- **Actors**: `cpt-cf-audit-actor-producing-gear`

#### Personal Data

- [ ] `p2` - **ID**: `cpt-cf-audit-fr-personal-data`

A reader **MUST** see personal data only with a separate permission, also for people of the own tenant. The library `toolkit-data-classification` says which fields contain personal data. These rules apply:

- The actor ID, the client ID, the ID in "on behalf of", the client IP address, and the user agent are always personal data. A gear cannot change this. The only exception is an actor of the kind `service` or `system` that works for itself. If it works on behalf of a person, only its own actor ID and client ID are visible.
- A gear **MUST** be able to mark its payload fields, the object ID, and the object name in its event type. If the object can be a person, the gear marks the object ID. A field without a mark is public. The gear is responsible for its marks, and the Audit gear does not check if one is missing. If only some values of a payload field are personal data, the gear uses two fields.
- A mark with a typing error **MUST** hide the field, if the system can still recognize it as a mark. A keyword that looks like one of another vendor is not a mark.
- A mark that gets lost when the schema is resolved **MUST** hide the field too.
- Data that an enricher added **MUST** be hidden if it can describe a hidden person: the actor, the person on whose behalf it works, or the object.
- If a new version of an event type removes a mark or makes it weaker, the operator **MUST** get an alert.
- The operator **MUST** be able to mark a payload field, the object ID, or the object name of an event type in the configuration, because a vendor can forget a mark. This **MUST** only make a field stricter, never visible.
- The answer **MUST** say which fields are hidden, and a reader **MUST NOT** be able to find a hidden value with a search.
- If the system cannot read the event type, it **MUST** hide the whole payload and the ID and name of the object.

Until this requirement is implemented, every reader with the permission to read events sees all fields. Only the rule for actors from outside (`cpt-cf-audit-fr-outside-actor`) hides something.

- **Rationale**: Not every auditor may see personal data. Settings Service requires this too.
- **Actors**: `cpt-cf-audit-actor-producing-gear`, `cpt-cf-audit-actor-auditor`

#### Tags

- [x] `p1` - **ID**: `cpt-cf-audit-fr-tags`

Producing gears and enrichers **MUST** be able to add tags. These limits apply:

- A gear adds at most 128 different tags to an event. Each enricher also adds at most 128.
- A tag has 1 to 128 characters.
- A tag contains only lowercase letters, digits, and the characters `.`, `_`, `:`, and `-`. It starts with a letter or a digit.

A search by tag **MUST** find an event if the gear or any enricher added this tag.

- **Rationale**: A search by tag is simple and works with every storage plugin. It often replaces a search inside the payload.
- **Actors**: `cpt-cf-audit-actor-producing-gear`, `cpt-cf-audit-actor-enricher`

### 5.2 Sending Events

#### Two Ways to Send

- [x] `p1` - **ID**: `cpt-cf-audit-fr-send-ways`

A producing gear **MUST** be able to send an audit event in either of these ways:

- **Audit SDK**: with the Audit SDK, which gives the event to the delivery client.
- **Direct POST**: with a POST request to Event Broker, without any library. This is for programs that cannot use the SDK, for example in another language.

The gear only says if it has a database, and if the event belongs to a database transaction.

The same SDK **MUST** work for gears with a database and for gears without one:

- **With a database**: every event **MUST** be saved in the database of the gear first and sent later. An event **MUST NOT** be lost when Event Broker is down.
- **Without a database**: the event **MUST** be sent at once. If this fails, the gear **MUST** get an error.

Both ways follow the same event format. With the default delivery client, both put the event into the same audit topic. The Audit gear **MUST NOT** have its own endpoint for sending events.

- **Rationale**: The SDK hides the transport from the gears. Event Broker already gives buffering, permissions, and format checks. The POST request also works for programs that are not written in Rust.
- **Actors**: `cpt-cf-audit-actor-producing-gear`

#### Pluggable Delivery

- [x] `p1` - **ID**: `cpt-cf-audit-fr-pluggable-delivery`

A platform vendor **MUST** be able to choose the delivery client of the Audit SDK when it builds an application, and to write its own by following the contract of the SDK. Producing gears **MUST NOT** need changes when the delivery client changes, and **MUST NOT** depend on Event Broker to record audit events.

The platform **MUST** include a delivery client for Event Broker as the default. An application **MUST NOT** start if a process with a producing gear has no delivery client or more than one.

In an application without the `event-broker` gear, the delivery client **MUST** make sure that the base event type is registered, because all audit event types are built on it.

- **Rationale**: Vendors use the same gears, for example Settings Service, in different applications. Some of them already have an audit system or do not want Event Broker as the audit transport. A missing client must not make audit events disappear silently.
- **Actors**: `cpt-cf-audit-actor-platform-vendor`, `cpt-cf-audit-actor-producing-gear`

#### Record Together With a Change

- [x] `p1` - **ID**: `cpt-cf-audit-fr-record-with-change`

A gear with a database **MUST** be able to save the audit event and the business change together, with the Audit SDK. Either both are saved or neither is saved. This **MUST** work in the same way with every delivery client. A direct POST request does not give this guarantee.

- **Rationale**: There must be no change without an audit event, and no audit event for a change that was cancelled.
- **Actors**: `cpt-cf-audit-actor-producing-gear`

#### Record Without a Change

- [x] `p1` - **ID**: `cpt-cf-audit-fr-record-standalone`

A gear **MUST** be able to record an event without a business change, for example a denied request or a read. Both ways to send **MUST** report success only after the event is durably saved. For a gear with a database, this can be its own database. If it cannot be saved, the gear **MUST** get an error.

A caller without an identity can cause very many events, for example with wrong passwords. The gear that records them **MUST** limit their number, for example with one event for many attempts in a minute.

- **Rationale**: A denied action changes nothing but must still be recorded. The gear decides what to do when recording fails.
- **Actors**: `cpt-cf-audit-actor-producing-gear`

#### Actor From the Verified Identity

- [x] `p1` - **ID**: `cpt-cf-audit-fr-trusted-actor`

The actor ID and the actor tenant **MUST** come from the verified identity of the caller. The SDK **MUST** fill them in from this identity and **MUST NOT** let the producing gear type them in by hand. A gear that builds the event without the SDK is responsible for this rule itself.

- **Rationale**: An audit record is useful only if the actor is real.
- **Actors**: `cpt-cf-audit-actor-producing-gear`

### 5.3 Enrichment

#### Enrich Events

- [x] `p1` - **ID**: `cpt-cf-audit-fr-enrich`

The system **MUST** define the format of enrichments and store them. The system **MUST NOT** create enrichments itself. An enricher **MUST** be able to add tags and attributes to an audit event. These rules apply:

- The system accepts enrichments only from enrichers that the operator allowed.
- An enricher cannot change or remove anything in the original event.
- An enricher cannot change or remove what another enricher added.
- If an enricher sends a newer enrichment for the same event, it replaces its own older one. A failed result (`cpt-cf-audit-fr-enrich-result`) never replaces a successful one.
- The system shows which enricher added each tag and attribute.

- **Rationale**: Enrichment makes events easier to read and find. The original event must stay as evidence.
- **Actors**: `cpt-cf-audit-actor-enricher`, `cpt-cf-audit-actor-platform-operator`

#### Enrichment Never Blocks Audit

- [x] `p1` - **ID**: `cpt-cf-audit-fr-enrich-failure`

The system **MUST** store an event and make it searchable without waiting for enrichers. This **MUST** also work when all enrichers are stopped.

- **Rationale**: An event without extra information is much better than a late or lost event.
- **Actors**: `cpt-cf-audit-actor-enricher`, `cpt-cf-audit-actor-auditor`

#### Failed Enrichment Is Visible

- [x] `p1` - **ID**: `cpt-cf-audit-fr-enrich-result`

An enricher that gives up on an event **MUST** send a failed result with a reason code. For each event and enricher, an auditor **MUST** be able to tell these cases apart:

- **Done**: the enricher finished. It may have added nothing.
- **Failed**: the enricher gave up. The reason code is shown.
- **No result**: nothing has arrived from this enricher.

- **Rationale**: Without this, a failed enrichment looks the same as a late one.
- **Actors**: `cpt-cf-audit-actor-enricher`, `cpt-cf-audit-actor-auditor`

#### Enrichment in Any Order

- [x] `p1` - **ID**: `cpt-cf-audit-fr-enrich-order`

The system **MUST** accept an enrichment that arrives before its original event. After both have arrived, the system **MUST** show them together. The system **MUST NOT** show an enrichment without its original event.

- **Rationale**: Events and enrichments travel separately, so their order is not guaranteed.
- **Actors**: `cpt-cf-audit-actor-enricher`, `cpt-cf-audit-actor-auditor`

### 5.4 Storage

#### Pluggable Storage

- [x] `p1` - **ID**: `cpt-cf-audit-fr-pluggable-storage`

The operator **MUST** be able to choose the storage plugin in the configuration. Producing gears and API clients **MUST NOT** need changes when the plugin changes. A platform vendor **MUST** be able to write a plugin without changing the Audit gear.

- **Rationale**: Small and large installations need different databases.
- **Actors**: `cpt-cf-audit-actor-platform-operator`, `cpt-cf-audit-actor-storage-plugin`

#### PostgreSQL Plugin

- [x] `p1` - **ID**: `cpt-cf-audit-fr-postgres-plugin`

The platform **MUST** include a PostgreSQL storage plugin that supports every `p1` storage and search requirement in this document. It **MUST** support 1 billion stored events in one installation. For more events, the operator chooses another plugin.

- **Rationale**: PostgreSQL is a good default for small and medium installations. For example, Settings Service plans for up to 50 million events per year, which is 350 million in 7 years.
- **Actors**: `cpt-cf-audit-actor-platform-operator`

#### SQLite Plugin

- [x] `p1` - **ID**: `cpt-cf-audit-fr-sqlite-plugin`

The platform **MUST** include a small SQLite storage plugin for development and tests. It supports every `p1` storage and search requirement, but not the targets for speed and size. It is not for production.

- **Rationale**: Developers can run an application with audit without a PostgreSQL server.
- **Actors**: `cpt-cf-audit-actor-producing-gear`

#### ClickHouse Plugin

- [ ] `p2` - **ID**: `cpt-cf-audit-fr-clickhouse-plugin`

The platform **MUST** include a ClickHouse storage plugin that passes the same tests as the PostgreSQL plugin.

- **Rationale**: ClickHouse fits installations with a very large number of events.
- **Actors**: `cpt-cf-audit-actor-platform-operator`

#### Elasticsearch or OpenSearch Plugin

- [ ] `p3` - **ID**: `cpt-cf-audit-fr-search-engine-plugin`

The platform **MUST** include a storage plugin for Elasticsearch or OpenSearch that passes the same tests as the PostgreSQL plugin and offers full-text search.

- **Rationale**: Some customers need text search across all event details.
- **Actors**: `cpt-cf-audit-actor-platform-operator`

#### No Duplicates

- [x] `p1` - **ID**: `cpt-cf-audit-fr-no-duplicates`

If the same event arrives more than once, search **MUST** return it only once. If the same enrichment arrives more than once, the event **MUST** show it only once.

- **Rationale**: Events can be delivered again after a failure. Duplicates would mislead the auditor.
- **Actors**: `cpt-cf-audit-actor-storage-plugin`

#### No Changes to Stored Events

- [x] `p1` - **ID**: `cpt-cf-audit-fr-immutable`

The system **MUST NOT** offer any API or plugin operation that changes a stored original event. Only retention and the deletion of selected events (`cpt-cf-audit-fr-delete-events`) can delete events. Enrichments are stored next to the original event and are deleted together with it.

This requirement covers the gear and its plugins. The storage of original events needs no permission to update data, only to read, insert, and delete. The operator **SHOULD** set the database permissions in this way. This is an operations task, not a function of the gear.

- **Rationale**: Auditors must be able to trust the records.
- **Actors**: `cpt-cf-audit-actor-auditor`

#### Retention

- [x] `p1` - **ID**: `cpt-cf-audit-fr-retention`

The operator **MUST** be able to set how long events are kept. The default is 7 years. Retention **MUST NOT** delete an event before this period ends, and **MUST** delete it at most 32 days after the period ends.

If the operator makes the period shorter, the system **MUST** wait 7 days before it deletes events by the new period, and the operator **MUST** get an alert at once. The 32 days then start after this wait.

- **Rationale**: Laws and contracts set the retention period. The extra 32 days let a plugin delete a whole month at once.
- **Actors**: `cpt-cf-audit-actor-platform-operator`

#### Retention for One Tenant

- [ ] `p2` - **ID**: `cpt-cf-audit-fr-tenant-retention`

The operator **MUST** be able to set a different retention period for one tenant. It can be shorter or longer than the common period, and it does not apply to the tenants below this tenant. All rules of `cpt-cf-audit-fr-retention` and `cpt-cf-audit-fr-audit-config` apply to it too.

- **Rationale**: Customers have different laws and contracts. Serverless Runtime requires this for its audit records.
- **Actors**: `cpt-cf-audit-actor-platform-operator`

#### Find Changed or Removed Events

- [ ] `p2` - **ID**: `cpt-cf-audit-fr-tamper-evidence`

The operator **MUST** be able to check if stored events were changed or removed in the database, outside of retention and `cpt-cf-audit-fr-delete-events`. The check **MUST** name the affected time period. A person who can change only the audit storage **MUST NOT** be able to hide such a change from the check.

- **Rationale**: Account Management and Settings Service expect this from the platform. The gear cannot stop a database administrator, but an auditor must be able to notice the change.
- **Actors**: `cpt-cf-audit-actor-platform-operator`, `cpt-cf-audit-actor-auditor`

#### Delete Selected Events

- [ ] `p2` - **ID**: `cpt-cf-audit-fr-delete-events`

The operator **MUST** be able to delete stored events before the retention period ends, in either of these ways:

- all events of one affected tenant, for example when a customer leaves the platform
- single events by their IDs, for example when a gear sent a secret by mistake

These rules apply:

- The enrichments of an event are deleted together with it.
- Only a caller with a separate permission can delete events. The permission to read events is not enough.
- The system **MUST** record an audit event for every deletion: who asked for it, why, what was selected, and how many events were deleted. This event **MUST NOT** contain the deleted data, and the deletion of a tenant **MUST NOT** delete it.
- A deleted event **MUST NOT** appear again when it is delivered once more.

- **Rationale**: Contracts and privacy laws can require that the data of a customer is deleted when the service ends. A secret that was sent by mistake must not stay readable for years.
- **Actors**: `cpt-cf-audit-actor-platform-operator`

#### Delete All Events About One Person

- [ ] `p2` - **ID**: `cpt-cf-audit-fr-delete-person`

The operator **MUST** be able to allow the deletion of all events in which one person is the actor, the user in "on behalf of", or the affected object. By default, it is not allowed. The rules of `cpt-cf-audit-fr-delete-events` apply. A person who is only mentioned in a payload is not found.

- **Rationale**: Some privacy laws require this deletion, others require that audit data is kept. It also removes evidence from the history of the affected tenants, so it is off by default.
- **Actors**: `cpt-cf-audit-actor-platform-operator`

#### One Bad Event Does Not Stop Others

- [x] `p1` - **ID**: `cpt-cf-audit-fr-rejected-event`

If a problem is temporary, for example the database is down, the system **MUST** keep retrying and **MUST NOT** skip any event. This holds as long as the topic keeps the event, which is 30 days. The operator gets an alert after 24 hours.

If the storage can never accept an event or an enrichment, for example because another event with the same ID and different content is already stored, the system **MUST** skip it, write an error log with the reason, and continue with the next events. The operator **MUST** get an alert. The event that was stored first stays unchanged.

The delivery client can also refuse an event, for example because the gear has no permission to send it. The event **MUST** then stay in the database of the producing gear, and the next events continue. The operator **MUST** get an alert. If the reason was a missing permission, the system **MUST** send the event again until it is accepted. Only the operator can remove such an event. A gear without a database gets an error instead.

- **Rationale**: One bad event must not stop all others, and no event can disappear silently. Such events are very rare, because Event Broker checks the format of every event before it accepts it.
- **Actors**: `cpt-cf-audit-actor-platform-operator`

### 5.5 Search

#### Search by Common Fields

- [x] `p1` - **ID**: `cpt-cf-audit-fr-search-common`

An auditor **MUST** be able to search with any combination of these fields, with every storage plugin:

- event time, event type, sending gear, affected tenant, and affected object
- every field from `cpt-cf-audit-fr-common-fields`, including tags. The exceptions are the home tenant of the object, the place of the affected tenant in the tenant tree, and the nearest self-managed tenants: they explain an event, and a search by them could show the tree above the reader
- the enrichers that finished, and the enrichers that failed
- a part of the object name, in upper or lower case. The time limits in `cpt-cf-audit-nfr-search-latency` do not apply to this

Results **MUST** be sorted by event time, in either direction, and returned in pages. Each result **MUST** also show the time when the Audit gear stored the event.

- **Rationale**: This is the main use of the gear. It must not depend on the chosen database.
- **Actors**: `cpt-cf-audit-actor-auditor`

#### Search the Whole Retention Period

- [x] `p1` - **ID**: `cpt-cf-audit-fr-search-full-period`

A search **MUST** be able to cover all stored events, from the oldest to the newest. The start time and the end time are optional. The system **MUST NOT** reject a search because the time range is long or missing.

- **Rationale**: Search is the main instrument for investigations. An incident is often found months or years after it started.
- **Actors**: `cpt-cf-audit-actor-auditor`

#### Get One Event

- [x] `p1` - **ID**: `cpt-cf-audit-fr-get-event`

An auditor **MUST** be able to get one event by its ID. The result **MUST** contain the original event with its payload, the time when the event was stored, and all enrichments.

- **Rationale**: The auditor needs all details of an event found by search.
- **Actors**: `cpt-cf-audit-actor-auditor`

#### Names of Tenants and People

- [x] `p1` - **ID**: `cpt-cf-audit-fr-names`

The answer **MUST** contain the current names of the tenants in an event, if the reader can see their IDs. The name of an organization from outside is shown only if the operator allows it. By default, it is not shown. If a name cannot be found, the answer contains only the ID.

The Audit gear **MUST NOT** look up the names of people. There are two ways to show them:

- The client looks up the current names with its own permission. Nothing is stored.
- An optional enricher adds the names from the time of the event. They are then stored with every event, so this is only for platforms that may keep names for years.

- **Rationale**: Account Management owns the names of people and sends audit events itself. The two gears must not depend on each other.
- **Actors**: `cpt-cf-audit-actor-auditor`, `cpt-cf-audit-actor-enricher`

#### Extra Search From Plugins

- [ ] `p2` - **ID**: `cpt-cf-audit-fr-search-capabilities`

A storage plugin **MUST** be able to offer extra search capabilities, such as payload search or full-text search. A client **MUST** be able to list the capabilities of the active plugin and use them. The system **MUST** return a clear error for a capability that the active plugin does not have.

- **Rationale**: Databases differ in how they search payloads. Each vendor can offer the best search of its own database.
- **Actors**: `cpt-cf-audit-actor-auditor`, `cpt-cf-audit-actor-storage-plugin`

#### Read New Events

- [ ] `p2` - **ID**: `cpt-cf-audit-fr-incremental-read`

An API client **MUST** be able to read events in the order in which the Audit gear stored them, and later continue from the place where it stopped. It **MUST NOT** miss an event that was stored late, for example after a failure. The same permissions and filters apply as for a search. The only events that are left out are the ones about this reading itself (`cpt-cf-audit-fr-audit-access`).

- **Rationale**: Customers copy audit events to their own systems, such as a SIEM. A client that reads by event time misses events that arrive late.
- **Actors**: `cpt-cf-audit-actor-auditor`

#### Access Control

- [x] `p1` - **ID**: `cpt-cf-audit-fr-access-control`

The system **MUST** check the permission of the caller for every read. It **MUST** return only events that the caller is allowed to see, including results of plugin search. If the permission check is not available, the system **MUST** refuse the request with an error and return no data.

If an event exists but the caller cannot see it, the answer **MUST** be the same as for an event that does not exist.

- **Rationale**: Audit data is sensitive. One tenant must never see the events of another tenant.
- **Actors**: `cpt-cf-audit-actor-auditor`

#### Self-Managed Tenants

- [x] `p1` - **ID**: `cpt-cf-audit-fr-barriers`

By default, a reader **MUST NOT** see events of a self-managed tenant below the own tenant, or of any tenant below that one. This is also true for events that were recorded before the tenant became self-managed.

A reader **MUST** be able to see these events only if all conditions are met:

- The reader asks for them explicitly.
- An authorization policy allows this reader to read audit events across the barrier. The permission to read audit events is not enough.
- The operator has switched this on for the installation. It is off by default.

The audit event about such a read (`cpt-cf-audit-fr-audit-access`) **MUST** say that the reader crossed a barrier.

- **Rationale**: A customer becomes self-managed to keep its provider out, and audit events show a lot about its work. Some contracts and laws still require that the parent can see them, so a policy can allow it.
- **Actors**: `cpt-cf-audit-actor-auditor`

#### Tenant With Another Parent

- [ ] `p2` - **ID**: `cpt-cf-audit-fr-moved-tenant`

If a tenant gets another parent, its events **MUST** stay with the tenant. Administrators of the tenant and of its new parents can read all its events, also from the time before the move. Administrators of the former parents can no longer read them. The rules for self-managed tenants (`cpt-cf-audit-fr-barriers`) and for actors from outside (`cpt-cf-audit-fr-outside-actor`) still apply, so by default a new parent does not see who acted for the former one.

The operator **MUST** be able to hide the payload, the object name, and the data of enrichers in events from before the move from administrators of a new parent, because they can contain information about the work of the former parent. By default, they are visible.

- **Rationale**: The history belongs to the customer, and a new provider needs it to investigate old problems. Account Management does not support this move in its first version.
- **Actors**: `cpt-cf-audit-actor-auditor`

#### Events of a Deleted Tenant

- [x] `p1` - **ID**: `cpt-cf-audit-fr-deleted-tenant`

The events of a deleted tenant **MUST** stay stored until the retention period ends. After the tenant is removed from the tenant tree, only an administrator of the root tenant with a separate permission **MUST** be able to read them. The administrator **MUST** ask for this tenant explicitly. The operator **MUST** first switch this on for the installation. It is off by default.

This also includes a tenant that was self-managed, because its barrier no longer exists.

- **Rationale**: Account Management removes a deleted tenant completely, by default after 90 days. Without this rule, nobody could read its events, although they are kept for years for investigations and disputes.
- **Actors**: `cpt-cf-audit-actor-auditor`, `cpt-cf-audit-actor-platform-operator`

#### Own Actions of a Former Parent

- [ ] `p3` - **ID**: `cpt-cf-audit-fr-former-parent`

An administrator of a tenant that has lost access to another tenant, because of a move or a new barrier, **MUST** be able to read the events of actions that users of the own tenant did there before that moment. The administrator **MUST NOT** see any other event of the other tenant.

- **Rationale**: A managed service provider must be able to show what its own people did, for example in a dispute with a former customer.
- **Actors**: `cpt-cf-audit-actor-auditor`

#### Actors From Outside the Tenant

- [x] `p1` - **ID**: `cpt-cf-audit-fr-outside-actor`

An actor is **inside** for a reader in these cases:

- The reader is from the root tenant.
- The actor and the reader are from the same tenant.
- The tenant of the actor was between the tenant of the reader and the affected tenant, or was the affected tenant itself. The tree at the time of the action decides.

Every other person or program is from **outside**. This includes an actor from another branch below the tenant of the reader. If the tree of that time is not known, the system **MUST NOT** show more than it would with the tree. Services and system processes are never from outside.

The operator **MUST** be able to choose a wider rule: people below the same self-managed tenant are inside for each other. Example: a university is one self-managed tenant with a tenant for each faculty. The auditor of one faculty can then see that a colleague of another faculty made a change. The default stays the rule above, because on other platforms the tenants below a self-managed tenant can be separate customers.

The system **MUST** always show that an actor is from outside. The operator **MUST** be able to choose how much the reader sees about this actor:

- everything. With `p2`, personal data also needs its own permission (`cpt-cf-audit-fr-personal-data`)
- only the organization (tenant) of the actor, but not the person. This is the default
- nothing more

A reader **MUST NOT** be able to find a hidden value with a search. If the hidden person is also the object of the action, the ID and the name of the object **MUST** be hidden too. An administrator of the tenant of the actor **MUST** be able to see the actor, if this administrator can read the event (with `p2` also its personal data).

- **Rationale**: Customers must know that somebody from outside changed their tenant, and whom to ask. The names and IP addresses of people in a parent tenant are personal data. Vendors have different rules and contracts, so one fixed behavior is not enough.
- **Actors**: `cpt-cf-audit-actor-auditor`, `cpt-cf-audit-actor-platform-operator`

#### Audit of Audit Access

- [x] `p1` - **ID**: `cpt-cf-audit-fr-audit-access`

The system **MUST** record an audit event for every search and every read of one event, also when it is refused. These rules apply:

- The system **MUST** limit the number of requests that one caller can send in a minute, so that a caller cannot fill the storage with these events. A request above the limit is refused and is the only one that is not recorded. The operator **MUST** get an alert.
- The event of a request that is denied or has a wrong argument does not contain the search filter.

- The event belongs to the tenant of the reader.
- If the reader crossed a barrier (`cpt-cf-audit-fr-barriers`), every tenant behind the barrier whose events were returned **MUST** also get an event about it. This event does not contain the search filter. The rules for actors from outside apply to it.
- Reading new events (`cpt-cf-audit-fr-incremental-read`) is recorded at the start, and then at most once every 24 hours while the same reading continues. These events **MUST NOT** appear in the result of the same reading.

- **Rationale**: Reading sensitive records is itself an important action.
- **Actors**: `cpt-cf-audit-actor-auditor`

#### Audit of Configuration Changes

- [x] `p1` - **ID**: `cpt-cf-audit-fr-audit-config`

The system **MUST** record an audit event with the old and the new value when one of these settings changes:

- the retention period, also the one of a single tenant (`p2`)
- if readers can cross the barrier of a self-managed tenant
- who is from outside, how much a reader sees about this actor, and if the name of the organization is shown
- if the events of deleted tenants can be read
- if a new parent sees the payload of events from before a move (`p2`)
- if all events about one person can be deleted (`p2`)
- the active storage plugin

Changes of permissions, for example of an enricher, are recorded by the gear that manages the permissions.

- **Rationale**: These settings decide what an auditor can see. For example, a shorter retention period deletes evidence.
- **Actors**: `cpt-cf-audit-actor-platform-operator`, `cpt-cf-audit-actor-auditor`

## 6. Non-Functional Requirements

### 6.1 Gear-Specific NFRs

The numbers below are first targets. They are measured with the PostgreSQL plugin on the reference environment, which the load test describes.

#### No Lost Events

- [ ] `p1` - **ID**: `cpt-cf-audit-nfr-no-loss`

The system **MUST NOT** lose an event or an enrichment after the sender got a success answer from the Audit SDK or from Event Broker. With another delivery client, this covers the way until that client accepts the event. After that, the vendor is responsible.

- **Threshold**: 0 lost events and enrichments when any single process is killed at any moment, and when the audit storage is down for 72 hours. Events that the storage or the delivery client refuses (`cpt-cf-audit-fr-rejected-event`) do not count as lost, but each of them causes an alert.
- **Rationale**: A missing record can hide an attack.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation

#### Audit Storage Failure Does Not Stop Gears

- [x] `p1` - **ID**: `cpt-cf-audit-nfr-storage-isolation`

Producing gears **MUST** be able to record events while the audit storage is down.

- **Threshold**: 100% of valid record calls succeed while only the audit storage is down.
- **Rationale**: A problem in the audit storage must not stop the whole platform.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation

#### Throughput

- [ ] `p2` - **ID**: `cpt-cf-audit-nfr-throughput`

The system **MUST** process a steady flow of events without a growing backlog.

- **Threshold**: 1,000 events and 1,000 enrichments per second for 1 hour, with an average event size of 2 KiB.
- **Condition**: Event Broker must deliver events in batches first (see [Dependencies](#10-dependencies)). In `p1`, events are saved one by one, and this load is not required.
- **Rationale**: Audit must keep up with the platform. This is a peak load, not the average load over years. At this load, 1 billion events arrive in less than 12 days.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation

#### Time Until Searchable

- [ ] `p1` - **ID**: `cpt-cf-audit-nfr-freshness`

New events and enrichments **MUST** appear in search quickly.

- **Threshold**: At most 10 seconds for 95% of events and 95% of enrichments. With `p2`, also at the load from `cpt-cf-audit-nfr-throughput`.
- **Rationale**: Auditors often check something that has just happened.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation

#### Search Speed

- [ ] `p1` - **ID**: `cpt-cf-audit-nfr-search-latency`

A search by common fields **MUST** be fast.

- **Threshold**: For one tenant, a page of 100 events, and 1 billion stored events that are spread over 7 years, 100 million of them in this tenant: at most 1 second for 95% of searches with a 7-day range, and at most 5 seconds for 95% of searches without a time range. The test uses searches by actor, by affected object, by action, and by tag.
- **Rationale**: Auditors run many searches one after another.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation

#### Search Speed Across Many Tenants

- [ ] `p2` - **ID**: `cpt-cf-audit-nfr-multi-tenant-search`

A search for the actions of one user across many tenants **MUST** be fast.

- **Threshold**: For a reader who can see 500 tenants, a page of 100 events, and 1 billion stored events that are spread over 7 years, 100 million of them in these tenants: at most 2 seconds for 95% of searches with a 7-day range, and at most 5 seconds for 95% of searches without a time range. The test searches by the actor and by the user whose rights were used. Other searches across many tenants have no target.
- **Rationale**: An MSP must find quickly what one of its employees did in the tenants of all customers.
- **Architecture Allocation**: See DESIGN.md § NFR Allocation

### 6.2 NFR Exclusions

- **Safety, accessibility, and other user interface topics**: not applicable. The gear has no user interface and controls no physical device.
- **Availability, backup, and disaster recovery**: no separate targets. The gear runs inside the platform server and uses the platform targets. The operator configures, protects, and backs up the audit storage (see [Out of Scope](#42-out-of-scope)).
- **Certification**: no specific standard is required for the first version. The operator decides about privacy law with `cpt-cf-audit-fr-delete-person`.
- **Real-time delivery**: not applicable. Events become searchable within seconds, not instantly.

## 7. Public Library Interfaces

### 7.1 Public API Surface

#### Audit SDK

- [x] `p1` - **ID**: `cpt-cf-audit-interface-sdk`

- **Type**: Rust crate
- **Stability**: unstable
- **Description**: Lets a gear define audit event types, and build and record audit events. Lets an enricher build enrichments, which it sends with the Event Broker library or a POST request. The SDK is optional: a program can also send the same JSON with a POST request to Event Broker.
- **Breaking Change Policy**: Follows the project versioning rules

#### Delivery Client Interface

- [x] `p1` - **ID**: `cpt-cf-audit-interface-delivery`

- **Type**: Rust trait
- **Stability**: unstable
- **Description**: Implemented by delivery clients to save finished audit events durably, in Event Broker or in another audit system.
- **Breaking Change Policy**: Follows the project versioning rules

#### REST API

- [x] `p1` - **ID**: `cpt-cf-audit-interface-rest-api`

- **Type**: REST API
- **Stability**: unstable
- **Description**: Search and get one event. With `p2`, also list search capabilities and delete selected events.
- **Breaking Change Policy**: Follows the project versioning rules

#### Storage Plugin Interface

- [x] `p1` - **ID**: `cpt-cf-audit-interface-storage-plugin`

- **Type**: Rust trait
- **Stability**: unstable
- **Description**: Implemented by storage plugins to save, search, and delete events and enrichments.
- **Breaking Change Policy**: Follows the project versioning rules


### 7.2 External Integration Contracts

#### Audit Event Contract

- [x] `p1` - **ID**: `cpt-cf-audit-contract-event`

- **Direction**: provided by library
- **Protocol/Format**: JSON events with a registered JSON Schema
- **Compatibility**: A published event type never changes in an incompatible way. An incompatible change needs a new version of the type.

#### Enrichment Contract

- [x] `p1` - **ID**: `cpt-cf-audit-contract-enrichment`

- **Direction**: required from client
- **Protocol/Format**: JSON events with a registered JSON Schema
- **Compatibility**: Same rules as for `cpt-cf-audit-contract-event`

## 8. Use Cases

### Record a Change

- [x] `p1` - **ID**: `cpt-cf-audit-usecase-record-change`

**Actor**: `cpt-cf-audit-actor-producing-gear`

**Preconditions**:
- The gear registered its audit event type.

**Main Flow**:
1. A user changes a setting.
2. The gear saves the change and the audit event together.
3. The system stores the event.
4. An enricher adds a tag to the event.

**Postconditions**:
- An auditor can find the event, also by the added tag.

**Alternative Flows**:
- **The change is cancelled**: Neither the change nor the audit event is saved.
- **The enricher is stopped**: An auditor can find the event, but not by the added tag. The tag appears after the enricher starts again.
- **The enricher gives up**: The event shows a failed result with a reason code.

### Find Actions of One User

- [x] `p1` - **ID**: `cpt-cf-audit-usecase-search`

**Actor**: `cpt-cf-audit-actor-auditor`

**Preconditions**:
- The auditor has permission to read audit events of the tenant.

**Main Flow**:
1. The auditor asks for all denied actions of one user in the last 7 days.
2. The system checks the permission and searches.
3. The system returns the first page of events, newest first.
4. The auditor opens one event to see its payload.

**Postconditions**:
- The auditor saw only events of allowed tenants.

**Alternative Flows**:
- **No time range**: The system searches all stored events of the allowed tenants, up to 7 years by default.

## 9. Acceptance Criteria

- [ ] Two different gears record actions of the same user, and one search returns both actions.
- [ ] The same API tests pass with two different storage plugins. One of them can be a test plugin.
- [ ] A user of tenant A cannot find, read, or detect events of tenant B through any API.
- [ ] Tenant B is below tenant A and becomes self-managed. An administrator of tenant A can no longer find the events of tenant B, also not the old ones. With an explicit request, a policy that allows it, and the switch of the operator, the administrator finds them, and an audit event shows that a barrier was crossed. Without the policy or the switch, the request is refused.
- [ ] Two events of the same type are sent, one with the Audit SDK and one with a POST request. One search returns both.
- [ ] A user of tenant A changes tenant B, and tenant B then gets another parent. The old event still shows that tenant A was above tenant B.
- [ ] With the default setting, a user of tenant B sees the organization of an actor from the parent tenant, but not the ID or the IP address, and cannot find them with a filter.
- [ ] The same gear, without changes, records events in two applications with different delivery clients. One of them can be a test client that does not use Event Broker.
- [ ] An application with a producing gear and no delivery client, or with two, does not start and shows a clear error.
- [ ] A search without a time range finds an event from the beginning of the retention period.
- [ ] A gear records an event about a self-managed tenant. The event is stored, and its place in the tenant tree starts at the root tenant.
- [ ] A gear has no permission to send its events. An alert is raised, and the events of other types are stored. After the permission is given, the missing events are stored too.
- [ ] A tenant is removed from the tenant tree. If the operator allows it, an administrator of the root tenant with the separate permission can read its events. Nobody else can, and nobody at all without the switch.
- [ ] `p2`: A payload field is marked as personal data. A reader without the separate permission sees that this field and the actor ID are hidden, and cannot find their values. The kind and the tenant of the actor stay visible.
- [ ] `p2`: The class of a payload field has a typing error. The field is hidden.
- [ ] `p2`: A service gives a role to a person, and the event type marks the object ID. A reader without the permission for personal data does not see the ID of this person or the data of enrichers, and cannot find the ID with a filter.
- [ ] `p2`: A new version of an event type no longer marks a field. The operator gets an alert.
- [ ] `p2`: A gear forgot to mark a field. The operator sets the class in the configuration, and the field is also hidden in old events.
- [ ] `p2`: A service works on behalf of a person. A reader without the permission for personal data sees the ID of the service, but not the ID of the person or the IP address.
- [ ] An event larger than 60 KiB is rejected with a clear error, and the business change is not saved.
- [ ] A workflow asks a gear to delete a file for a user. One search finds the requests that were refused because of the workflow, and another one those that were refused because of the user.
- [ ] A reader crosses a barrier. The tenant behind it finds an event about this read.
- [ ] The storage is down for a test period, then starts again. All events recorded during that time become searchable.
- [ ] An event with the ID of a stored event and different content is sent. The stored event does not change, an alert is raised, and the next events are stored.
- [ ] A search, a read of one event, and a change of the retention period each create an audit event.
- [ ] `p2`: A client reads new events in several steps while events with an old event time arrive. It gets every event, and the reading ends when nothing else happens.
- [ ] `p2`: The operator deletes all events of one tenant. They cannot be found any more, the events of other tenants do not change, and an audit event about the deletion exists.
- [ ] `p2`: With the default setting, a request to delete all events about one person is refused. After the operator allows it, these events cannot be found any more, and an audit event about the deletion exists.
- [ ] `p2`: A tenant gets a new parent. An administrator of the new parent sees the payload of the old events or not, as the operator chose. An administrator of the tenant always sees it.
- [ ] An object is deleted. A search for a part of its name still finds its events.
- [ ] A reader sees the current name of a tenant only if the reader can also see its ID.
- [ ] A test enricher adds the name of the actor. A reader who may not see the actor does not see the name either.
- [ ] Two tenants are below the same self-managed tenant. With the wider rule, an auditor of one tenant sees an actor from the other one. With the default rule, this auditor does not.
- [ ] `p2`: One tenant has a shorter retention period than the others. Only its events are deleted earlier.
- [ ] `p2`: A stored event is changed directly in the database. The check finds it.
- [ ] All enrichers are stopped. New events are still searchable. After the enrichers start again, their tags appear.
- [ ] All thresholds in [Non-Functional Requirements](#6-non-functional-requirements) pass on the reference environment.

## 10. Dependencies

| Dependency | Description | Criticality |
|------------|-------------|-------------|
| Event Broker | Carries events and enrichments. Needed by the Audit gear and the default delivery client, not by producing gears | p1 |
| Types Registry | Keeps the schemas of audit event types | p1 |
| AuthZ Resolver | Decides what a caller can read | p1 |
| Tenant Resolver | Gives the tenant tree at the time of the action, and says if a tenant was deleted | p1 |
| `toolkit-data-classification` | The library that marks personal fields in the schema of an event type, and hides them | p2 |
| Event batches in Event Broker | The consumer must deliver events in batches ([constructorfabric/gears-rust#5814](https://github.com/constructorfabric/gears-rust/issues/5814)). Needed for `cpt-cf-audit-nfr-throughput` | p2 |
| `toolkit-odata` | Must support search inside a list. This is needed for tags | p1 |
| Request origin task | Gives gears the client IP address and user agent. Until it is done, these fields are often null | p2 |
| Client identity task | Gives gears the client ID and the user behind a delegated call from the verified token. Until it is done, these fields are null, and an action of a program with the API key of a person is recorded as an action of this person. Such events cannot be corrected later, so the task is needed before the first production release | p1 |

## 11. Assumptions

- The verified identity of the caller is available in every gear that records an event.
- A person who can read an audit event can see all its fields, including its payload. The exceptions are an actor from outside (`cpt-cf-audit-fr-outside-actor`) and, with `p2`, personal data (`cpt-cf-audit-fr-personal-data`).
- Clocks of the servers are synchronized.

## 12. Risks

| Risk | Impact | Mitigation |
|------|--------|------------|
| Client IP address, user agent, and client ID are empty until the platform tasks are done | Auditors do not see where an action came from | Plan the tasks before many gears start to use audit |
| A gear sends a secret by mistake | The secret can be read until the event is deleted | The sending gear is responsible for its payload (see [Out of Scope](#42-out-of-scope)). Replace the secret at once. The operator can delete the event only with `p2` (`cpt-cf-audit-fr-delete-events`) |
| Before `p2`, nothing protects personal data inside a tenant | Every reader with the permission to read events sees names, IP addresses, and complete payloads | The operator gives this permission only to people who may see personal data |
| A gear forgets to mark personal data (`p2`) | Every auditor of the tenant can read it | The operator sets the class in the configuration, or a later version of the schema adds it. Both also work for old events |
| A gear has events above 60 KiB | The change is rejected, or the gear cannot record it | The error names the size and the limit, and a metric counts these events for each gear. Large payloads are in the [Future Scope](#43-future-scope) |
| Too many different tags are created | Search becomes slow and tags lose meaning | Limits in `cpt-cf-audit-fr-tags`; each enricher documents its tags |
| Tags from enrichers appear later than the event | A search by tag can miss a very new event | Document this behavior in the API; limit the delay with `cpt-cf-audit-nfr-freshness` |
| A self-managed tenant becomes managed again | Its parent can then read all its events, also from the time when the tenant was self-managed. The customer may not expect this | The operator documents this for its customers |
| A tenant gets a new parent | The new parent can read all its old events. The customer or the former parent may not expect this | The operator documents this for its customers, and can hide the payload, the object name, and the data of enrichers (`cpt-cf-audit-fr-moved-tenant`, `p2`) |
| An enricher adds a wrong tag | An auditor gets a wrong impression | Show who added each tag; the operator allows only trusted enrichers |
| Seven years of events need a lot of space. At the full load from `cpt-cf-audit-nfr-throughput` all the time, this is about 450 TB of events, without enrichments and indexes | High storage cost, slow search | The operator can set a shorter period or choose a storage plugin for large volumes |
| The retention period is shortened by mistake | Evidence is deleted | The system waits 7 days and raises an alert (`cpt-cf-audit-fr-retention`) |
| A search over many years reads too much data | Other searches become slow | Each search request has a time limit and continues on the next page (see DESIGN.md) |
| A service with the permission to send fills in a wrong actor | An auditor gets a wrong impression, and the Audit gear cannot detect it | Only trusted services get the permission to send; use the SDK in Rust gears |
| Before `p2`, somebody with write access to the audit database removes events | Nobody notices it | The operator limits this access and logs it outside of the database. With `p2`, a check finds the change (`cpt-cf-audit-fr-tamper-evidence`) |
| The delivery client of a vendor loses or changes events | The audit trail of this application is incomplete | Shared tests that every delivery client must pass. The outbox and the retries stay in the SDK |
| The storage is too slow | New events appear late in search | Backlog metrics and alerts |

## 13. Open Questions

There are no open questions about the scope. The operator can change these defaults, but they need a review:

- Compliance, before the first production release: all events about one person cannot be deleted (`cpt-cf-audit-fr-delete-person`).
- Product and Settings Service, before the first production release: a customer sees the ID of an organization from outside, but not its name (`cpt-cf-audit-fr-outside-actor`).
- Product and legal, before a tenant can be moved: a new parent sees the payload of old events (`cpt-cf-audit-fr-moved-tenant`).

## 14. Traceability

- **Design**: [DESIGN.md](./DESIGN.md)
- **ADRs**: [ADR/](./ADR/)
