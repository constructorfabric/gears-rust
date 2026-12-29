---
description: "Splits the p1 scope of the Task Engine gear's PRD and DESIGN into 20 features with their order and dependencies."
---

# Decomposition: Task Engine

**Overall implementation status:**
- [ ] `p1` - **ID**: `cpt-cf-task-engine-status-overall`

<!-- toc -->

- [1. Overview](#1-overview)
- [2. Entries](#2-entries)
  - [2.1 SDK Contract and Domain Model - HIGH](#21-sdk-contract-and-domain-model---high)
  - [2.2 Gear Skeleton, Configuration and Storage Schema - HIGH](#22-gear-skeleton-configuration-and-storage-schema---high)
  - [2.3 Task Types, Queues and Entry Types - HIGH](#23-task-types-queues-and-entry-types---high)
  - [2.4 Authentication, Authorization and Tenant Scope - HIGH](#24-authentication-authorization-and-tenant-scope---high)
  - [2.5 Event History and Event Publishing - HIGH](#25-event-history-and-event-publishing---high)
  - [2.6 Task Creation, Read and Admission - HIGH](#26-task-creation-read-and-admission---high)
  - [2.7 Atomic Claim and Dispatch Order - HIGH](#27-atomic-claim-and-dispatch-order---high)
  - [2.8 Worker Execution: Sessions, Fencing and Completion - HIGH](#28-worker-execution-sessions-fencing-and-completion---high)
  - [2.9 Timers, Timeouts and Background Scans - HIGH](#29-timers-timeouts-and-background-scans---high)
  - [2.10 Retries, Backoff and Manual Retry - HIGH](#210-retries-backoff-and-manual-retry---high)
  - [2.11 Wait Framework and Timer Wait - MEDIUM](#211-wait-framework-and-timer-wait---medium)
  - [2.12 Cancel, Pause and Queue Hold - MEDIUM](#212-cancel-pause-and-queue-hold---medium)
  - [2.13 Entries, Progress, Name and Notes - MEDIUM](#213-entries-progress-name-and-notes---medium)
  - [2.14 Creator Checks and Task Lookup - MEDIUM](#214-creator-checks-and-task-lookup---medium)
  - [2.15 Search and Count - MEDIUM](#215-search-and-count---medium)
  - [2.16 Retention and Table Maintenance - MEDIUM](#216-retention-and-table-maintenance---medium)
  - [2.17 REST API Completion, SDK Clients and Out-of-Process Deployment - HIGH](#217-rest-api-completion-sdk-clients-and-out-of-process-deployment---high)
  - [2.18 Observability, Load Management and Lifecycle - MEDIUM](#218-observability-load-management-and-lifecycle---medium)
  - [2.19 Benchmarks, Capacity Proof and Test Coverage - HIGH](#219-benchmarks-capacity-proof-and-test-coverage---high)
  - [2.20 Idle Claims, Task Targets and Task Sets - HIGH](#220-idle-claims-task-targets-and-task-sets---high)
- [3. Feature Dependencies](#3-feature-dependencies)

<!-- /toc -->

## 1. Overview

This document splits the **p1 scope** of the Task Engine ([PRD](PRD.md), [DESIGN](DESIGN.md), [ADR-0001 to ADR-0020](ADR/)) into features that can be specified, built and tested one after another. p1 is a complete engine: create, claim with leases, heartbeats, retries, timeouts, timer waits, cancel, pause and resume, queue hold, manual retry, names and notes, search, events, SDK and REST, in-process or as its own process. Nothing is implemented yet, so every checkbox is open.

**How the scope was split**:

- **By capability, bottom up.** Contract first, then storage, then security, then the lifecycle in the order a task lives it: create, claim, run, time out, retry. Features that people use to manage or follow tasks come after the lifecycle works.
- **Each feature is a vertical slice.** It owns its domain logic, its repository code, its REST routes, its SDK methods, its metrics, and its tests on all three databases. Two features are different on purpose: the API surface feature makes the whole route set one contract, and the verification feature proves the numbers.
- **One owner per requirement.** Every p1 requirement, principle, constraint and design element is assigned to exactly one feature. Where several features touch the same requirement (for example the REST API or observability), the owner feature holds the definition of done and the others add their part.
- **The p1 contract already carries p2.** The SDK models, the schema and the route table have the fields and routes of p2 (parent/child, dependencies, input, children and event waits, trash, child limit). p1 rejects them with `400` naming the feature; it never accepts and ignores them (PRD §5.4). So each feature lists the p2 parts it must reject.
- **The risky part starts early.** The atomic claim decides the throughput of the engine and depends on work outside this gear. It is step 6 of 12 in the order of §3, right after task creation, and its benchmark can run as soon as it exists.

**Work outside this gear that p1 needs** (the full list for the ToolKit, with what the engine does until each item exists, is in [TOOLKIT-NEEDS.md](TOOLKIT-NEEDS.md)):

| Dependency | Needed by | State |
|---|---|---|
| `toolkit-db` secure claim, parts A and B ([#5477](https://github.com/constructorfabric/gears-rust/issues/5477), [#5478](https://github.com/constructorfabric/gears-rust/issues/5478)) | Atomic claim | Open |
| `toolkit-db` leases with fencing tokens ([#5479](https://github.com/constructorfabric/gears-rust/issues/5479)) | Atomic claim, worker execution | Open |
| `toolkit-db` guarded counters ([#5483](https://github.com/constructorfabric/gears-rust/issues/5483)) | Task creation (backlog), atomic claim (slots), retention (reconciliation) | Open |
| `toolkit-db` and `toolkit-http` shared idempotency keys ([#5480](https://github.com/constructorfabric/gears-rust/issues/5480)) | Task creation | Open |
| `toolkit-db` payload column type with compression ([#5486](https://github.com/constructorfabric/gears-rust/issues/5486)) | Gear foundation | Open |
| `toolkit-db` partitioned retention, fixed partition ring ([#5481](https://github.com/constructorfabric/gears-rust/issues/5481)) | Gear foundation (ring layout), retention | Open |
| `toolkit-taskward` sharded background ownership ([#5482](https://github.com/constructorfabric/gears-rust/issues/5482)) | Timers, retention | Open |
| Event Broker SDK producer (`DbProducer`, outbox) | Event log | SDK crate is in the repository |
| AuthN, AuthZ and Tenant Resolver SDKs, Types Registry SDK | Authorization, type registry | SDK crates are in the repository |

The seven ToolKit items were open when this plan was written. The DESIGN describes each of them as a ToolKit primitive that the engine uses. For each one there is a choice to make before its feature starts: wait for the ToolKit primitive, or build the logic in the gear behind the same interface and move it to the ToolKit later. This plan does not make that choice; it only shows which feature is blocked by which item. The claim and the guarded counters are on the main path (step 5 and step 6 of the order in §3), so they need the decision first.

**Not in this decomposition** (later phases; each gets its own entries when its phase is planned):

- **p2**: derived dedup and supersession, recycle bin, tags, resource references, task-type concurrency limits and overrides, event, input and children waits, progress events, dead-letter queues, parent/child and child limit, dependencies, link authorization, event publishing configuration, task type license, bulk operations, ready-task cache, rate limits, recurring schedules.
- **p3**: checkpoint, runtime configuration, priority aging, match expressions, worker blacklist, reassignment, subject offboarding, task domains.
- **p4**: delegated access and capability tokens.

Design elements that belong to those phases and are therefore not assigned here:

- `cpt-cf-task-engine-design-child-limit`: p2, child concurrency limit (ADR-0019)
- `cpt-cf-task-engine-design-task-trash`: p2, recycle bin
- `cpt-cf-task-engine-design-type-license`: p2, task type license requirement
- `cpt-cf-task-engine-design-cascades`: p2, cascades need parent/child links and dependencies
- `cpt-cf-task-engine-seq-event-wait-condition`: p2, event waits
- `cpt-cf-task-engine-design-caching`: p2, ready-task cache on the Cluster gear
- `cpt-cf-task-engine-design-subject-offboarding`: p3
- `cpt-cf-task-engine-design-delegated-access`: p4

**Open points found while decomposing** (they do not block the first features):

- **Checkpoint.** `cpt-cf-task-engine-fr-task-checkpoint` is `p3`, but the REST API requirement lists `checkpoint` among its routes and the pause requirement says a worker may give a task back with a checkpoint. This plan follows the phase tag: p1 has no checkpoint route. If checkpoint is wanted in p1, it joins the worker execution feature.
- **Creator checks without resource references.** Creator checks are `p1` and resource references are `p2`. In p1 a creator check can therefore name only a required string field of the input.

## 2. Entries

### 2.1 SDK Contract and Domain Model - HIGH

- [ ] `p1` - **ID**: `cpt-cf-task-engine-feature-sdk-contract`

- **Purpose**: Create the `task-engine-sdk` crate: the public trait, the models, the closed enums, the errors and the GTS type definitions. Every other feature builds on these types, and other gears can start to code against them before the engine exists. The contract is the full p1 contract, so it already has the fields that p2 needs.

- **Depends On**: None

- **Scope**:
  - `TaskEngineApi` trait with `SecurityContext` on every method, and the request and response models
  - Closed enums with stable numeric codes and stable wire names: task state (11 states), result code, urgency, wait kind (all four kinds), timer type, cancel mode; every decoder maps an unknown value to `Unknown`
  - `Lease` and `Claimed` types (`task_id`, `domain`, `session_id`, `lease_token`, `lease_epoch`, `attempt`, deadline, `lost` token); the task ID is an opaque value
  - `TaskEngineError` with the platform canonical error categories and the `context.reason` codes
  - GTS base types and well-known instances: task type, queue, entry type, permissions, event types
  - Fields that only p2 uses are in the models from the start: `parent_task_id`, `wait_for_children`, `propagate_cancel`, `predecessors`, `max_active_children`, the `dependency_failed` result

- **Out of scope**:
  - Any behaviour: the trait has no implementation here (local client and REST client come later)
  - REST DTOs and OpenAPI (API surface feature)

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-task-engine-fr-state-result-enums`
  - [ ] `p1` - `cpt-cf-task-engine-interface-client-trait`
  - [ ] `p1` - `cpt-cf-task-engine-interface-gts-types`

- **Design Principles Covered**:

  - `cpt-cf-task-engine-principle-sdk-first`
  - `cpt-cf-task-engine-principle-gts-typed`
  - `cpt-cf-task-engine-principle-domain-model`

- **Design Constraints Covered**:

  - `cpt-cf-task-engine-constraint-no-workflow-engine`

- **Domain Model Entities**:
  - Task, TaskDefinition, TaskResult, TaskError
  - Lease, Claimed, WorkerSession
  - WaitCondition, WaitGroup
  - TaskEntry, TaskEvent, Progress
  - TaskState, TaskResultCode, Urgency, WaitKind

- **Design Components**:

  - `cpt-cf-task-engine-design-domain-model`
  - `cpt-cf-task-engine-design-gts-types`
  - `cpt-cf-task-engine-design-positioning`
  - `cpt-cf-task-engine-design-operational-core`

- **API**:
  - Rust: `task_engine_sdk::TaskEngineApi`, `models`, `error`, `gts`

- **Sequences**: None

- **Data**: None of its own (tables come from the foundation feature)

### 2.2 Gear Skeleton, Configuration and Storage Schema - HIGH

- [ ] `p1` - **ID**: `cpt-cf-task-engine-feature-gear-foundation`

- **Purpose**: Create the `task-engine` gear crate with its layers, its configuration, and the complete p1 database schema on PostgreSQL, MySQL/MariaDB and SQLite. After this feature the gear starts inside the example server, runs its migrations, and every later feature only adds behaviour on tables that already exist.

- **Depends On**: `cpt-cf-task-engine-feature-sdk-contract`

- **Scope**:
  - Crate layout (`api/rest`, `domain`, `infra`), `#[toolkit::gear]` wiring, lifecycle with `CancellationToken`, registration in `cf-gears-example-server`
  - `TaskEngineConfig` with every p1 setting and its default, validated at start
  - Migrations and SeaORM entities (with `Scopable`) for all p1 tables, including the split into immutable, live and terminal task tables
  - Columns and tables that only p2 uses but the p1 schema must already carry: parent and dependency columns, `te_dependencies`, all four wait kinds
  - Portable JSON storage and the MySQL forms of every partial index
  - The fixed partition ring of the history tables (`ring_slot`, `te_ring_state`): all partitions are created once by the migrations; recycling them is the retention feature
  - zstd compression of stored payloads with the magic prefix and codec byte
  - Repository traits and a test-support module that runs the same tests on all three databases
  - REST plumbing shared by all handlers: `OperationBuilder` route registration, RFC 9457 error mapping, extractors

- **Out of scope**:
  - Any task behaviour
  - Tables of later phases: `te_supersede_heads`, `te_tags`, `te_resource_refs`, `te_event_inbox` (p2), `te_worker_blacklist` (p3)
  - More than one task domain: p1 has one domain, the router always returns it

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-task-engine-nfr-compression`

- **Design Principles Covered**:

  - `cpt-cf-task-engine-principle-operation-builder`
  - `cpt-cf-task-engine-principle-rfc9457`

- **Design Constraints Covered**:

  - `cpt-cf-task-engine-constraint-single-binary`
  - `cpt-cf-task-engine-constraint-multi-sql`

- **Domain Model Entities**:
  - Persistence entities for every p1 table
  - TaskEngineConfig

- **Design Components**:

  - `cpt-cf-task-engine-design-layers`
  - `cpt-cf-task-engine-design-overview`
  - `cpt-cf-task-engine-design-drivers`
  - `cpt-cf-task-engine-tech-dependencies`
  - `cpt-cf-task-engine-design-internal-deps`
  - `cpt-cf-task-engine-design-external-deps`
  - `cpt-cf-task-engine-design-deployment`
  - `cpt-cf-task-engine-design-config`
  - `cpt-cf-task-engine-component-model`

- **API**:
  - None (no public route yet; the gear exposes only its lifecycle)

- **Sequences**: None

- **Data**:

  - `cpt-cf-task-engine-design-db-schemas`
  - `cpt-cf-task-engine-design-live-history-split`
  - `cpt-cf-task-engine-design-mysql-partial-indexes`

### 2.3 Task Types, Queues and Entry Types - HIGH

- [ ] `p1` - **ID**: `cpt-cf-task-engine-feature-type-registry`

- **Purpose**: Register and resolve the GTS entities that describe work: task types, queues and entry types. Creation, claim and every limit read their settings from here, so this feature fixes how defaults are resolved and which types and queues the engine trusts.

- **Depends On**: `cpt-cf-task-engine-feature-sdk-contract`, `cpt-cf-task-engine-feature-gear-foundation`

- **Scope**:
  - Provisioning of the engine's own GTS types and instances at start (`type_provisioning`)
  - Resolution of a task type by its versioned ID: input and output schemas, timeouts, retry policy, traits
  - Resolution of a queue: kind, order (`fifo` or `round_robin`), limits, timeouts; the built-in `default` queue
  - Type defaults resolution: request, then type, then queue, then global default
  - Trust rules: type, queue and entry type settings are untrusted input; each setting is validated and capped by platform limits before the engine uses it
  - An in-memory cache of resolved types and queues, refreshed on registry change

- **Out of scope**:
  - Behaviour of the traits of later phases: `dedup`, `supersede`, `license` (p2)
  - Runtime configuration updates through the API (p3)
  - Dead-letter queues (`kind = dead_letter`, p2)

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-task-engine-fr-gts-task-type`
  - [ ] `p1` - `cpt-cf-task-engine-fr-gts-queue`
  - [ ] `p1` - `cpt-cf-task-engine-fr-gts-entry-type`
  - [ ] `p1` - `cpt-cf-task-engine-fr-type-trust`

- **Design Principles Covered**: None

- **Design Constraints Covered**: None

- **Domain Model Entities**:
  - TaskType, Queue, EntryType (GTS entities)
  - Resolved type and queue settings

- **Design Components**: None of its own (it builds on the services of `cpt-cf-task-engine-component-services`)

- **API**:
  - None (types and queues are registered through the Types Registry, not through this gear's API)

- **Sequences**: None

- **Data**: None of its own (tables come from the foundation feature)

### 2.4 Authentication, Authorization and Tenant Scope - HIGH

- [ ] `p1` - **ID**: `cpt-cf-task-engine-feature-authz`

- **Purpose**: Put every entry point behind the platform security stack. Each call is authenticated, checked by the PDP for one action, and limited to the caller's tenant scope in the database. This comes before any task route so that no route is ever written without it.

- **Depends On**: `cpt-cf-task-engine-feature-gear-foundation`, `cpt-cf-task-engine-feature-type-registry`

- **Scope**:
  - `SecurityContext` from the AuthN Resolver on every REST call; the same checks for an in-process SDK call
  - PolicyEnforcer (PEP) with the task and queue actions of p1: `create`, `read`, `claim`, `cancel`, `pause`, `retry`, `update`, `resolve`, `expedite`, `lookup`, `admin`, and queue `read` and `configure`
  - PDP constraints compiled to an `AccessScope` and applied through `SecureConn` to every read and write
  - Fail closed: PDP says no gives `403`; PDP cannot be reached gives `503`; nothing changes in both cases
  - No PDP call inside a database transaction
  - Tenant hierarchy and barriers from the Tenant Resolver; `created_by` and `owner_id` are sent to the PDP as resource properties
  - Access policies by task type and by queue; worker principals and the least-privilege worker action set
  - The short, reviewed list of places that may read without a scope (`allow_all()` list)
  - A task the caller may not read answers `404`, the same as a missing task

- **Out of scope**:
  - Creator checks and the task lookup for resource gears (own feature)
  - Subject offboarding (p3), delegated access and capability tokens (p4), license checks (p2)
  - Group-scoped policies through the Resource Group Resolver (p2)

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-task-engine-fr-authn`
  - [ ] `p1` - `cpt-cf-task-engine-fr-authz`
  - [ ] `p1` - `cpt-cf-task-engine-fr-tenant-scoping`
  - [ ] `p1` - `cpt-cf-task-engine-fr-resource-path-access`
  - [ ] `p1` - `cpt-cf-task-engine-fr-worker-principals`
  - [ ] `p1` - `cpt-cf-task-engine-nfr-tenant-isolation`
  - [ ] `p1` - `cpt-cf-task-engine-nfr-security`

- **Design Principles Covered**:

  - `cpt-cf-task-engine-principle-secure-by-default`
  - `cpt-cf-task-engine-principle-tenant-scope`
  - `cpt-cf-task-engine-principle-fail-closed`

- **Design Constraints Covered**: None

- **Domain Model Entities**:
  - Permission (GTS instances)
  - AccessScope

- **Design Components**:

  - `cpt-cf-task-engine-design-authz`
  - `cpt-cf-task-engine-design-authz-model`
  - `cpt-cf-task-engine-design-sdk-security`

- **API**:
  - None of its own: it guards every route of the other features

- **Sequences**: None

- **Data**: None of its own (tables come from the foundation feature)

### 2.5 Event History and Event Publishing - HIGH

- [ ] `p1` - **ID**: `cpt-cf-task-engine-feature-event-log`

- **Purpose**: Write an immutable event for every change of a task, and publish lifecycle events to the Event Broker through a transactional outbox. Every later feature calls this in its own transaction, so it must exist before the first state change is implemented.

- **Depends On**: `cpt-cf-task-engine-feature-sdk-contract`, `cpt-cf-task-engine-feature-gear-foundation`

- **Scope**:
  - Append to `te_events` in the same transaction as the change; one event per transition, with actor, time and reason
  - The p1 event types and their GTS schemas, including `taskPaused`, `taskUnpaused`, `queueHeld`, `queueReleased`
  - Publishing through `event_broker_sdk::DbProducer` and the ToolKit outbox; delivery is at-least-once and in order per task
  - Paged read of a task's events (`GET /tasks/{id}/events`, keyset cursor)
  - Events carry resource references by type and ID only, never authorization data

- **Out of scope**:
  - Progress events and per-type publishing configuration (p2)
  - The event consumer for event waits (p2)
  - Removing old event partitions (retention feature)

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-task-engine-fr-event-history`
  - [ ] `p1` - `cpt-cf-task-engine-fr-event-publishing`
  - [ ] `p1` - `cpt-cf-task-engine-fr-event-type-suppression`

- **Design Principles Covered**: None

- **Design Constraints Covered**: None

- **Domain Model Entities**:
  - TaskEvent
  - Typed lifecycle events

- **Design Components**: None of its own (it builds on the services of `cpt-cf-task-engine-component-services`)

- **API**:
  - GET /tasks/{id}/events

- **Sequences**: None

- **Data**: None of its own (tables come from the foundation feature)

### 2.6 Task Creation, Read and Admission - HIGH

- [ ] `p1` - **ID**: `cpt-cf-task-engine-feature-task-create`

- **Purpose**: Create a task safely and read it back. This is the first end-to-end slice: a caller sends a request, the engine validates it, checks admission, stores the task and its first event, and answers the same task again when the request is repeated.

- **Depends On**: `cpt-cf-task-engine-feature-type-registry`, `cpt-cf-task-engine-feature-authz`, `cpt-cf-task-engine-feature-event-log`

- **Scope**:
  - `POST /tasks`: validation of the input against the type's schema, defaults resolution, `created_by` set by the server, urgency (`critical` needs `expedite`)
  - Idempotent create with the caller's key: unique per tenant and creator, request fingerprint, same key and same payload returns the existing task, same key and other payload is rejected; a missing key gives `428`
  - Payload limit: input, context and output together at most 64 KiB, checked on every write that changes a payload (`413`)
  - Queue depth admission: sampled queue-wide and domain-wide ceilings before the transaction, exact per-tenant counters inside it (`429` with `QUEUE_DEPTH_LIMIT`)
  - First state: `queued`, or `scheduled` when `run_after` is in the future (the first state `paused` is only for a child of a paused parent, p2)
  - `GET /tasks/{id}` with bounded embedded lists (latest 50 events and 50 entries)
  - The phase gate on create: `parent_task_id`, `predecessors` and `max_active_children` are rejected with `400` `FEATURE_NOT_AVAILABLE` naming the feature, never accepted and ignored

- **Out of scope**:
  - Derived dedup identity and supersession (p2)
  - Parent and predecessor links (p2); license check (p2)
  - Creator checks (creator authority feature)
  - Moving a `scheduled` task to `queued` when its time comes (timers feature)

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-task-engine-fr-task-create`
  - [ ] `p1` - `cpt-cf-task-engine-fr-structured-io`
  - [ ] `p1` - `cpt-cf-task-engine-fr-idempotent-create`
  - [ ] `p1` - `cpt-cf-task-engine-fr-queue-depth`
  - [ ] `p1` - `cpt-cf-task-engine-nfr-payload-size`

- **Design Principles Covered**: None

- **Design Constraints Covered**:

  - `cpt-cf-task-engine-constraint-payload-size`
  - `cpt-cf-task-engine-constraint-idempotency-key`

- **Domain Model Entities**:
  - Task (immutable part and live state)
  - Idempotency record
  - Tenant backlog counters

- **Design Components**:

  - `cpt-cf-task-engine-component-services`

- **API**:
  - POST /tasks
  - GET /tasks/{id}
  - Rust: `create_task`, `get_task`

- **Sequences**: None

- **Data**: None of its own (tables come from the foundation feature)

### 2.7 Atomic Claim and Dispatch Order - HIGH

- [ ] `p1` - **ID**: `cpt-cf-task-engine-feature-claim-dispatch`

- **Purpose**: Give queued tasks to workers: at most one worker per task, in the promised order, inside the concurrency limits, and fairly between tenants. This is the hardest part of p1 and it decides the throughput of the engine, so it starts as early as possible and has its own benchmark.

- **Depends On**: `cpt-cf-task-engine-feature-task-create`

- **Scope**:
  - `POST /tasks/claim`: long-poll up to 50 s, several tasks per call, at most `claim_max_queues` queues of one domain
  - The claim protocol of ADR-0008: pick candidates without locks, reserve counter rows in a fixed order, take the task rows with guarded updates, settle the counters
  - Order: `critical` tasks first, then rotation between the queues of the claim; inside a queue, priority then age (`fifo`) or one task per tenant in turn (`round_robin`)
  - Queue concurrency limits, queue-wide and per tenant, exact, on counter rows
  - The scan budgets per claim, and the separate bound of the critical pass
  - The lease on each claimed task: `lease_token`, `lease_epoch`, assignment deadline; `attempt` is increased on claim
  - The worker session row: the first claim that takes a task opens it, and every lease belongs to it
  - Signals that wake waiting claims when a task becomes ready (`newTask`), with a polling fallback
  - Queue introspection: `GET /queues` and `GET /queues/{id}` with depth, running count, limits, counts per state, hold state and domain set
  - The global lock order for all transactions of the gear

- **Out of scope**:
  - Task-type concurrency limits and limit overrides (p2); worker blacklist and priority aging (p3)
  - Heartbeats and session expiry (worker execution feature)
  - The ready-task cache on the Cluster gear (p2)
  - More than one task domain (p3); a claim that names another domain gets `TASK_DOMAIN_MISMATCH`

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-task-engine-fr-assignment`
  - [ ] `p1` - `cpt-cf-task-engine-fr-priority-dispatch`
  - [ ] `p1` - `cpt-cf-task-engine-fr-tenant-fairness`
  - [ ] `p1` - `cpt-cf-task-engine-fr-queue-concurrency`
  - [ ] `p1` - `cpt-cf-task-engine-fr-queue-introspection`
  - [ ] `p1` - `cpt-cf-task-engine-nfr-latency`

- **Design Principles Covered**: None

- **Design Constraints Covered**: None

- **Domain Model Entities**:
  - Lease, WorkerSession
  - Concurrency slot counters (queue and tenant)

- **Design Components**:

  - `cpt-cf-task-engine-component-signals`

- **API**:
  - POST /tasks/claim
  - GET /queues
  - GET /queues/{id}
  - Rust: `claim_tasks`

- **Sequences**: None

- **Data**:

  - `cpt-cf-task-engine-design-lock-order`

### 2.8 Worker Execution: Sessions, Fencing and Completion - HIGH

- [ ] `p1` - **ID**: `cpt-cf-task-engine-feature-worker-execution`

- **Purpose**: Let a worker run a claimed task to its end: start it, keep its lease alive, give it back, or finish it with a result. A worker that lost its lease can change nothing. With this feature the main use case works from create to complete.

- **Depends On**: `cpt-cf-task-engine-feature-claim-dispatch`

- **Scope**:
  - `start`, `complete` (success or failure with a structured result), `release` (at once or with a delay)
  - Batch heartbeat: one call per worker process renews the session and all its leases, without a PDP call; the answer reports `pause_requested`, cancel requests and lost leases per task
  - Lease fencing on every worker write: token, subject and state in one guarded update; a stale token gets `409` `LEASE_LOST`
  - Scope-loss release: when the worker's scope no longer covers the task, the engine gives the task back and answers `403` `CLAIM_REVOKED`
  - Validation of the output against the type's output schema; replay of the same completion is safe
  - The single terminal path `finalize()`: move the task to its result row, free slots and backlog counters, write the event
  - The state machine with its guards for the p1 states and moves
  - SDK lease handle: the heartbeat loop, the `lost` token, and the rule for dropped work (a handler that panics, returns without an outcome or misses its touch interval is reported as a retryable failure; work the SDK stops itself is released)
  - At-least-once execution: `lease_epoch` as the fence for systems outside the engine

- **Out of scope**:
  - Session expiry and all deadline scans (timers feature)
  - What happens after a failure: retry or final failure (retry feature)
  - Checkpoint (`fr-task-checkpoint` is p3), reassignment and accept (p3)
  - The `CHILDREN_PENDING` rule and cascades to children or successors (p2)

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-task-engine-fr-heartbeat`
  - [ ] `p1` - `cpt-cf-task-engine-fr-release`
  - [ ] `p1` - `cpt-cf-task-engine-fr-lease-fencing`
  - [ ] `p1` - `cpt-cf-task-engine-fr-execution-semantics`
  - [ ] `p1` - `cpt-cf-task-engine-usecase-create-execute`

- **Design Principles Covered**:

  - `cpt-cf-task-engine-principle-fenced-execution`

- **Design Constraints Covered**: None

- **Domain Model Entities**:
  - Task live state, TaskResult, TaskError
  - Lease, WorkerSession

- **Design Components**:

  - `cpt-cf-task-engine-design-state-machine`
  - `cpt-cf-task-engine-design-terminal-transition`
  - `cpt-cf-task-engine-design-sequences`

- **API**:
  - POST /tasks/{id}/start
  - POST /tasks/heartbeat
  - POST /tasks/{id}/release
  - POST /tasks/{id}/complete
  - Rust: `start_task`, `complete_task`, `release_task`, `Lease`

- **Sequences**:

  - `cpt-cf-task-engine-seq-create-claim-execute-complete`

- **Data**: None of its own (tables come from the foundation feature)

### 2.9 Timers, Timeouts and Background Scans - HIGH

- [ ] `p1` - **ID**: `cpt-cf-task-engine-feature-timers`

- **Purpose**: Make every deadline fire, on time and exactly once, on a deployment with several instances. Without this feature a crashed worker holds its tasks forever and a delayed task never starts.

- **Depends On**: `cpt-cf-task-engine-feature-worker-execution`

- **Scope**:
  - The durable timer wheel on `te_timers` for rare, absolute deadlines: scheduled start, queue timeout, lifetime, SLA, wait timeout, graceful-cancel escalation; rebuilt after a restart
  - Deadline scans on columns for the frequent deadlines: assignment and execution timeouts
  - The session scan: a session without heartbeats expires with all its leases; its tasks are requeued as liveness failures, except a task past its execution deadline, which ends `timed_out`
  - One precedence rule for both scans, so the result does not depend on which scan finds the task first
  - `scheduled` to `queued` at `run_after`
  - Queue timeout that does not count paused time or time in a held queue (hook used by the pause and hold feature)
  - SLA breach raises `slaBreached` and does not stop the task
  - How background work is shared between instances: shards, leader locks through `toolkit_db::advisory_locks`, and scan intervals

- **Out of scope**:
  - Wait timeouts for p2 wait kinds
  - Recurring schedules (future scope)

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-task-engine-fr-timeouts`
  - [ ] `p1` - `cpt-cf-task-engine-fr-delayed-enqueue`
  - [ ] `p1` - `cpt-cf-task-engine-nfr-timer-accuracy`

- **Design Principles Covered**: None

- **Design Constraints Covered**: None

- **Domain Model Entities**:
  - Timer
  - Deadline columns of the live task state
  - WorkerSession

- **Design Components**:

  - `cpt-cf-task-engine-design-bg-scaling`

- **API**:
  - None (background work; its effects are visible through task state and events)

- **Sequences**: None

- **Data**: None of its own (tables come from the foundation feature)

### 2.10 Retries, Backoff and Manual Retry - HIGH

- [ ] `p1` - **ID**: `cpt-cf-task-engine-feature-retry`

- **Purpose**: Decide what happens after a failure. A retryable failure runs again after a backoff until the attempts are used up; then the task ends as `failed`. An owner can run a failed task again by hand.

- **Depends On**: `cpt-cf-task-engine-feature-worker-execution`, `cpt-cf-task-engine-feature-timers`

- **Scope**:
  - Retry policy per task type: maximum attempts, `fixed`, `linear` or `exponential` backoff, maximum delay, jitter
  - Classification of a failure: retryable or not, and whose fault it is (task or worker); liveness failures count against the worker
  - `running` to `scheduled` with `run_after` at the end of the backoff, then back to `queued` by the timer wheel
  - Final failure: `failed` in p1, because dead-letter queues are p2
  - An execution timeout or a lifetime timeout ends the task and is never retried
  - Manual retry `POST /tasks/{id}/retry` (actions `retry` and `create`): `failed` to `queued`, retry budgets reset, history kept

- **Out of scope**:
  - Dead-letter queues and the DLQ list (p2)
  - Bulk retry (p2)
  - Renewal of creator checks on a manual retry (creator authority feature)

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-task-engine-fr-retry`
  - [ ] `p1` - `cpt-cf-task-engine-fr-task-retry`
  - [ ] `p1` - `cpt-cf-task-engine-usecase-retry`

- **Design Principles Covered**: None

- **Design Constraints Covered**: None

- **Domain Model Entities**:
  - RetryPolicy
  - TaskError (retryable, fault)

- **Design Components**: None of its own (it builds on the services of `cpt-cf-task-engine-component-services`)

- **API**:
  - POST /tasks/{id}/retry
  - Rust: `retry_task`

- **Sequences**:

  - `cpt-cf-task-engine-seq-retry-with-backoff`

- **Data**: None of its own (tables come from the foundation feature)

### 2.11 Wait Framework and Timer Wait - MEDIUM

- [ ] `p1` - **ID**: `cpt-cf-task-engine-feature-waits`

- **Purpose**: Let a worker park its task until something happens, and free the worker meanwhile. p1 ships the framework and the timer kind. The contract and the storage already have all four kinds, so input, children and event waits arrive in p2 without a breaking change.

- **Depends On**: `cpt-cf-task-engine-feature-worker-execution`, `cpt-cf-task-engine-feature-timers`

- **Scope**:
  - `POST /tasks/{id}/wait-conditions` by the lease holder only: park the task (`waiting`), free its slot, clear its lease, consume the SDK `Lease`
  - A wait group with `all` or `any`, at most 16 conditions, and an optional timeout that fails or resumes the task
  - Timer condition: resume at `resume_at`, through the timer wheel
  - Resume: the task goes back to `queued` with `resume_pending`, so the next claim does not increase `attempt` and returns the resolved data
  - `GET /tasks/{id}/wait-conditions`
  - The per-tenant counter of waiting tasks and its limit
  - The phase gate: an event, input or children condition is rejected with `400` `FEATURE_NOT_AVAILABLE` naming the feature

- **Out of scope**:
  - Input, children and event wait kinds, and the resolve call (p2); match expressions (p3)
  - A wait set by an API consumer: only the lease holder may park a task

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-task-engine-fr-wait-conditions`
  - [ ] `p1` - `cpt-cf-task-engine-fr-wait-timer`

- **Design Principles Covered**: None

- **Design Constraints Covered**: None

- **Domain Model Entities**:
  - WaitCondition, WaitGroup
  - Tenant wait counters

- **Design Components**: None of its own (it builds on the services of `cpt-cf-task-engine-component-services`)

- **API**:
  - POST /tasks/{id}/wait-conditions
  - GET /tasks/{id}/wait-conditions
  - Rust: `set_wait`

- **Sequences**: None

- **Data**: None of its own (tables come from the foundation feature)

### 2.12 Cancel, Pause and Queue Hold - MEDIUM

- [ ] `p1` - **ID**: `cpt-cf-task-engine-feature-stop-controls`

- **Purpose**: The three ways to stop work in p1: cancel one task, pause and resume one task, and hold a whole queue. They share the same questions (what happens to a running task, to timers and to capacity), so they are built together.

- **Depends On**: `cpt-cf-task-engine-feature-worker-execution`, `cpt-cf-task-engine-feature-timers`

- **Scope**:
  - Cancel with three modes: `requested` and `graceful` end an unleased task at once and only flag a leased one; `graceful` escalates after the grace time; `forced` ends the task and overrides `cancellable = false`
  - Pause and resume of one task by its creator, its owner subject or a tenant admin (action `pause`): `queued` to `paused`; other states keep their state and become `paused` when they would become `queued`; a running task only gets `pause_requested`
  - `pause_root_id`: each pause remembers which task started it, and a resume touches only its own pause
  - Pause and capacity: the paused task leaves the queue depth and counts toward the tenant's deferred limit (pause can get `429`; resume is never refused); the queue timeout stops, lifetime and SLA continue
  - Queue hold and release by an admin (queue action `configure`): no task of a held queue is claimed, running tasks finish, creation continues; `reason` is required; the hold is visible in queue introspection
  - Held time accounting (`held_total_ms`, `held_base_ms`), so time in a held queue is not counted toward the queue timeout, and the release sweep
  - Events for all of them, with who did it and why

- **Out of scope**:
  - Cascades to children and successors (`propagate_cancel`, pause of child tasks): p2 with parent/child
  - Recycle bin (p2); bulk cancel (p2)

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-task-engine-fr-task-cancel`
  - [ ] `p1` - `cpt-cf-task-engine-fr-task-pause`
  - [ ] `p1` - `cpt-cf-task-engine-fr-queue-hold`

- **Design Principles Covered**: None

- **Design Constraints Covered**: None

- **Domain Model Entities**:
  - Task live state (pause and cancel flags)
  - QueueHold

- **Design Components**:

  - `cpt-cf-task-engine-design-task-pause`

- **API**:
  - POST /tasks/{id}/cancel
  - POST /tasks/{id}/pause
  - POST /tasks/{id}/resume
  - POST /admin/queues/{id}/hold
  - POST /admin/queues/{id}/release

- **Sequences**: None

- **Data**: None of its own (tables come from the foundation feature)

### 2.13 Entries, Progress, Name and Notes - MEDIUM

- [ ] `p1` - **ID**: `cpt-cf-task-engine-feature-task-tracking`

- **Purpose**: What people and tools use to follow a task: fine-grained execution records, progress, a readable name and free-text notes. None of this changes how a task runs.

- **Depends On**: `cpt-cf-task-engine-feature-worker-execution`

- **Scope**:
  - Task entries: immutable records of a GTS entry type, written by the lease holder (or by a caller with `create`), listed with paging
  - Progress: percent, milestone, counters, stage and ETA; kept in the in-memory progress cache and written in batches; fenced on accept; the flush interval is configurable globally and per type or queue
  - Task name: up to 256 characters, changeable at any time, also after the task ended; never used for scheduling
  - Task notes: free text with author and time, a version number against lost updates (`409` `CONCURRENT_MODIFICATION`); the lease holder may edit them too
  - Name and notes changes are written to the history and are not published as events

- **Out of scope**:
  - Progress events (p2)
  - Tags (p2)
  - Checkpoint (p3)
  - Comments and attachments (out of scope of the gear)

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-task-engine-fr-task-entries`
  - [ ] `p1` - `cpt-cf-task-engine-fr-progress`
  - [ ] `p1` - `cpt-cf-task-engine-fr-task-name`
  - [ ] `p1` - `cpt-cf-task-engine-fr-task-notes`

- **Design Principles Covered**: None

- **Design Constraints Covered**: None

- **Domain Model Entities**:
  - TaskEntry
  - Progress
  - TaskNotes

- **Design Components**:

  - `cpt-cf-task-engine-design-task-name`
  - `cpt-cf-task-engine-design-task-notes`

- **API**:
  - POST /tasks/{id}/entries
  - GET /tasks/{id}/entries
  - GET /tasks/{id}/entries/{entry_id}
  - POST /tasks/{id}/progress
  - PUT /tasks/{id}/name
  - PUT /tasks/{id}/notes

- **Sequences**: None

- **Data**: None of its own (tables come from the foundation feature)

### 2.14 Creator Checks and Task Lookup - MEDIUM

- [ ] `p1` - **ID**: `cpt-cf-task-engine-feature-creator-authority`

- **Purpose**: A worker acts with its own identity, not with the creator's token. This feature proves at creation that the creator may do what the task will do, limits how long that proof counts, and lets a resource gear ask the engine whether a call really belongs to a running task.

- **Depends On**: `cpt-cf-task-engine-feature-task-create`, `cpt-cf-task-engine-feature-worker-execution`, `cpt-cf-task-engine-feature-retry`

- **Scope**:
  - Creator checks of a `creator_verified` type, run with the caller's own `SecurityContext` before the create transaction; in p1 a check names a required string field of the input
  - The verdicts and `verified_until` stored on the task (`authority_json`); default age 1 day
  - Age rule: automatic retries, waits and pauses do not extend `verified_until`; after it the worker fails the task with `AUTHORITY_EXPIRED`
  - Manual retry by the creator runs the checks again; a manual retry by someone else after expiry is rejected with `AUTHORITY_EXPIRED`
  - Task lookup `GET /tasks/{id}/lookup` (action `lookup`): is the task running, does the caller hold its lease, does the epoch match; returns the creator and the verified actions

- **Out of scope**:
  - Checks that name a resource reference type (resource references are p2)
  - Delegated access and capability tokens (p4)
  - Subject offboarding (p3)

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-task-engine-fr-creator-check-age`
  - [ ] `p1` - `cpt-cf-task-engine-fr-task-lookup`

- **Design Principles Covered**: None

- **Design Constraints Covered**: None

- **Domain Model Entities**:
  - Creator authority record on the task

- **Design Components**:

  - `cpt-cf-task-engine-design-creator-authority`
  - `cpt-cf-task-engine-design-task-lookup`

- **API**:
  - GET /tasks/{id}/lookup

- **Sequences**: None

- **Data**: None of its own (tables come from the foundation feature)

### 2.15 Search and Count - MEDIUM

- [ ] `p1` - **ID**: `cpt-cf-task-engine-feature-search`

- **Purpose**: Find tasks by their standard fields with a cost that does not grow with the number of stored tasks. Dashboards and support tools depend on it; the engine itself does not.

- **Depends On**: `cpt-cf-task-engine-feature-task-create`, `cpt-cf-task-engine-feature-worker-execution`

- **Scope**:
  - `GET /tasks` with OData `$filter` on standard fields (state, queue, type, priority, assignee, age) and `$select` detail levels
  - Two sort orders only: created time (newest first), and finished time for ended tasks; keyset cursor paging
  - The time window: 7 days by default, at most `search_max_window_days` (90); a wider range gets `400`; unfinished tasks are always found
  - Page limits: 100 tasks, 20 at `full` detail; `GET /tasks/count` with an exact count up to 10,000, then capped
  - The search indexes on the live and the history tables, and their MySQL forms
  - Every search runs under the caller's `AccessScope`

- **Out of scope**:
  - Filters on tags, resource references, parent and predecessor (p2 data)
  - Search across several task domains (p3)
  - Search inside payloads (out of scope of the gear)

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-task-engine-fr-search`
  - [ ] `p1` - `cpt-cf-task-engine-nfr-search-latency`

- **Design Principles Covered**: None

- **Design Constraints Covered**: None

- **Domain Model Entities**:
  - Task search projection

- **Design Components**: None of its own (it builds on the services of `cpt-cf-task-engine-component-services`)

- **API**:
  - GET /tasks
  - GET /tasks/count
  - Rust: `search_tasks`, `count_tasks`

- **Sequences**: None

- **Data**: None of its own (tables come from the foundation feature)

### 2.16 Retention and Table Maintenance - MEDIUM

- [ ] `p1` - **ID**: `cpt-cf-task-engine-feature-retention`

- **Purpose**: Keep the database small and its counters right. Finished tasks are removed after their retention time by dropping partitions, and the live tables stay small enough to keep claims fast.

- **Depends On**: `cpt-cf-task-engine-feature-worker-execution`, `cpt-cf-task-engine-feature-timers`

- **Scope**:
  - Retention counted from the finish time: 180 days by default; a tenant policy wins over a configured type pattern, then the type's own setting, then the global default
  - Recycling of the fixed partition ring: mark the slot, rescue rows that must live longer into the `_retained` tables, truncate the slot; no partition is created or dropped at run time
  - Bounded deletes for what the ring cannot remove: expired `_retained` rows and rows under a retention shorter than the ring horizon
  - The hard limit for unfinished tasks: a task still unfinished after `hard_retention_days` is cancelled (`forcibly_cancelled`) through `finalize()` and then removed like any finished task
  - Maintenance of the live tables (dead rows, index bloat) and its monitoring
  - Reconciliation of concurrency and backlog counters against the real rows, with a metric for every correction
  - Cleanup of idempotency keys after their window (7 days by default)

- **Out of scope**:
  - Recycle bin (p2)
  - An archive or analytics store (future scope)

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-task-engine-fr-retention`

- **Design Principles Covered**: None

- **Design Constraints Covered**: None

- **Domain Model Entities**:
  - Retention rule

- **Design Components**: None of its own (it builds on the services of `cpt-cf-task-engine-component-services`)

- **API**:
  - None (background work)

- **Sequences**: None

- **Data**:

  - `cpt-cf-task-engine-design-live-table-maintenance`
  - `cpt-cf-task-engine-design-counter-reconciliation`

### 2.17 REST API Completion, SDK Clients and Out-of-Process Deployment - HIGH

- [ ] `p1` - **ID**: `cpt-cf-task-engine-feature-api-surface`

- **Purpose**: Finish the public surface as one contract. Each earlier feature adds its own routes; this feature makes the set complete and consistent, publishes the OpenAPI document, delivers both SDK clients, and makes the engine run as its own process. After it, a gear uses the same code against a local or a remote engine.

- **Depends On**: `cpt-cf-task-engine-feature-task-tracking`, `cpt-cf-task-engine-feature-stop-controls`, `cpt-cf-task-engine-feature-waits`, `cpt-cf-task-engine-feature-creator-authority`, `cpt-cf-task-engine-feature-search`

- **Scope**:
  - Review of the full p1 route table against the PRD: paths, actions, status codes, `Retry-After` on every shed response, bounded response sizes
  - The phase gate for routes: `PUT /tasks/{id}/child-limit`, `POST /tasks/{id}/trash` and `/restore` answer `400` `FEATURE_NOT_AVAILABLE`; one test walks the whole contract and proves that no p2 field or route is accepted and ignored
  - OpenAPI document generated from the routes, and a contract test that fails on a breaking change
  - The local client: `TaskEngineApi` over the domain services, registered in ClientHub
  - The REST client: the same trait over HTTP, with the heartbeat loop, long-poll claim, and a retry rule that never retries `LEASE_LOST`
  - Out-of-process deployment: the engine as its own binary, with configuration, discovery through ClientHub, and the same security checks as in-process
  - A quick-start document and one example producer and worker

- **Out of scope**:
  - A gRPC transport (future scope, ADR-0013)
  - Client libraries in other languages

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-task-engine-fr-rest-api`
  - [ ] `p1` - `cpt-cf-task-engine-fr-sdk`
  - [ ] `p1` - `cpt-cf-task-engine-contract-rest-api`

- **Design Principles Covered**: None

- **Design Constraints Covered**: None

- **Domain Model Entities**:
  - REST DTOs

- **Design Components**:

  - `cpt-cf-task-engine-design-api-contracts`
  - [ ] `p1` - `cpt-cf-task-engine-design-oop-deployment`

- **API**:
  - All p1 routes under `/api/task_engine/v1`
  - Rust: local and REST implementations of `TaskEngineApi`

- **Sequences**: None

- **Data**: None of its own (tables come from the foundation feature)

### 2.18 Observability, Load Management and Lifecycle - MEDIUM

- [ ] `p1` - **ID**: `cpt-cf-task-engine-feature-operations`

- **Purpose**: Make the engine safe to run in production: it reports what it does, it protects itself and the database under overload, and it starts, stops and upgrades without losing work.

- **Depends On**: `cpt-cf-task-engine-feature-claim-dispatch`, `cpt-cf-task-engine-feature-timers`, `cpt-cf-task-engine-feature-retention`

- **Scope**:
  - Metrics for every operation, queue and background loop; traces and structured logs with the trace ID; no payload or secret in logs
  - Health: the platform health endpoints cover the engine; it has no routes of its own
  - Admission control: a shared permit pool plus reserved permits and reserved pool connections for the execution path (heartbeat, complete, fail, release, cancel); shed requests get `429` or `503` with `Retry-After`
  - The mapping from client connections to database connections, and the write budget at the capacity profile
  - The order of graceful degradation under sustained overload
  - Graceful shutdown: stop taking claims, flush the progress cache, end background loops, release leader locks
  - Recovery after a crash or a database failover: timers and scans continue from stored state, nothing is lost
  - Rolling upgrade: two versions run side by side; enum values and schema changes stay compatible
  - Work without the Cluster cache: p1 has no cache, so every operation runs on the database alone
  - Data protection: what personal data a task can hold, how it is removed by retention, and what is kept out of events and logs

- **Out of scope**:
  - The ready-task cache and rate limits (p2)
  - Slow-query tracing (platform component)

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-task-engine-fr-observability`
  - [ ] `p1` - `cpt-cf-task-engine-nfr-availability`
  - [ ] `p1` - `cpt-cf-task-engine-nfr-graceful-shutdown`
  - [ ] `p1` - `cpt-cf-task-engine-nfr-recovery`
  - [ ] `p1` - `cpt-cf-task-engine-nfr-rolling-upgrade`
  - [ ] `p1` - `cpt-cf-task-engine-nfr-data-protection`

- **Design Principles Covered**: None

- **Design Constraints Covered**: None

- **Domain Model Entities**:
  - None

- **Design Components**:

  - `cpt-cf-task-engine-design-metrics`
  - `cpt-cf-task-engine-design-health-metrics`
  - `cpt-cf-task-engine-design-load-management`
  - `cpt-cf-task-engine-design-conn-mapping`
  - `cpt-cf-task-engine-design-admission`
  - `cpt-cf-task-engine-design-write-budget`

- **API**:
  - None of its own (metrics and health go through the platform endpoints)

- **Sequences**: None

- **Data**: None of its own (tables come from the foundation feature)

### 2.19 Benchmarks, Capacity Proof and Test Coverage - HIGH

- [ ] `p1` - **ID**: `cpt-cf-task-engine-feature-verification`

- **Purpose**: Prove the numbers that the PRD promises. The tests of each feature show that it works; this feature shows that the whole engine meets its throughput, latency and capacity targets on every supported database, and that the coverage targets hold.

- **Depends On**: `cpt-cf-task-engine-feature-api-surface`, `cpt-cf-task-engine-feature-operations`

- **Scope**:
  - The claim benchmark of ADR-0008 on PostgreSQL and MySQL, with per-tenant limits turned on, also with one tenant; its result confirms or changes the claim strategy
  - A load profile at the capacity target (900 million stored tasks, 100,000 active, 100,000 tenants) for throughput and for the search thresholds, including the widest search window
  - End-to-end suites under `testing/e2e/` for the PRD use cases and acceptance criteria of p1
  - Fault tests: worker crash, instance crash, PDP outage, database failover, two workers on one task
  - The same integration suite on PostgreSQL, MySQL/MariaDB and SQLite in CI
  - Coverage gates as set in the PRD
  - A final trace check: every p1 requirement has a test that names its ID

- **Out of scope**:
  - Performance work for p2 features
  - Benchmarks with more than one task domain (p3)

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-task-engine-nfr-throughput`
  - [ ] `p1` - `cpt-cf-task-engine-nfr-capacity`
  - [ ] `p1` - `cpt-cf-task-engine-nfr-code-coverage`

- **Design Principles Covered**: None

- **Design Constraints Covered**: None

- **Domain Model Entities**:
  - None

- **Design Components**: None of its own (it builds on the services of `cpt-cf-task-engine-component-services`)

- **API**:
  - None

- **Sequences**: None

- **Data**: None of its own (tables come from the foundation feature)

### 2.20 Idle Claims, Task Targets and Task Sets - HIGH

- [ ] `p1` - **ID**: `cpt-cf-task-engine-feature-fleet-claims`

- **Purpose**: Serve a fleet of a million workers that mostly find nothing: a claim that can get nothing is a memory lookup. Let a task be addressed to one worker or to a group, and let any N different workers take the members of a task set (ADR-0020)

- **Depends On**: `cpt-cf-task-engine-feature-claim-dispatch`, `cpt-cf-task-engine-feature-worker-execution`

- **Scope**:
  - The ready index per node: one entry per `(queue, access scope)`, refreshed on demand by one probe per poll interval, made stale by local signals, `Blocked` for a queue at its limit (built); with targets, the claim key `(queue, target)` and the grouped read of targeted keys
  - The idle path of a claim: no statement and no row; parking up to `claim_parked_max`; `204` with `Retry-After`; the SDK worker loop obeys `Retry-After`
  - The worker session is opened in the take step of the first claim that takes a task, not before
  - The claim scope cache (`claim_scope_cache_secs`) and the fruitless memo
  - `target` on create (`worker` or `group`) and `groups` on claim; `target_key` on `te_task_state` and in both dispatch indexes; the order own tasks, groups, tasks without a target; the PDP property `target_group`
  - `copies` on create, `set_id` and `set_index`, the table `te_set_claims`, search by `set_id`
  - The load test of ADR-0020 Confirmation at the p1 scale: 10,000 worker identities, 1,000 tasks running in parallel, three nodes (1,000,000 and 100,000 are the p2 scale)

- **Out of scope**:
  - Feeding the ready index from the Cluster gear (the ready-task cache, p2)
  - A selection rule among the workers of a group other than "who asks first"
  - Streaming or push delivery to workers (ADR-0013)

- **Requirements Covered**:

  - [ ] `p1` - `cpt-cf-task-engine-fr-idle-claim`
  - [ ] `p1` - `cpt-cf-task-engine-fr-task-target`
  - [ ] `p1` - `cpt-cf-task-engine-fr-task-set`
  - [ ] `p1` - `cpt-cf-task-engine-nfr-idle-scale`

- **Design Principles Covered**: None

- **Design Constraints Covered**: None

- **Domain Model Entities**:
  - TaskTarget, TaskSet
  - Claim key, ready index (in memory)

- **Design Components**:

  - `cpt-cf-task-engine-component-ready-index`

- **API**:
  - POST /tasks (`target`, `copies`)
  - POST /tasks/claim (`groups`, `Retry-After`)
  - GET /tasks (`set_id` filter)
  - Rust: `create_task`, `claim_tasks`

- **Sequences**: None

- **Data**:
  - `te_task_state.target_key`, `te_tasks.target_*`, `te_tasks.set_id`, `te_set_claims`

---

## 3. Feature Dependencies

```text
sdk-contract
    ↓
gear-foundation
    ├─→ type-registry ─┐
    │                  ├─→ authz ─┐
    └─→ event-log ─────┴──────────┴─→ task-create
                                          ↓
                                     claim-dispatch
                                          ↓
                                     worker-execution
                                          ├─→ timers ─┬─→ retry ──────────┐
                                          │           ├─→ waits            │
                                          │           ├─→ stop-controls    ├─→ creator-authority
                                          │           └─→ retention        │   (also task-create)
                                          ├─→ task-tracking                │
                                          └─→ search (also task-create)    │
                                                                           ↓
  (task-tracking + stop-controls + waits + creator-authority + search) ─→ api-surface
  (claim-dispatch + timers + retention) ─→ operations
  (api-surface + operations) ─→ verification
  (claim-dispatch + worker-execution) ─→ fleet-claims
```

Every name above is the last part of a feature ID (`cpt-cf-task-engine-feature-{name}`).

**Suggested order of work**:

| Step | Features | Can run in parallel |
|---|---|---|
| 1 | SDK contract | No |
| 2 | Gear foundation | No |
| 3 | Type registry, event log | Yes, both |
| 4 | Authorization | No |
| 5 | Task creation | No |
| 6 | Atomic claim | No (start its benchmark as soon as it works) |
| 7 | Worker execution | No |
| 8 | Timers; task tracking; search | Yes, all three |
| 9 | Retry; waits; stop controls; retention | Yes, all four |
| 10 | Creator authority; operations | Yes, both |
| 11 | API surface | No |
| 12 | Verification | No |
| 13 | Fleet claims (idle claims, targets, task sets) | Can start after step 7, beside steps 8 to 11; it changes the dispatch indexes, so do it before the claim benchmark is final |

The first point where the main use case works from end to end (create, claim, start, heartbeat, complete) is the end of step 7.

**Dependency Rationale**:

- `cpt-cf-task-engine-feature-gear-foundation` requires `cpt-cf-task-engine-feature-sdk-contract`: the entities, the repositories and the configuration use the SDK models and enums
- `cpt-cf-task-engine-feature-type-registry` requires `cpt-cf-task-engine-feature-sdk-contract`, `cpt-cf-task-engine-feature-gear-foundation`: it registers the GTS types that the SDK defines and needs the gear's lifecycle to do so at start
- `cpt-cf-task-engine-feature-event-log` requires `cpt-cf-task-engine-feature-sdk-contract`, `cpt-cf-task-engine-feature-gear-foundation`: it writes to `te_events` and the outbox tables and uses the event types of the SDK
- `cpt-cf-task-engine-feature-authz` requires `cpt-cf-task-engine-feature-gear-foundation`, `cpt-cf-task-engine-feature-type-registry`: the access policies are defined per task type and per queue, and the scope is applied through the gear's `SecureConn` repositories
- `cpt-cf-task-engine-feature-task-create` requires `cpt-cf-task-engine-feature-type-registry`, `cpt-cf-task-engine-feature-authz`, `cpt-cf-task-engine-feature-event-log`: a create validates against a type, is authorized and scoped, and writes its first event in the same transaction
- `cpt-cf-task-engine-feature-claim-dispatch` requires `cpt-cf-task-engine-feature-task-create`: there is nothing to claim before tasks exist, and the backlog counters that creation fills are the ones a claim reduces
- `cpt-cf-task-engine-feature-worker-execution` requires `cpt-cf-task-engine-feature-claim-dispatch`: every worker call needs a lease and a session, and both are created by a claim
- `cpt-cf-task-engine-feature-timers` requires `cpt-cf-task-engine-feature-worker-execution`: the deadline scans end or requeue tasks through the same fenced transitions and the same `finalize()` path
- `cpt-cf-task-engine-feature-retry` requires `cpt-cf-task-engine-feature-worker-execution`, `cpt-cf-task-engine-feature-timers`: a retry starts from a failure outcome and waits for its backoff on the timer wheel
- `cpt-cf-task-engine-feature-waits` requires `cpt-cf-task-engine-feature-worker-execution`, `cpt-cf-task-engine-feature-timers`: only a lease holder can park a task, and the timer wait and every wait timeout fire through the timer wheel
- `cpt-cf-task-engine-feature-stop-controls` requires `cpt-cf-task-engine-feature-worker-execution`, `cpt-cf-task-engine-feature-timers`: cancel and pause change the answer of the heartbeat and use the terminal path; pause and hold change how the queue timeout is computed
- `cpt-cf-task-engine-feature-task-tracking` requires `cpt-cf-task-engine-feature-worker-execution`: entries, progress and notes written by a worker are fenced by its lease
- `cpt-cf-task-engine-feature-creator-authority` requires `cpt-cf-task-engine-feature-task-create`, `cpt-cf-task-engine-feature-worker-execution`, `cpt-cf-task-engine-feature-retry`: the checks run inside the create flow, the lookup answers about a running task and its lease, and the renewal rule is part of manual retry
- `cpt-cf-task-engine-feature-search` requires `cpt-cf-task-engine-feature-task-create`, `cpt-cf-task-engine-feature-worker-execution`: search reads both the live rows and the result rows, so it needs tasks that have finished
- `cpt-cf-task-engine-feature-retention` requires `cpt-cf-task-engine-feature-worker-execution`, `cpt-cf-task-engine-feature-timers`: it removes what the terminal path wrote and runs as a background loop on the same shard and leader mechanism
- `cpt-cf-task-engine-feature-api-surface` requires `cpt-cf-task-engine-feature-task-tracking`, `cpt-cf-task-engine-feature-stop-controls`, `cpt-cf-task-engine-feature-waits`, `cpt-cf-task-engine-feature-creator-authority`, `cpt-cf-task-engine-feature-search`: the route set can be made complete and frozen only when the features that own routes exist
- `cpt-cf-task-engine-feature-operations` requires `cpt-cf-task-engine-feature-claim-dispatch`, `cpt-cf-task-engine-feature-timers`, `cpt-cf-task-engine-feature-retention`: admission control protects the claim and execution paths, and shutdown and recovery are about the background loops
- `cpt-cf-task-engine-feature-verification` requires `cpt-cf-task-engine-feature-api-surface`, `cpt-cf-task-engine-feature-operations`: the benchmarks and the end-to-end suites run against the complete, protected engine
- `cpt-cf-task-engine-feature-fleet-claims` requires `cpt-cf-task-engine-feature-claim-dispatch`, `cpt-cf-task-engine-feature-worker-execution`: it puts the ready index in front of the claim round, adds the target key to the dispatch indexes, and moves the opening of the worker session into the take step
- The features in one step of the order table do not depend on each other and can be developed in parallel
