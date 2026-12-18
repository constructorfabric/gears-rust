# Feature: Record Intake


<!-- toc -->

- [1. Feature Context](#1-feature-context)
  - [1.1 Overview](#11-overview)
  - [1.2 Purpose](#12-purpose)
  - [1.3 Actors](#13-actors)
  - [1.4 References](#14-references)
- [2. Actor Flows (CDSL)](#2-actor-flows-cdsl)
  - [Send One Record](#send-one-record)
  - [Forget Sent Records](#forget-sent-records)
- [3. Processes / Business Logic (CDSL)](#3-processes--business-logic-cdsl)
  - [Check a Record Against Its Type](#check-a-record-against-its-type)
  - [Hand a Received Record to Processing](#hand-a-received-record-to-processing)
  - [Write a Drop Event](#write-a-drop-event)
  - [Decide What a Forget Removes](#decide-what-a-forget-removes)
- [4. States (CDSL)](#4-states-cdsl)
- [5. Definitions of Done](#5-definitions-of-done)
  - [Record Types](#record-types)
  - [Intake Checks](#intake-checks)
  - [Record Identity Table](#record-identity-table)
  - [Connector Switch](#connector-switch)
  - [Hand-off](#hand-off)
  - [Drop Event](#drop-event)
  - [Intake Route](#intake-route)
  - [Record Forget](#record-forget)
  - [Client in ClientHub](#client-in-clienthub)
- [6. Acceptance Criteria](#6-acceptance-criteria)
- [7. Non-Functional Considerations](#7-non-functional-considerations)

<!-- /toc -->

- [ ] `p1` - **ID**: `cpt-cf-construct-featstatus-record-intake-implemented`

<!-- reference to DECOMPOSITION entry -->
- [ ] `p1` - `cpt-cf-construct-feature-record-intake`

## 1. Feature Context

### 1.1 Overview

Record Intake is the single entry for connectors (`cpt-cf-construct-component-results-api`). A connector sends one record per request for one tenant. Intake checks the record against its GTS type and the types it derives from, checks that the connector is on and, for a record about a subject, that personalization is on with no erasure under way. It then keeps the record's identity, so that a resend is a repeat, hands the record to background processing, and answers received, repeat or refused at once. Processing runs where the deployment configures a processing identity and a model and opts in to processing without sensitive-data checks (Profile Reader, `cpt-cf-construct-feature-profile-reader`); elsewhere a stub drops every received record with a content-free drop event.

### 1.2 Purpose

The PRD requires Construct to take records one at a time, check each against its type and base types, and answer received, repeat or refused (`cpt-cf-construct-fr-record-intake`). A refusal names the type, the place in the record and the broken rule, and changes nothing. A repeat changes no fact. Records are refused while personalization is off or an erasure is under way (`cpt-cf-construct-fr-settings`). Construct depends only on the base record shape (`cpt-cf-construct-principle-base-record-only`): a record of a newly registered type is taken with no change to Construct.

**The record types.** The record base type `gts.cf.connectors.core.record.v1~` and the five derived types (chat message, screen text, enrichment fact candidate, mastery course catalog, mastery student mastery) are Rust structs in the SDK crate (`construct_sdk::gts`), which is their source of truth (`cpt-cf-construct-contract-gts-record`). Construct owns publication on behalf of the connectors. The SDK's `#[gts_type_schema]` macro adds each generated schema to its crate-local collector.

**Managed publication.** Construct declares `gts_publication(crates = [crate, construct_sdk])`. The runtime publishes the manifest to Types Registry and waits for admission before any application `init`. At intake, Construct reads the record's type and its ancestors through `TypesRegistryApi` with the connector's `SecurityContext`.

**Generated schemas.** The schemas are committed under `construct-sdk/schemas/`, and a test fails when the generated output differs, so a change to a registered type version shows in review. The enum values of a type are fixed for its version; a new value needs a new version of the type. The payload structs define the schemas; intake checks the JSON and never reads them. The envelope is the base: `type` (at most 1024 characters), `provenance`, `version`, `observed_at` and `payload` are required, `subject_id` is optional (absent only for source-scoped records), and the top level takes no other member. A pushed record **MUST NOT** carry `id`. The base declares it as optional, under the Rust name `store_id` (the generator takes a base with either a `GtsInstanceId` named `id` or a type member, and a record needs `type`), so a record kept in a GTS store with its `id` validates against the registered base; intake refuses an `id` in a pushed record before any schema runs. A type about a person requires `subject_id`. A derived schema cannot say so, so each type states it as the GTS trait `subject_required`, on unless the type turns it off (only the course catalog does), and inherited by a derived type; a type derived from a person type cannot turn it off. Another reader of the registered schemas sees the trait but not a schema rule. Other rules a generated schema cannot carry either: a derived schema refines only `payload`, and cannot tie one payload member to another. The SDK states them per type (`construct_sdk::gts::check_type_rules`), and intake checks them after the schema. For the screen text: `version` is `sha256:` plus the 64 lower-case hex digits of the SHA-256 digest of the UTF-8 bytes of `text`, and `provenance` is the record's `subject_id` in lower case, `/`, a window part, `/` and that `version`, so two people who see the same text in a shared window send two records. For the fact candidate: `provenance` and `version` are `sha256:` plus 64 lower-case hex digits, derived as the SDK's `docs/fact-candidate-identity.md` specifies; `value` is a list for `research_areas` and `skills` and one string for every other field; and no value or list item is whitespace only, nor a list item unstripped, by the derivation's set, which is wider than `\S` in a validator that follows ECMA-262.

**The tenant and the connector.** A connector serves many tenants with one login, so it names the tenant in the `tenant` query parameter, never in the record (`cpt-cf-construct-fr-access-control`, as amended with this feature). The AuthZ resolver must authorize the connector for that tenant: intake asks for the resource type `gts.cf.connectors.core.record.v1~` with the action `send`, passes the named tenant as the context tenant (root only) and as the owner tenant, and every later step runs under the scope this one decision returns. The connector identity is the subject id of the connector's login. The subject's settings are read only in the named tenant, also when the scope covers more than one tenant.

**The record identity.** One row per tenant and record identity in `construct__record_ids` (`cpt-cf-construct-dbtable-record-ids`). The identity is (tenant, connector, provenance, version), as the record base type states, and it is kept only as its record key: the SHA-256 of connector, provenance and version. A provenance can hold record content (a fact candidate's is the fact key and its value), so the table stores neither the provenance nor the version, and no log line names them. Inserting the key is the repeat check, so two copies sent at once cannot both be received. The table holds no record content.

**Taking a record.** The identity insert and the hand-off run in one transaction, which commits only after processing took the record. A hand-off that refuses (the Planner's full queue) rolls the identity back and answers `503`, so the connector can send the record again. A request cancelled before the commit, by a client that goes away or the gateway's timeout, leaves no identity behind either. A request cancelled while the commit is under way can leave the record handed off without its identity; a resend is then processed twice, which the Profile Writer's idempotent write tolerates.

**What a connector can rely on.** `202` is best effort, not durable acceptance (DESIGN, Results API): the record's content stays only in memory, so a record lost after it was taken, by a stopped instance or a drop, is a repeat on resend. A connector that must have a record processed keeps its copy and sends it again with a new identity. A refusal stores nothing, so the same record can be sent again; whether a resend can succeed depends on the reason in the answer (`construct_sdk::reason`):

- `SCHEMA_VIOLATION`, `ID_IN_PUSH`, `NOT_A_RECORD_TYPE` and `ABSTRACT_TYPE` are final for the record: only a corrected record can pass.
- `UNKNOWN_TYPE` and `CONNECTOR_OFF` can clear: once the type is registered, or the tenant turns the connector on.
- `PERSONALIZATION_OFF` and `ERASURE_IN_PROGRESS` are final for the record, though the state behind them can change: a connector **MUST NOT** send such a record again, so data from a time the subject opted out, or data an erasure removed, never comes back. Construct does not remember refusals, so it cannot enforce this; it is the connector's rule.
- `PAST_RETENTION` is final for the record: it was observed before the tenant's retention period began (`cpt-cf-construct-feature-retention`), and only gets older. Retention removes a record's identity with the rest, so without this check a record sent again after its period would be stored afresh.

**Without processing.** Where no processing identity, no model or no opt-in to processing without sensitive-data checks is configured, the stub takes every record and drops it, with a drop event: intake answers `202` and keeps the identity. A record received while the stub is wired in is not processed, and a resend once processing is configured is a repeat. Records the stub takes are development data: an environment that took records with the stub is reset when processing is configured.

**Out of scope**:

- The Planner's entry point and background processing, which the Planner and the Profile Reader's wiring deliver; this feature's stub, which drops every record with a drop event, stands in where processing is not configured.
- Connectors on or off in the settings service. This feature reads the switch through a small interface whose first version takes the deployment config (every connector on unless configured off); declaring and reading it in the settings service waits until it is decided whether the settings service runs in Construct's host.
- Writing drop events to the Audit gear, which does not exist yet; they go to the structured log.
- Erasure and retention of record identities, which their features own. A connector's forget removes the identities of the records it forgets (`cpt-cf-construct-flow-record-intake-forget`).
- How the personalization check, the identity insert and the later write stay in step when personalization is turned off between them; Admission's own check covers the write, and the DESIGN leaves the rest to later features.
- Moving the connector side (the chat connector still sends a list to `/results/records`) to this wire format.
- Binding a record to a connector contract. Intake takes no contract reference and checks none: the AuthZ resolver binds the connector to the tenant, and the subject's settings stand for consent. Two consequences stay open: a connector authorized for a tenant can send records about any subject in it, and once an erasure has finished and removed the record identities, a replay of the subject's records is taken again. Per-subject binding could come later as a policy on the subject, and the replay is the Erasure feature's.

**Requirements**: `cpt-cf-construct-fr-record-intake`, `cpt-cf-construct-fr-settings` (shared: records refused while personalization is off or an erasure is under way), `cpt-cf-construct-fr-access-control` (the tenant named at intake), `cpt-cf-construct-fr-tenant-isolation`.

**Principles**: `cpt-cf-construct-principle-base-record-only`.

### 1.3 Actors

| Actor | Role in Feature |
|-------|-----------------|
| `cpt-cf-construct-actor-connector` | Sends one record per request for one tenant, and resends with a new version when the content changes. |
| `cpt-cf-construct-actor-platform-auth` | Authenticates the connector and decides, through the AuthZ resolver, whether it may send records for the named tenant. |
| `cpt-cf-construct-actor-types-registry` | Resolves a record's type and the types it derives from. |
| `cpt-cf-construct-actor-settings-service` | Holds the tenant's personalization default (read through Subject Settings); later also connectors on or off. |

### 1.4 References

- **PRD**: [PRD.md](../PRD.md)
- **Design**: [DESIGN.md](../DESIGN.md), Results API component, the record-in sequence and the table `construct__record_ids`
- **Decomposition**: [DECOMPOSITION.md](../DECOMPOSITION.md), entry 2.4
- **Dependencies**: `cpt-cf-construct-feature-gear-foundation`, `cpt-cf-construct-feature-subject-settings`

## 2. Actor Flows (CDSL)

### Send One Record

- [x] `p1` - **ID**: `cpt-cf-construct-flow-record-intake-submit`

**Actor**: `cpt-cf-construct-actor-connector`

**Success Scenarios**:
- A record that passes every check, with a new identity, is received: `202` with `{"outcome":"received"}`. It is handed to processing.
- A record with an identity already received is a repeat: `200` with `{"outcome":"repeat"}`. Nothing changes, even when its content differs.

**Error Scenarios**:
- No `tenant` query parameter, or one that is not a UUID: `400` problem, before any check.
- A body that is not JSON: `400`; no JSON content type: `415`. Both are problem responses.
- The platform does not authorize the connector for the named tenant: `403`. Nothing is read or stored.
- The record is refused: `422` problem with one field violation (the place as a JSON pointer, or `(record)` for the record as a whole; the broken rule; the reason code) and the record's type as the resource name. Nothing is stored. Reason codes: `ID_IN_PUSH`, `SCHEMA_VIOLATION`, `UNKNOWN_TYPE`, `ABSTRACT_TYPE`, `NOT_A_RECORD_TYPE`, `CONNECTOR_OFF`, `PAST_RETENTION`, `PERSONALIZATION_OFF`, `ERASURE_IN_PROGRESS`.
- Processing cannot take the record (the Planner's full queue): `503`, and nothing is stored, so the record can be sent again.
- The record is not taken within the receive window of 10 seconds from its subject's settings to the insert of its identity: `503`, and nothing is stored, so the record can be sent again.
- The types registry, the settings service or the policy service is unavailable, too slow or throttling: `503`. The types registry refuses the connector: `403`, or `401` (`AUTHN_FAILED`) when it does not accept its credentials, without the registry's text. Any other failure: `500`, without its cause.
- A refusal names the record's type only once the envelope has accepted it as a well-formed type id, so a malformed `type` is never repeated. The `422` status is the REST route's: through the in-process client a refusal is the same invalid-argument error without an HTTP status.

**Steps**:
1. [x] - `p1` - Connector sends `POST /construct/v1/records?tenant=<tenant id>` with one record as the JSON body. The route is authenticated - `inst-submit-send`
2. [x] - `p1` - API: the security context, the `tenant` query parameter and the JSON body are extracted; a missing or malformed one is answered with a problem before the service runs - `inst-submit-parse`
3. [x] - `p1` - Ask the AuthZ resolver for `gts.cf.connectors.core.record.v1~` / `send`, with the named tenant as the context tenant (root only) and as the owner-tenant property. A denial is `403`. The connector identity is the subject id of the caller - `inst-submit-authorize`
4. [x] - `p1` - Run `cpt-cf-construct-algo-record-intake-check-record` on the record. **IF** it is refused, **RETURN** the refusal (`422`) - `inst-submit-refused`
5. [x] - `p1` - From the next step to the insert of the identity, take at most the receive window, 10 seconds; the hand-off and the commit follow at once, and a commit that ends past the window is a warning naming the tenant, the subject and the record's key, as an erasure of that subject may have missed it. **IF** it runs out, **RETURN** unavailable (`503`): the insert is rolled back before the hand-off, so nothing is kept and the record can be sent again. An erasure waits three windows after its mark, so it also removes the identity of a record whose settings were read before the mark (`cpt-cf-construct-feature-erasure`) - `inst-submit-window`
6. [x] - `p1` - **IF** the connector is off for the tenant, **RETURN** a refusal `CONNECTOR_OFF` - `inst-submit-connector`
7. [x] - `p1` - **IF** the tenant has a retention period (`cpt-cf-construct-algo-retention-period`) and the record's `observed_at` is before the period began, **RETURN** a refusal `PAST_RETENTION` at `/observed_at`. This holds for a record without a subject too - `inst-submit-retention`
8. [x] - `p1` - **IF** the record names a subject, read the subject's settings in the named tenant under the scope of step 3 (`cpt-cf-construct-algo-subject-settings-read`). **IF** that scope does not cover the subject's settings, **RETURN** forbidden (`403`): a row the scope leaves out never becomes the tenant's default. **IF** an erasure is under way, **RETURN** a refusal `ERASURE_IN_PROGRESS`; **IF** personalization is off, **RETURN** a refusal `PERSONALIZATION_OFF`. Otherwise read the subject's profile generation, which the taken record carries, so processing drops it once an erasure moved the generation on (`cpt-cf-construct-algo-erasure-generation`). A record without a subject skips this step and carries generation 0 - `inst-submit-subject`
9. [x] - `p1` - DB: in one transaction, INSERT the identity (tenant, the record key, the connector, the subject and the time received) into `construct__record_ids` through the secure ORM, checked against the scope of step 3 - `inst-submit-insert`
10. [x] - `p1` - **IF** the identity is there already, **RETURN** repeat (`200`) - `inst-submit-repeat`
11. [x] - `p1` - Otherwise hand the record to processing (`cpt-cf-construct-algo-record-intake-hand-off`). **IF** processing refuses it, roll the transaction back and **RETURN** unavailable (`503`). Otherwise commit and **RETURN** received (`202`) - `inst-submit-received`
12. [x] - `p1` - API: write the outcome as `{"outcome": "received" | "repeat"}` with its status; map an error inside a span that names the tenant and the connector, so its one log line names them too - `inst-submit-answer`
13. [x] - `p1` - In process, `ConstructClientV1::submit_record` runs the same service and returns `RecordOutcome`; a refusal is an invalid-argument error whose reason is one of the codes in `construct_sdk::reason` - `inst-submit-client`

### Forget Sent Records

- [x] `p1` - **ID**: `cpt-cf-construct-flow-record-intake-forget`

**Actor**: `cpt-cf-construct-actor-connector`

**Success Scenarios**:
- The connector forgets 1 to 100 records it sent, each named by its subject, provenance and version: `200` with `{removed, kept, under_review}`. The facts are written without the records, and the records' identities go, so the same record sent again is processed again.
- A repeat of the same call changes nothing more and answers `200`.

**Error Scenarios**:
- No records, more than 100, or a provenance or version longer than the record base type takes: `422`, before any read.
- The platform does not authorize the connector for the named tenant: `403`. Nothing is read or written.
- A profile cannot be read or written because a store is unavailable, the writer fails, its write may have landed, or a link the records made could not be deleted: `503`, and the identities of that subject and of every subject after it stay, so a repeat finishes the work. A stored fact the reader cannot read: `500`; the identities stay too.

**Steps**:
1. [x] - `p1` - Connector sends `POST /construct/v1/records/forget?tenant=<tenant id>` with `{records: [{subject_id, provenance, version}]}`. The route is authenticated - `inst-forget-send`
2. [x] - `p1` - Check the count and the lengths; ask the AuthZ resolver for `gts.cf.connectors.core.record.v1~` / `forget`, with the named tenant as the context tenant (root only) and as the owner-tenant property. The connector is the subject id of the caller, so a connector forgets only its own records - `inst-forget-authorize`
3. [x] - `p1` - Group the records by subject. Take one deadline, the profile write budget, for the whole call - `inst-forget-group`
4. [x] - `p1` - **FOR EACH** subject: read its facts and the facts under review, run `cpt-cf-construct-algo-record-intake-forget-decide`, and write one plan that removes the facts that go and names the records and the facts that stay without them. A conflict reads and decides again. A writer that fails is never taken as done, as the facts cannot show the links it had to delete: **RETURN** unavailable (`503`) that says the write may have landed - `inst-forget-write`
5. [x] - `p1` - The writer writes the facts that stay without the records and without their places, old places that name no record included, and deletes the links whose record is forgotten. **IF** a link delete fails, the write **RETURNS** unavailable - `inst-forget-links`
6. [x] - `p1` - **FOR EACH** subject, once its write is done: log the audit event `records_forgotten` without content: the tenant, the subject, the connector and the counts. DB: delete from `construct__record_ids`, under the scope of step 2, the identities of its records that were sent for that subject; an identity sent for another subject stays. **RETURN** the counts of all subjects (`200`) - `inst-forget-identities`

## 3. Processes / Business Logic (CDSL)

### Check a Record Against Its Type

- [x] `p1` - **ID**: `cpt-cf-construct-algo-record-intake-check-record`

**Input**: The record as JSON.

**Output**: The record's envelope, or a refusal that names the place and the rule, and the type once the envelope has accepted it. Never a value from the record.

**Steps**:
1. [x] - `p1` - **IF** the record has an `id`, **RETURN** a refusal `ID_IN_PUSH` at `/id`, without naming the type, which nothing has checked yet - `inst-check-id`
2. [x] - `p1` - Run the type check (steps 3 to 6) through the record-types interface; **IF** it refuses, **RETURN** its refusal. A passing record gets its type chain and each type's traits - `inst-check-type`
3. [x] - `p1` - Check the record against the record base type's schema, which this gear ships, so no registry is needed. **IF** it breaks a rule, **RETURN** a refusal `SCHEMA_VIOLATION` at the first broken rule's place, without naming the type: the broken rule may be the type itself. A missing or an unexpected member is named by its own pointer; a body that is not an object is refused as a whole - `inst-check-base`
4. [x] - `p1` - Look the record's `type` and every type it derives from up in the types registry, as the connector that pushes the record (the registry's tenant API, `TypesRegistryApi`, with the caller's security context), in one read that revalidates every type together, read from ClientHub on each check, within a timeout (5 seconds by default). **IF** the registry does not have the type, has it deleted, or calls it malformed, **RETURN** a refusal `UNKNOWN_TYPE` at `/type`. **IF** the registry refuses the caller, **RETURN** forbidden (`403`) or unauthenticated (`401`), as it answered. No registry client, no answer in time or a retryable failure is unavailable; any other failure, a type without one of the types it derives from, or a type without its authored schema is internal, and its message keeps the registry's diagnostic for the log - `inst-check-lookup`
5. [x] - `p1` - **IF** the type is abstract, **RETURN** a refusal `ABSTRACT_TYPE`; **IF** it does not derive from the record base type, **RETURN** a refusal `NOT_A_RECORD_TYPE`. The base itself never gets here: the envelope's `type` pattern only takes a derived type - `inst-check-derives`
6. [x] - `p1` - Check the record against the type's resolved schema, which includes the base (JSON Schema draft 7). The compiled schema of each type is kept while the registry serves the same resolved schema, since a type can be revised under its id. **IF** it breaks a rule, **RETURN** a refusal `SCHEMA_VIOLATION` at the first broken rule's place. Otherwise **RETURN** the type chain, from the record's type to the base, and each type's own `subject_required` value along it, with a value that is not a boolean logged with its type - `inst-check-schema`
7. [x] - `p1` - In the domain, check the rules of the record's type and of every type it derives from that a generated schema cannot carry (`construct_sdk::gts::check_type_rules`). **IF** one is broken, **RETURN** a refusal `SCHEMA_VIOLATION` at its place, naming the record's type - `inst-check-type-rules`
8. [x] - `p1` - Read the envelope (step 9). Resolve the traits in the domain: a subject is required when any type below the base turns `subject_required` on, since a type derived from a person type stays about a person; otherwise the closest declared value wins, a malformed one requires a subject, and with none the SDK's default (`RecordTraits::default()`, on) applies. **IF** a subject is required and the record has no `subject_id`, **RETURN** a refusal `SCHEMA_VIOLATION` at `/subject_id` with the rule `required`, naming the type. A derived schema can only refine `payload`, so this rule is a trait, not a schema rule; it is checked in the domain, after the type's schema - `inst-check-subject`
9. [x] - `p1` - **RETURN** the envelope read from the checked record: `type`, `provenance`, `version`, `subject_id` and `observed_at`, as a date-time; the profile writer stores `observed_at` as the fact's `produced_at` - `inst-check-envelope`

### Hand a Received Record to Processing

- [x] `p1` - **ID**: `cpt-cf-construct-algo-record-intake-hand-off`

**Input**: A received record: the tenant, the connector, the envelope and the content, in memory only. It carries no security context: the connector's token can expire before processing runs, so processing builds its own context and scope for the tenant (one Construct writer identity per tenant). The connector identity is there for the plan's origin and the audit events.

**Output**: Taken, or refused with an unavailable error. The hand-off returns at once; the Planner's implementation puts the record on a bounded queue and refuses when it is full.

**Steps**:
1. [x] - `p1` - Where processing is not configured (no processing identity, no model or no opt-in to processing without sensitive-data checks), take every record and drop it: write a drop event (stage `planner`, reason `no_planner`, `cpt-cf-construct-algo-record-intake-drop-event`) and **RETURN** taken, so intake commits the identity and answers `202` - `inst-hand-off-drop`

### Write a Drop Event

- [x] `p1` - **ID**: `cpt-cf-construct-algo-record-intake-drop-event`

**Input**: A received record that processing drops, the stage that drops it, and the reason.

**Output**: One content-free event: tenant, subject, connector, record key (never the provenance or the version), record type, stage (`planner`, `checks`, `admission`, `writer`, `worker`) and reason: `no_planner` and `processing_failed`, and, from the Sensitive-Data Checks and Admission, `check_failed`, `personalization_off`, `erasure_in_progress`, `erased_since_taken`, `untrusted_source`, `below_confidence_floor`, `entity_kind_not_allowed` and `write_cap_exceeded`. A plan with no record behind it (an agent's, a reviewer's or an administrator's) has no drop event; its caller gets the reason in the result.

**Steps**:
1. [x] - `p1` - Write the event to the structured log at warn level under the target `construct::audit`, until the Audit gear ships. The subject is a plain id, only when the record names one; no record content is written. The Planner, the Sensitive-Data Checks, Admission and the Profile Writer emit it - `inst-drop-event-log`

### Decide What a Forget Removes

- [x] `p1` - **ID**: `cpt-cf-construct-algo-record-intake-forget-decide`

**Input**: One subject's facts, the forgotten records, and the facts under review.

**Output**: The facts to remove, each with the facts it owns, and the facts that stay without the records.

**Steps**:
1. [x] - `p1` - A fact names a record when one of its places names it, its last write was the record, or a place from before places named records names the record's connector and the first 500 characters of its provenance. Such a place holds no version, so it matches every version of the record, and every provenance that starts with the same 500 characters - `inst-decide-names`
2. [x] - `p1` - A fact that names a forgotten record goes **IF** one of them wrote its value, or every record it came from is forgotten and no person wrote it; and it is not under review. A person's mark does not keep a value a forgotten record wrote - `inst-decide-goes`
3. [x] - `p1` - A fact that an earlier forget left without sources, because a fact it owns stayed, goes **IF** this forget takes a fact it owns, whichever connector sent the forget. A forget that takes none of the facts it owns leaves it - `inst-decide-sourceless`
4. [x] - `p1` - A fact goes only when every fact it owns goes too; otherwise it stays without the records. A fact under review stays without them. A review that keeps it writes nothing, so a later forget decides it by steps 2 and 3 like any other fact: a forget of the records it still names, or of a fact it owns once it has no sources left, can take it - `inst-decide-owned`
5. [x] - `p1` - A record bears a fact out only when the planner names the fact again and the fact holds everything the call states, so most facts list only the record that wrote them; a forget errs toward removal. A record that only names held facts again and loses a write conflict is written again on a new read, without the model, for the facts that still hold the value it named and are not under review, through the erasure check and Admission again - `inst-decide-bear-out`

## 4. States (CDSL)

None. A record identity is inserted once and never changes; a connector's forget, erasure and retention remove it later.

## 5. Definitions of Done

### Record Types

- [x] `p1` - **ID**: `cpt-cf-construct-dod-record-intake-types`

The SDK **MUST** define the record base type and its five derived types as `#[gts_type_schema]` structs in its crate-local GTS collector. Construct **MUST** include the collector in its publication manifest for admission before application `init`. The SDK **MUST** declare whether each type requires `subject_id` through the `subject_required` trait, which defaults to true. Intake **MUST** check a record against the base envelope, its type's registration, abstractness, derivation from the base, its type's effective schema and, when the type's resolved traits require it, the presence of `subject_id`, in that order, and report the first broken rule with its place and without the value. The SDK **MUST** expose the reason codes (`construct_sdk::reason`).

**Implements**:
- `cpt-cf-construct-algo-record-intake-check-record`

**Touches**:
- Contract: `cpt-cf-construct-contract-gts-record`
- Entities: Record (`cpt-cf-construct-entity-record`)

**Verified by**: `every_record_type_is_in_the_link_time_inventory`, `the_crate_collector_holds_exactly_the_record_types`, `every_record_type_validates_in_a_gts_store_and_only_the_base_is_abstract`, `every_derived_type_derives_from_the_base`, `the_envelope_is_closed_and_requires_its_members`, `a_derived_type_closes_its_payload_and_inlines_its_enums`, `the_base_requires_a_subject_unless_a_type_turns_it_off`, `only_the_course_catalog_turns_the_subject_off`, `observed_at_is_an_rfc_3339_string_on_the_wire`, `a_chat_record_reads_into_the_typed_envelope_and_back`, `the_generated_schemas_match_the_committed_ones`, `a_payload_without_an_optional_member_reads_it_as_none`, `a_record_kept_in_a_store_carries_its_instance_id`, `only_research_areas_and_skills_are_list_fields`, `every_field_takes_the_value_form_its_kind_says`, `the_type_rules_apply_only_to_the_fact_candidate`, `a_digest_is_sha256_and_64_lower_case_hex_digits`, `a_list_item_that_is_not_stripped_breaks_the_rules`, `an_unknown_field_or_a_non_string_item_breaks_the_rules`, `a_rule_is_named_by_its_json_schema_keyword` (SDK), `a_record_that_breaks_its_types_rules_beyond_the_schema_is_refused` (service), `a_record_of_a_type_about_a_person_without_a_subject_is_refused`, `the_type_schema_is_checked_before_the_subject`, `the_subject_rule_resolves_across_the_type_chain` (service), and `a_valid_record_of_every_derived_type_passes`, `a_broken_envelope_is_refused_before_the_type_is_looked_up`, `a_body_that_is_not_an_object_is_refused_as_a_whole`, `an_unexpected_member_is_named`, `an_unexpected_member_with_a_slash_or_tilde_is_named_as_one_member`, `a_missing_payload_member_of_the_derived_type_is_named`, `a_passing_record_gets_whether_its_type_requires_a_subject`, `a_type_derived_from_a_person_type_requires_a_subject`, `a_type_derived_from_the_course_catalog_inherits_that_no_subject_is_needed`, `a_new_record_type_that_states_no_traits_requires_a_subject`, `a_malformed_subject_trait_requires_a_subject_and_is_logged`, `a_type_derived_from_a_person_type_cannot_turn_the_subject_off`, `a_type_derived_from_the_course_catalog_can_require_a_subject`, `every_generated_constraint_refuses_a_record_that_breaks_it`, `every_example_reads_into_its_typed_envelope_and_back`, `a_fact_candidate_with_a_list_value_for_a_list_field_passes`, `the_fact_candidates_rules_beyond_its_schema_refuse_a_record_that_breaks_them`, `a_type_derived_from_the_fact_candidate_keeps_its_rules`, `a_list_item_that_is_not_stripped_is_refused_at_the_item`, `a_research_areas_candidate_takes_a_list_and_refuses_one_string`, `the_schema_is_checked_before_the_type_rules`, `the_list_form_of_a_fact_candidate_reads_into_its_typed_envelope_and_back`, the property tests `the_digest_check_matches_its_pattern` and `the_type_rules_answer_any_field_and_value_without_a_panic`, `an_empty_or_non_string_list_item_is_refused_at_the_item`, `a_refusal_does_not_repeat_the_value`, `a_malformed_type_is_not_echoed`, `an_unregistered_type_is_refused`, `the_base_type_itself_is_refused_by_the_envelope`, `an_abstract_derived_type_is_refused`, `a_type_that_does_not_derive_from_the_base_is_refused`, `without_a_types_registry_the_check_is_unavailable`, `a_registry_that_fails_in_a_retryable_way_is_unavailable`, `a_registry_that_does_not_answer_in_time_is_unavailable`, `a_registry_that_calls_the_type_id_malformed_refuses_the_record`, `any_other_registry_failure_is_internal_and_keeps_its_diagnostic`, `a_read_the_registry_answers_not_found_as_a_whole_is_internal`, `a_chain_member_without_an_authored_object_is_internal`, `the_type_is_read_as_the_caller`, `a_registry_that_refuses_the_caller_forbids_the_push`, `a_registry_that_does_not_know_the_caller_answers_unauthenticated`, `a_deleted_record_type_is_refused_as_unknown`, `a_revised_record_type_applies_its_new_schema`, `the_subject_rule_reads_the_whole_chain_together`, and the property test `any_json_is_answered_without_a_panic` (record types, with the SDK's generated schemas in a mock types registry).

### Intake Checks

- [x] `p1` - **ID**: `cpt-cf-construct-dod-record-intake-checks`

Intake **MUST** authorize the connector for the named tenant once, refuse a record with an `id`, a broken type, a connector that is off, an observation before the tenant's retention period began, or, for a record about a subject, personalization off or an erasure under way, and only then insert the identity and hand the record off, in one transaction that commits only when processing took it. A refused record, or one processing does not take, **MUST NOT** store anything.

**Implements**:
- `cpt-cf-construct-flow-record-intake-submit`

**Touches**:
- DB Table: `construct__record_ids`, `construct__subject_settings` (read)

**Verified by**: `a_valid_record_is_received_handed_off_and_its_identity_kept`, `the_same_identity_again_is_a_repeat_and_changes_nothing`, `the_identity_is_tenant_connector_provenance_and_version`, `a_record_with_an_id_is_refused_without_naming_its_type`, `a_record_that_breaks_its_type_is_refused_with_the_place_and_nothing_is_stored`, `a_connector_that_is_off_is_refused`, `personalization_off_for_the_subject_is_refused`, `a_new_subject_takes_the_tenant_default`, `an_erasure_under_way_is_refused_even_with_personalization_on`, `the_subject_settings_of_another_tenant_do_not_apply`, `a_record_without_a_subject_skips_the_subject_checks`, `a_connector_without_permission_is_refused_before_the_record_is_checked`, `a_connector_authorized_only_for_its_own_tenant_cannot_write_into_another`, `a_retryable_policy_failure_is_unavailable`, `an_unanswered_policy_request_is_unavailable`, `any_other_policy_failure_is_internal_and_hides_its_cause`, `a_hand_off_that_refuses_leaves_no_identity_so_the_record_can_be_sent_again`, `a_record_not_taken_within_the_receive_window_is_unavailable_and_keeps_nothing`, `an_identity_insert_past_the_receive_window_is_rolled_back_before_the_hand_off`, `the_check_and_the_insert_share_one_receive_window`, `a_check_and_an_insert_that_fit_in_the_receive_window_together_take_the_record`, `a_record_taken_after_its_receive_window_is_named_in_a_warning_and_a_late_repeat_is_not`, `a_record_observed_before_the_tenants_retention_period_is_refused_and_one_within_it_taken`, `intake_asks_for_the_record_resource_with_the_named_tenant`, `every_refusal_reason_has_its_wire_code`, `an_observed_at_in_lower_case_form_is_read`, `an_observed_at_that_is_no_real_date_is_refused_with_its_place` (service), and `a_scope_over_several_tenants_reads_only_the_named_tenants_row` (subject settings repository). The policy service is a stub; the real AuthZ resolver was not run. No test cancels a request mid-transaction.

### Record Identity Table

- [x] `p1` - **ID**: `cpt-cf-construct-dod-record-intake-storage`

The system **MUST** supply a migration, `m003_record_ids`, that creates `construct__record_ids` (tenant, record key, connector, provenance, version, optional subject, time received) with the primary key (tenant, record key) and the index `idx_construct__record_ids__subject`, and drops the foundation's placeholder table `construct__foundation_notes`, and a migration, `m004_record_ids_key_only`, that drops the provenance and version columns, since a provenance can hold record content; it is safe to run twice. `initial_001` and `m003_record_ids` are not edited. The record key (`RecordKey`, which only the hashing builds) is the SHA-256, in hex, of the connector, the provenance and the version, each prefixed with its length as an 8-byte big-endian integer so that no two identities give the same input, because the identity can be longer than a MySQL key. The repository receives the key, never the parts. The encoding **MUST NOT** change: the parts are not stored, so a stored key cannot be computed again. The entity is tenant-scoped for the secure ORM.

**Implements**:
- `cpt-cf-construct-flow-record-intake-submit`

**Touches**:
- DB Table: `construct__record_ids` (`cpt-cf-construct-dbtable-record-ids`), `construct__foundation_notes` (dropped)

**Verified by**: `every_backend_keys_the_table_by_tenant_then_record_key`, `the_placeholder_note_table_is_dropped` (runs the migrations on SQLite and checks the table is gone), `the_identity_table_keeps_no_provenance_or_version` (runs the migrations on SQLite, checks the two columns are gone and the step runs twice), `a_row_stored_before_the_upgrade_still_makes_a_resend_a_repeat`, `identifiers_are_namespaced_and_within_63_bytes`, `the_names_sort_in_the_order_the_migrations_must_run` (migrations), `a_new_identity_is_inserted`, `a_second_insert_of_the_same_identity_is_a_repeat`, `an_insert_outside_the_scope_is_forbidden_and_stores_nothing`, `the_key_separates_the_parts_of_the_identity`, `the_key_encoding_does_not_change` (repository). The SQLite DDL runs in every test; the MySQL and PostgreSQL DDL is only asserted as text. No test: the `down` step.

### Connector Switch

- [x] `p1` - **ID**: `cpt-cf-construct-dod-record-intake-connector-switch`

Intake **MUST** read whether a connector is on through one interface. Its first version **MUST** take the deployment config: every connector is on unless `connectors_off` lists its identity, a UUID. A value that is not a UUID **MUST** stop the gear from starting, and a UUID in another spelling is the same connector.

**Implements**:
- `cpt-cf-construct-flow-record-intake-submit`

**Verified by**: `a_connector_that_is_off_is_refused` (service), and the config tests `both_keys_are_read`, `a_connector_that_is_not_a_uuid_is_rejected`, `a_connector_in_another_spelling_is_the_same_connector`.

### Hand-off

- [x] `p1` - **ID**: `cpt-cf-construct-dod-record-intake-hand-off`

A received record **MUST** go to processing through one interface that returns at once and can refuse. It **MUST** carry the tenant, the connector identity and the record, and **MUST NOT** carry the caller's security context or scope; processing builds its own for the tenant. Where processing is not configured, the wired-in hand-off **MUST** take every record and emit the drop event, so intake answers `202` and keeps the identity; where it is configured, the hand-off **MUST** put the record on a bounded queue and refuse when the queue is full. A hand-off that refuses **MUST** leave no identity behind.

**Implements**:
- `cpt-cf-construct-algo-record-intake-hand-off`

**Verified by**: `without_a_planner_the_hand_off_drops_the_record_with_an_event` (stub), `until_the_planner_exists_a_record_is_received_and_dropped_with_an_event`, `a_hand_off_that_refuses_leaves_no_identity_so_the_record_can_be_sent_again` (service), `until_the_planner_exists_a_record_gets_202_and_a_resend_200` (routes), and the recording hand-off in every received-record test.

### Drop Event

- [x] `p1` - **ID**: `cpt-cf-construct-dod-record-intake-drop-event`

The system **MUST** define one content-free drop event (tenant, subject, connector, record key, record type, stage, reason), which names neither the provenance nor the version and write it to the structured log until the Audit gear ships.

**Implements**:
- `cpt-cf-construct-algo-record-intake-drop-event`

**Verified by**: `a_drop_event_names_the_record_its_stage_and_its_reason`, `the_drop_event_is_logged_without_record_content` (captures the log). The stub, the Sensitive-Data Checks and Admission emit it today (`a_failed_check_drops_the_record_with_a_drop_event`, `an_admission_drop_is_logged_in_the_record_drop_shape_without_content`); processing emits it for the Planner, the writer and the worker (`a_conflict_on_every_rerun_drops_the_record_at_the_writer`).

### Intake Route

- [x] `p1` - **ID**: `cpt-cf-construct-dod-record-intake-route`

The system **MUST** register `POST /construct/v1/records` with OperationBuilder, authenticated, with the `tenant` query parameter, answering `202` received, `200` repeat, `422` refused and `503` when processing cannot take the record (a full queue), and RFC 9457 problems for every error. Only the route adds the `422` to a refusal. A refusal is logged once, at info level, where it is mapped. The foundation's placeholder route, client operations, service, repository, entity and note model **MUST** be gone.

**Implements**:
- `cpt-cf-construct-flow-record-intake-submit`

**Touches**:
- API: `POST /construct/v1/records` (the DESIGN's `POST /api/construct/v1/records` behind the gateway prefix)

**Verified by**: `a_received_record_gets_202`, `a_repeat_gets_200`, `a_refused_record_gets_422_naming_type_place_and_rule`, `a_record_with_an_id_gets_422`, `a_connector_without_permission_gets_403`, `a_request_without_a_tenant_gets_a_problem_and_takes_nothing`, `a_body_that_is_not_json_gets_a_problem`, `until_the_planner_exists_a_record_gets_202_and_a_resend_200` (routes), `refused_on_the_route_is_422_naming_the_type_the_place_and_the_rule`, `refused_for_an_in_process_caller_carries_no_http_status`, `a_refusal_of_the_whole_record_names_the_record_as_the_place`, `other_errors_map_the_same_on_the_route_and_in_process` (error mapping), `each_outcome_has_its_wire_name` (DTO).

### Record Forget

- [x] `p1` - **ID**: `cpt-cf-construct-dod-record-intake-forget`

The system **MUST** register `POST /construct/v1/records/forget` with OperationBuilder, authenticated, with the `tenant` query parameter, answering `200` with the counts, and RFC 9457 problems for every error. The service **MUST** decide each subject's facts by `cpt-cf-construct-algo-record-intake-forget-decide`, write them in one plan per subject, remove a subject's record identities, only those sent for that subject, after that subject's write is done, and log one audit event without content per subject. A failed write, one that may have landed, and a link that could not be deleted **MUST** keep the identities of that subject and of every later one and answer `503`. The audit event **MUST** be logged once the subject's write is done, before its identities are removed.

**Implements**:
- `cpt-cf-construct-flow-record-intake-forget`
- `cpt-cf-construct-algo-record-intake-forget-decide`

**Touches**:
- API: `POST /construct/v1/records/forget`
- DB Table: `construct__record_ids` (`cpt-cf-construct-dbtable-record-ids`)

**Verified by**: `a_fact_goes_only_when_every_record_it_came_from_is_forgotten_and_no_person_wrote_it`, `a_fact_whose_value_a_forgotten_record_wrote_goes_though_another_record_or_a_person_bore_it_out`, `a_fact_goes_with_what_it_owns_only_when_all_of_it_goes`, `an_owner_kept_for_a_fact_it_owns_goes_when_a_later_forget_takes_that_fact`, `a_place_from_before_places_named_records_counts_as_where_its_record_taught_the_fact`, `a_connector_forgets_its_record_in_one_write_and_its_identity_goes`, `a_forget_asks_the_policy_service_to_forget_records_of_the_named_tenant`, `a_forget_whose_identities_cannot_go_still_logs_what_it_wrote`, `a_forget_the_platform_refuses_or_of_no_or_too_many_or_too_long_records_changes_nothing`, `a_record_at_the_longest_provenance_and_version_is_forgotten`, `a_fact_under_review_stays_without_the_record_and_is_counted`, `a_failed_write_is_never_taken_as_written_and_a_repeat_finishes_the_forget`, `a_forget_that_cannot_read_the_reviews_writes_nothing_and_keeps_the_identities` (service), `a_forgotten_record_leaves_the_nodes_that_stay_and_takes_its_links`, `a_forget_whose_link_stays_is_not_taken_as_written_and_a_repeat_takes_the_link` (graph writer), `a_forget_removes_the_named_identities_of_the_subject_and_no_other` (identities). No test: a record still in the queue when the call answers, which can store its facts afterwards.

### Client in ClientHub

- [x] `p1` - **ID**: `cpt-cf-construct-dod-record-intake-client`

`ConstructClientV1` **MUST** offer `submit_record`, the same operation as the route, returning `RecordOutcome`, and the gear **MUST** register it in ClientHub. Its errors **MUST** carry no HTTP status.

**Implements**:
- `cpt-cf-construct-flow-record-intake-submit`

**Verified by**: `the_client_trait_is_dyn_compatible` (SDK), `refused_for_an_in_process_caller_carries_no_http_status` (error mapping). The local client is a direct call into the service, which the service tests cover; the registration at startup has no test.

## 6. Acceptance Criteria

- [ ] An invalid payload is refused with the schema violation named, and nothing is half-written (`a_record_that_breaks_its_type_is_refused_with_the_place_and_nothing_is_stored`, `a_refused_record_gets_422_naming_type_place_and_rule`).
- [ ] The same record identity a second time answers repeat and changes nothing (`the_same_identity_again_is_a_repeat_and_changes_nothing`, `a_repeat_gets_200`).
- [ ] A connector without permission for the record's tenant is refused (`a_connector_without_permission_is_refused_before_the_record_is_checked`, `a_connector_authorized_only_for_its_own_tenant_cannot_write_into_another`, `a_connector_without_permission_gets_403`).
- [ ] Records are refused while personalization is off or an erasure is under way, and when the connector is off (`personalization_off_for_the_subject_is_refused`, `an_erasure_under_way_is_refused_even_with_personalization_on`, `a_connector_that_is_off_is_refused`).
- [ ] A record of a registered derived type is taken with no type-specific code: one schema check covers every type (`a_valid_record_of_every_derived_type_passes`, `a_record_without_a_subject_skips_the_subject_checks`).
- [ ] Where processing is not configured, a record is answered `202` and dropped with a drop event, and its identity is kept (`until_the_planner_exists_a_record_is_received_and_dropped_with_an_event`, `until_the_planner_exists_a_record_gets_202_and_a_resend_200`).
- [ ] The tests named in this document pass. They run on an in-memory SQLite database.

## 7. Non-Functional Considerations

- **Security**: The connector is taken only from the platform. The tenant comes only from the `tenant` query parameter, never from the record, and the platform must authorize the connector for it before anything is read; every read and the insert run under that one decision's scope. A refusal never repeats a value from the record.
- **Data integrity**: The insert is the repeat check, so two copies sent at once cannot both be received. Record content is never written to a store.
- **Reliability**: An unavailable, slow or throttling types registry is a `503`, never a guess. Both the types registry and the settings service are resolved from ClientHub on each request, so their start order does not matter. The identity is kept only once processing took the record, so a refused hand-off or a cancelled request leaves nothing behind. While the stub is wired in, every received record is taken and dropped: its identity is kept and the record is not processed. A record lost when an instance stops after it was taken leaves its identity behind; a resend is a repeat, as the DESIGN states.
- **Observability**: The intake span carries the tenant and the connector, and every error is logged once, inside it, where it is mapped. A refusal is logged at info level with its reason code, type and place. A drop is a warn-level event under `construct::audit`, with no record content. A connector's forget writes one `records_forgotten` event under `construct::audit` per subject whose write is done, with the counts and no provenance.
- **Performance**: A type's schema is compiled once and kept while the registry serves the same resolved schema. The type chain is revalidated with the registry on every push (a conditional read through the SDK cache), so a parent's revised trait cannot pair with a child read later.
- **Known risk, outside this feature**: the types registry lets any authenticated caller register a type, with no permission check, so a type that derives from the record base can be added by anyone who can log in. Allow-listing types in Construct would contradict `cpt-cf-construct-fr-record-intake` (a new type needs no Construct change); the authorization belongs in the types registry.
- **Rollback**: The migration's `down` drops `construct__record_ids` and does not bring back the placeholder table.
- **Not done by this feature**: see the out-of-scope list in 1.2.
