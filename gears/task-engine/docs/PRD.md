---
description: "Product requirements for the Task Engine gear: durable, multi-tenant task lifecycle with queues, leases, retries, waits, dependencies, and lifecycle events."
---

# PRD — Task Engine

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
  - [5.1 Task — Core Work Unit](#51-task--core-work-unit)
  - [5.2 Queue + Concurrency Control](#52-queue--concurrency-control)
  - [5.3 Scheduling + Timeouts](#53-scheduling--timeouts)
  - [5.4 Wait Conditions / Durable Suspension](#54-wait-conditions--durable-suspension)
  - [5.5 Task Entries](#55-task-entries)
  - [5.6 Assignment + Atomic Claim + Lease](#56-assignment--atomic-claim--lease)
  - [5.7 Progress Tracking](#57-progress-tracking)
  - [5.8 Retry / Failure Handling](#58-retry--failure-handling)
  - [5.9 Dependencies / Parent-Child Execution](#59-dependencies--parent-child-execution)
  - [5.10 Event History / Audit Trail](#510-event-history--audit-trail)
  - [5.11 Authentication and Authorization](#511-authentication-and-authorization)
  - [5.12 GTS Extension Points](#512-gts-extension-points)
  - [5.13 REST API](#513-rest-api)
  - [5.14 Data Retention and Cleanup](#514-data-retention-and-cleanup)
  - [5.15 Observability](#515-observability)
  - [5.16 SDK Crate](#516-sdk-crate)
  - [5.17 Search and Querying](#517-search-and-querying)
  - [5.18 Bulk Operations](#518-bulk-operations)
  - [5.19 Task Domain Routing](#519-task-domain-routing)
  - [5.20 Caching Layer](#520-caching-layer)
  - [5.21 Rate Limiting](#521-rate-limiting)
  - [5.22 Recurring / Cron Tasks](#522-recurring--cron-tasks)
- [6. Non-Functional Requirements](#6-non-functional-requirements)
  - [6.1 Gear-Specific NFRs](#61-gear-specific-nfrs)
  - [6.2 NFR Exclusions](#62-nfr-exclusions)
- [7. Public Library Interfaces](#7-public-library-interfaces)
  - [7.1 Public API Surface](#71-public-api-surface)
  - [7.2 External Integration Contracts](#72-external-integration-contracts)
- [8. Use Cases](#8-use-cases)
  - [Create, Claim, and Execute a Task](#create-claim-and-execute-a-task)
  - [Task Waits for External Event](#task-waits-for-external-event)
  - [Retry with Backoff After Transient Failure](#retry-with-backoff-after-transient-failure)
- [9. Acceptance Criteria](#9-acceptance-criteria)
- [10. Dependencies](#10-dependencies)
- [11. Assumptions](#11-assumptions)
- [12. Risks](#12-risks)
- [13. Open Questions](#13-open-questions)
- [14. Traceability](#14-traceability)

<!-- /toc -->

## 1. Overview

### 1.1 Purpose

**Task Engine** is a CF/Gears gear that orchestrates units of work ("tasks") for many tenants across a cluster. API clients create tasks; workers claim them, run them, and report results. The engine owns the full task lifecycle: queues with priorities and concurrency limits, safe claiming with leases, timeouts, retries, durable waits, dependencies, progress, and an audit trail. Task types are extensible through the Global Type System (GTS).

The engine is a **control plane only**: it runs no task code and hosts no workers. Running a gear's own activities and workflows in-process, on a local worker, is the job of the [Durable Execution](../../../libs/toolkit-durable-execution/docs/PRD.md) gear.

This PRD states **what** the engine must do and **why**. **How** it is built is in [DESIGN.md](./DESIGN.md) and the [ADRs](./ADR/).

### 1.2 Background / Problem Statement

Teams that run background work across services and tenants keep hitting the same problems:

1. **No shared task lifecycle** — each team builds its own job queue, cron jobs, and status tables. States, timeouts, retries, and progress work differently everywhere.
2. **Weak tenant isolation** — most task frameworks have one namespace. A multi-tenant platform needs tasks that other tenants cannot see, queue access per role and tenant, and per-tenant limits and retention.
3. **No durable waiting** — tasks often wait for a time, an external event, or human input. Without built-in waits, teams write polling loops and fragile callbacks.
4. **Rigid task typing** — fixed enums and schemas force coordinated releases for every new task type.
5. **Stalled work** — without central timeout handling, tasks can hang forever.
6. **Fragile retries** — failures either lose the task or retry without limit and flood downstream systems.

### 1.3 Goals (Business Outcomes)

- One reusable task orchestration control plane for the whole CF/Gears platform, replacing per-gear job queues
- Strong tenant isolation with per-tenant limits, retention, and access policies
- Durable waits (timer, event, input, children) so tasks can pause without polling
- New task types, schemas, and entry types without engine releases or database migrations
- Reliable execution: retries with backoff, dead-letter handling, clear failure classification
- Fair, priority-based dispatch with concurrency limits and safe, lease-based claiming
- Parent/child tasks and dependencies for multi-step work
- A REST API and a Rust SDK for every lifecycle and admin operation
- A complete, immutable audit trail for every task

### 1.4 Glossary

| Term | Definition |
|------|------------|
| Task | The unit of work: type, state, urgency, priority, input/output, metadata, owner, and lifecycle |
| Urgency | `normal` (default) or `critical`. `critical` runs before other tenants' work and needs the `expedite` action (§5.2) |
| Priority | 0 (highest) to 1000 (lowest). Orders only one tenant's own tasks in a queue (§5.2) |
| Task Entry | An immutable record attached to a task during execution: work done, an observation, an issue, a note, or a measurement |
| Queue | A named channel, registered as a GTS instance (`gts.cf.core.tasks.queue.v1~`), with concurrency limits, default priority, timeouts, retry policy, and an optional dead-letter queue. Tasks are put into queues; workers claim from queues |
| Worker | A process that claims tasks, runs them, reports progress, and completes them with a result |
| Worker Identity | The pair (authenticated subject, `worker_id`) that names one worker process (§5.6 Worker identity) |
| Wait Condition | A durable condition a task waits for before it continues. Four kinds: timer, event, input, children |
| Assignment | The link between a task and the worker that claimed it: worker identity, claim time, lease, heartbeat, attempt |
| Lease | A time-limited hold on a claimed task. If the worker stops renewing it, the task goes back to the queue |
| Lease Token | A random value issued with each lease. Every worker write must carry it and come from the lease holder; otherwise it is rejected (§5.6 Lease Fencing) |
| Lease Epoch | A per-task counter that grows with every new lease. Workers pass it to external systems to reject writes from old leases |
| Heartbeat | A periodic worker call that renews the lease and returns control signals such as a cancel request |
| Worker Session | The liveness record of one worker process in one task domain. A heartbeat renews the session, and so every lease it holds (§5.6) |
| Checkpoint | Saved intermediate state that lets a task resume after an interruption |
| Dependency | A predecessor/successor link, fixed at creation: a task stays blocked until its links are satisfied (predecessor succeeded, or ended at all for an `ignore` link) |
| Retry Policy | Per task, or inherited from the task type or queue (§5.12 Type defaults resolution): two budgets — `max_retries` for reported failures and `max_liveness_requeues` for lost workers — plus backoff, jitter, and error codes that are never retried |
| Dead Letter Queue | A parking place for tasks that ended in failure, kept for inspection and retry |
| Manual Retry (re-enqueue) | Running a `failed` or `dead_lettered` task again, by its creator, its owner subject, or a tenant administrator (§5.8) |
| Task Type | A GTS type that sets input/output schemas and optional defaults, limits, and dedup behavior |
| Concurrency Limit | A cap on how many tasks may run (`claimed` or `running`) at once, per queue or task type, globally or per tenant |
| Queue Depth | The number of `queued` tasks waiting for a worker. `scheduled`, `blocked`, and `waiting` tasks are **deferred** and are counted separately |
| Child Limit | The most children of one parent task that may be `queued`, `claimed`, or `running` at once (`max_active_children`); extra children wait as `blocked` (§5.9) |
| Dedup Identity | A task identity the engine computes from input fields declared by the task type, used instead of a caller key (§5.1 Derived Dedup Identity) |
| Supersession | Cancelling an in-flight task because a newer submission of the same work (higher order value) was accepted (§5.1 Task Supersession) |
| Task Domain | A configured database that holds the tasks of matching queues. Each task belongs to exactly one domain, the domain of its queue (§5.19) |
| Client | A worker process or an API consumer that calls the engine: one worker identity or one subject. The scale targets count clients (§6.1 Capacity) |
| Task Target | Who may claim a task: nobody in particular (default), one worker, or the workers of a named group (§5.6 Task Targets) |
| Task Set | N member tasks created by one request with `copies: N`, which N different workers take (§5.6 Task Sets) |
| Idle Claim | A claim for which no claimable task exists. It is answered from memory, without a database call (§5.6 Idle Claims) |
| Cluster Gear | The platform coordination gear ([Cluster PRD](../../system/cluster/docs/PRD.md)). The engine uses its distributed cache, for ready signals between engine nodes (p1, optional) and for an optional ready-task cache (p2), and its distributed locks, to share the background work between instances (p1, optional). Task correctness never depends on it |

## 2. Actors

### 2.1 Human Actors

#### Platform Administrator

**ID**: `cpt-cf-task-engine-actor-platform-admin`

- **Role**: Operates the Task Engine: configures queues and limits, sets retention, watches health, inspects and retries dead-lettered tasks.
- **Needs**: Admin APIs for queues, runtime configuration, DLQ handling, and monitoring.

#### API Consumer (Developer)

**ID**: `cpt-cf-task-engine-actor-api-consumer`

- **Role**: Creates tasks, follows their progress, provides input to waiting tasks, and reads results, entries, and history.
- **Needs**: Task create/read/search, entry read/list, input resolution, progress and result access.

### 2.2 System Actors

#### Worker (Task Consumer)

**ID**: `cpt-cf-task-engine-actor-worker`

- **Role**: Claims tasks, runs them, renews leases, reports progress, saves checkpoints, writes entries, waits when needed, and completes tasks with a result.
- **Needs**: Claim, heartbeat, progress, checkpoint, complete, release, wait, and entry APIs; a lease token on every call; fast notice when a lease is lost. Workers run idempotently (§5.6 Execution Semantics).

#### Event Broker

**ID**: `cpt-cf-task-engine-actor-event-broker`

- **Role**: The platform Event Broker gear. It receives task lifecycle events for other gears, and it delivers external events that can satisfy event wait conditions.
- **Needs**: Structured lifecycle events with task metadata, result codes, and resource references.

#### Storage Backend

**ID**: `cpt-cf-task-engine-actor-storage-backend`

- **Role**: One or more relational databases (PostgreSQL, MariaDB/MySQL, or SQLite) that hold all task data. Task domains can split task classes across databases.
- **Needs**: Transactions, tenant-scoped queries, schema migrations, and per-domain routing.

## 3. Operational Concept & Environment

> **Note**: Runtime, OS, architecture, lifecycle policy, and gear integration patterns are defined in this repository's foundational documents — the [architecture manifest](../../../docs/ARCHITECTURE_MANIFEST.md) and [guidelines/](../../../guidelines/). This section captures only this gear's deviations.

### 3.1 Gear-Specific Environment Constraints

- Runs on the ToolKit database layer and supports three backends: PostgreSQL (recommended for production), MariaDB/MySQL, and SQLite (development, tests, and small single-node use)
- Can use several databases at once through task domains (§5.19)
- Can use the Cluster gear's distributed cache to tell other engine nodes that a task is ready, and for an optional ready-task cache; works fully without it
- Needs no message broker or external scheduler to run tasks

## 4. Scope

### 4.1 In Scope

**Definition**:
- Task types as GTS types with input/output schemas and optional defaults
- Four built-in wait condition kinds (timer, event, input, children)
- Queues and task entry types as GTS entities

**Execution**:
- Full lifecycle: create, queue, claim, start, heartbeat, progress, checkpoint, release, complete, cancel
- Priority-based dispatch with tenant fairness and concurrency limits
- Lease-based claiming with fencing of stale workers
- Retries with backoff and dead-letter handling
- Timeouts: queue, assignment, execution, heartbeat, lifetime, and SLA deadlines
- Durable waits, parent/child tasks, and dependencies
- Cancellation (requested, graceful, forced)
- Pause and resume of one task by its owner or a tenant administrator
- Duplicate-safe creation (caller key or type-declared identity) and supersession
- Queue depth limits at admission
- Delayed start (`run_after`)

**Tracking**:
- Task entries, progress with optional progress events, resource references
- Structured results with error classification
- Immutable event history; lifecycle events published to the Event Broker
- Transparent compression of stored payloads

**Operations**:
- REST API and Rust SDK
- Tenant-scoped, policy-based access control through the platform authorization stack
- Search, bulk operations, runtime configuration, retention, metrics, and health probes
- Tags for filtering
- Task targets (one worker or a group) and task sets (any N different workers)
- Task domains (several databases per deployment)

### 4.2 Out of Scope

- **Executing task code** — the engine never runs task handlers or hosts workers; workers pull work through the API (§5.6). In-gear execution on a local worker belongs to the Durable Execution gear (§1.1)
- **Workflow orchestration** — the engine supports dependencies, parent/child links, and waits, but it does not run user-defined control flow (branches, loops, sagas, arbitrary DAGs). Control flow belongs to the worker or caller
- **UI or dashboard** — consumers build them on the REST API
- **Message broker replacement** — the engine manages tasks, not pub/sub messaging
- **File or blob storage** — tasks carry JSON up to 64 KB; larger artifacts live in external storage (e.g., the File Storage gear) and are referenced by URL or ID
- **Comments and attachments** — use a collaboration gear or external storage referenced from task entries
- **Notifications** — use the Event Broker for routing
- **Own cluster mesh** — use the Cluster gear when cross-instance coordination is needed
- **Slow-query tracing** — belongs to a platform-wide observability component
- **Search inside payloads** — search covers standard task fields only (state, queue, type, tags, resource references, priority, assignee, age, dependencies)

### 4.3 Future Scope

The following may be considered later and are not part of this PRD:

- Per-tenant database sharding
- Cross-tenant administrative queries, analytics, and status views
- An approval wait kind — **not planned**. Approval gates use the `approval-service` gear: the task sets an **event** wait for its approval event (§5.4). The engine **MUST NOT** re-implement approval lifecycle, decisions, or approver policies. The **input** wait stays available for simple structured decisions
- An optional analytics, archive, and search layer (for example ClickHouse or OpenSearch) fed by lifecycle events ([ADR-0001](ADR/0001-pluggable-execution-backends.md)). If added, it **MUST NOT** hold the true task state, take part in claims, leases, or limits, or stop task execution when it is down
- Recurring / cron tasks (§5.22)
- Other client APIs, such as gRPC ([ADR-0013](ADR/0013-worker-transport.md))

## 5. Functional Requirements

> **Testing strategy**: All requirements are verified by automated tests (unit, integration, e2e). Coverage targets are in §6.1 Code Coverage.

### 5.1 Task — Core Work Unit

#### Task Creation

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-task-create`

The system **MUST** accept a task definition with: task type (GTS identifier), optional queue (§5.12 Type defaults resolution), optional urgency (§5.2), priority, input (JSON), optional context (JSON), optional owner, optional timeouts, optional SLA deadline, optional retry policy, optional `run_after`, a cancellable flag, tags, an optional name (§5.1 Task Name), optional notes (§5.1 Task Notes), resource references, an optional parent task, optional `wait_for_children` / `propagate_cancel` flags, an optional child limit `max_active_children` (§5.9 Child Concurrency Limit), and optional predecessors with a mode and a per-link `on_predecessor_failure` (§5.9).

On creation the system **MUST**:

- assign a unique ID and record the creating subject;
- reject an unknown task type (`UNKNOWN_TASK_TYPE`) before anything is stored, and fail closed (`503`) if the GTS registry cannot be reached and the type is not known yet;
- validate the input against the type's input schema, when one is registered;
- authorize the parent and predecessors (§5.9 Link Authorization);
- check that parent and predecessors are in the same task domain (§5.19) (a new task cannot close a dependency cycle, §5.9);
- store the task, arm its timers, and record the `taskCreated` event as one atomic step, so a crash never leaves a task without its timers or its event;
- place the task in `blocked` if it has unmet predecessors, else in `scheduled` if `run_after` is in the future, else in `queued`. A blocked task with a future `run_after` goes to `scheduled` when it is unblocked.

**Payload size**: the combined size of a task's `input`, `context`, and `output` **MUST NOT** exceed a configurable limit (default 64 KB), measured on the uncompressed JSON. The limit applies to every write that can change the payload — create, checkpoint, set-wait with checkpoint, release with checkpoint, and completion. A write over the limit is rejected (`413`) and changes nothing. Two concurrent payload writes on one task **MUST NOT** together exceed the limit or overwrite each other; the losing write is rejected (`409`, `CONCURRENT_MODIFICATION`) and may be retried.

- **Rationale**: Creation is the entry point for all work. Early validation and atomic creation keep tasks consistent from the start; the size limit keeps the engine from becoming a blob store.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`, `cpt-cf-task-engine-actor-worker`

#### Structured Input/Output

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-structured-io`

Every task **MUST** carry a structured input (set at creation) and a structured result (set at completion). The result **MUST** contain a result code (§5.12), an output (JSON), an optional error, and optional warnings. An error has a domain, a code, a message, optional context, a `retryable` flag (§5.8), and a `fault`: `task` (default — bad input or a business error), `dependency` (a downstream service failed), or `worker` (the worker's own infrastructure failed). `fault` affects only worker blacklisting (§5.6). Input and output **MUST** be validated against the task type's schemas when they are registered.

- **Rationale**: Structured results allow automation, reporting, and correct failure handling; without them a task is just "status plus comments".
- **Actors**: `cpt-cf-task-engine-actor-worker`, `cpt-cf-task-engine-actor-api-consumer`

#### Idempotent Task Creation

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-idempotent-create`

A create request for a task type without a derived dedup identity (below) **MUST** carry an idempotency key (`Idempotency-Key` header). A request without a key is rejected (`428`). The key is unique per **tenant and creating subject** ([ADR-0012](ADR/0012-task-deduplication.md)):

- **Subject-scoped keys**: two subjects using the same key get two independent tasks. One subject can never see, collide with, or block another subject's task through a key.
- **Replay**: if a task with the same key already exists — in any state, terminal or not — no new task is created and the request returns `409 Conflict` (`already_exists`) with the existing task's ID. The caller treats this as success and reads the task.
- **Different request, same key**: if the request differs in type, queue, input, or context from the request the key was **first accepted with**, it is rejected (`400`, `invalid_argument` on the key). The comparison is with the original request, never with the task's current state, which checkpoints, moves, and dead-lettering change; so a retry sent after the task has progressed is still a replay.
- **Window**: a key is held while its task is unfinished, and in any case for `idempotency_key_window_days` after creation (default 7, configurable up to the task's retention, §5.14). After that, the same key creates a new task. A caller that may retry later than the window **MUST** look for the task first (for example by tag or resource reference). A short window keeps the key store small; a key held for the whole retention would grow with every stored task.

**Deliberate differences from common practice**: Stripe-style APIs and the IETF `Idempotency-Key` draft make the key optional, answer a replay with the original `201`, and answer a reused key with `422`. This engine differs on purpose, and clients **MUST NOT** assume the common behavior:

- The key is **required**, because a duplicate task means duplicate work, and forgotten keys are the usual cause.
- A replay returns **`409`** with the task ID, because a task changes after creation and a stored `201` body would be stale. The SDK hides this and returns the existing task.
- A reused key with a different request returns **`400`**, the default status of the platform's `invalid_argument` category.

- **Rationale**: Retries by APIs, events, and integrations must never create duplicate work. Scoping keys to the subject stops one producer in a tenant from squatting on, blocking, or discovering another producer's tasks.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`

#### Derived Dedup Identity

- [ ] `p2` - **ID**: `cpt-cf-task-engine-fr-derived-dedup`

A caller key answers "is this a retry by the same caller?". Some work needs "is this the same work?", where independent producers must land on one task. A task type **MAY** declare a `dedup` policy (a GTS trait, §5.12) so the **engine** computes the identity:

- `key_fields` — input fields (JSON Pointers) whose values form the identity. Each **MUST** be a required field of the input schema; at most 16 fields, each value at most 4 KiB.
- `scope` — who may collide: `subject` (default, the creating subject) or `tenant` (all callers of the tenant; only for types whose output does not depend on the caller, and never a default). A type whose result depends on what the caller may see uses `subject`, or puts the relevant role or group into `key_fields`. (There is no scope based on the caller's access scope: the only scope available at create time is the right to *create* the type in the queue, not the caller's rights on the data, so two callers who see different data could share a result.)
- `window` — how long the identity is held: `active` (default; released when the task ends in any way, so a failed task can be resubmitted) or `active_or_succeeded` (also held after a successful completion, until retention, so a good result is reused).

The identity always includes the task type (with its version), the tenant, the scope, and the key field values. It is computed from validated input, after authorization.

For a type with `dedup`:

- No idempotency key is needed. Platform SDKs and gateways may still send one, so a key that is sent anyway is ignored — not rejected, not stored, and not checked. Clients **MUST NOT** rely on it for these types.
- A duplicate returns `409 Conflict` with the existing task ID, as for caller keys. Fields outside `key_fields` are not compared; the first accepted request wins.
- The engine **MUST** validate the policy against the input schema when it first loads the type, and again when the type changes. A type with an invalid policy cannot be created (fail closed).

**Security**: identities never cross tenants, and different scopes never share an identity. The caller's access rights are not part of the identity (above), so a policy change does not change it. A duplicate reveals the existing task's ID only if the caller may read it; otherwise the request fails with `403` and no ID. Under `tenant` scope, the registrant accepts that callers in the same tenant learn that an identical task exists. The identity is not secret and is never an authorization token.

- **Rationale**: Systems that submit equal work from several producers need one task per piece of work. Putting the dedup scope (`subject` by default) into the identity keeps one caller's task from answering another caller's request unless the type chose `tenant`. Releasing the identity on failure avoids a "failed forever" trap.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`

#### Task Supersession

- [ ] `p2` - **ID**: `cpt-cf-task-engine-fr-task-supersede`

When a task's input changes over time (for example a new graph revision), the running task becomes useless. A type with `dedup` **MAY** declare a `supersede` policy:

- `order_field` — a required, non-negative integer in the input (for example a revision number). It is not part of `key_fields`. Tasks with the same identity apart from this field form a **supersede group**.
- `mode` — how an outdated task is stopped: `graceful` (default; cancel request plus grace period, §5.1 Task Cancellation) or `forced`.

On creation, the new order value is compared with the latest value seen for the group, atomically with the insert:

1. **Higher** — the new task is created. The group's unfinished task, if any, is cancelled with result `superseded` and records the new task's ID; it ends as `superseded` even if a `graceful`-mode worker reports `cancelled`. Its capacity is released, cancellation reaches its children, and `taskCancelled` carries `superseded_by`. If that task finished at the same moment, there is nothing to replace and creation goes ahead.
2. **Equal** — normal deduplication: a replay while the identity is held, otherwise a new task.
3. **Lower** — the request is stale and is rejected (`400`, `STALE_ORDER`), even if the newer task already finished. An old revision can never replace a newer outcome. The group's latest order value is kept until the retention of its latest task ends.

Rules:

- A supersede-enabled type **MUST NOT** accept `cancellable=false` tasks.
- The caller **MUST** be allowed to `create` and also to `cancel` the task being replaced; otherwise the whole request is rejected (`403`) and nothing changes. Because the group shares the dedup `scope`, one subject can replace another subject's task only for types that declare `tenant`.
- A replaced task that holds a lease follows the normal lease rules: `forced` ends the lease at once; `graceful` tells the worker through its heartbeat. In `graceful` mode the old and new task may overlap for a short time; work that needs exclusivity **MUST** use `forced`.
- The replaced task's history records who replaced it and with which task.

- **Rationale**: One rule — newer wins, equal is a replay, older is stale — replaces outdated work without callers having to cancel and recreate it, and without a slow old request ever replacing a newer one.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`

#### Task Cancellation

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-task-cancel`

The system **MUST** support three cancellation modes:

- **requested** — the worker sees the request on its next heartbeat and ends the task as `cancelled`;
- **graceful** — like requested, but if the worker does not finish within a configurable grace period, the engine cancels the task by force;
- **forced** — the engine ends the task at once with result `forcibly_cancelled`, without waiting for the worker.

A task that holds no lease (not `claimed` or `running`) has no worker to ask, so `requested` and `graceful` cancel it at once with result `cancelled`. Cancellation reaches child tasks unless the parent opted out (§5.9). `taskCancelRequested` and `taskCancelled` events are published.

**`cancellable=false`**: `requested` and `graceful` **MUST** be rejected for such a task. `forced` **MUST** still work, because it is the emergency stop.

**Cancel reported by the worker**: by default a worker may end a task as `cancelled` only after a cancel was requested, so a worker cannot hide a failure as a cancel. A task type **MAY** set `worker_cancel: allowed`. The holder of the lease may then complete a task of this type as `cancelled` without a request before it, with a reason (a result warning with the code `CANCELLED_BY_WORKER`); `taskCancelled` records that the worker cancelled it, and the reason. This is for work that a person can stop at its own end, for example with Ctrl+C. It needs no right besides `claim`, and `cancellable=false` does not block it, because that flag is about requests from outside.

- **Rationale**: Operators need both cooperative shutdown and a guaranteed emergency stop. Letting only `forced` override the flag protects tasks from routine cancellation.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`, `cpt-cf-task-engine-actor-platform-admin`

#### Task Pause

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-task-pause`

The owner of a task **MUST** be able to **pause** a task that has not ended, and later **resume** it. A paused task does not start again until it is resumed. Pausing does not cancel the task. The owner is the subject that created the task (`created_by`, a user or an API client) or the owner subject of the task (`owner_id`). An administrator of the task's tenant **MUST** be able to pause and resume it too.

While a task is paused:

- A `queued` task moves to the `paused` state. No worker can claim it. If the engine would move a paused task to `queued` (for example when `run_after` is reached, a wait ends, a retry delay ends, or a worker releases it), the task goes to `paused` instead.
- A `claimed` or `running` task keeps its lease and can finish. The worker sees `pause_requested` in the heartbeat response. The worker **MAY** release the task early, with a checkpoint. A pause never takes a task away from its worker; only cancellation does that.
- The queue timeout stops. The lifetime timeout, the SLA deadline, and wait timeouts keep running.
- The task can still be cancelled or superseded, and retention applies as usual. When the task ends, the pause ends too, also for the children paused through it (they are resumed; children paused on their own stay paused).

Resume removes the pause. A `paused` task goes back to `queued` with the same priority and age as before. A leased task stops showing `pause_requested`.

Pause and resume accept an optional `reason`. Calling pause on a paused task, or resume on a task that is not paused, changes nothing. The engine records each pause and resume, with the subject who did it, as a `taskPaused` or `taskUnpaused` event. Pause and resume also apply to the unfinished child tasks (§5.9), at every depth. A child created while its parent is paused starts paused: in the `paused` state if it would otherwise start `queued`.

**Whose pause it is**: each paused task remembers the task whose pause call paused it (its **pause root**): itself for a direct call, the paused ancestor for a pause that reached it through a parent. Resuming a task removes only the pauses it caused. A child that was paused on its own, before or after its parent, **MUST** stay paused when the parent is resumed. Resuming a child that was also paused through its parent ends only its own pause; it stays paused while the parent is. Resume on a child that is paused only through its parent changes nothing and names the task to resume, as restore does for a task trashed with its parent (§5.1 Recycle Bin).

**Capacity**: a paused task counts toward the deferred limit (§5.2). So pausing a `queued` task **MAY** fail with `429` (`QUEUE_DEPTH_LIMIT`, `deferred`); then nothing changes. Resume never fails because of limits, and neither does an engine move into `paused`.

**Authorization**: pause and resume need the task action `pause` (§5.11). This action allows nothing else. The actions `cancel`, `update`, `claim`, and `admin` do not include it. The engine **MUST NOT** decide by itself who is an owner or an administrator. It sends `created_by` and `owner_id` to the PDP and applies the constraints that the PDP returns. The PDP policies decide:

- For owners, a policy allows `pause` only when `created_by` or `owner_id` equals the caller.
- For tenant administrators, a policy allows `pause` for every task in the tenant (§5.11 Tenant Scoping).

A caller that can read the task but does not have `pause` gets `403`. A caller that cannot read the task gets `404`. Holding a lease does not give the right to pause.

- **Rationale**: A user or API client that started a long job needs to stop it from taking new work and continue it later, without losing progress and without creating it again. A queue hold (§5.2) stops a whole queue for all tenants, and only the worker can set a wait (§5.4). A separate `pause` action lets owners control their own tasks without the right to cancel or manage other tasks.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`, `cpt-cf-task-engine-actor-platform-admin`

#### Task Name

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-task-name`

A task **MUST** carry an optional **name**: a short, human-readable title such as "Label 200 PRs with Sonnet". The name is for people; the engine never uses it for scheduling, deduplication, or authorization.

- **Set**: the create request **MAY** set the name. It is at most a configured number of characters (default 256); a longer name is rejected (`400`). An empty name means no name.
- **Rename**: the creator of the task (`created_by`), its owner subject (`owner_id`), and an administrator of the task's tenant **MAY** rename it at any time until retention removes the task, also after the task has ended. Renaming needs the task action `update` (§5.11). The engine sends `created_by` and `owner_id` to the PDP and applies the constraints it returns, so policies give `update` to owners (constraint on `created_by` or `owner_id`) and to tenant administrators. A worker cannot rename a task through its lease.
- **Who and when**: the engine stores who set the current name and when. Each rename is recorded in the task history with the subject, the old name, and the new name. Renames are not published to the Event Broker.
- **Read**: the name is returned when the task is read and in search at the `short` level and above (§5.17). The name is not a search filter in the first release (§4.2), and it is not compared when a create request is replayed (§5.1 Idempotent Task Creation).
- **Safety**: the name is untrusted text. Clients **MUST** show it as plain text.

- **Rationale**: Lists of jobs need a readable title, and users fix titles after the fact. Keeping it out of the input means a rename never changes the task's payload or its dedup identity.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`, `cpt-cf-task-engine-actor-platform-admin`

#### Task Notes

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-task-notes`

A task **MUST** carry an optional **notes** field: free text that people and workers keep about the task, for example why a job was started or what to check in its result. The engine stores the **notes owner** next to the text: the subject that wrote the current notes, and the time it wrote them.

- **Who can edit**: the creator of the task (`created_by`), its owner subject (`owner_id`), the worker that holds the task's lease, and an administrator of the task's tenant. The creator, the owner subject, and the administrator need the task action `update` (§5.11). The engine sends `created_by` and `owner_id` to the PDP and applies the constraints it returns, so policies give `update` to owners (constraint on `created_by` or `owner_id`) and to tenant administrators. The worker sends its lease token and needs only `claim`. Holding a lease gives no right to edit notes after the lease ends.
- **When**: notes can be set in the create request, and changed at any time until the task is removed by retention, also after the task has ended. A worker can change them only while it holds the lease.
- **Edit**: an edit replaces the whole text; an empty text clears it. The text is at most a configured number of characters (default 4,096); a longer text is rejected (`400`). Notes are not part of the payload size limit (§5.1 Task Creation) and are not compared when a create request is replayed (§5.1 Idempotent Task Creation).
- **Lost updates**: every edit increases a notes version. An edit **MAY** send the version it read; if the notes changed since, the edit is rejected (`409`, `CONCURRENT_MODIFICATION`) and changes nothing. An edit without a version replaces the notes as they are.
- **Read**: notes, the notes owner, the time, and the version are returned when the task is read and in search at the `long` and `full` levels (§5.17). Notes are not a search filter (§4.2).
- **History**: each edit is recorded in the task history with the subject and the new version, but without the text, so text that was removed does not stay in the history. Notes edits are not published to the Event Broker.
- **Safety**: notes are untrusted text from users and workers. Clients **MUST** show them as plain text. Notes belong to the tenant and follow the same access rules as the task.

- **Rationale**: Users who run jobs keep notes on them (why the job runs, what to look at), and workers want to leave a short human-readable status. Task entries (§5.5) are immutable audit records, so they cannot hold a note that is corrected later. Storing who wrote the current notes tells readers whose words they are.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`, `cpt-cf-task-engine-actor-worker`, `cpt-cf-task-engine-actor-platform-admin`

#### Recycle Bin (Soft Delete)

- [ ] `p2` - **ID**: `cpt-cf-task-engine-fr-task-trash`

The creator of a task (`created_by`), its owner subject (`owner_id`), and an administrator of the task's tenant **MUST** be able to move a task to the **recycle bin** (trash, soft delete) and to **restore** it from there.

- **Any state**: a task can be trashed in any state. A task that has not ended is cancelled in the same step (mode `graceful` by default, or `forced` if the call asks for it, §5.1 Task Cancellation); it moves to the trash at once and ends when the cancellation completes. Trashing an unfinished task therefore also needs the `cancel` action. A `cancellable=false` task can be trashed only with `forced`, which needs no extra right beyond `cancel`.
- **Children**: trashing a parent also trashes its children (§5.9), and cancels the unfinished ones as above, even when the parent sets `propagate_cancel=false`. So trashing a parent that has children also needs the `cancel` action on the parent, also when the parent itself has ended and its children have too (a finished child can be retried before the trash reaches it). Restoring the parent restores the children that were trashed with it, and only those.
- **Hidden by default**: a trashed task **MUST NOT** appear in reads unless the caller asks for it. A read of a trashed task (`GET /tasks/{id}` and its entries, events, and wait conditions) returns `404` unless it carries `include_deleted=true`. Search and count leave trashed tasks out by default; the parameter `deleted` selects `exclude` (default), `include`, or `only`. A caller who may not read the task gets `404` either way.
- **Read-only while trashed**: a trashed task cannot be renamed, edited, retried, paused, resumed, or named as a parent or predecessor; these calls get `404` like a missing task. The worker that still holds the lease of a task being cancelled keeps its lease and finishes as usual (it sees the cancel request on its heartbeat).
- **Restore**: a restore makes the task visible again in the state it is in. It does not undo a cancellation: a task that was cancelled when it was trashed stays `cancelled`, and its owners can create it again or retry it if it had failed before. Trashing a trashed task, or restoring a task that is not trashed, changes nothing.
- **Deleting for good**: there is no call that deletes a task at once. Retention (§5.14) removes trashed tasks like any other finished task, counted from the time they finished.
- **Authorization**: trash and restore need the task action `delete` (§5.11); trash also needs `cancel` when the task has not ended or has children. The engine sends `created_by` and `owner_id` to the PDP and applies the constraints it returns, so policies give `delete` to owners (constraint on `created_by` or `owner_id`) and to tenant administrators. A lease gives no right to trash a task.
- **History**: each trash and restore is recorded in the task history with the subject who did it. Trash and restore are not published to the Event Broker; the cancellation of an unfinished task is, as usual.

- **Rationale**: Users clean up lists of old or wrong jobs and sometimes change their mind. A recycle bin hides tasks without losing their history, and restore brings them back. Deleting rows at once would break the retention ring (§5.14), so final removal stays with retention.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`, `cpt-cf-task-engine-actor-platform-admin`

#### Tags and Classification

- [ ] `p2` - **ID**: `cpt-cf-task-engine-fr-tags`

The system **MUST** support key-value tags on tasks. Keys (up to 128 characters) and values (up to 256 characters) are free-form strings; there is no tag registry. A task **MUST NOT** carry more than a configured number of tags (default 64); a create or tag change over the limit is rejected (`400`). Tags **MUST** be filterable in search and changeable after creation (they affect only search, never scheduling). Tags belong to the tenant: they are visible only within the caller's tenant scope (§5.11), and one tenant's tag keys are never visible to another. Common keys (such as `project` or `region`) are recommendations only.

- **Rationale**: Tags are cheap, tenant-local labels. A global, registered key space would add a privileged step and leak key names across tenants.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`

#### Resource References

- [ ] `p2` - **ID**: `cpt-cf-task-engine-fr-resource-refs`

A task **MAY** carry a bounded list of resource references, each naming a platform resource by type (GTS identifier) and ID. References **MUST** be filterable in search (§5.17), included in task-scoped lifecycle events (§5.10) with their type and ID only, and tenant-scoped like all task data. The maximum number per task is configurable.

**Verified or not**: a reference is a claim made by the creator, not a proof of access. Each reference carries a `verified` flag. It is `true` only when a creator-authority check of the task type (§5.11 Creator authority) confirmed, at creation, that the creator may act on that resource; otherwise it is `false`. Reads, search, and the claim response show the flag. Events do not carry it (§5.10). Consumers and workers **MUST NOT** treat an unverified reference as proof that the creator may access the resource.

- **Rationale**: Consumers need "all tasks touching this resource" views. Payload search is out of scope, so a standard field is the only way to offer them. An explicit flag keeps a creator from using a reference to point privileged workers or downstream consumers at a resource the creator cannot reach.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`, `cpt-cf-task-engine-actor-event-broker`

#### Task Checkpoint

- [ ] `p3` - **ID**: `cpt-cf-task-engine-fr-task-checkpoint`

A worker **MUST** be able to save checkpoint data (JSON). It is merged into the task's context key by key. The merged payload is checked against the payload size limit (§5.1 Task Creation); a checkpoint over the limit is rejected (`413`) and changes nothing. Each checkpoint publishes a `taskCheckpointed` event.

- **Rationale**: Long tasks can resume from their last checkpoint instead of starting over.
- **Actors**: `cpt-cf-task-engine-actor-worker`

### 5.2 Queue + Concurrency Control

#### Priority-Ordered Dispatch

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-priority-dispatch`

The system **MUST** dispatch the tasks of a queue in this order:

1. **Urgency** — `critical` before `normal` (default). Setting `critical`, at creation or later (§5.18), needs the `expedite` action (§5.11); otherwise `403`.
2. **Tenant fairness** — the queue's fairness mode picks the next tenant (below).
3. **Priority** — 0 (highest) to 1000 (lowest), out of range `400`. It orders only the chosen tenant's tasks, so it needs no extra permission.
4. **Age, then task ID** — FIFO.

- **Rationale**: If priority ranked tenants, one tenant could send everything at `0` and starve the rest. Only urgency ranks tenants, and only trusted callers can set it.
- **Actors**: `cpt-cf-task-engine-actor-worker`, `cpt-cf-task-engine-actor-api-consumer`

#### Tenant Fairness

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-tenant-fairness`

Many tenants share one queue, so plain FIFO lets one tenant's burst delay everyone else. Each queue **MUST** have a tenant fairness mode, set in its registration (§5.12) and overridable in config:

- `round_robin` (default) — tenants take turns; each turn takes that tenant's best task (highest priority, then oldest). Turns may be tracked per node, so across nodes the rotation is approximate, but no active tenant is skipped for more than one cycle per node.
- `fifo` — all tenants' tasks in one order by priority, then age. Priority then ranks tenants, so use it only for single-tenant or trusted queues.

Fairness only orders eligible tasks. Per-tenant concurrency limits (below) decide how many tasks a tenant may run.

- **Rationale**: A shared queue needs a fair share per tenant, or one noisy tenant starves the rest (compare per-tenant fair queuing in Hatchet and Oban Pro).
- **Actors**: `cpt-cf-task-engine-actor-worker`, `cpt-cf-task-engine-actor-platform-admin`

#### Queue Concurrency Limits

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-queue-concurrency`

Each queue **MUST** declare, in its registration (§5.12):

- `global_concurrency_limit` — the most tasks from this queue that may run at once across all tenants;
- `per_tenant_concurrency_limit` — the most tasks from this queue that may run at once for one tenant.

A task counts against these limits while it is `claimed` or `running`. The system **MUST** assign a task only if every applicable limit (queue and task type, global and per tenant) has room, and **MUST** never exceed a limit, even under many concurrent claims. A full limit blocks only the tasks it covers: the claim moves on to other tenants and types (no head-of-line blocking).

A claim that assigns nothing returns `429` (`CONCURRENCY_LIMIT`, with `Retry-After`) only when an eligible task was skipped because a limit was full; when nothing was eligible it returns `200` with an empty list of claims. A long-poll claim keeps waiting until its timeout before it returns either answer.

- **Rationale**: Global limits protect the platform; per-tenant limits stop noisy neighbors. Limits that are never exceeded let operators size downstream systems safely.
- **Actors**: `cpt-cf-task-engine-actor-worker`

#### Queue Depth Limits

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-queue-depth`

Concurrency limits bound running tasks; nothing else bounds waiting ones. A client that polls, times out, and resubmits can grow a queue forever. The system **MUST** therefore limit the number of `queued` tasks (queue depth) and, separately, the number of deferred tasks:

| Limit | Counts | Set by | Default |
|---|---|---|---|
| `queue_max_queue_depth` | `queued` tasks in one queue, all tenants | queue registration, config override | 1,000,000 |
| `tenant_max_queue_depth` | `queued` tasks in one queue, one tenant | config, per queue pattern | 100,000 |
| `global_max_queue_depth` | `queued` tasks in all queues of a task domain | config | 5,000,000 |
| `tenant_max_deferred_tasks` | `scheduled`, `blocked`, `waiting`, and `paused` tasks of one tenant in a task domain | config | 100,000 |

`0` means unlimited. For a queue, a config override wins over the queue registration, which wins over the config default. `queue_max_queue_depth` and `global_max_queue_depth` cover all tenants, so an exact count would make every create and claim of a queue wait on one shared counter. They **MAY** therefore be checked against a periodically sampled count and passed by at most the admissions of one sampling interval. The per-tenant limits (`tenant_max_queue_depth`, `tenant_max_deferred_tasks`) **MUST** never be passed at admission.

Rules:

- **Admission** — creation (including child tasks), bulk move into a queue, and re-enqueue (§5.8) **MUST** be refused when a limit is full, with `429` (`QUEUE_DEPTH_LIMIT`) and `Retry-After`.
- **Deferring by choice is an admission** — parking in `waiting` (§5.4), release with a delay (§5.6), and pausing a `queued` task (§5.1) **MUST** pass the deferred limit. If it is full: `429` (`QUEUE_DEPTH_LIMIT`, `deferred`), nothing changes, and a worker keeps its lease. Otherwise a caller could park tasks to free queue space, create more, and later flood the queue.
- **Never strand admitted work** — engine-driven moves (retry, lease-expiry requeue, release without delay, wait resume, unblock, `run_after` reached) **MUST NOT** be refused. A limit can be passed for a short time, by at most the work claimed within one maximum retry backoff. One exception: a paused task that a worker releases, or a queued child paused through its parent, enters the deferred set even when it is full and stays there until resumed or cancelled; this excess is bounded by the tenant's concurrency and queue limits (§5.1 Task Pause).
- **Order** — authorization, validation, and duplicate checks run first, so a replay (`409`) never uses capacity and is never refused as full. Supersession (§5.1) frees the replaced task's capacity before the new task is admitted.
- **Security** — counts are per tenant, so one tenant cannot use another's capacity. A `429` names only the full limit (`queue`, `tenant`, `domain_global`, `deferred`) and never shows usage figures. Changing limits at runtime needs the queue `configure` action (§5.11) and emits `configUpdated`.
- **Subjects share tenant capacity** — within one tenant, all subjects share the depth limits; per-subject sub-limits are out of scope. Tenants that need subject isolation use separate queues or PDP queue constraints (§5.11).
- **Visibility** — current depth and effective limits are shown by Queue Introspection and as metrics.

- **Rationale**: Bounded queues are the normal overload contract of brokers (for example RabbitMQ `x-max-length` with `reject-publish`). Per-tenant limits stop one tenant's resubmission storm; the domain ceiling is the last line of defense. A clear `429` turns silent growth into back-pressure that clients can follow.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`, `cpt-cf-task-engine-actor-platform-admin`

#### Task Type Concurrency Limits

- [ ] `p2` - **ID**: `cpt-cf-task-engine-fr-type-concurrency`

A task type **MAY** declare `global_concurrency_limit` and `per_tenant_concurrency_limit` in its registration (§5.12). A task **MUST** satisfy both queue and type limits, global and per tenant, before it is assigned.

- **Rationale**: Some limits follow the kind of work, not the queue — for example, at most 5 expensive AI inference tasks at once, wherever they are queued.
- **Actors**: `cpt-cf-task-engine-actor-worker`

#### Concurrency Limit Overrides

- [ ] `p2` - **ID**: `cpt-cf-task-engine-fr-concurrency-overrides`

Operators **MUST** be able to override the concurrency limits of queues and task types in the Task Engine config, using GTS patterns with wildcards (for example `gts.cf.core.tasks.task.v1~cf.vendor.*`). The most specific pattern wins.

- **Rationale**: Registrations give sensible defaults; operators must be able to tune them per deployment without changing the registrations.
- **Actors**: `cpt-cf-task-engine-actor-platform-admin`

#### Runtime Configuration Updates

- [ ] `p3` - **ID**: `cpt-cf-task-engine-fr-runtime-config`

Queue settings (concurrency limits, depth limits, default priority, timeouts, retry policy) and concurrency overrides **MUST** be changeable at runtime without a restart. A change needs the queue `configure` action (§5.11) and **MUST** be recorded as a `configUpdated` event with the actor, the time, and the changed keys.

- **Rationale**: Operators tune limits without a deployment; authorization and audit keep changes controlled and traceable.
- **Actors**: `cpt-cf-task-engine-actor-platform-admin`

#### Queue Hold

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-queue-hold`

An administrator **MUST** be able to **hold** a queue, so no new work of that queue starts, without cancelling anything, and to release the hold by hand or at a set time (`until`). While a queue is held:

- creates (and bulk moves and re-enqueues into it) are still accepted and admitted as usual, including queue depth limits (§5.2 Queue Depth Limits), so a long hold pushes back on producers with `429` once the queue is full;
- no queued task of the queue is claimed; claims skip it and keep serving the other queues they name;
- claimed and running tasks keep their leases and finish normally — a hold never takes a task from its worker;
- timers keep running: scheduled tasks become queued and resumed waits return to the queue, where they also stay held;
- time spent in a held queue does not count toward a queue timeout: a queue timeout never ends a task while its queue is held, and after the release each queued task still has the part of its queue timeout that was left when the hold began. Lifetime timeouts are not extended.

Holding and releasing need the queue `configure` action (§5.11) and a caller of an operator tenant of the deployment (a hold stops the queue for every tenant; DESIGN §3.3 Authorization Model, *Queue hold*), and apply on every engine node within a short refresh interval (a claim already in progress on another node may still complete), are shown by queue introspection (held, since when, by whom, why, until when), and are recorded as `queueHeld` and `queueReleased` events. A hold **MUST** carry a `reason` (1–1024 characters; a missing or longer one is rejected with `400`); a release takes none. A dead-letter queue cannot be held (`400`): it is never claimed. A hold deliberately blocks the head of its queue; the "no head-of-line blocking" rule of §5.2 is about limits.

- **Rationale**: During an incident or maintenance, operators need to stop work from starting without cancelling it. Queue-level pause is standard in job systems (BullMQ, Sidekiq, Hatchet). API consumers cannot park single tasks (§5.4); a hold stops a whole queue, and Task Pause (§5.1) stops one task.
- **Actors**: `cpt-cf-task-engine-actor-platform-admin`

#### Queue Introspection

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-queue-introspection`

The system **MUST** show, per queue: queue depth, running count, concurrency limits, effective depth limits, the number of tasks in each state, and its hold state (§5.2 Queue Hold).

- **Rationale**: Operators need these numbers for capacity planning, autoscaling, and alerts.
- **Actors**: `cpt-cf-task-engine-actor-platform-admin`

### 5.3 Scheduling + Timeouts

#### Delayed / Scheduled Enqueue

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-delayed-enqueue`

A task **MAY** carry a `run_after` time. The task stays `scheduled` until that time and then becomes `queued`.

- **Rationale**: Delayed start is needed for backoff, maintenance windows, and time-triggered work.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`

#### Multi-Type Timeout Enforcement

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-timeouts`

The system **MUST** enforce these timeouts, and they **MUST** survive restarts:

| Timeout | Fires when | Outcome |
|---|---|---|
| Queue | a task waited in `queued` too long | ends the task with `timed_out` (terminal rule below) |
| Assignment | a claimed task was not started in time (heartbeats do not extend it). **Every claimed task has one**: if no level sets it, the engine default applies (`default_assignment_timeout_secs`), so a worker that never starts a task, including one whose permission was revoked, cannot hold it forever | **liveness failure**: back to the queue with backoff, using the `max_liveness_requeues` budget (§5.8); counts toward the worker blacklist (§5.6) |
| Execution | one run took too long, measured from its start (time in `waiting` is not counted; heartbeats do not extend it). **Every task has one**: if neither the request, the type, nor the queue sets it, the engine default applies (`default_execution_timeout_secs`), and every declared value is capped by the trust limits (§5.12) | ends the task with `timed_out`, never retried; not counted against the worker |
| Heartbeat | the lease expired because the worker stopped renewing it | **liveness failure**: as for assignment |
| Lifetime | the task existed too long in total | ends the task with `timed_out`, even if retries remain |
| SLA deadline | the task had not finished by its deadline | publishes `slaBreached`; the task keeps running |

**Terminal rule**: a timed-out task, like a task that used up its retries (§5.8), goes to `dead_lettered` if its queue has a dead-letter queue, otherwise to `failed`. The `timed_out` result is kept either way.

**Deadlines survive requeues**: the lifetime timeout and the SLA deadline are measured from creation and stay in force across retries, requeues, waits, and resumes. Only the deadlines that belong to the state being left (queue, assignment, execution, wait, scheduled start) are dropped on a transition.

All deadlines **MUST** fire within the timer-accuracy bound (§6.1) on a multi-instance deployment ([ADR-0003](ADR/0003-timer-architecture.md)).

- **Rationale**: Every lifecycle stage needs a limit, or tasks can hang forever. Separating liveness failures (the worker was lost) from task failures (the work is too slow) keeps healthy tasks and healthy workers from being punished for each other's problems.
- **Actors**: `cpt-cf-task-engine-actor-platform-admin`

#### Priority Aging / Fairness

- [ ] `p3` - **ID**: `cpt-cf-task-engine-fr-priority-aging`

The system **SHOULD** raise the priority of tasks that have waited in a queue longer than a configurable threshold, so low-priority work is not starved forever by the same tenant's higher-priority work. Aging never changes urgency.

- **Rationale**: Tenant fairness prevents starvation across tenants; aging prevents it inside one tenant.
- **Actors**: `cpt-cf-task-engine-actor-platform-admin`

### 5.4 Wait Conditions / Durable Suspension

#### Wait Condition Framework

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-wait-conditions`

A task **MUST** be able to wait durably for a condition. Wait conditions are fixed engine concepts, not GTS types, with four kinds: timer, event, input, and children ([ADR-0004](ADR/0004-wait-condition-model.md)). Only the worker that holds the task's lease sets the conditions (an API consumer cannot park a task: that would race with the claim and revoke a lease mid-run; an operator who must stop work from starting holds the queue instead, §5.2 Queue Hold, and an owner pauses the task, §5.1 Task Pause); the task moves to `waiting` and goes back to `queued` when they are satisfied.

**Waiting parks the task**: while `waiting`, a task holds no worker, lease, or concurrency slot, however long it waits. Setting a wait ends the worker's lease (a later call with the old token fails `LEASE_LOST`), and resuming needs a new claim with a new lease. The set-wait call **MAY** include a checkpoint, so the worker that resumes the task can continue from it; the resumed worker also receives the wait result (event header, provided input, child counts, or a timeout note). A `waiting` task counts against the deferred limit (§5.2), so parking **MAY** be refused (`429`); resuming never is.

**Groups**: all conditions of a wait are set in one call, with mode `ALL` (every condition must be satisfied) or `ANY` (the first satisfied one resumes the task). A group has at most a configured number of conditions (default 16); more is rejected (`400`). Conditions cannot be added later.

**Arm before acting (no missed events)**: a worker often starts an action and then waits for the event that reports its result. If the event comes before the wait exists, it would be lost. So a worker that holds the lease **MAY** set the group in two steps:

1. **Arm** — set the group without parking. The conditions start matching at once; the task keeps running and keeps its lease. The call returns only when the engine is ready to receive the referenced events; an event admitted shortly before it **MAY** also match. Matches while armed are recorded and do not change the task state.
2. **Park** — park the armed group (optionally with a checkpoint). If the group is already satisfied, the task is not parked: the call returns the result and the task keeps running under the same lease. Otherwise the task moves to `waiting` as usual.

The worker arms, then starts its action, then parks. An armed group is dropped when the task stops running without parking. Wait timeouts start at park time. A task has at most one wait group.

**Timeouts**: each condition **MAY** have a timeout. When it fires, a `waitTimedOut` event is published and the condition's `on_timeout` action applies: fail the task (with `timed_out`, terminal rule §5.3) or resume it with a timeout note. In an `ALL` group the first timeout decides the group at once and cancels the other conditions. In an `ANY` group a timed-out condition just drops out; when all have timed out, the group fails if any condition says `fail`, otherwise it resumes. A task never stays waiting on a group that can no longer be satisfied.

**Phasing without breaking changes**: only the timer kind is p1; event, input, and children conditions, and parent/child links, are p2. The p1 contract **MUST** already carry everything they need, so they arrive in p2 without a breaking change: the wait model with all four kinds, `parent_task_id`, `wait_for_children`, and `propagate_cancel` on the task, `dependency_failed` among the cancel results, and parent-before-child in the lock order are in the p1 schemas, storage, and API from the start. Until a kind ships, setting a condition of that kind, and `parent_task_id` on create, **MUST** be rejected with `400` naming the unavailable feature. The same holds for every other p2 field or endpoint that the p1 contract already carries: `predecessors` with their mode and `on_predecessor_failure` (§5.9 Dependencies), `max_active_children` and the child-limit change (§5.9 Child Concurrency Limit), and trash and restore (§5.1 Recycle Bin). p1 never accepts and ignores them. Clients and the SDK **MUST** treat wait kinds, result codes, and event types as open sets, so values added later do not break them. Within p2, input and children conditions come first (candidate adopters depend on them); event conditions follow once the Event Broker issues they depend on are closed and the approval service has a design.

- **Rationale**: Built-in waits replace polling loops and fragile callbacks with something durable and observable. Parking frees workers and capacity during long waits. Arm-then-park closes the classic race between starting an action and waiting for its result.
- **Actors**: `cpt-cf-task-engine-actor-worker`, `cpt-cf-task-engine-actor-api-consumer`

#### Timer Wait Condition

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-wait-timer`

A **timer** condition has a `resume_at` time and is satisfied when that time is reached.

- **Rationale**: Timer waits give cool-downs and planned pauses without external scheduling.
- **Actors**: `cpt-cf-task-engine-actor-worker`

#### Event Wait Condition

- [ ] `p2` - **ID**: `cpt-cf-task-engine-fr-wait-event`

An **event** condition names an `event_type` (GTS identifier), optionally a `subject_id`, and a `subject_type`. The `subject_type` **MAY** be left out only when the event type allows exactly one subject type, which is then used; otherwise it is required (`400`). It is satisfied by a matching event from the Event Broker. An event **MUST** only match conditions of tasks in the event's own tenant, so one tenant's events can never resume or inject data into another tenant's tasks. A repeated delivery of the same event **MUST NOT** satisfy a condition twice, even across task domains (§5.19).

- **Waitable topics**: only topics the operator lists as waitable are received. A condition on another topic's event type is rejected (`400`). Setting a wait **MUST NOT** change the engine's broker subscription.
- **Authorization**: a wait **MUST NOT** let the caller observe more than its own Event Broker subscription with the same filters would. Setting or arming an event condition **MUST** require the caller's own Event Broker `consume` permission, in the task's tenant, on the event's topic, on the event type, and on the condition's subject type: the same checks the broker makes when a subscriber joins. If the policy decision limits access with conditions, the engine **MUST** apply them to every event before it matches; if it cannot apply them completely, it **MUST** refuse the wait. A denial or an unenforceable decision returns `403`, an unreachable policy service returns `503`, and nothing is stored.
- **Bounded validity**: the engine holds no credential of the caller, so these checks cannot be repeated later. Every event condition **MUST** therefore have a timeout no longer than a configured maximum (default 7 days); a condition without one gets the maximum. A right removed after the wait was set stops counting no later than that.
- **Header only**: the engine **MUST** store and return only the matched event's header (ID, type, subject, subject type, time, broker position), never its data. A resumed worker that needs the data reads it from the source with its own permissions.
- **Bounded per tenant**: one consumer serves all tenants, so the matching work one tenant can cause **MUST** be bounded. The number of pending event conditions (armed or parked) **MUST** be limited per tenant, per tenant and event type, and — tighter — per tenant and event type for conditions without a `subject_id`, which every event of that type must be checked against. Defaults: 100,000, 10,000, and 100 per task domain; `0` means unlimited. Setting or arming a wait over a limit is refused (`429`, `EVENT_WAIT_LIMIT`, naming only the full limit); nothing changes and a worker keeps its lease. Resolving, timing out, or cancelling a condition frees its place.

- **Rationale**: Event waits let a task react to other systems without polling. The engine reads events with platform rights; the caller's subscription-equivalent checks, enforced conditions, bounded validity, and header-only storage keep waits (and their match expressions) from bypassing event authorization. Without per-tenant bounds one tenant could arm enough broad waits to slow event matching, and so wake-ups, for every other tenant.
- **Actors**: `cpt-cf-task-engine-actor-worker`, `cpt-cf-task-engine-actor-event-broker`

#### Event Wait Condition — Match Expression

- [ ] `p3` - **ID**: `cpt-cf-task-engine-fr-wait-event-expression`

An event condition **SHOULD** support an optional `match_expression` that is checked against the event (for example against payload fields) after the field match succeeds. The expression language and its safety limits are defined in [ADR-0007](ADR/0007-event-wait-matching.md). An invalid expression **MUST** be rejected when the wait is set, not when an event arrives.

**Bounded evaluation**: every evaluation **MUST** run under a fixed cost budget that the evaluator enforces while it runs (a wall-clock timeout cannot stop a synchronous evaluation). Outcomes:

- an expression that evaluates to anything but `true`, or fails at run time (for example a missing field), does not match that event;
- an evaluation that runs out of budget does not match either, and counts as an **evaluation failure** of the condition. After a configured number of consecutive failures (default 10) the condition is resolved like a timeout, with reason `eval_budget_exceeded`, and its `on_timeout` action applies, so a task never waits for ever on an expression that cannot finish.

- **Rationale**: Many waits depend on a value inside the event, not only on its type and subject. A cost budget enforced inside the evaluator bounds the work per event; the failure rule keeps a pathological expression from parking a task with no way out.
- **Actors**: `cpt-cf-task-engine-actor-worker`, `cpt-cf-task-engine-actor-event-broker`

#### Input Wait Condition

- [ ] `p2` - **ID**: `cpt-cf-task-engine-fr-wait-input`

An **input** condition has an `input_schema` (JSON Schema or GTS type reference) and an optional `prompt`. It is satisfied by an API call that provides a JSON value valid against the schema. The value is stored and given to the worker on resume. Providing input needs the `resolve` action on the task (§5.11), which grants nothing else.

**Safe to retry**: providing the same value again (canonical-JSON equal) from the same subject **MUST** return success with the stored result and change nothing, as completion replay does; a different value, or the same value from another subject, gets `409`; a condition that timed out or was cancelled gets `400` (`failed_precondition`). The condition records the subject that answered (`resolved_by`), so the history names the one who answered. The call names the task and the condition, so a retry is found through the task even after the condition itself is no longer live. A retry stays answerable for as long as the task is retained and readable: a task in the recycle bin (§5.1) answers `404` until it is restored.

The schema comes from the caller, so it is untrusted input. It **MUST** be checked when the wait is set, and refused (`400`) if it is too large or too deep, refers to anything outside itself other than a GTS type the caller can see (no remote `$ref`), or uses a regular expression that cannot be checked in linear time. The provided value is subject to the payload size limit (§5.1).

- **Rationale**: Tasks can ask people or systems for data or decisions without being completed and recreated.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`

#### Children Wait Condition

- [ ] `p2` - **ID**: `cpt-cf-task-engine-fr-wait-children`

A **children** condition has no fields. It is satisfied when the task has no unfinished child tasks (§5.9); if there are none when it is parked, it is satisfied at once. A waiting parent cannot create children, so the set cannot grow. The result **MUST** give the number of children in each terminal state (`completed`, `failed`, `cancelled`, `dead_lettered`). The parent **MUST** be resumed when its last child finishes, without polling, and within the timer-accuracy bound (§6.1) even if a check is lost.

- **Rationale**: Without it, a parent waiting for children must hold its lease and slot or poll. This is the usual fan-out / fan-in pattern (compare Celery chords and Temporal child workflows).
- **Actors**: `cpt-cf-task-engine-actor-worker`

> **Note on retry/back-off**: no separate "backoff" wait kind is needed. Retry delays come from the retry policy (§5.8), and the timer condition covers planned pauses.

### 5.5 Task Entries

#### Fine-Grained Execution Records

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-task-entries`

Workers and users **MUST** be able to attach **task entries** to a task: immutable, timestamped records of what happened during execution. Each entry has a GTS entry type, a time, a creator, and a JSON payload of at most 64 KB (larger is rejected, `413`). Entries **MUST** be listable and filterable by type, time range, and creator. These entry types **MUST** be built in:

```
gts.cf.core.tasks.entry.v1~cf.core.tasks.entry_work.v1~        — work performed
gts.cf.core.tasks.entry.v1~cf.core.tasks.entry_observation.v1~ — observation / check
gts.cf.core.tasks.entry.v1~cf.core.tasks.entry_issue.v1~       — issue encountered
gts.cf.core.tasks.entry.v1~cf.core.tasks.entry_note.v1~        — freeform note
gts.cf.core.tasks.entry.v1~cf.core.tasks.entry_measurement.v1~ — measurement / metric
```

**No client mutation**: entries are audit records, so clients can only create, read, and list them. Only retention (§5.14) removes them.

- **Rationale**: Entries record what happened during execution, separate from progress (how far) and result (what outcome). Making them immutable keeps them trustworthy.
- **Actors**: `cpt-cf-task-engine-actor-worker`, `cpt-cf-task-engine-actor-api-consumer`

### 5.6 Assignment + Atomic Claim + Lease

#### Atomic Claim with Lease

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-assignment`

A worker **MUST** be able to claim a task from one or more queues. The claim assigns eligible tasks from the named queues in the order below, gives the worker a lease (§5.6 Lease Fencing), counts the task against concurrency limits, and returns the task — all as one atomic step. Two workers **MUST NOT** claim the same task. A task that another claim is taking at that moment is skipped; the claim takes the best task that no other claim holds.

**Batch claim**: a claim **MAY** ask for up to `max_tasks` tasks (capped by config). Each task is chosen, leased, and counted as in a single claim, with its own lease token; the claim returns between 0 and `max_tasks` tasks. All named queues **MUST** be in one task domain (§5.19); the number of queues per claim **MAY** be capped. Requests that break these rules are rejected (`400`); a worker that consumes queues in several domains sends one claim per domain.

**Order across queues**: within one claim (all its queues are in one domain), `critical` tasks come first: the claim takes queued `critical` tasks from any of its queues, oldest first. Otherwise the claim **rotates** between its queues: it starts at the queue after the one its previous claim started at, takes tasks in that queue's own order (§5.2), and moves to the next queue only while its batch is not full. The order in which queues are listed does not matter, and priority is never compared across queues. Order across queues is best effort: there is no oldest-first order between queues, and none between domains (a worker that consumes several domains sends one claim per domain). Work that needs one order goes in one queue, where the order stays exact per tenant; when one task must run before another, the guarantee is a dependency (§5.9), not claim order.

Why: merging every named queue by age made each claim read every queue, made claimers with overlapping queue sets collide on the same head rows, and let one queue with an old backlog take every claim until it was empty. Queues exist to separate work, and comparable queue systems (Hatchet, Temporal, BullMQ, Celery) offer no age order across queues either. Draining an old backlog first is still possible: mark the urgent tasks `critical`, point more workers at that queue, or hold the other queues (§5.2 Queue Hold).

**Long poll**: if no task is ready, a claim **MAY** wait for one up to a requested timeout, capped by config (`claim_max_wait_secs`, default 50 seconds, below common 60-second proxy timeouts); a longer request is shortened, not rejected. Clients **SHOULD** use a timeout at or below the cap. When an empty response carries `Retry-After` (§5.6 Idle Claims), a client **MUST** wait that long before its next claim; otherwise it sends the next claim right away. A task that becomes ready on any engine instance **MUST** reach a waiting worker within a configurable poll interval, without the Cluster gear ([ADR-0013](ADR/0013-worker-transport.md)). The claim response **MUST** include `heartbeat_interval_secs` — one third of the lease, at least 1 second — so one late heartbeat never loses the lease.

**Attempt count**: `attempt` counts claims. It goes up by one on each claim, except when the claimed task was resumed from a wait or given back by a release (those continue the same attempt).

**Worker identity**: many worker processes often share one service principal. Every claim **MUST** carry a `worker_id`: 1–128 characters from `[A-Za-z0-9._:-]`, naming one worker process (for example pod name plus process ID), and kept across restarts where possible. A missing or invalid `worker_id` is rejected (`400`). The **worker identity** is the pair (caller's `subject_id`, `worker_id`). It is recorded on the assignment and used for the blacklist, events, and audit. Because it includes the authenticated subject, one principal cannot act as, or blacklist, another principal's workers. `worker_id` is not a credential ([ADR-0014](ADR/0014-worker-identity.md)).

The assignment **MUST** record the worker identity, claim time, worker session (whose record holds the lease expiry and last heartbeat), attempt, lease token, and lease epoch.

- **Rationale**: Atomic, lease-based claiming is the base of safe distributed execution: no double dispatch, and abandoned tasks are recovered automatically. A per-process `worker_id` lets the engine blacklist one faulty replica instead of a whole fleet.
- **Actors**: `cpt-cf-task-engine-actor-worker`

#### Registered Tasks

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-task-register`

Some work is already running when the platform first hears of it: a test run that a person started on a laptop, a job of an external system. The engine cannot start such work, so it cannot queue it or run it again. A task type **MAY** declare the trait `registered: true` for work of this kind. For such a type:

- **Register.** The only way to create a task is the **register** call. As one atomic step it creates the task, gives its lease to the caller, and starts it: the task begins in `running`. No other worker can see it in a queue or claim it at any moment. A normal create of a registered type is rejected (`400`), and a register call for any other type is rejected (`400`).
- **Rights.** The caller needs both `create` and `claim` for the type and the queue (§5.11). Creator checks and the type's license requirement (§5.12) run as for a create.
- **Session.** Each register call opens a **new worker session** that holds only this task, so one heartbeat keeps one task alive and a lost run never lives on the heartbeats of another run. A claim **MUST NOT** add tasks to such a session.
- **Queue.** The task names a queue as any task does: for access policies, for concurrency limits, and for inherited settings. It counts against the concurrency limits of the queue. If the queue is held or has no free slot, the call fails at once with the reason; it never waits.
- **Idempotent.** The call needs an idempotency key (§5.1). The same caller with the same key and the same request gets the same task **with its lease** while the task is not finished, and the task without a lease after it finished.
- **History.** The task has the events `taskCreated`, `taskClaimed`, and `taskStarted`, in this order, with the same time. There is no `taskQueued` event.
- **Never run again.** A registered task never enters a queue. A lost lease, a missed deadline, and a revoked `claim` right end it with `timed_out` (§5.6 Heartbeat, *Worker lost*). A failure ends it as failed even when the worker reports it as retryable. Release, pause, wait conditions, and manual retry are rejected (`400`) with the reason. `run_after`, predecessors, and a parent are rejected at registration.
- **Lease.** The register call **MAY** set the lease of the task, inside the limits of the type (§5.12 Task Type and Queue Trust), because here the caller is the worker.

The call **MUST** be available in the SDK (local client and REST client) and as a REST endpoint.

- **Rationale**: Without it, a caller needs three calls (create, claim, start), a claim can return the task of another run, and a crash between the calls leaves a task without an owner. One model for queued work and for work that runs elsewhere gives both the same history, events, and tools.
- **Actors**: `cpt-cf-task-engine-actor-worker`, `cpt-cf-task-engine-actor-api-consumer`

#### Idle Claims

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-idle-claim`

Most claims of a large worker fleet find nothing. A claim for which no claimable task exists (an **idle claim**) **MUST NOT** cost a database statement, and **MUST NOT** create or renew any row. The load on the database **MUST** depend on the claimable work and on the number of queues in use, not on the number of workers that ask ([ADR-0020](ADR/0020-idle-claim-scalability.md)).

- **Ready index**: each engine instance keeps in memory, per queue and per access scope of the callers (and per target, §5.6 Task Targets), whether queued work exists. It asks the database about once per poll interval for each such entry that claims ask about (an answer is good for four fifths of the interval, so a waiting claim that looks again when its answer runs out stays inside the interval), and it first asks once for the queue as a whole, for all scopes together: a queue that holds no queued task costs that one read, whatever the number of tenants that wait, and drops what it knows as soon as a change on the same instance may have made work claimable. Workers with the same access scope, for example all workers of one tenant, share one entry. The index is a hint only: it decides whether a claim is worth a database call, never who gets a task. A stale index **MUST NOT** cause a double claim; it **MAY** delay a claim by at most one poll interval, or cost one claim that takes nothing.
- **No session for idle workers**: a worker session (§5.6 Heartbeat) is opened by the first claim that takes a task, in the same transaction. A worker that holds no task has no session and sends no heartbeat.
- **Empty answers**: a claim that asks to wait is parked only while the instance has fewer parked claims than a configured cap; above the cap it is answered at once. An empty response to a claim that did not wait its time (it asked for no wait, it was above the cap, or the instance is stopping) carries `Retry-After` (configurable, default 5 seconds, 20% more or less so a fleet does not return in one wave; `0` turns it off). A claim that waited its time gets none and may claim again at once. So a fleet much larger than the connection limit (§6.1 Capacity) checks in at the rate the deployment sets, instead of holding connections.
- **Capacity**: while every claimable task of a queue is blocked by a concurrency limit, claims for that queue are answered from memory until a slot is released or the next refresh.
- **Authorization**: the authorization result of a claim **MAY** be reused on the same instance for a configured time (default 30 seconds, `0` turns it off) for the same subject, tenant, token scopes, queues and groups, so a token with narrower scopes never reuses the result of a wider one. A revoked permission stops new claims after at most this time; it never affects leases that are already held, which are fenced as before.

- **Rationale**: With a million agents and a thousand tasks, the cost of the engine is the cost of saying "nothing for you". It has to be a memory lookup.
- **Actors**: `cpt-cf-task-engine-actor-worker`

#### Task Targets

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-task-target`

A task **MAY** be created with one **target** that says who may claim it. The target is fixed at creation.

| Target | Who may claim the task |
|---|---|
| none (default) | any worker that claims from the task's queue |
| `worker` | the worker whose authenticated subject is the target's `subject_id`; if the target also names a `worker_id`, only that worker process |
| `group` | a worker whose claim names the group (1–128 characters from `[A-Za-z0-9._:-]`) |

A claim **MAY** name the groups the worker serves, up to a configured number (default 16). The claim returns tasks addressed to the worker itself, tasks addressed to one of its groups, and tasks without a target. A targeted task **MUST NOT** be returned to any other claim.

- **Trust**: a `worker` target is enforced by the engine, because the subject comes from the token. A group name is routing: any worker that may claim from the queue may name any group. A deployment that needs groups as a security boundary constrains the `target_group` property of the `claim` action in its policy (§5.11); the engine sends the named groups to the PDP and applies the answer to every task it reads.
- **Order**: in one queue a claim takes the worker's own tasks first, then the tasks of its groups in the order the claim names them, then tasks without a target. Inside each of these, urgency, priority and age decide as in §5.2. Tenant fairness (§5.2) applies to tasks without a target as the queue's mode sets it. Targeted tasks are taken in that order by a claim that sees one tenant; a claim whose scope covers several tenants takes the targeted tasks of the most urgent class one tenant at a time, in rotation (inside a tenant, priority and age decide), so another tenant's backlog under the same group name never uses up its read budget. `critical` first, concurrency limits, queue hold and pause apply to targeted tasks without change.
- **No taker**: a targeted task that nobody claims ends by its queue timeout or lifetime timeout (§5.3) like any other task.
- A target needs no queue of its own: tasks for a million different workers **MAY** share one queue, and the cost of a claim **MUST NOT** grow with the number of targets in the queue.

- **Rationale**: Work for one agent or one group of agents is common in fleets. A queue per agent would make the number of queues grow with the fleet.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`, `cpt-cf-task-engine-actor-worker`

#### Task Sets

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-task-set`

A create request **MAY** ask for `copies: N` (2 to a configured maximum, default 1,000). The engine then creates a **task set**: N member tasks in one atomic step, with the same type, queue, input and target, a common `set_id`, and a `set_index` from 0 to N-1. The response returns the `set_id` and the member IDs.

- Each member is an ordinary task with its own state, attempts, lease, result and history. Search **MUST** support filtering by `set_id`.
- **One worker, one member**: a worker identity (§5.6 Worker identity) **MUST NOT** hold or have held more than one member of a set. A claim skips the other members of a set of which the worker already took one; the worker **MAY** take its own member again after a retry or a release. This holds on every instance and every supported database. The rule is per worker identity, not per subject: one subject that runs several worker processes (different `worker_id`s) **MAY** hold one member per process, up to the whole set. A set that needs N different subjects gives each agent its own subject.
- A set **MAY** have no target or a `group` target, not a `worker` target. Together with a `group` target it means "any N different workers of the group".
- `copies` is rejected (`400`) for a type with a derived dedup identity or supersession (§5.1). The idempotency key of the request covers the whole set: a repeated request returns the same members.
- The creator finds the members and their results with a search by `set_id`. Waiting for all members inside another task uses a parent task with a children wait (§5.9, §5.4), which are p2.

- **Rationale**: "Any ten agents of this group must do this" needs per-agent results, retries and history. Ordinary tasks already give all of that; a set only adds the rule that the takers differ.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`, `cpt-cf-task-engine-actor-worker`

#### Heartbeat / Lease Renewal

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-heartbeat`

A heartbeat **MUST** renew the lease and return the cancel-requested and pause-requested flags, the task state, and `heartbeat_interval_secs`. Workers **MUST** heartbeat at least that often. There is one heartbeat call, the **batch heartbeat**: it **MUST** renew many leases of one caller in one request, with a result per lease (renewed, or `LEASE_LOST`); a worker holding one task sends a batch of one. A heartbeat with a stale token returns `LEASE_LOST`, which tells the worker to stop.

**Worker sessions**: leases are kept alive per worker process, not per task ([ADR-0017](ADR/0017-worker-session-leases.md)). The first claim of a worker process in a task domain **that takes a task** opens a **worker session** (a claim that takes nothing opens none, §5.6 Idle Claims); every lease the process holds in that domain belongs to it. A heartbeat renews the session, and so all of its leases; the cost of a heartbeat **MUST NOT** grow with the number of tasks the process holds. As a result, a task stays leased while its worker process keeps heartbeating, even if the task's own handler is stuck; the execution timeout (§5.3), which every task has, bounds that case, and a worker that stops working on a task **MUST** release it. The platform SDK **MUST** do this for its handlers: a handler that panics, or returns without completing, failing, releasing, or parking its task, ends its attempt automatically, so a dropped task does not hold its slot until the execution timeout. The SDK reports it as a **retryable failure** (fault `task`, code `HANDLER_DROPPED`), not as a release: the failure uses the retry budget and its backoff (§5.8), so a handler that drops the same task every time ends it as failed or dead-lettered instead of being claimed again without end. Only a handler that the SDK itself stops, at shutdown or when the process is over capacity, gives the lease back as a voluntary release (below). The SDK **SHOULD** also let a handler opt in, per task type, to a **touch interval**: the handler signals progress (a touch or a progress update) at least that often, and a lease left untouched longer is treated as dropped — the handler is cancelled (`lease.lost`) and the task is failed the same way (retryable, code `HANDLER_STUCK`) — so a handler that is alive but stuck is detected long before the execution timeout, and one that is stuck every time runs out of retries. Types that set no touch interval rely on the execution timeout. When a session expires, all of its leases expire together and count as one outage for the blacklist (below).

If a lease expires, it is a liveness failure (§5.3): the task goes back to the queue with backoff while the `max_liveness_requeues` budget remains (§5.8), otherwise it ends with `timed_out`. Lease expiry **MUST** use the retry policy's backoff, not an immediate requeue, and counts toward the worker blacklist (below).

**Lease length**: the lease of a task is the first value found in: the register call (§5.6 Registered Tasks), the config override for the task type (§5.12), the type's `timeouts.heartbeat_timeout_secs`, the queue, and the engine default `default_lease_duration_secs` (30 seconds). A type **MAY** set a lease longer than the engine default, up to `max_lease_secs` of its class (§5.12). A new worker session takes the **shortest** lease of the tasks its first claim took; a later claim can only make the lease of the session shorter. So a long lease is in force when every task of the session has it, which is always true for a registered task.

**Worker lost**: a task type **MAY** set `on_worker_lost`: `requeue` (default, the behavior above) or `end`. With `end`, a liveness failure (lease expiry, assignment timeout) and a revoked `claim` right end the task with `timed_out` instead of putting it back in a queue; the history names the cause. `end` is for work that must not run twice. It is always in force for a registered type. `max_liveness_requeues` keeps its meaning and is not used with `end`.

- **Rationale**: Heartbeats detect lost workers and carry control signals back to them. Backoff on expiry stops a slow but alive worker from getting the same task back in a tight loop. Batch heartbeats keep request volume low for workers that run many tasks.
- **Actors**: `cpt-cf-task-engine-actor-worker`

#### Voluntary Release

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-release`

A worker **MUST** be able to give a `claimed` or `running` task back without failing it — for example when it shuts down or is over capacity. The release carries the lease token and **MAY** carry a checkpoint and a `delay_secs` value. As one atomic step it ends the lease, frees the task's concurrency slots, applies the checkpoint, and moves the task to `queued` (or to `scheduled` after the delay). A `taskQueued` event with reason `released` is published.

A release **MUST NOT** use either retry budget, **MUST NOT** count toward the worker blacklist, and does not start a new attempt. A release without a delay is never refused by queue depth limits; a release with a delay passes the deferred limit (§5.2) and may get `429`. A release with a stale token returns `LEASE_LOST`.

- **Rationale**: Without it, a worker that stops early must let its lease expire: the task is delayed by a full lease, a liveness requeue is spent, and a healthy worker gets a blacklist strike. Lease-based queues offer the same operation (SQS visibility timeout 0, Azure Service Bus abandon).
- **Actors**: `cpt-cf-task-engine-actor-worker`

#### Worker Blacklisting

- [ ] `p3` - **ID**: `cpt-cf-task-engine-fr-worker-blacklist`

The system **MUST** stop assigning tasks from a queue to a worker (worker identity, §5.6 Worker identity) that keeps failing on that queue:

- **What counts**: a reported failure with `fault=worker`, and a liveness failure (lease expiry or assignment timeout). Each counts as one failure.
- **Outages count once**: all liveness failures of one worker on one queue that are detected within one lease duration of the last counted one count as a single failure, because one connection loss drops every lease the worker holds. Reported `fault=worker` failures always count.
- **What does not count**: failures with `fault=task` or `fault=dependency`, and execution timeouts. They neither count nor reset the counter, so bad input or a broken downstream service never blacklists a healthy worker.
- **Reset**: the counter goes back to zero on the worker's next successful completion on that queue.
- **Blacklist**: after a configurable number of consecutive failures (default 10), the worker is skipped for that queue for a configurable time (default 60 minutes). Both values can be set per queue. Each blacklisting is recorded as a `workerBlacklisted` event.

- **Rationale**: Stop sending work to a worker that keeps failing, while letting it recover after a cool-down. Counting only worker-caused failures keeps worker health separate from task health.
- **Actors**: `cpt-cf-task-engine-actor-worker`, `cpt-cf-task-engine-actor-platform-admin`

#### Reassignment / Handoff

- [ ] `p3` - **ID**: `cpt-cf-task-engine-fr-reassignment`

An administrator **MUST** be able to move a claimed or running task to another worker identity (subject and `worker_id`) without losing its history. It needs the `admin` action (§5.11). In one atomic step it ends the current lease (the old holder gets `LEASE_LOST`), records the new assignee, increases the lease epoch, and records `taskReassigned`. State, attempt, slots, and deadlines do not change.

The administrator gets no lease token. The new holder calls **accept** with its own credentials (`claim` action; subject and `worker_id` **MUST** match the new assignee) and gets a new token; anyone else gets `404`. If nobody accepts within one lease duration, the task is requeued like a lost lease (§5.3), with no blacklist strike.

- **Rationale**: Supports hand-off without recreating the task. Giving the administrator a token would make the token a password.
- **Actors**: `cpt-cf-task-engine-actor-platform-admin`

#### Lease Fencing

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-lease-fencing`

Every lease grant (claim, or accept after reassignment) **MUST** issue a **lease token** and the task's **lease epoch**, returned only to the new holder. The token is random (at least 122 bits from a secure generator, no timestamp part) and unique per lease. The epoch grows with every lease and reassignment and never decreases ([ADR-0011](ADR/0011-lease-fencing.md)).

**Holder binding**: a lease belongs to the subject that received it. Every worker write — start, heartbeat, progress, checkpoint, complete, release, set wait, and worker entries — **MUST** carry the token and come from that subject; otherwise it is rejected with `409` (`LEASE_LOST`) and changes nothing. A copied token is useless to anyone else. `LEASE_LOST` is final: the worker **MUST NOT** retry the call and **MUST** treat the task as lost. A progress update accepted under a lease that is lost before it is saved **MUST** be dropped. A lost token never becomes valid again. Non-worker operations (create, cancel, reassign, provide input, bulk, admin) carry no token and are governed by authorization only.

**Idempotent completion**: the lease holder repeating a completion with the same token and the same result **MUST** get the stored outcome (`200`), so a network retry is not mistaken for lease loss. A different result is rejected (`400`, task already ended).

- **Rationale**: A worker that stalls past its lease (GC pause, network split) must not be able to complete or overwrite a task already given to someone else. An identity check alone fails when the same worker claims the task again; a token alone acts as a password if it leaks. Together they need a current lease and the holder's credentials. The epoch lets workers protect external systems.
- **Actors**: `cpt-cf-task-engine-actor-worker`

#### Execution Semantics

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-execution-semantics`

Execution is **at-least-once**: a task **MAY** run more than once (after lease expiry, a crash, or a retry). Task state is fenced, so at most one completion is accepted per task. There is **no** exactly-once guarantee for side effects outside the engine. Therefore:

- Workers **MUST** make external side effects idempotent, keyed on a value that is the same for every attempt — the task ID (plus a step ID for multi-step tasks), **not** the attempt number or lease epoch.
- Workers **SHOULD** pass the lease epoch to external systems that support fencing.
- Workers **SHOULD** resume from the last checkpoint.
- Workers **SHOULD** stop as soon as the lease is lost — on `LEASE_LOST`, or when their own lease deadline passes without a successful renewal.

- **Rationale**: Every lease-based dispatcher (SQS, Kafka, Temporal) is at-least-once. Stating it clearly, next to what *is* guaranteed, tells worker authors exactly where idempotency is their job.
- **Actors**: `cpt-cf-task-engine-actor-worker`

### 5.7 Progress Tracking

#### Multi-Dimensional Progress

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-progress`

Workers **MUST** be able to report progress with: percent (0–100), and optionally a milestone, completed/total counters, a current stage, and an ETA. Progress writes **MUST** support batching to reduce database load, and the batching **MUST** be configurable: the flush interval is set globally and per task type or queue (resolved as for progress events, below). Progress read through the API is at most one flush interval old.

- **Rationale**: Useful monitoring needs more than one percentage.
- **Actors**: `cpt-cf-task-engine-actor-worker`

#### Progress Events

- [ ] `p2` - **ID**: `cpt-cf-task-engine-fr-progress-events`

The system **MUST** support a `taskProgressed` event with the latest progress, controlled by a **progress event mode**:

- `none` — no progress events (**default**);
- `milestones` — an event only when the milestone or stage changed;
- `all` — an event when any progress value changed.

The mode and the flush interval can be set on the task type (GTS trait) and on the queue, and overridden in config by type or queue pattern. Order of precedence: config for the type, config for the queue, type trait, queue registration, global default.

A progress event **MUST** only be published together with the saved progress it describes, at most once per task per flush. Changes within one flush **MAY** be merged, so consumers **MUST NOT** expect an event for every intermediate step. Publishing also follows the event publishing policy (§5.10).

- **Rationale**: Dashboards otherwise have to poll every running task. Per-type settings let user-facing long tasks report milestones while high-volume system tasks stay quiet.
- **Actors**: `cpt-cf-task-engine-actor-worker`, `cpt-cf-task-engine-actor-api-consumer`, `cpt-cf-task-engine-actor-event-broker`, `cpt-cf-task-engine-actor-platform-admin`

### 5.8 Retry / Failure Handling

#### Configurable Retry Policies

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-retry`

A task **MUST** have a retry policy, set on the task or inherited from the task type or queue (§5.12 Type defaults resolution). A policy has: `max_retries`, `max_liveness_requeues`, a backoff strategy (`fixed`, `linear`, `exponential`), base and maximum intervals, a jitter factor, and optional `non_retryable_codes`. A reported error is retryable only if the worker marks it `retryable` and its code is not in `non_retryable_codes`.

**Two separate budgets**:

- `max_retries` limits retries after **reported** retryable failures.
- `max_liveness_requeues` limits requeues after **liveness** failures (lease expiry, assignment timeout). `0` means unlimited, bounded only by the lifetime timeout; the queue default is 20.

A liveness failure **MUST NOT** use `max_retries`, and a reported failure **MUST NOT** use `max_liveness_requeues`, so losing a worker never eats the retry budget of a healthy task. Each budget computes its backoff from its own count.

**Backoff**: the n-th retry or requeue of a budget (n starts at 1) waits `base` (`fixed`), `base × n` (`linear`), or `base × 2^(n−1)` (`exponential`), capped at the maximum interval. The calculation **MUST NOT** overflow. Jitter only **shortens** the wait, by a random part of up to `jitter_factor` of it, so the wait never exceeds the maximum interval (`jitter_factor = 1` gives "full jitter").

**Lifecycle**: a retryable failure with budget left moves the task to `scheduled` with a backoff delay; it **MUST NOT** pass through `failed`. A terminal failure, or a failure with no budget left, follows the terminal rule (§5.3): `dead_lettered` if the queue has a dead-letter queue, otherwise `failed`.

- **Rationale**: Retries with backoff are the standard answer to transient failures. Separate budgets keep worker loss and task failure from consuming each other's allowance.
- **Actors**: `cpt-cf-task-engine-actor-worker`

#### Manual Retry

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-task-retry`

The creator of a task (`created_by`, a user or an API client) and its owner subject (`owner_id`) **MUST** be able to **retry** the task after it failed, without creating it again. An administrator of the task's tenant **MUST** be able to retry it too. A manual retry is also called a **re-enqueue**.

- A `failed` task goes back to its current queue. A `dead_lettered` task goes back to the queue it came from (§5.8 Dead Letter Queue).
- Only `failed` and `dead_lettered` tasks can be retried. A `completed` or `cancelled` task, and a task that has not ended, cannot be retried: the call changes nothing and returns `400` (`failed_precondition`). A client that is not sure whether its retry went through reads the task first.

**Retry rules**: a retry **MUST**, as one atomic step:

- reset both retry budgets (`attempt` keeps counting);
- clear the previous result and keep the context, so the next run can resume from its checkpoint;
- restart the lifetime timeout from now, and keep the SLA deadline only if it is still in the future;
- for a type with a derived dedup identity, take the identity again, or fail with `409` naming the task that now holds it;
- for a type with supersession, fail with `400` (`STALE_ORDER`) if the group has a newer order value;
- for a type with a license requirement, check it again (§5.12 Task Type License Requirement);
- for a type with creator checks (§5.11 Worker Principals), keep the retry from starting a run that can only fail with `AUTHORITY_EXPIRED`:
  - when the caller is the task's creator, run the creator checks again with the caller's rights, and record the new `checked_at` and `verified_until`; a failed check rejects the retry (`403`) and changes nothing;
  - when the caller is someone else, the checks cannot be repeated and stay as they are; if a verified reference has passed its `verified_until`, the retry is rejected (`400`, `failed_precondition`, `AUTHORITY_EXPIRED`), and the creator has to retry the task;
- pass queue depth admission (may be refused with `429`);
- move the task to `queued` and publish `taskQueued` with reason `reenqueued`, the actor, and the optional `reason` given in the call.

The retried task starts without a pause (§5.1 Task Pause). Successors already cancelled with `dependency_failed` are not revived (§5.9).

**Authorization**: a retry needs the task action `retry` (§5.11). This action allows nothing else. The actions `cancel`, `update`, `pause`, `claim`, and `admin` do not include it. A retry starts work again, so the caller **MUST** also be allowed to `create` the task's type in the target queue: a subject that lost the right to create a type cannot start its tasks again by retrying them. The engine **MUST NOT** decide by itself who is an owner or an administrator. It sends `created_by` and `owner_id` to the PDP and applies the constraints that the PDP returns. The PDP policies decide:

- For owners, a policy allows `retry` only when `created_by` or `owner_id` equals the caller.
- For tenant administrators, a policy allows `retry` for every task in the tenant (§5.11 Tenant Scoping).

A caller that can read the task but does not have `retry` (or `create`) gets `403`. A caller that cannot read the task gets `404`. Retrying many tasks in one request is a bulk operation (§5.18).

- **Rationale**: A user or API client whose task failed for a passing reason (an outage, a quota, a bug fixed since) needs to run it again. Creating a new task loses the history, the checkpoint, and the links of the old one. A separate `retry` action lets creators retry their own failed tasks without any administrator right. The `create` check, the limits, the license check, the dedup rules, and the renewed creator checks keep a retry from doing anything a new create could not do. Renewing the checks for the creator matters because the default check age is one day: without it, a task retried a day after it was created would fail again at once.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`, `cpt-cf-task-engine-actor-platform-admin`

#### Dead Letter Queue

- [ ] `p2` - **ID**: `cpt-cf-task-engine-fr-dead-letter`

A task that ends in failure on a queue with a dead-letter queue **MUST** be moved there instead of being discarded. The engine records the queue it came from. A dead-letter queue is a queue registered with `kind = dead_letter` (§5.12): it only holds `dead_lettered` tasks, it is never dispatched (a claim naming it is rejected, `400`), and it has no dispatch settings. The task state (`dead_lettered`) says the task ended and can be re-enqueued; the queue says where it is parked, which drives DLQ listing, metrics, and PDP queue constraints. A dead-letter queue is not bound to a task domain: a dead-lettered task stays in the database of the queue it came from (§5.19), so one dead-letter queue can serve queues in several domains. Dead-lettered tasks **MUST** be searchable, inspectable, and retryable. A retry follows §5.8 Manual Retry and returns the task to the queue it came from. A `failed` task can be retried in the same way, so failed work can be retried even without a dead-letter queue.

**Inspection across domains**: listing dead-lettered tasks **MUST** cover all task domains (§5.19), unless it is filtered by a source queue, so operators never miss parked failures.

- **Rationale**: Failed work must never vanish silently. A clean retry gives the task a full fresh start without reusing stale state.
- **Actors**: `cpt-cf-task-engine-actor-platform-admin`

### 5.9 Dependencies / Parent-Child Execution

#### Parent/Child Task Hierarchies

- [ ] `p2` - **ID**: `cpt-cf-task-engine-fr-parent-child`

A task **MAY** create child tasks while it runs. The system **MUST** track each child's state. When the parent sets `wait_for_children`, its successful completion is rejected while any child is unfinished (`400`, `CHILDREN_PENDING`); a parent that must wait **SHOULD** park on a children condition (§5.4). Cancelling a parent cancels its unfinished children, unless the parent sets `propagate_cancel=false` (default `true`). A parent and its children **MUST** be in the same task domain (§5.19).

**Forced cancellation**: a force-cancelled parent ends at once and does not wait for its children. Every unfinished child **MUST** still be cancelled exactly once, even across crashes and restarts.

- **Rationale**: Large work can be split into independent sub-tasks; guaranteed cancellation leaves no orphans.
- **Actors**: `cpt-cf-task-engine-actor-worker`

#### Child Concurrency Limit

- [ ] `p2` - **ID**: `cpt-cf-task-engine-fr-child-concurrency`

A parent task **MAY** limit how many of its children are active at once. This is the limit on parallel batches per job: the job is the parent task, and each batch is a child task. A child is **active** while it is `queued`, `claimed`, or `running`.

- **Setting the limit**: the create request of the parent **MAY** set `max_active_children` (at least 1, at most a configured maximum). If the request does not set it, the task type's `max_active_children` trait (§5.12) applies. Without either, the parent has no child limit. A child limit can only be added when the parent is created.
- **Changing the limit**: while the parent has not ended, its creator (`created_by`), its owner subject (`owner_id`), the worker that holds the parent's lease, or an administrator of the tenant **MAY** change the value. The creator, the owner subject, and the administrator need the task action `update` (§5.11). The engine sends `created_by` and `owner_id` to the PDP and applies the constraints it returns, so policies give `update` to owners (constraint on `created_by` or `owner_id`) and to tenant administrators. The worker sends its lease token and needs only `claim`. Each change is recorded in the parent's history, with the subject who made it, the old value, and the new value.
- **Holding back extra children**: when the parent already has as many active children as its limit, a child that would become `queued` (on creation, when its delay ends, when it is unblocked, when its wait ends, when it is resumed, or when it is retried) goes to `blocked` instead, with the reason `parent_limit`. When an active child leaves the active set (it ends, parks, is paused, or goes to `scheduled` for a retry or a delayed release), the engine moves the next held child to `queued`, in priority, then age order. A held child stays visible in search as `blocked` with its reason.
- **Never refused**: holding back a child is not an admission failure. Creating a child never fails because the parent is at its limit, and no task is taken from its worker. Held children count toward the deferred limit (§5.2) like other `blocked` tasks, but engine moves into `blocked` are never refused. Creating or retrying a child that starts held is still an admission: it is checked against the deferred limit instead of the queued limit, so it can fail with `429` when that limit is full, as any create that starts deferred can.
- **Lowering and raising**: lowering the limit below the current number of active children takes nothing away; children that are already active keep running, and no held child becomes active until the count is below the new limit. Raising the limit lets held children become active at once, up to the new limit.
- **Other limits still apply**: an active child still needs room in the queue and type concurrency limits (§5.2) to be claimed. The child limit only adds a cap per parent.

- **Rationale**: A job split into many batches must not take every worker slot of its queue, for example when each batch calls a paid or rate-limited service. A queue or type limit is shared by all jobs; this limit belongs to one job. Holding extra children back before they are queued keeps the claim path as it is: a claim never scans past children it may not take.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`, `cpt-cf-task-engine-actor-worker`, `cpt-cf-task-engine-actor-platform-admin`

#### Predecessor/Successor Dependencies

- [ ] `p2` - **ID**: `cpt-cf-task-engine-fr-dependencies`

A task **MAY** name predecessors that must be **satisfied** before it can be claimed. Modes: `ALL` (every predecessor link must be satisfied) and `ANY` (the first satisfied link unblocks). A predecessor and its successor **MUST** be in the same task domain.

**Fixed at creation**: predecessors, the mode, and each link's failure rule are set in the create request and **MUST NOT** change afterwards. There is no API to add or remove a dependency later. A task created wrongly is cancelled and created again.

**Predecessor failure**: a predecessor that ends `failed`, `cancelled`, or `dead_lettered` counts as failed (a later re-enqueue does not revive or re-block its successors). Each link carries `on_predecessor_failure`:

- `cancel` (default): the link is satisfied only when its predecessor **succeeds** — ends `completed` (result `success` or `warning`).
- `ignore`: the link is satisfied when its predecessor ends in **any** terminal state, so the successor still runs after a failed predecessor. Naming a predecessor that has already failed is accepted and the link is satisfied at once.

When a successor can no longer be unblocked — in `ALL` mode any `cancel` link whose predecessor failed; in `ANY` mode every link a `cancel` link whose predecessor failed — it **MUST** be cancelled with `dependency_failed`, and this cascades to its own successors. A failure on an `ignore` link never cancels or cascades. Every affected successor **MUST** be cancelled exactly once, even for large fan-outs and across crashes. A creation that would be unsatisfiable at once (for example `ALL` with a `cancel` link on an already failed task) is rejected (`400`).

**Running past a hung predecessor**: an operator who wants a successor to run although a predecessor hangs cancels the predecessor; the successor then runs if that link says `ignore`, and is cancelled with `dependency_failed` if it says `cancel`.

**No cycles by construction**: a task being created has no successors yet, so a create request cannot close a cycle, and since dependencies never change afterwards, no cycle check, graph walk, or per-tenant serialization is needed. The number of predecessors per task is bounded (default 64); a create over the bound is rejected (`400`, `DEPENDENCY_GRAPH_TOO_LARGE`).

**Concurrent end of a predecessor**: a task created with predecessors at the same moment a predecessor ends **MUST** see that outcome — the link is satisfied, the successor is cancelled with the rules above, or the create is rejected as unsatisfiable. A successor **MUST NEVER** stay `blocked` on a predecessor that has already ended.

- **Rationale**: Dependencies give multi-step pipelines without an external orchestrator. Changing them after creation would race with the claim (a worker can take, even finish, the task before the change arrives), and it would need a cycle check, a per-tenant graph lock, and moves from `queued` or `scheduled` back to `blocked` when a predecessor is added. (The child limit, above, also sends children to `blocked`, but only in place of `queued`, and it never needs a graph check.) Workflow engines (Temporal, Hatchet, Airflow, Argo) also fix dependencies when the run starts; BullMQ's `ignoreDependencyOnFailure`, set at creation, is the closest match to `ignore`.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`

#### Link Authorization

- [ ] `p2` - **ID**: `cpt-cf-task-engine-fr-link-authz`

A link affects the task it points at, so the system **MUST** authorize that task too:

- **Same tenant**: parent and children, and predecessor and successors, **MUST** have the same owner tenant.
- **Parent**: creating a child needs the parent's lease — only the worker that holds it, sending its token (§5.6), can create a child; no permission on the parent replaces the lease. A creator that needs fan-out and join without a running parent creates the tasks first and then a join task naming them as predecessors (§5.9), with `on_predecessor_failure: ignore` where failures are acceptable; new work for a running task reaches it through an input wait, and its worker creates the children. The parent **MUST** be unfinished and not `waiting`. A child created at the same moment its parent ends is either rejected or reached by the parent's cancellation (§5.9 Parent/Child) — never left orphaned.
- **Predecessor**: naming one (only possible in the create request) needs `read` on it.
- **No existence oracle**: a missing, foreign, or forbidden linked task gets the same `404`, never `403`. State checks (unsatisfiable) run only after this.

- **Rationale**: Otherwise any creator could block another subject's parent with children, cancel work through a cascade, or probe tasks it cannot read.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`, `cpt-cf-task-engine-actor-worker`

### 5.10 Event History / Audit Trail

#### Immutable Event Log

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-event-history`

The system **MUST** keep an immutable, append-only history per task: state changes, assignments (including reassignment and blacklisting), waits set and resolved, retries, enabled progress events, checkpoints, cancel requests, timeouts, configuration changes, and user actions. Each entry has a unique, stable event ID, a time, the actor, the event type, and a structured payload.

The history **MUST** always be complete, whatever the publishing policy (below) says, and **MUST** be written atomically with the change it records, so it can never disagree with the task state.

- **Rationale**: A complete audit trail is needed for debugging, compliance, and operations. Keeping it independent of external publishing lets operators reduce event traffic without losing audit data.
- **Actors**: `cpt-cf-task-engine-actor-platform-admin`, `cpt-cf-task-engine-actor-api-consumer`

#### Event Publishing

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-event-publishing`

The system **MUST** publish lifecycle events to the platform Event Broker.

**One topic, many event types**: every event **MUST** be published to the single Task Engine topic (`gts.cf.core.events.topic.v1~cf.core.tasks.task_events.v1`). Events differ by their GTS event type, never by topic, so a consumer subscribes to one topic and selects by type, and the events of one task keep their order.

**Event types in `p1`**: `taskCreated`, `taskQueued`, `taskClaimed`, `taskStarted`, `taskCompleted`, `taskFailed`, `taskCancelled`, `taskCancelRequested`, `taskPaused`, `taskUnpaused`, `taskWaiting`, `taskResumed`, `taskRetrying`, `taskTimedOut`, `slaBreached`, `waitConditionSet`, `waitConditionSatisfied`, `waitTimedOut`, `queueHeld`, `queueReleased`.

**Event types in `p2`**: the types below are part of the event contract and their schemas are registered, but the engine does not emit them in `p1`, because the feature that causes each one is not in `p1`:

| Event type | Emitted when | Arrives with |
|------------|--------------|--------------|
| `taskProgressed` | a worker reports progress, as enabled by the progress event mode (§5.7) | progress events |
| `taskCheckpointed` | a worker saves a checkpoint (§5.1) | checkpoints |
| `taskDeadLettered` | a task ends in a dead-letter queue (§5.8) | dead-letter queues |
| `taskReassigned` | an operator moves a task to another worker (§5.6) | reassignment |
| `workerBlacklisted` | the engine stops giving a queue's tasks to a worker (§5.6) | worker blacklist |
| `configUpdated` | an operator changes the runtime configuration (§5.2) | runtime configuration updates |

A task that leaves a wait publishes `taskResumed`, not `taskQueued`: `taskQueued` is for a task that enters its queue any other way (a scheduled start, a release, a retry, an unpause).

`taskTimedOut` is published when a task ends because one of its own deadlines passed: queue, assignment, execution, heartbeat, or lifetime (§5.3). A task that ends because a **wait** timed out is not one of these: it publishes `waitTimedOut` (with `on_timeout = fail`) and then `taskFailed` with the result code `timed_out`, and no `taskTimedOut`.

**Delivery contract**:

- Each event carries the stable event ID from the history.
- **No authorization data in events**: events carry resource references with their type and ID only, never `verified`, the checked action, or its expiry. An event is a snapshot and can arrive late, so it is not a basis for access decisions. A consumer that acts on a resource **MUST** read the task (or use the task lookup, §5.11) and make its own access decision.
- A state change and its events **MUST** be recorded atomically in the database of the task's domain (§5.19), even when the Event Broker is down; events are delivered later, in order per task.
- Delivery is **at-least-once**. Consumers, including the engine's own event-wait matcher, **MUST** deduplicate on the event ID.

**When the Event Broker is unavailable**: the task history stays readable through the API (`GET /tasks/{id}/events`). Undelivered events wait in the platform outbox and are delivered when the broker is back. Retention and back-pressure of undelivered events are governed by the platform outbox, not by the engine.

**Publishing identity**: events are published by the engine itself, never on behalf of the caller that caused them. The engine **MUST** publish as a dedicated root-tenant service subject (client credentials, tenant plane, §5.11), separate from the subject it uses to consume waitable topics. Each event names the task's owner tenant as its tenant (queue-scoped events: the tenant recorded in the history). That subject **MUST** hold Event Broker `produce` on the Task Engine topic, on the Task Engine event types, and on the task and queue subject types, for every tenant that can own tasks — including tenants behind a barrier — and nothing more. A publish the broker refuses for authorization is a deployment fault: it **MUST NOT** change task state, the event stays in the history, and it **MUST** raise an alert.

- **Rationale**: Other gears react to task changes without polling, and event waits get their input. Atomic recording means state and events never disagree and no event is lost. A fixed, narrowly granted publishing identity lets operators see and limit exactly what the engine may emit, and keeps a caller from emitting events into tenants it cannot reach.
- **Actors**: `cpt-cf-task-engine-actor-event-broker`

#### Event Type Suppression

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-event-type-suppression`

The Task Engine configuration **MUST** let an operator suppress the publishing of chosen event types. The setting is a list of patterns; each is the GTS identifier of a Task Engine event type (for example `gts.cf.core.events.event.v1~cf.core.tasks.task_claimed.v1~`), or the start of such identifiers followed by `*` (for example `gts.cf.core.events.event.v1~cf.core.tasks.wait_*`).

- A suppressed event **MUST NOT** be sent to the Event Broker. It **MUST** still be written to the task history, so the audit trail is complete.
- Suppression applies to every task and every tenant of the deployment. It is read when the engine starts.
- A pattern that names no event type the engine publishes **MUST** stop the start with an error that names the pattern. A typing error must not silently publish an event the operator wanted quiet.
- The list is empty by default: every event type is published.
- The engine **MUST** count suppressed events in its metrics.

- **Rationale**: Frequent execution events (`taskClaimed`, `taskStarted`) can dominate event traffic for deployments that only react to outcomes. A deployment-wide switch by event type is the simplest control that covers this, and it needs no per-type policy.
- **Actors**: `cpt-cf-task-engine-actor-platform-admin`

#### Event Publishing Configuration

- [ ] `p2` - **ID**: `cpt-cf-task-engine-fr-event-publishing-config`

Operators **MUST** be able to choose which events are published, per task type pattern (with wildcards). Each policy names a pattern, the enabled event types (or `all` / `none`), and optionally the state transitions that trigger events (for example only `taskCompleted` and `taskFailed` for light system tasks). A `default` policy covers unmatched types. These policies refine the deployment-wide suppression of `p1` (Event Type Suppression): an event type suppressed there is never published, whatever a policy says. Without configuration, the default is the `lifecycle` preset: every event type except the frequent execution events `taskQueued`, `taskClaimed`, `taskStarted`, `taskCheckpointed`, and `taskProgressed`; operators opt into `all` explicitly. The local history always records everything.

- **Rationale**: High-volume system tasks need only key events, while user-facing tasks may want everything. A quiet default keeps event traffic and storage in check.
- **Actors**: `cpt-cf-task-engine-actor-platform-admin`

### 5.11 Authentication and Authorization

#### Authentication via AuthN Resolver

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-authn`

Every protected request **MUST** be authenticated by the platform (API Gateway and AuthN Resolver), which gives the engine the caller's security context (subject, tenant, token scopes). The engine exposes no anonymous endpoint of its own: health and readiness are served by the platform health endpoints, and metrics are exported through the platform telemetry pipeline (§5.15).

- **Rationale**: The engine follows the platform model: the AuthN Resolver checks tokens and gears act as policy enforcement points ([docs/arch/authorization/DESIGN.md](../../../docs/arch/authorization/DESIGN.md)).
- **Actors**: All actors

#### Authorization via PolicyEnforcer (PEP)

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-authz`

Every access **MUST** be authorized by the platform policy decision point (AuthZ Resolver), and its constraints **MUST** limit which tasks a query can see or change. Authorization fails closed: a denial or missing constraints result in `403`; an unreachable PDP results in `503` (`service_unavailable`) and changes nothing. Neither is ever served from a guessed or default decision. PDP internals are never shown to clients. **No existence oracle**: a request about one task that the caller may not read **MUST** get the same `404` as a task that does not exist; `403` is returned only when the caller may read the task but not perform the action.

Permissions are GTS permission instances (base type `gts.cf.toolkit.authz.permission.v1~`) in the `task_engine` namespace:

- **Task actions** (resource `gts.cf.core.tasks.task.v1~`): `create`, `read`, `update`, `resolve`, `delete`, `claim`, `cancel`, `pause`, `retry`, `lookup`, `admin`, `expedite`. `expedite` allows urgency `critical` (§5.2) and is meant for platform gears and operators. `resolve` allows only answering an input wait (§5.4), so a service that answers a question gets no other right on the task. `pause` allows only pausing and resuming a task (§5.1 Task Pause). `retry` allows only retrying a failed task (§5.8 Manual Retry). `delete` allows only moving a task to the recycle bin and restoring it (§5.1 Recycle Bin); tasks are removed for good only by retention. `lookup` allows only the task lookup for resource gears (§5.11 Task Lookup for Resource Gears). **Task owners**: the owners of a task are its creator (`created_by`) and its owner subject (`owner_id`, when set). For `update`, `delete`, `pause`, and `retry`, the engine sends both to the PDP; an owner policy returns `created_by eq <caller>` or `owner_id eq <caller>`, and a tenant administrator policy returns only the tenant constraint. Because the owner subject gets these rights, the create request's `owner_id` is part of the PDP request for `create`, so a policy can limit which owner subjects a caller may name. A permission on the base type covers every task type; policies can narrow it to one type or a type pattern (below).
- **Queue actions** (resource `gts.cf.core.tasks.queue.v1~`): `read` (list and inspect queues) and `configure` (runtime configuration and queue hold, §5.2). Seeing or tuning queues never grants access to task data.

**Least privilege for workers**: every worker call that carries a lease token — claim, start, progress, checkpoint, complete, release, worker wait (arm and park), and worker entries — and accept **MUST** need only `claim`. A heartbeat **MUST NOT** call the PDP: it is authenticated, it is accepted only from the subject that owns the worker session, and it changes no task data, so it only extends leases that subject already holds (§5.6 Worker sessions). A worker needs `claim` (and `read` for its own reads), never `update`; to create children of its own task it needs `create` plus the parent's lease (§5.9). `update` covers only renames (§5.1 Task Name), tag changes, notes edits (§5.1 Task Notes), and child limit changes (§5.9 Child Concurrency Limit) that an API consumer makes to a task it does not hold; a worker edits the notes of its own task with its lease and `claim`; providing input needs `resolve`. Reassignment needs `admin` (§5.6 Reassignment).

- **Rationale**: Policy-based, query-level enforcement follows the platform authorization architecture ([docs/arch/authorization/DESIGN.md](../../../docs/arch/authorization/DESIGN.md)). Narrow worker permissions limit the damage a compromised worker can do.
- **Actors**: All actors

#### Tenant Scoping and Hierarchy

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-tenant-scoping`

Every task **MUST** have an owner tenant (the isolation boundary) and **MAY** have an owner subject (for "my tasks" views). Every query **MUST** be limited to the caller's accessible tenants, resolved through the Tenant Resolver, regardless of what the PDP returns, and every operation **MUST** check tenant ancestry.

- **Rationale**: Tenant scoping is the base of multi-tenant isolation; owner subjects give per-user views inside it.
- **Actors**: All actors

#### Type and Queue Access Policies

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-resource-path-access`

Policies **MUST** be able to limit, per subject, which task types and queues it may create in, claim from, read, or change. The engine **MUST** send each task's type and queue to the PDP and apply the returned constraints to the write or query ([ADR-0016](ADR/0016-authorization-model.md)). Token scopes **MUST** act as a ceiling on allowed operations.

- **Rationale**: A broad `create` grant must not let a tenant put a platform task type into a queue served by privileged workers. Teams in one tenant can also be kept apart by queue.
- **Actors**: `cpt-cf-task-engine-actor-worker`, `cpt-cf-task-engine-actor-api-consumer`

#### Worker Principals

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-worker-principals`

All task work happens inside a tenant, so every task operation **MUST** use a tenant security context, also for platform services. The platform (workload) context is used only for work without a tenant, such as registering the engine's own GTS entities ([ADR-0016](ADR/0016-authorization-model.md)).

- **Tenant workers** run as a subject of a tenant and see only that tenant's subtree. Tenant barriers apply.
- **Platform workers** run as a service subject of the root tenant (client credentials). They reach tenants behind a barrier only on queues with `operated_by: platform` (§5.12), and only if the PDP allows it.
- **Workers act as themselves.** The claim returns the task's owner tenant, creator, and owner. When a worker calls other gears for a task, it names the task's owner tenant as the context tenant, so the PDP limits it to that tenant. The engine **MUST NOT** store or forward the creator's token.
- **Creator authority.** The tenant limit does not stop a creator from naming, in the task, a resource of its own tenant that only the worker may reach. Each task type therefore declares an `authority` mode (§5.12):
  - `creator_verified` (default): the type lists **creator checks** — each names where a resource is referenced (a resource reference type pattern, or a required string field of the input) and the action the work will perform on it. At creation the engine **MUST** ask the PDP, with the creating caller's own security context and the task's owner tenant as context tenant, whether that action is allowed on every referenced resource. A denial, an unreachable PDP, or a decision the engine cannot fully evaluate (constraints on properties only the resource's owning gear knows) rejects the create (`403`, fail closed; `503` when the PDP is unreachable) and stores nothing. Checked references are stored as `verified`. A worker of such a type **MUST** act downstream only on resources that passed a check, and **MUST NOT** use its own wider rights to reach any other resource named in the task.
  - `worker`: the work uses only the worker's own authority. Allowed only for platform-owned types. It fits work that acts on no creator-chosen resource, and **gear-mediated creation**, where the gear that owns the resources authorizes the user with its own PEP and then creates the task as its own service subject.
  - Checks run once, at creation; the engine holds no creator credential to repeat them later. A right revoked after creation is therefore not seen by tasks already created. Types that need a short window **SHOULD** set a short lifetime timeout.
- **Loss of access stops work.** Every worker call except the heartbeat checks `claim` again, so a revoked worker cannot save progress, checkpoints, or results; revocation takes effect at the worker's next such call. On an explicit denial — or when the PDP allows the call but its constraints no longer cover the task the worker holds — the engine returns the task to the queue as a voluntary release (no budget, attempt, or blacklist change) and answers `403`; the worker **MUST** stop. So a worker that lost the right to a task cannot keep it past its next such call. A revoked worker that only heartbeats and makes no such call is bounded by the task's assignment or execution deadline (§5.3), not sooner. If the PDP cannot be reached, the call fails with `503` and nothing changes.
- **A PDP outage stops progress, not leases.** The engine fails closed (above), so while the PDP is down no task is created or claimed, and a running handler keeps its lease but cannot save progress, checkpoint, or finish. Two costs follow, and both are accepted:
  - a task whose execution timeout passes during the outage ends `timed_out`, even if its handler finished and is retrying `complete`: the result is lost, and execution timeouts **SHOULD** be set with room for a PDP outage;
  - a claimed task whose worker cannot call `start` reaches its assignment deadline (default 5 minutes) and goes back to the queue as a liveness failure, with backoff and against `max_liveness_requeues`. Only tasks claimed shortly before the outage are affected, because no claim succeeds during it. These failures **SHOULD NOT** count toward the worker blacklist (§5.6): the worker is healthy.

  The SDK retries a `503` with the `Retry-After` it carries until the call succeeds or the lease is lost.

- **Rationale**: Shared workers with broad rights are the usual path to privilege escalation in a task engine. Following the platform's two-plane model and the Durable Execution rule ("worker identity does not replace the execution owner") keeps the task's tenant in force for every action. Creator checks close the remaining gap inside a tenant: the platform has no token exchange, so the only moment the engine can prove the creator's own rights is the create request, which carries the creator's context.
- **Actors**: `cpt-cf-task-engine-actor-worker`, `cpt-cf-task-engine-actor-platform-admin`

#### Creator Check Age

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-creator-check-age`

A creator check (§5.11 Worker Principals) proves the creator's rights only at creation. The engine cannot repeat it later, because it keeps no credential of the creator. So the engine **MUST** limit how long a check counts:

- Each verified resource reference **MUST** record the checked `action`, the time of the check (`checked_at`), and the time when the check stops counting (`verified_until`).
- `verified_until` is `checked_at` plus the verification age. A task type **MAY** set the age in its `authority` trait. Without it, the engine default applies (default 1 day). A type that asks for more than the trust limit (§5.12; default 30 days for platform-owned types, 7 days for tenant-owned types) cannot be created.
- After `verified_until`, the reference **MUST** be treated as not verified. Reads, search, and the claim response show both `verified` and `verified_until`, so every reader can see the age.
- Automatic retries, requeues, waits, and pauses **MUST NOT** extend `verified_until`. Only a new creator check sets a new one, and the engine can make one only while the creator is the caller: when the task is created, and when **the creator** retries it by hand (§5.8 Manual Retry). A manual retry by anyone else (the owner subject, a tenant administrator) cannot renew the check.
- The SDK **MUST** give a worker only references that are verified, not expired, and checked for the action the worker asks for. A worker that needs an expired reference **MUST NOT** use it. It fails the task with a non-retryable error (code `AUTHORITY_EXPIRED`, fault `task`), so the creator can submit the task again.

- **Rationale**: Without a limit, a check made once stays "verified" for the whole life of the task, even after the creator lost access. A time limit bounds that window. Recording the action stops a check for one action (for example `read`) from being used for another (for example `delete`).
- **Actors**: `cpt-cf-task-engine-actor-worker`, `cpt-cf-task-engine-actor-api-consumer`

#### Task Lookup for Resource Gears

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-task-lookup`

A worker calls other gears with its own identity. The gear that owns the data (the **resource gear**) often knows rules that the PDP does not know, for example who owns a record or who it is shared with. The engine **MUST** help a resource gear check, at the moment of use, that a call is really made for a running task and for that task's creator:

- **Task context**: the worker SDK **MUST** add a task context (task ID and lease epoch) to every call the worker makes to another gear for a task.
- **Task lookup**: the engine **MUST** offer a lookup of one task. It returns only: owner tenant, task type, creator (`created_by`), owner subject (`owner_id`), state, lease holder, lease epoch, and the resource references with `action` and `verified_until`. It never returns input, context, output, or entries. It returns only tasks that have not ended; a task that ended, does not exist, or is hidden gets `404`.
- **Authorization**: the lookup needs the task action `lookup` (§5.11), which allows nothing else. It is meant for the service subjects of resource gears.
- **Helper for resource gears**: the SDK **MUST** offer one helper that confirms a task context. It accepts the call only if the task is `claimed` or `running`, the caller is the current lease holder, the lease epoch matches, and the task's owner tenant is the resource's tenant. It also returns the creator and owner subject, so the resource gear can apply its own rule (for example "the creator owns this record or it is shared with them"). The creator is set by the engine; the owner subject is chosen by the creator at create time, so a gear rule **MUST NOT** treat `owner_id` as proof of identity unless the tenant's create policy binds it (for example `owner_id` must equal the caller). Optionally, it checks that the resource is a verified, not expired reference of the task for the requested action.
- A resource gear **MUST NOT** keep a positive lookup result longer than a short, configured time (default 5 seconds), so a requeue, reassignment, or end of the task stops access quickly.

The resource gear decides; the engine only confirms the task. With this, a resource gear can refuse a call when the creator has lost access to the record, even if the PDP checks only the tenant.

- **Rationale**: The PDP plugins that ship with the platform check only the tenant, and the engine cannot repeat creator checks. The resource gear can check its own data at the moment of use. It only needs to know, reliably, which task a call is for and who created it. The lease holder check stops a worker from acting for a task it does not hold.
- **Actors**: `cpt-cf-task-engine-actor-worker`, `cpt-cf-task-engine-actor-api-consumer`

#### Subject Offboarding

- [ ] `p3` - **ID**: `cpt-cf-task-engine-fr-subject-offboarding`

When the platform reports that a subject was deprovisioned or removed from a tenant, the engine **MUST** act on that subject's unfinished tasks, where it is the creator (`created_by`) or the owner subject (`owner_id`). When a tenant is deleted, the same applies to all unfinished tasks of that tenant.

- A task type **MAY** choose the action with a trait: `pause` (default; Task Pause, §5.1), `cancel`, or `none`. A tenant deletion always cancels. A registered task (§5.6) cannot be paused, so `pause` cancels it.
- The engine applies the action in bounded batches. Each step is safe to repeat, and every task is handled once, even after a crash.
- Each change is recorded with the reason `subject_offboarded` and no actor (the engine caused it).

**Dependency**: the platform does not report these changes yet. Account management plans tenant and user lifecycle events for the Events and Audit Bus, and offers tenant lifecycle hooks. This requirement starts when one of them is available.

- **Rationale**: Losing access because of offboarding is the most common reason for stale rights. Pausing or cancelling the tasks right away closes this case for every task type, without waiting for creator check age or for a check in each resource gear.
- **Actors**: `cpt-cf-task-engine-actor-platform-admin`

#### Delegated Access and Capability Tokens

- [ ] `p4` - **ID**: `cpt-cf-task-engine-fr-delegated-access`

When the platform offers these features, the engine **MUST** support them:

- **Delegated access check** ([constructorfabric/gears-rust#6819](https://github.com/constructorfabric/gears-rust/issues/6819)): a resource gear asks the PDP about the task's creator, at the moment of use. The worker SDK sends the creator with the task context, and the task lookup (above) confirms the creator and the lease holder. Worker service subjects hold no direct rights on resources.
- **Capability tokens** ([constructorfabric/gears-rust#6820](https://github.com/constructorfabric/gears-rust/issues/6820)): the engine gives the worker short-lived signed tokens for exactly the resources and actions of the task. It issues them at claim and renews them at heartbeat, only after a delegated access check. The tokens are bound to the lease epoch, and the engine stops renewing them when the lease ends.

- **Rationale**: These platform features move the access decision to the resource gear and the PDP, and remove the worker's wide rights. The engine holds the data they need (creator, lease holder, lease epoch, resource references), so it must expose it in the form they need.
- **Actors**: `cpt-cf-task-engine-actor-worker`, `cpt-cf-task-engine-actor-platform-admin`

### 5.12 GTS Extension Points

#### Task Type as GTS Base Type

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-gts-task-type`

The system **MUST** define a GTS base type for task types:

```
gts.cf.core.tasks.task.v1~
```

Other gears register derived task types with input and output JSON Schemas ([ADR-0015](ADR/0015-gts-hybrid-model.md)). A task type **MAY** declare, as GTS traits: concurrency limits, a default child limit `max_active_children` (§5.9 Child Concurrency Limit), `dedup` and `supersede` policies (§5.1), progress settings (§5.7), the `authority` mode and creator checks (§5.11 Creator authority), a `license` requirement (§5.12 Task Type License Requirement), the execution rules `registered` (§5.6 Registered Tasks), `on_worker_lost` (§5.6 Heartbeat), and `worker_cancel` (§5.1 Task Cancellation), and **type defaults** — `default_queue`, `timeouts`, `retry_policy`, and `retention_days`. A new task type **MUST NOT** need a database migration or an engine release.

**Type defaults resolution**: for each setting the engine uses the first value found: (1) the create request, (2) the config override for the task type (below), (3) the task type trait, (4) the queue's effective value (config override, then queue registration). The queue itself comes from the request, then the type's `default_queue`, then the `default` queue. Each timeout resolves on its own, so a request may set one timeout and inherit the rest; a retry policy is taken whole from the first level that has one. `retention_days` follows §5.14.

**Config overrides per task type**: operators **MUST** be able to override, in the Task Engine config, these settings of task types by GTS pattern with a wildcard at the end (for example `gts.cf.core.tasks.task.v1~cf.vendor.*`): `timeouts`, `retention_days`, `on_worker_lost`, `worker_cancel`, `registered`, and the search window (§5.17). The most specific (longest) pattern wins, and each setting is taken on its own from the most specific pattern that sets it. An override is the operator's word: it is checked against the hard limits of the engine (minimum lease, `retention.hard_retention_days`), not against the class limits of §5.12 Task Type and Queue Trust, so an operator can give one trusted type a longer execution timeout without raising the limit for every type. The effective settings of a task are fixed at its creation; a later change of a trait or of the config does not change a task that exists.

- **Rationale**: Gears add task types at runtime without migrations. Registering task types and queues is itself a privileged action, governed by the GTS registry's authorization. Type-level defaults let each kind of work carry sensible settings while operators keep the final word through config.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`

#### Queue as GTS Base Type

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-gts-queue`

The system **MUST** define a GTS base type for queues:

```
gts.cf.core.tasks.queue.v1~
```

Every queue **MUST** be a registered GTS instance of this type; task creation and claims **MUST** name registered queues. A queue has a `kind`: `dispatch` (default) or `dead_letter`.

A `dispatch` queue **MUST** declare concurrency limits, a default priority, default timeouts, and a default retry policy. It **MAY** declare default progress settings, `queue_max_queue_depth`, blacklist threshold and duration, a tenant fairness mode (default `round_robin`), and a dead-letter queue. A `dead_letter` queue declares only its ID and description; dispatch settings **MUST NOT** be set on it, and a dead-letter reference **MUST** point to a `dead_letter` queue. New queues **MUST NOT** need a database migration.

- **Rationale**: Queues as GTS instances are discoverable and self-describing, and their settings are defined once and can be overridden in config.
- **Actors**: `cpt-cf-task-engine-actor-platform-admin`

#### Task Type and Queue Trust

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-type-trust`

Task types, queues, and entry types are registered by other gears and, where the Types Registry allows it, by tenants. The engine **MUST** treat their settings as untrusted input:

- **Who may register** is set by the Types Registry registration policy for each GTS region. Expected setup: task and entry types may be tenant-owned if the deployment allows it; queues are platform-owned only.
- **Visibility**: a create **MUST** resolve the type with the caller's security context. A type the caller cannot see is unknown (`UNKNOWN_TASK_TYPE`).
- **Limits**: every value a type or queue declares (lease, timeouts, retry budgets, retention, progress settings) **MUST** be inside engine limits set in config, with tighter limits for tenant-owned types. A type outside the limits cannot be created; a queue outside them refuses new tasks; a create request outside them is rejected (`400`). The error names the setting. A value a task only **inherits** — from its queue or the config default, not from the request or its own type — is brought within the limits of the task's type (tenant-owned or platform-owned) — lowered to a maximum, raised to a minimum — instead of being rejected, so a tenant-owned type can use a platform queue with longer defaults; the stored effective value is the adjusted one. The minimum lease is 10 seconds by default. The lease has a maximum, `max_lease_secs` (default 24 hours for platform-owned types and queues, 5 minutes for tenant-owned types), because a long lease hides a lost worker for that long. The execution timeout has a maximum (default 24 hours for platform-owned types and queues, 1 hour for tenant-owned types), so no task can hold a lease and a concurrency slot without bound while its worker process keeps heartbeating.
- **Platform queues**: a tenant-owned type **MUST NOT** be placed in a queue with `operated_by: platform`. A queue **MAY** list `accepted_types`; other types are rejected (`400`) on create, move, and re-enqueue.
- **Authority mode**: a tenant-owned type **MUST NOT** declare `authority.mode = worker` (§5.11 Creator authority); such a type cannot be created. Creator checks are bounded in number (default 16 per type) and their pointers **MUST** name required string fields of the input schema.
- **Removed or unavailable type**: new tasks are refused as unknown; existing tasks run to the end. Output is checked against the type revision recorded at creation.

- **Rationale**: Extending the engine must not let a registrant switch off its protections, or let one tenant use another tenant's private type.
- **Actors**: `cpt-cf-task-engine-actor-platform-admin`, `cpt-cf-task-engine-actor-api-consumer`

#### Task Type License Requirement

- [ ] `p2` - **ID**: `cpt-cf-task-engine-fr-type-license`

A task type **MAY** declare, as a GTS trait, a **license requirement**: the licensed resource that must be granted before a task of that type can be started — typically a feature that is switched on or off per tenant by its license. The engine **MUST** then check it itself, through the platform License Resolver, so the registering gear writes no licensing code and no caller can skip the check.

- **What is checked**: the trait names a Resource licensing contract type (derived from `gts.cf.core.lic.res.v1~`) and, optionally, an instance id — for a feature, its well-known name. Without an instance id the check asks about the resource type as a whole. The engine builds the request only from the type's trait and the task's own data, never from the request body, and sends no other metadata.
- **Who must hold the license**: `tenant` (default) — the task's owner tenant; or `creator` — the subject that created the task, in the owner tenant. Types created by a gear on a user's behalf (the gear's service subject is the creator) **SHOULD** use `tenant`, or the gear checks the user's license itself before it creates the task.
- **When**: when work is asked to start — every create (including a child created by a worker, and a create that supersedes another task), every register call of a registered type (§5.6 Registered Tasks), and every re-enqueue of a `failed` or `dead_lettered` task (single or bulk retry). It is **not** checked on claim, start, heartbeat, retry, resume, release, or completion: a license that lapses while a task is already admitted does not strand it half-done. Moving or reprioritizing a task does not change its type and is not checked.
- **Outcome**: not granted → `403` (`permission_denied`, reason `LICENSE_FEATURE_REQUIRED`, naming the resource contract and instance id, which are part of the public type definition), nothing stored. License Resolver unreachable or failing → `503`, nothing stored (fail closed, like an unreachable PDP, §5.11). Authorization (§5.11) runs first, so a caller without `create` never learns which license a type needs.
- **Bad trait**: a trait whose resource type is unknown, is not derived from `gts.cf.core.lic.res.v1~`, or does not admit the chosen subject makes the type non-creatable (`400`, naming the trait), checked when the engine first resolves the type (§5.12 Task Type and Queue Trust).
- **Audit**: the task records which license requirement was checked, for whom, and when; the check result is not cached by the engine, so a license switched off applies to the next create at once.

- **Rationale**: Licensed capabilities are often run as background tasks. Checking the license at the one point where all such work enters — creation and re-enqueue — enforces it the same way for every type and every caller, instead of each gear checking it (or forgetting to) before it creates a task. It uses the platform's license contract model, so platform vendors write licensing rules against registered contracts, not against Task Engine internals.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`, `cpt-cf-task-engine-actor-platform-admin`

#### Task State and Result Code Domain Enums

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-state-result-enums`

Task states, result codes, and urgency **MUST** be closed engine enums, not GTS entities ([ADR-0015](ADR/0015-gts-hybrid-model.md)):

- **States**: `scheduled`, `queued`, `blocked`, `paused`, `claimed`, `running`, `waiting` (not terminal); `completed`, `failed`, `cancelled`, `dead_lettered` (terminal).
- **Result codes**: `success`, `warning`, `error`, `cancelled`, `timed_out`, `forcibly_cancelled`, `superseded`, `dependency_failed`.
- **Urgency**: `critical`, `normal` (default) (§5.2).

A terminal task **MUST NOT** change state again, except by a manual retry (`dead_lettered` or `failed` → `queued`, §5.8 Manual Retry).

**State and result code pairing**: a terminal task has exactly one result code, from the set allowed for its state. Unfinished tasks have none.

| Terminal state | Allowed result codes |
|---|---|
| `completed` | `success`, `warning` |
| `failed` | `error`, `timed_out` |
| `dead_lettered` | `error`, `timed_out` (the code of the failure that sent it there) |
| `cancelled` | `cancelled`, `forcibly_cancelled`, `superseded`, `dependency_failed` |

"The task succeeded" always means `completed` with `success` or `warning`. A worker may report only `success`, `warning`, `error`, or `cancelled` (the last only after a cancel request, or for a task type with `worker_cancel = allowed`, §5.1 *Cancel reported by the worker*); other codes are rejected (`400`). `timed_out`, `forcibly_cancelled`, `superseded`, and `dependency_failed` are set only by the engine.

**Enum evolution** (applies to all engine enums: states, result codes, urgency, wait kinds, timer types, dependency modes, concurrency dimensions):

- Each value has a fixed numeric code that is never renumbered or reused.
- On the wire (REST/JSON) a value is its snake_case name (for example `"dead_lettered"`, `"timed_out"`).
- A client that gets a value it does not know **MUST** show it as `Unknown`, never guess or crash. A server that reads an unknown stored value **MUST** treat it as non-actionable.
- Adding a value is a minor change; renumbering, removing, or reusing one is breaking. This also holds for rolling upgrades and stored data.

- **Rationale**: States and result codes drive the state machine and must stay exhaustive and safe. Clear evolution rules let them grow across SDK versions and mixed-version clusters.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`

#### Task Entry Type as GTS Base Type

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-gts-entry-type`

The system **MUST** define a GTS base type for task entry types (`gts.cf.core.tasks.entry.v1~`) with built-in derived types for work, observation, issue, note, and measurement (§5.5).

- **Rationale**: Gears can define their own entry kinds for domain-specific records.
- **Actors**: `cpt-cf-task-engine-actor-worker`

### 5.13 REST API

#### REST API

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-rest-api`

The system **MUST** expose a REST API at `/api/task_engine/v1` covering:

- task create, read, claim, start, heartbeat (batch: one request for every lease of a session), progress, checkpoint, release, complete, cancel, pause, resume, retry (§5.8 Manual Retry), rename (§5.1 Task Name), notes edit (§5.1 Task Notes), trash and restore (§5.1 Recycle Bin; in the contract from p1, enabled in p2), reassign, accept a reassignment, and the task lookup for resource gears (§5.11);
- task entries: create, read, list (no update or delete, §5.5);
- wait conditions: set (arm and park), list, and provide input — approvals use an event wait on the `approval-service` gear (§4.3), not dedicated endpoints;
- queues: list, inspect, configure, hold, and release (§5.2 Queue Hold);
- dependencies: set only at creation, no endpoint to change them (§5.9);
- search with filters, sorting, detail levels, and cursor paging, plus a capped count query (§5.17);
- manual retry (§5.8), bulk operations (§5.18), and DLQ inspection (§5.8);
- task event history, paged with a cursor, a page-size limit, and filters — the complete history of a task;
- no health or metrics endpoints of its own: health and readiness go through the platform health endpoints, metrics through platform telemetry (§5.15).

Errors **MUST** use RFC 9457 Problem Details with the platform's canonical error types.

- **Rationale**: The REST API is the main integration surface for every actor.
- **Actors**: All actors

### 5.14 Data Retention and Cleanup

#### Scheduled Retention

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-retention`

The system **MUST** remove finished tasks, with their entries and history, once their retention has passed:

- Retention is counted from the moment the task **finished**, not from its creation.
- Unfinished tasks are never removed by retention. They are bounded by their lifetime timeout and by the limit on the age of unfinished tasks below.
- One tenant's or type's policy **MUST NOT** delay cleanup of other data (for example, one tenant's legal hold must not block everyone else's cleanup).

Retention is set at three levels, highest first:

1. **Per tenant** — for compliance needs. It wins over type rules, because legal obligations belong to the tenant.
2. **Per task type** — by GTS pattern in config (most specific pattern wins), or by the type's `retention_days` trait (§5.12); a config pattern wins over the trait.
3. **Global default** — **180 days**, set in the config (`retention.global_retention_days`).

**Keep forever**: `0` means no limit, as for queue depth and concurrency limits. A `retention_days` of `0` (trait or config pattern) keeps the finished tasks of the type until an operator changes the setting; a `global_retention_days` of `0` does so for every type without its own value. The limits `retention.hard_retention_days` and `max_retention_days` of a class (§5.12) accept `0` as "no upper limit"; a type may ask for `0` only where its limit is `0`. Any number of days **MUST** be accepted: a date the engine cannot represent is treated as "forever", never as an error.

Before cleanup, tasks still unfinished at the age `retention.max_unfinished_age_days` (default 365 days from creation; `0` turns the check off) **MUST** be force-cancelled. This limit is separate from the retention limits, so long or unlimited retention of finished tasks does not let unfinished tasks live without bound. Cleanup runs separately in each task domain.

- **Rationale**: Without retention the database grows forever. Per-type rules clean short-lived system tasks quickly; per-tenant rules meet compliance needs. Counting from completion keeps every finished task for its full retention.
- **Actors**: `cpt-cf-task-engine-actor-platform-admin`

### 5.15 Observability

#### Instrumentation and Metrics

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-observability`

The system **MUST** emit metrics through the platform telemetry pipeline (OpenTelemetry) for: request counts and latency, queue depth and running counts, retries, DLQ sizes, wait conditions by kind, SLA breaches, timer and signal backlog, retention, and database pool usage. Metrics **MUST NOT** be readable without authentication and **MUST NOT** carry tenant-private values (tenant or subject IDs, tenant-owned task type IDs) or unbounded labels. Readiness **MUST** be reported through the platform healthcheck mechanism and reflect database connectivity, applied migrations, and completed startup recovery; liveness stays shallow.

- **Rationale**: Operators need these signals for capacity planning, alerts, and health checks.
- **Actors**: `cpt-cf-task-engine-actor-platform-admin`

### 5.16 SDK Crate

#### Public SDK

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-sdk`

The system **MUST** provide a `task-engine-sdk` crate with: a client trait for all task operations; GTS type definitions for task and entry types; the engine enums (states, result codes, wait kinds, and others); request and response types; and error types that map to RFC 9457. The SDK **MUST** follow the ToolKit SDK-first pattern and **MUST** enforce the same authorization as the REST API.

- **Rationale**: Other gears integrate type-safely, without hand-written HTTP calls.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`

### 5.17 Search and Querying

#### Advanced Search

- [ ] `p1` - **ID**: `cpt-cf-task-engine-fr-search`

The system **MUST** provide paged search over tasks with:

- **detail levels**: `tiny` (ID, state, type), `short` (adds name, priority, queue, assignee, times), `long` (adds input, output, context, progress, tags, notes with their owner), `full` (adds a **bounded** event history, waits, entries, dependencies);
- filters on standard fields: state, assignee, queue, type, tags, resource references, age, urgency, priority, dependencies; trashed tasks are left out unless the `deleted` parameter asks for them (§5.1 Recycle Bin);
- sorting by creation time (default, newest first) or, for finished tasks only, by finish time, always with the task ID as tie-breaker so paging is stable. Other sort keys are rejected (`400`), because only these orders are served by an index at the capacity profile;
- cursor-based paging that follows the platform query conventions (ToolKit OData: `$filter`, `$orderby`, `$select`, `$top`, opaque cursor; no offset paging and no totals on a page), and a separate count-only query.

**Bounds**: search **MUST** stay bounded, whatever the number of stored tasks:

- **Time window**: a search that can return finished tasks covers at most `search_max_window_days` of creation time (default 90). Without a creation-time filter the last `search_default_window_days` (default 7) are searched. Both values are set in the config. A wider range is rejected (`400`). A search for unfinished tasks only has no window. `search_max_window_days: 0` means no limit: any range is accepted. Both values **MAY** also be set for task types by GTS pattern (§5.12 Config overrides per task type); the values of a pattern apply to a search whose filter names exactly one task type (`type eq`) that the pattern matches. The window is a cost limit of the operator, so it is set in the config only, not by a trait of the type. The latency threshold of §6.1 holds for the default limit; an operator who widens or removes the limit accepts slower searches.
- **Page size**: at most 100 items per page, 20 at `full`.
- **Count**: exact up to `search_max_count` (default 10,000). A larger result returns the cap and is marked as capped.

**Bounded responses**: no read **MUST** return a list that can grow without limit. At `full` level, and in a single-task read, each embedded list is capped: the most recent events (default 50), the most recent entries (default 50), the current wait group (bounded by the conditions-per-group limit, §5.4), and the predecessors (bounded, §5.9). The complete lists are read from paged endpoints: the task's event history (cursor paging, a page-size limit, filters by event type and time), its entries, and search filtered by `parent_task_id` (children) or `predecessor_id` (unfinished successors). Search inside payloads is out of scope (§4.2); large-scale analytics belongs to other gears fed by lifecycle events (§4.3).

- **Rationale**: Dashboards, debugging, and bulk management need rich search. Fixed sort orders, a time window, and capped counts keep every search on an index, and its cost bounded by the tenant's tasks in the window and by the window's width, not by the total number of stored tasks. The widest window has its own latency threshold (§6.1 Search Latency), so the limit of 90 days is a tested value, not only a configured one. Capping embedded history keeps response sizes predictable.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`, `cpt-cf-task-engine-actor-platform-admin`

### 5.18 Bulk Operations

#### Bulk Task Management

- [ ] `p2` - **ID**: `cpt-cf-task-engine-fr-bulk-ops`

The system **MUST** support bulk cancel, bulk reprioritize, bulk retry (manual retry of `dead_lettered` or `failed` tasks, §5.8 Manual Retry), and bulk move between queues, each on an explicit list of task IDs:

- **Per-task authorization**: each task is authorized on its own. The response lists an outcome per task — `succeeded`, `unauthorized`, `not_found`, `invalid_state`, or `rejected` — so allowed tasks proceed even if others are refused. `rejected` covers every other refusal a single-task call can give (for a retry: a full queue, a dedup identity held by another task, a newer order value, a missing license, expired creator checks) and carries that call's error, so the caller can tell them apart.
- **Size limit**: at most a configurable number of IDs per request (default 1,000); a larger request is rejected as a whole (`400`, `BATCH_TOO_LARGE`). Each task is applied independently, so one request never locks the whole batch.
- **Move**: only `queued`, `scheduled`, or `blocked` tasks can be moved; a task with an active lease returns `invalid_state`. A moved task takes the destination queue's settings at once. Source and destination **MUST** be in the same task domain.
- **Reprioritize**: changes priority and/or urgency; raising to `critical` also needs `expedite` (else `unauthorized`).
- **Retry**: each task needs `retry` and `create`, as for a single retry (§5.8 Manual Retry); a task that is not `failed` or `dead_lettered` returns `invalid_state`.

- **Rationale**: Operators fix many tasks at once. Per-task outcomes keep authorization strict; moving only unleased tasks keeps limits and leases consistent.
- **Actors**: `cpt-cf-task-engine-actor-platform-admin`, `cpt-cf-task-engine-actor-api-consumer`

### 5.19 Task Domain Routing

#### Multi-Database Storage Domains

- [ ] `p3` - **ID**: `cpt-cf-task-engine-fr-task-domains`

The system **MUST** support **task domains** that send different task classes to different databases ([ADR-0010](ADR/0010-task-domains.md)). A domain is configured with a name, a list of queue patterns (with wildcards), optional task type patterns, and a database. A `default` domain catches every other queue. Each domain has its own schema, migrations, connection pool, and retention.

**Routing by queue**: each task belongs to exactly one domain, the domain of its queue. Queue patterns are checked in config order and the first match wins; every operation (create, claim, search, retention, cache) uses the same rule. Dead-letter queues are not routed (§5.8).

**Type rules**: a domain **MAY** list task type patterns. A type that matches them (first matching domain wins) **MUST** only be placed in queues of that domain. Task types are registered at runtime, so this is checked on every create, bulk move, and re-enqueue, not at startup; a violation is rejected (`400`, `TASK_DOMAIN_MISMATCH`, naming the type, queue, and domains).

**Routing changes**: a change applies only to new tasks; existing tasks never move between databases. A queue change that would leave unfinished tasks in their old domain **MUST** stop startup with an error naming the queues. Until online queue moves exist, moving a live queue to another domain needs draining its unfinished tasks first (a queue hold, §5.2, stops claims but not creates, so producers must be pointed away first). A re-enqueue into a queue that now routes to another domain is rejected (`400`, `TASK_DOMAIN_MISMATCH`).

**Fixed task domain, queue domain set**: a task's domain is set when it is created and **MUST NOT** change. A queue has a **domain set**: its one primary domain, plus — only while a future online queue move lasts — the domain it is moving from. Without moves (all of p1–p3 as specified) the set has one member. The API **MUST** already carry what a move would need, so adding moves later is not a breaking change:

- the claim response carries, per lease, the task's domain, and the session it belongs to (sessions are per domain), and every worker call is routed to the task's domain from the lease;
- `GET /queues` and `GET /queues/{id}` return each queue's domain set, so the SDK knows when it would need one claim loop per domain;
- the claim request accepts an optional `domain`; it is required only when a named queue has more than one domain, and a claim always stays in one domain. A claim that leaves it out when it is required, or names a domain that is not in the domain set of every named queue, is rejected (`400`, `TASK_DOMAIN_MISMATCH`, naming the queues and their domains);
- dispatch order (§5.2) is promised within a domain only;
- a task ID is **opaque** to clients: a client **MUST NOT** read a time, a domain, or anything else from it. How a call that names only a task ID finds the task's domain is the engine's concern (with several domains it asks them in a fixed order; a later version may put a routing hint into new IDs), and it can change without changing the API.

**One domain per atomic operation**: a claim, a parent with its children, and a predecessor with its successor **MUST** each stay in one domain; requests that cross domains are rejected (`400`).

**Events per domain**: each domain keeps its own outgoing events (§5.10). An incoming event that satisfies waits in several domains **MUST** be applied exactly once in each, without a cross-database transaction.

**Reads across domains**: a read filtered by queue covers that queue's domain set (one domain unless a move is in progress); a read filtered by a type that has a type rule uses that one domain. Any other read **SHOULD** cover all domains with consistent sorting and paging. DLQ inspection **MUST** cover all domains unless it is filtered by a source queue (§5.8). After a drained queue is routed to another domain (*Routing changes*), the finished tasks it left behind are no longer in its domain set: a read filtered by that queue does not return them. A read filtered by a type that has a type rule now uses the new domain and misses them too. They stay readable by ID, and through reads without a queue filter or such a type filter, until retention removes them; dead-lettered tasks among them **SHOULD** be retried or cleared before the reroute, because a re-enqueue afterwards is rejected.

- **Rationale**: Heavy system tasks can live apart from user-facing tasks, so they do not compete for I/O, and each class gets its own retention.
- **Actors**: `cpt-cf-task-engine-actor-platform-admin`

### 5.20 Caching Layer

#### Cluster-Backed Ready-Task Cache

- [ ] `p2` - **ID**: `cpt-cf-task-engine-fr-cluster-cache`

The system **MUST** support an optional ready-task cache on the Cluster gear's distributed cache, to speed up claims. The cache is only a hint: claims **MUST** stay correct, and **MUST** fall back to the database alone, when the cache is missing, stale, or unavailable.

- **Rationale**: High-throughput deployments can cut database reads per claim without a direct Redis dependency.
- **Actors**: `cpt-cf-task-engine-actor-platform-admin`

### 5.21 Rate Limiting

#### Per-Tenant and Per-Queue Rate Limits

- [ ] `p2` - **ID**: `cpt-cf-task-engine-fr-rate-limiting`

The system **SHOULD** support rate limits on task creation and claims, per tenant and per queue, enforced on each engine instance. Exceeded limits return `429` with `Retry-After`. The effective cluster-wide limit is therefore about the per-instance limit times the number of instances. A true cluster-wide limit is out of scope for the first releases, because it would put a shared counter on the hot path.

- **Rationale**: Rate limits stop noisy neighbors without tying the fast path to shared cluster state. They complement the engine's own load shedding (DESIGN §3.9).
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`

### 5.22 Recurring / Cron Tasks

#### Recurring Schedules

- [ ] `p2` - **ID**: `cpt-cf-task-engine-fr-recurring`

**Status: deferred.** Recurring schedules are not part of the first releases (§4.3). This entry keeps the ID so the future work stays traceable.

The system **SHOULD** support recurring task definitions with cron-like schedules and configurable overlap policies (skip, enqueue, cancel previous). Before this is scheduled, it **MUST** be specified in full: schedule syntax and time zone, handling of runs missed while the engine was down, the exact meaning of each overlap policy, which subject creates the spawned tasks and how that is authorized, and where schedules are stored.

- **Rationale**: Built-in schedules remove the need for external cron jobs.
- **Actors**: `cpt-cf-task-engine-actor-api-consumer`

## 6. Non-Functional Requirements

### 6.1 Gear-Specific NFRs

> **Default guidelines**: Project-wide NFR baselines are defined in this repository's [architecture manifest](../../../docs/ARCHITECTURE_MANIFEST.md) and [guidelines/](../../../guidelines/). This section captures only gear-specific NFRs.

#### Claim Latency

- [ ] `p1` - **ID**: `cpt-cf-task-engine-nfr-latency`

A claim **MUST** complete within 50 ms (p50) and 200 ms (p99) under normal load, not counting long-poll waiting.

- **Threshold**: p50 ≤ 50 ms, p99 ≤ 200 ms over 5 minutes, with ≥ 100 concurrent workers claiming from ≥ 10 queues.

#### Throughput

- [ ] `p1` - **ID**: `cpt-cf-task-engine-nfr-throughput`

One task domain (one PostgreSQL database) **MUST** handle **peaks** of at least 1,000 task creations and 500 claims per second. The **average** create rate over the retention period is bounded by the capacity profile (§6.1 Capacity: 900 million stored tasks over 180 days, about 5 million a day or 58 per second); a deployment whose average is higher needs more task domains or a larger profile, sized again. All engine nodes share the domain's database, so more nodes add availability and request capacity, not database write capacity; more write capacity comes from more task domains (§5.19).

- **Threshold**: The peak rate held for at least one hour with ≤ 5% errors and no growth of claim p99 over the hour, with one domain database and both one and three engine nodes; the three-node run **MUST NOT** be slower than the one-node run. The claim figure **MUST** also hold with ≥ 100 workers claiming from the **same** queue.

#### Idle Worker Scale

- [ ] `p1` - **ID**: `cpt-cf-task-engine-nfr-idle-scale`

The engine **MUST** serve the clients of the capacity profile (§6.1 Capacity: 10,000 in p1) when most of them find nothing to claim. The cost of the engine and of the database **MUST** follow the work and the number of tenants, not the number of clients.

- **Threshold (p1)**: 10,000 workers that check in for work, 1,000 tasks running at the same time, three engine nodes, one domain database, held for one hour: a claim that can get nothing runs no database statement beyond the reads of the ready index (§5.6 Idle Claims): for a queue without queued work at most 1.25 reads per queue and poll interval, whatever the number of access scopes, and one more per access scope only while the queue holds work; the number of database statements per second does not change when the check-in rate is doubled; an idle claim takes ≤ 20 ms (p99), measured at the engine after authentication; `te_worker_sessions` has rows only for workers that hold or held a task; a task that becomes claimable for a parked worker on another node is claimed within the poll interval; the claim latency and throughput thresholds above still hold for the claims that take a task.
- **p2**: the same thresholds **MUST** hold for 1,000,000 workers and 100,000 running tasks (`cpt-cf-task-engine-nfr-capacity-p2`).

#### Cache Degradation

- [ ] `p1` - **ID**: `cpt-cf-task-engine-nfr-availability`

If the Cluster cache is unavailable, all task operations **MUST** keep working on the database alone.

- **Threshold**: All lifecycle operations succeed within 2× normal latency while the cache is unreachable for 5 minutes.

#### Timer Accuracy

- [ ] `p1` - **ID**: `cpt-cf-task-engine-nfr-timer-accuracy`

Timeouts and deadlines (queue, assignment, execution, heartbeat, lifetime, SLA) **MUST** fire within 1 second under normal load.

- **Threshold**: 99% fire within 1 second of their due time at the capacity profile below (100,000 active tasks with their deadlines).

#### Tenant Isolation

- [ ] `p1` - **ID**: `cpt-cf-task-engine-nfr-tenant-isolation`

No API path **MUST** ever let one tenant see or change another tenant's tasks.

- **Threshold**: Zero cross-tenant leaks across all endpoints, verified by automated isolation tests with ≥ 3 tenants.

#### Request Payload Limits

- [ ] `p1` - **ID**: `cpt-cf-task-engine-nfr-payload-size`

A task's combined payload (input, context, output; uncompressed JSON) and each entry payload **MUST** be at most 64 KB (configurable). HTTP request bodies **MUST** be at most 1 MB (configurable), and bodies over 256 KB **MUST** be logged as warnings. A body whose declared `Content-Length` is over the limit **MUST** be rejected before it is read. The limit **MUST** also hold for bodies without a `Content-Length` (chunked or HTTP/2): the request is stopped as soon as the limit is passed, without reading the whole body. The engine is not a place for logs, blobs, or other large artifacts; clients **MUST** keep them in external storage and reference them by URL or ID.

- **Threshold**: Payloads over 64 KB are rejected with `413`. Bodies over 1 MB are rejected within 10 ms when `Content-Length` is present, or within one buffer read after the limit when it is not.

#### Storage Compression

- [ ] `p1` - **ID**: `cpt-cf-task-engine-nfr-compression`

Stored payloads (input, context, output, entry payloads, event payloads) larger than a configurable size (default 1 KB) **MUST** be compressed transparently ([ADR-0006](ADR/0006-blob-compression.md)).

- **Threshold**: ≥ 40% smaller on average for typical JSON over 1 KB, with < 1 ms per payload to compress and < 1 ms to decompress.

#### Search Latency

- [ ] `p1` - **ID**: `cpt-cf-task-engine-nfr-search-latency`

Search **MUST** stay fast at every detail level, including the cost of decompressing payloads at `long` and `full`.

- **Threshold**: Over 5 minutes at the capacity profile (900 million tasks, 100,000 active) on PostgreSQL, page size 50 (20 at `full`), within the search bounds (§5.17: supported sort keys, default time window, count cap), for a tenant with up to 1 million tasks in the window: `tiny`, `short`, and count p95 ≤ 100 ms; `long` p95 ≤ 300 ms; `full` p95 ≤ 500 ms. The widest window is measured too: with an explicit range of `search_max_window_days` (90 days, about half of the stored tasks at this profile) and the same tenant (up to 1 million tasks in the range), every p95 above **MUST** stay within twice its value (200 ms, 600 ms, and 1 s). A wider window reads more partitions, not more of the tenant's rows, so the cost per page must not grow with the number of stored tasks.

#### Capacity Planning

- [ ] `p1` - **ID**: `cpt-cf-task-engine-nfr-capacity`

The system **MUST** meet all latency and throughput targets with this reference profile:

- up to **10,000 clients** (worker processes and API consumers, §1.4), of which at most the connection limit hold a connection at one time;
- up to **1,000 tasks running in parallel** (`claimed` or `running`);
- up to **100,000 tenants**;
- up to **900 million stored tasks** (before retention);
- **180-day** default retention, so an average of about **5 million creates a day** (≈ 58 per second); peaks up to the throughput target (1,000 per second, §6.1 Throughput) for hours, not for the whole retention period;
- up to **100,000 active tasks** (not ended: queued, scheduled, waiting, or running);
- up to **12,000 parallel client connections** on a node: 10,000 clients that wait for work, and 2,000 for all other requests.

Index design, connection pooling, and retention cleanup **MUST** be validated against this profile.

- **Threshold**: Create, claim, heartbeat, complete, and search meet their targets with 900 million tasks, 100,000 active tasks of which 1,000 run in parallel, 10,000 clients, and 12,000 connections on PostgreSQL.

#### Capacity Planning, Large Fleets

- [ ] `p2` - **ID**: `cpt-cf-task-engine-nfr-capacity-p2`

In p2 the system **MUST** meet the same latency, throughput and idle-claim targets with a larger profile:

- up to **1,000,000 clients**;
- up to **100,000 tasks running in parallel**.

The other figures of the p1 profile stay. The p1 design **MUST NOT** contain anything that makes this profile impossible: no row and no database statement per idle client (§5.6 Idle Claims), and one heartbeat row per worker process, not per task (§5.6 Worker sessions).

- **Threshold**: The thresholds of `cpt-cf-task-engine-nfr-capacity` and `cpt-cf-task-engine-nfr-idle-scale` with 1,000,000 clients and 100,000 tasks running in parallel.
- **What p2 adds for it**: reuse of authorization decisions for claims (about 17,000 claims per second when a million clients check in once a minute), the ready index fed by the Cluster gear instead of by polling (§5.20), and task targets (§5.6) so that clients with their own access scope do not each cost a database read.

#### Graceful Shutdown

- [ ] `p1` - **ID**: `cpt-cf-task-engine-nfr-graceful-shutdown`

On shutdown the system **MUST** finish in-flight requests, save buffered progress, and close database connections, within a configurable deadline (default 30 seconds).

- **Threshold**: No dropped in-flight requests with ≤ 50 concurrent requests; shutdown finishes within 30 seconds.

#### Service Availability and Recovery

- [ ] `p1` - **ID**: `cpt-cf-task-engine-nfr-recovery`

The engine keeps no state outside its databases, so its availability and recovery follow the database. With a healthy database and at least two instances, losing one instance **MUST NOT** stop create, claim, heartbeat, or complete. After a restore from backup, the engine **MUST** start without manual repair and rebuild its timers and counters before it accepts claims.

- **Threshold**: Monthly availability ≥ 99.9% for create, claim, heartbeat, and complete while the database is available. Losing one of two or more instances loses no task and causes no claim gap longer than one lease. RPO equals the database backup RPO (target ≤ 5 minutes with point-in-time recovery); RTO ≤ 30 minutes after the database is restored.

#### Rolling Upgrade

- [ ] `p1` - **ID**: `cpt-cf-task-engine-nfr-rolling-upgrade`

The system **MUST** support rolling upgrades, with old and new versions running against the same database at the same time. Schema changes **MUST** stay backward-compatible for one release (add first, remove old columns only in a later release). Enum changes follow §5.12.

- **Threshold**: An upgrade from release N to N+1 under steady load has no failed request other than retried `503`s, no lost task, and no stuck lease.

#### Code Coverage

- [ ] `p1` - **ID**: `cpt-cf-task-engine-nfr-code-coverage`

The gear crate **MUST** reach at least 85% line coverage from unit tests, and at least 90% from unit and integration tests together.

- **Threshold**: Both figures measured by `cargo llvm-cov` in CI.

#### Security

- [ ] `p1` - **ID**: `cpt-cf-task-engine-nfr-security`

Every data access **MUST** go through the platform's tenant-scoped, PDP-authorized data layer; no code path may bypass it. Payloads **MUST** be treated as opaque data and never executed.

- **Threshold**: Zero raw database access outside migrations, and zero authorization bypasses, verified by static analysis and integration tests.

#### Data Protection and Privacy Controls

- [ ] `p1` - **ID**: `cpt-cf-task-engine-nfr-data-protection`

The engine does not process personal data of its own, but it stores caller identities, opaque payloads, and history. It **MUST** therefore provide these controls:

- **Access control**: all stored data is reachable only through tenant-scoped, authorized access (§5.11).
- **Encryption**: all API traffic uses TLS. Encryption at rest is provided by the database deployment and **MUST** be supported.
- **No payloads in logs or events**: payload and entry contents **MUST NOT** appear in logs, metrics, traces, error messages, or published events. Error `message` and `context` may echo payload data, so published events carry only the error's `domain`, `code`, `fault`, and `retryable`; the full error is read from the task.
- **Retention and deletion**: retention (§5.14) supports callers' erasure duties. Payloads are opaque, so a single field cannot be erased in place; erasure removes or rewrites the whole payload, and callers that need field-level erasure **MUST** keep such data outside payloads.
- **Caller responsibility for PII**: the engine does not know which payload fields are personal data. Callers identify and, where needed, encrypt them before submission.

- **Threshold**: All read paths are authenticated and tenant-scoped (isolation tests); zero payload contents found by log-scanning tests; TLS on all endpoints.

### 6.2 NFR Exclusions

- **Accessibility (WCAG)**: Not applicable — no user interface.
- **Internationalization**: Not applicable — English API and logs; payloads are opaque JSON.
- **Data Classification**: Payloads are caller-controlled opaque JSON that the engine does not read, index, or log. Callers are responsible for any personal data in them (§6.1 Data Protection).
- **Safety (ISO 25010 §4.2.9)**: Not applicable — information system with no physical interaction.

## 7. Public Library Interfaces

### 7.1 Public API Surface

#### Task Engine Client Trait (`task-engine-sdk`)

- [ ] `p1` - **ID**: `cpt-cf-task-engine-interface-client-trait`

- **Description**: Async trait with all task lifecycle operations, implemented in-process by the gear and by an HTTP client for remote use.
- **Breaking Change Policy**: Semver; trait changes are breaking.

#### GTS Type Definitions (`task-engine-sdk`)

- [ ] `p1` - **ID**: `cpt-cf-task-engine-interface-gts-types`

- **Description**: GTS base types for tasks and entries, and the engine enums, which follow the evolution rules in §5.12.
- **Breaking Change Policy**: Changing a GTS type ID is breaking. Renumbering, removing, or reusing an enum value is breaking; adding one is minor when clients handle unknown values. Adding schema fields is minor.

### 7.2 External Integration Contracts

#### Task Engine REST API Contract

- [ ] `p1` - **ID**: `cpt-cf-task-engine-contract-rest-api`

- **Direction**: provided by the gear
- **Protocol/Format**: HTTP/JSON REST API at `/api/task_engine/v1`
- **Compatibility**: Backward-compatible additive changes within a major version

## 8. Use Cases

### Create, Claim, and Execute a Task

- [ ] `p1` - **ID**: `cpt-cf-task-engine-usecase-create-execute`

**Actor**: `cpt-cf-task-engine-actor-api-consumer`, `cpt-cf-task-engine-actor-worker`

**Preconditions**:
- The Task Engine is running
- A worker is claiming from the target queue

**Main Flow**:
1. The API consumer creates a task with type, queue, priority, and input
2. The system validates and stores it and publishes `taskCreated`
3. A worker claims the task and gets a lease
4. The worker starts the task and sends heartbeats to keep the lease
5. The worker reports progress, may save checkpoints, and may write entries
6. The worker completes the task with a result
7. The system publishes `taskCompleted`

**Postconditions**: The task is `completed` with its result; its full history is recorded.

**Alternative Flows**:
- **Worker stops heartbeating**: the lease expires; the task is rescheduled with backoff (§5.6); the worker gets one blacklist strike
- **Worker stops early on purpose**: it releases the task (§5.6 Voluntary Release); no budget or strike is used
- **Cancellation requested**: the worker sees it on a heartbeat and ends the task as `cancelled`
- **Retries used up**: the task moves to the dead-letter queue

### Task Waits for External Event

- [ ] `p2` - **ID**: `cpt-cf-task-engine-usecase-event-wait`

**Actor**: `cpt-cf-task-engine-actor-worker`, `cpt-cf-task-engine-actor-event-broker`

**Preconditions**:
- The task is `running`

**Main Flow**:
1. The worker arms an event wait (event type, subject, optional match expression)
2. The worker starts the external action, then parks the wait with a checkpoint
3. The task moves to `waiting` and the worker is free
4. The external system publishes a matching event through the Event Broker
5. The condition is satisfied and the task goes back to `queued`
6. A worker claims it and continues from the checkpoint, with the event header (§5.4)

**Postconditions**: The task resumed with the event header; the wait is recorded in its history.

**Alternative Flows**:
- **Event arrives before parking**: park returns the event header at once and the task keeps running

### Retry with Backoff After Transient Failure

- [ ] `p1` - **ID**: `cpt-cf-task-engine-usecase-retry`

**Actor**: `cpt-cf-task-engine-actor-worker`

**Preconditions**:
- The task has a retry policy

**Main Flow**:
1. The worker completes the task with a retryable error
2. The system classifies the error as retryable and budget remains
3. The task moves to `scheduled` with a backoff delay
4. When the delay ends, the task becomes `queued`
5. A worker claims and runs it again

**Postconditions**: The task was retried after a delay; each attempt is in its history.

**Alternative Flows**:
- **Retries used up**: the task moves to the dead-letter queue and `taskDeadLettered` is published

## 9. Acceptance Criteria

- [ ] The lifecycle create → claim → start → heartbeat → progress → complete runs end to end with correct states and events
- [ ] Two workers can never claim the same task
- [ ] An expired lease returns the task within 1 second of the deadline
- [ ] Every timeout type fires within 1 second and applies the right outcome
- [ ] Lifetime and SLA deadlines still fire after retries, lease-expiry requeues, and waits; an execution timeout fires on time even while the worker heartbeats, and is terminal and not counted against the worker
- [ ] A tenant at its per-tenant limit does not stop other tenants' tasks from being claimed; a claim returns `429` (`CONCURRENCY_LIMIT`) only when nothing was assignable and a task was skipped for capacity
- [ ] On several instances, a task created on one instance is claimed by a worker waiting on another within the poll interval
- [ ] A claim that can get nothing runs no database statement and leaves no row; a worker that never took a task has no worker session
- [ ] A task targeted at one worker is never returned to another worker, also when both claim from the same queue with the same subject and different `worker_id`
- [ ] A set of 10 copies for a group, claimed by 1,000 workers of the group at the same time, is taken by exactly 10 different worker identities
- [ ] With the ready index emptied or forced to "everything ready", no task is lost and no task is claimed twice
- [ ] Retries use the right backoff; `attempt` grows only on claims
- [ ] The first retry waits `base`; no wait ever exceeds the maximum interval, also with jitter and with a very large retry count
- [ ] Tasks that run out of retries are dead-lettered and can be retried
- [ ] The creator, the owner subject, and a tenant administrator can rename a task, also after it ended; another subject without `update` gets `403` (or `404` without `read`); a worker cannot rename through its lease; the history records the old and new name
- [ ] The creator, the owner subject, the lease holder, and a tenant administrator can edit a task's notes, and the notes owner and time show who wrote the current text; another subject without `update` gets `403` (or `404` without `read`); a worker whose lease ended cannot edit; an edit with an old version gets `409`; the history records each edit without the text
- [ ] The creator, the owner subject, and a tenant administrator can retry a `failed` or `dead_lettered` task; another subject of the tenant without `retry` gets `403` (or `404` without `read`); a caller that lost `create` on the type cannot retry; a retry of a task in any other state changes nothing (`400`)
- [ ] All four wait kinds suspend and resume tasks; a waiting task holds no slot, lease, or assignee, resumes through `queued` and a new claim, and that claim does not start a new attempt
- [ ] Ten `fault=task` failures in a row do not blacklist a worker; ten lease expiries or `fault=worker` failures do
- [ ] Event waits apply their match expressions
- [ ] A caller without `consume` on the topic, the event type, or the subject type of an event condition cannot set or arm it (`403`); a condition without a subject type is rejected (`400`) unless the event type allows exactly one; a policy decision whose conditions the engine cannot apply is refused (`403`), and one it can apply stops events outside it from matching; an event condition never waits longer than the configured maximum; a satisfied event condition stores and returns only the event header
- [ ] A wait on a non-waitable topic is rejected (`400`); waits in ≥ 1,000 tenants never change the broker subscription
- [ ] With two task domains, an event matching waits in both is applied exactly once in each, also after a crash and redelivery, and each domain's outgoing events commit with its state changes
- [ ] Concurrency limits (queue and type, global and per tenant) are never exceeded under concurrent claims
- [ ] Per-tenant queue depth limits are never exceeded at admission under concurrent creates, the queue-wide and domain-wide limits are exceeded by at most one sampling interval of admissions, and no tenant ever has more than `tenant_max_deferred_tasks` deferred tasks (including `waiting`); a full limit returns `429` (`QUEUE_DEPTH_LIMIT`) with `Retry-After` and shows no other tenant's usage; replays and requeues are never refused
- [ ] A type with a derived dedup identity accepts creates with or without a key (a sent key has no effect on the identity), answers a duplicate with `409`, and gives different subjects under `subject` scope independent tasks
- [ ] Supersession: a newer order value cancels the in-flight task (result `superseded`, `superseded_by` set, capacity freed) atomically with the new insert; an equal value is a replay; a lower value is rejected `STALE_ORDER`, even after the newer task finished; a caller without `cancel` on the old task gets `403` and nothing changes
- [ ] A child paused on its own stays paused when its paused parent is resumed; a held child of a parent with a child limit that is paused does not become `queued` when the limit has room; a child created under a paused parent without `run_after` or unmet dependencies starts in `paused` and its `taskCreated` event says so
- [ ] No worker can claim a paused task. A resumed task keeps its priority and age. A leased task keeps its lease and shows `pause_requested`. The creator, the owner subject, and a tenant administrator can pause and resume a task; another subject of the tenant without `pause` gets `403` (or `404` without `read`)
- [ ] After `verified_until`, a reference is reported as not verified, the SDK does not give it to the worker, and no automatic retry, requeue, wait, or pause extends it; a manual retry by the creator runs the checks again and sets a new `verified_until`, and a manual retry by another subject is rejected with `AUTHORITY_EXPIRED` once a verified reference has expired
- [ ] The task lookup returns only the listed fields, only for tasks that have not ended, and only with `lookup`; the resource gear helper refuses a task context from a worker that is not the current lease holder or has an old lease epoch
- [ ] The creator, the owner subject, and a tenant administrator can trash and restore a task; a trashed task is missing from reads and search unless `include_deleted=true` or `deleted=include|only` is given; trashing an unfinished task cancels it and needs `cancel`, and so does trashing a parent with children, also an ended one; trashing a parent trashes its children and restoring it restores only those; a restored task keeps its state; another subject without `delete` gets `403` (or `404` without `read`)
- [ ] Tenant A cannot see or change tenant B's tasks
- [ ] Every permission boundary is enforced through PDP decisions
- [ ] Bulk operations authorize each task and return per-task outcomes
- [ ] Bulk requests over the size limit are rejected (`BATCH_TOO_LARGE`)
- [ ] Creating a task with an unknown type is rejected (`UNKNOWN_TASK_TYPE`)
- [ ] Concurrent payload writes near the limit never store an oversized payload or lose an accepted write
- [ ] Input that violates the registered schema is rejected
- [ ] The combined payload limit (input + context + output, uncompressed JSON) applies on create, checkpoint, and completion
- [ ] Parent/child tasks track completion and cancel children, including on forced parent cancellation
- [ ] Blocked tasks cannot be claimed until their predecessor links are satisfied; a failed predecessor cancels successors on `cancel` links and satisfies `ignore` links; dependencies cannot be changed after creation
- [ ] Without the parent's lease, a caller cannot add a child (no permission replaces it); without `read`, it cannot name a predecessor; both get the same `404` as a missing task
- [ ] Cross-domain claims, parent/child links, and dependencies are rejected (`400`)
- [ ] A type with a type rule is rejected (`400`, `TASK_DOMAIN_MISMATCH`) in a queue of another domain, also when the type was registered after startup; one dead-letter queue serves queues of several domains
- [ ] Cursor paging stays stable while tasks are being added
- [ ] A register call makes exactly one task in `running` with its lease and a session of its own, also when the call is repeated or its answer was lost; the task is never returned by a claim; a normal create of a registered type and a register call for another type are rejected (`400`)
- [ ] A registered task whose lease expires ends with `timed_out` and has one attempt; a retryable failure ends it as failed; release, pause, wait, and manual retry are rejected; when one of two registered tasks stops its heartbeats, only that task ends
- [ ] A task of a type with `on_worker_lost: end` is not queued again after its lease expired; a task of a type without it is requeued as before
- [ ] A session whose tasks all have a lease longer than the engine default has that lease; a session with one task of a shorter lease has the shorter one
- [ ] A worker can complete a task as `cancelled` without a cancel request only for a type with `worker_cancel: allowed`, and the history says the worker cancelled it
- [ ] A config override for a task type pattern wins over the trait of the type; the most specific pattern wins; a task that exists keeps its settings
- [ ] With `retention_days: 0` a finished task is never removed by cleanup; with `search_max_window_days: 0` a search over any time range is accepted; an unfinished task older than `max_unfinished_age_days` is force-cancelled whatever the retention limits are
- [ ] A search over the widest window (`search_max_window_days`) at the capacity profile meets the widest-window thresholds of the search latency requirement
- [ ] A search with an unsupported sort key or a time range over the window is rejected (`400`); a search without a time range covers the default window; a count over the cap is returned as capped
- [ ] A duplicate key returns `409` with the existing task (in any state, including after it checkpointed, was moved or dead-lettered, or finished); the same key with a request different from the original returns `400`; a missing key returns `428`; after the key window, the key of a finished task creates a new task, while the key of an unfinished task is never released
- [ ] Two subjects in one tenant using the same key get two independent tasks; neither receives the other's task
- [ ] With mode `milestones`, a percent-only update publishes no `taskProgressed` and a stage change publishes exactly one at the next flush; with mode `none`, none are published
- [ ] Search by resource reference returns exactly the matching tasks in the caller's tenant scope
- [ ] An SLA breach publishes `slaBreached` and the task keeps running
- [ ] Lifetime timeout and used-up retries end the same way (dead-lettered if there is a DLQ, else failed)
- [ ] Lease expiries and assignment timeouts use only `max_liveness_requeues`: with `max_retries = 3`, a task survives more than 3 lease expiries and still gets 3 retries after reported failures
- [ ] A worker that loses N leases on one queue in one outage (all detected within one lease duration) gets exactly one blacklist strike
- [ ] A long-poll timeout over `claim_max_wait_secs` is shortened to the cap; claim and heartbeat responses carry `heartbeat_interval_secs` = one third of the lease (at least 1)
- [ ] Graceful shutdown finishes within 30 seconds
- [ ] After a lease expires and the task is claimed again, the old worker's complete, checkpoint, progress, and heartbeat calls return `409` (`LEASE_LOST`), and the new holder's result is kept
- [ ] After reassignment, the old holder's heartbeat returns `LEASE_LOST` and the epoch has increased; the response has no token, and only the named identity can accept
- [ ] A valid token sent by another subject returns `LEASE_LOST`
- [ ] A progress update buffered under a lease that is then lost is never saved
- [ ] Repeating a completion with the same token and result returns `200` with the stored outcome; a different result returns `400`
- [ ] A claim without a valid `worker_id` is rejected (`400`); two processes under one principal with different `worker_id`s are blacklisted independently
- [ ] A release returns the task to `queued` (or `scheduled` after a delay) at once, frees its slots, and changes neither retry budget, `attempt`, nor the worker's blacklist count
- [ ] An event published after an arm call returns satisfies the armed condition; the following park returns the data and the task keeps running under the same lease
- [ ] A parent parked on a children wait resumes exactly once, after its last child finishes, with the count of children per terminal state
- [ ] A parent with `max_active_children = N` never has more than N children in `queued`, `claimed`, or `running`, also under concurrent claims and completions; after a limit change, no child becomes active while the active count is at or above the new limit; extra children wait as `blocked` (reason `parent_limit`) and become `queued` in priority, then age order as active children leave; creating a child never fails because of the limit; lowering the limit takes no task from its worker; the creator, the owner subject, the lease holder, and a tenant administrator can change the limit, and another subject without `update` gets `403`
- [ ] On a `round_robin` queue, with tenant A holding 1,000 queued tasks and tenant B holding 10, B's tasks are claimed between A's, not after all of them, even if A uses priority `0` and B `1000`
- [ ] A `critical` task is claimed before `normal` tasks of its queue; creating one without `expedite` returns `403`
- [ ] A subject allowed to create only type A gets `403` for type B; a worker allowed to claim only queue Q never receives a task from another queue
- [ ] A tenant-owned type is unknown to other tenants and is rejected on an `operated_by: platform` queue
- [ ] A type with a lease below the minimum cannot be created, and a queue with one refuses new tasks; the error names the setting
- [ ] A task whose request, type, and queue set no execution timeout gets the engine default; an execution timeout above the trust limit is rejected on the request, makes a type non-creatable, and makes a queue refuse new tasks; a task whose handler hangs in a heartbeating worker process ends `timed_out` at its execution deadline
- [ ] A platform worker gets no task of a tenant behind a barrier from a queue without `operated_by: platform`
- [ ] After `claim` is revoked — by a denial, or by constraints that no longer cover the task — the worker's next PDP-checked call returns `403` and the task is back in the queue with no budget, attempt, or blacklist change
- [ ] A handler built on the SDK that panics, or returns without an outcome, on every run does not loop: each drop is a retryable failure with backoff, and the task ends `failed` or `dead_lettered` after `max_retries`; a handler stopped by SDK shutdown is released and uses no budget
- [ ] With the PDP unreachable for longer than one lease duration, heartbeats keep sessions alive and no running task is requeued; PDP-checked calls fail with `503` and change nothing; a `complete` retried by the SDK succeeds once the PDP is back if the execution deadline has not passed, and a task whose execution deadline passed during the outage ends `timed_out`
- [ ] A running task past its execution deadline whose session also expired ends `timed_out`, whichever expiry scan reaches it first
- [ ] Under admission overload caused by claims and creates, heartbeats and completions are not shed
- [ ] A held queue accepts creates, serves no claims, lets claimed and running tasks finish, does not end tasks by queue timeout, and serves claims again after release or at its `until` time; a task queued for half of its queue timeout before a hold longer than that timeout is not timed out at release and keeps the other half
- [ ] Providing the same input twice from the same subject returns success once stored and changes nothing; a different value or another subject gets `409`; `update` alone cannot provide input
- [ ] No read response embeds a list longer than its configured cap; a task's complete event history is readable page by page
- [ ] For a type with a license requirement, a create, register, or re-enqueue whose owner tenant (or creator, with `subject: creator`) is not granted the resource returns `403` `LICENSE_FEATURE_REQUIRED` and stores nothing; with the License Resolver unreachable it returns `503`; claims, retries, and completions of already admitted tasks are not affected; switching the license off applies to the next create
- [ ] Re-enqueuing a `dead_lettered` or `failed` task resets both retry budgets, clears the old result, restarts the lifetime timeout, and returns `409` if another task now holds its dedup identity
- [ ] For a `creator_verified` type, a creator who may not perform a checked action on a referenced resource gets `403` and no task is stored, even when the type's workers may perform it; a PDP decision the engine cannot fully evaluate is also refused; references not covered by a check are stored with `verified = false`, and events carry no `verified` flag
- [ ] A tenant-owned type declaring `authority.mode = worker` cannot be created
- [ ] With the per-tenant event-wait limits full, arming or setting another event wait returns `429` (`EVENT_WAIT_LIMIT`) and the worker keeps its lease; one tenant at its limits does not raise event-wait resume latency for another tenant above the timer-accuracy bound
- [ ] A match expression that exceeds its evaluation budget never matches; after the configured number of consecutive failures its condition resolves with reason `eval_budget_exceeded` and applies `on_timeout`
- [ ] Lifecycle events of a task in a tenant behind a barrier are published under the engine's publishing subject with that tenant; with the publishing grant removed, task operations keep working, the history stays complete, and an alert fires
- [ ] A task created with predecessors, or a child created while the linked task ends concurrently is never left `blocked` on an ended predecessor and never orphaned under an ended parent
- [ ] Counter reconciliation that runs during concurrent claims, releases, and admissions never lets a concurrency or queue-depth limit be exceeded
- [ ] Every terminal path (completion, failure, every cancel mode, supersession, each timeout, liveness exhaustion, wait failure, `dependency_failed`, hard-retention cancel) leaves no live-only rows, frees all counters and the dedup identity per its window, records `terminal_at`, and reaches children and successors

## 10. Dependencies

| Dependency | Description | Criticality |
|------------|-------------|-------------|
| ToolKit framework | REST operations, security context, tenant-scoped data access, client hub, canonical errors | p1 |
| AuthN Resolver gear | Validates bearer tokens and provides the security context; client credentials give platform workers and the engine's broker subscription a root-tenant service identity | p1 |
| AuthZ Resolver gear | Authorization decisions and query constraints (through `authz-resolver-sdk`) | p1 |
| Tenant Resolver gear | Tenant hierarchy, subtree, and barrier rules | p1 |
| Resource Group Resolver gear | Resource-group hierarchy for group-scoped policies | p2 |
| License Resolver gear | Answers whether a task type's licensed resource is granted to the owner tenant or the creator (§5.12 Task Type License Requirement), through `PlatformLicenseResolverApi` | p2 |
| GTS Registry | Registers and resolves task, queue, and entry types and instances; applies registration policy and per-tenant visibility (§5.12 Task Type and Queue Trust) | p1 |
| Event Broker gear | Receives lifecycle events and delivers inbound events for event waits. The engine publishes as its publishing subject, which needs `produce` grants on its topic, event types, and subject types for every tenant that can own tasks, including tenants behind a barrier (§5.10 Publishing identity). It consumes waitable topics as a separate platform service subject with `consume` grants on them. It keeps running without the broker: events wait in the outbox, but event waits cannot resolve until it is back | p1 |
| ToolKit DB layer | Database access, connection pools, migrations, and the event outbox | p1 |
| Cluster gear | Distributed cache for ready signals between engine nodes (optional, p1) and for the optional ready-task cache (p2); distributed locks that share the background work between instances (optional, p1) ([Cluster PRD](../../system/cluster/docs/PRD.md)) | p1, optional |
| CEL evaluator | Evaluates match expressions for event waits under a cost budget enforced inside the evaluator | p2 |

## 11. Assumptions

- The ToolKit DB layer supports PostgreSQL, MariaDB/MySQL, and SQLite behind one API
- Authentication is done by the platform; the engine receives a ready security context
- The AuthZ Resolver (PDP) is available and configured
- The Tenant Resolver provides tenant hierarchies
- The GTS registry is available; unknown task types are rejected, and input is validated only when the type registers a schema
- The Types Registry registration policy keeps instances of `gts.cf.core.tasks.queue.v1~` platform-owned (§5.12 Task Type and Queue Trust)
- The Event Broker, when available, delivers events at least once
- The Cluster gear, when configured, provides a distributed cache and distributed locks; the engine does not use Redis directly

## 12. Risks

| Risk | Impact | Mitigation |
|------|--------|------------|
| Background timer processing falls behind under load | Tasks time out late | Timer work is split across instances; backlog metrics and alerts |
| Ready-task cache is stale after a Cluster outage | Wasted claim attempts | Cache is only a hint; rebuilt on reconnect; database fallback |
| High event volume slows event-wait matching | Waiting tasks resume late | Only waitable topics consumed; indexed probe (type, tenant, subject) before any expression; consumer lag alert |
| Event waits used to read events the caller may not see | Disclosure across authorization boundaries | Caller's `consume` checks on topic, event type, and subject type at set/arm, with policy conditions applied to every event; capped wait lifetime; only the event header is stored (§5.4) |
| Expensive match expressions | Slow event processing | Expressions checked when set; a cost budget enforced inside the evaluator; repeated budget failures resolve the condition (§5.4) |
| One tenant arms many broad event waits | Event matching, and so wake-ups, slow down for every tenant | Per-tenant, per-type, and subject-less condition limits (§5.4 Event Wait Condition) |
| A worker acts with more rights than the task's creator | Disclosure or change of a resource the creator cannot reach, inside the tenant | Creator checks at creation, `verified` references, `worker` mode only for platform-owned types (§5.11 Creator authority) |
| The publishing subject lacks a grant, or a barrier blocks it | Lifecycle events missing for some tenants | Dedicated publishing subject with documented grants; history unaffected; alert on refused publishes (§5.10) |
| The PDP is unavailable | No creates or claims; running handlers cannot save or finish; a task that passes its execution timeout during the outage ends `timed_out` although its work is done; claimed tasks that cannot start are requeued as liveness failures | Heartbeats make no PDP call, so leases survive (ADR-0017); the SDK retries `503` until the lease is lost; execution timeouts sized with room for an outage; alert on PDP errors (§5.11) |
| License Resolver unavailable | Creates, registers, and re-enqueues of types with a license requirement fail (`503`) | Only types that declare a license trait call it; admitted work keeps running; alert on resolver errors (§5.12 Task Type License Requirement) |
| Links race with a task ending | Successors blocked for ever, orphaned children | Dependencies are fixed at creation (no cycles possible); links lock the linked task (DESIGN §4.6) |
| Dead-letter queues grow unnoticed | Unbounded storage | DLQ size metrics and alerts; retention applies to dead-lettered tasks |
| A tenant marks all its work most important | Other tenants starve | Priority is tenant-local; `critical` needs `expedite` (§5.2) |
| A lease token leaks | Another principal changes the task | Random token bound to the holder (§5.6) |
| A caller links to someone else's task | Blocked parent, cascaded cancel, probing | Link authorization, uniform `404` (§5.9) |
| A tenant puts a platform task type into a privileged queue | Privilege escalation through platform workers | Type and queue constraints from the PDP; `operated_by` and `accepted_types` (§5.11, §5.12) |
| A registrant declares unsafe settings | Endless retries, leases that always expire | Engine limits on every declared value (§5.12) |
| Many workers race for the head of one queue | Claim throughput collapses | ToolKit secure claim primitive (counter-first guarded updates, no task write for a full scope), batch claims, node-local claim coalescing, and sharded counter rows (DESIGN §4.6, ADR-0008, `proposed` until the ToolKit primitive exists and the benchmark passes); the throughput NFR measures this case |
| Heartbeat writes grow with running tasks | Write load and table bloat on the live table | Worker-session leases: one heartbeat write per worker process and domain (ADR-0017) |
| Stalled ("zombie") worker writes after its lease expired | Double execution, overwritten result | Lease fencing (§5.6); at-least-once contract with idempotent workers |
| Clients that poll, time out, and resubmit | Unbounded backlog, noisy tenants | Queue depth limits at admission with `429` and `Retry-After` (§5.2) |
| Deduplication or supersession crosses an access boundary | Disclosure or unauthorized cancellation | Scope inside the identity; explicit opt-in for `tenant` scope; `cancel` check on the replaced task (§5.1) |
| Buffered progress lost on crash | Latest progress missing | Configurable flush interval; accepted trade-off for lower write load |
| Oversized payloads | Rejected creates, memory pressure | 64 KB payload limit, 1 MB body limit, external storage for large data |

## 13. Open Questions

- Is one indexed probe per event (or batch) enough for the volume of the waitable topics, or is broker-side filtering needed?
- When will the Event Broker offer reads by position (post-MVP `GET /v1/events`), so a resumed worker can fetch a matched event's data with its own rights?
- What is the maximum depth of parent/child hierarchies?
- Should retried tasks prefer the same worker ("sticky" assignment)?
- Will AuthN offer a way to act on behalf of a subject (token exchange)? Until then workers act as themselves, and creator rights are proven only at creation (§5.11 Worker Principals, Creator authority).
- Will the Event Broker let a root-tenant producer publish into tenants behind a barrier by policy alone, or does its tenant check need an explicit barrier option for platform producers (§5.10 Publishing identity)?
- May platform workers cross tenant barriers for task data on `operated_by: platform` queues, and what audit does AuthZ require?
- When will Types Registry validation hooks be available, so invalid types are rejected at registration instead of at first use?

## 14. Traceability

- **Design**: [DESIGN.md](./DESIGN.md)
- **ADRs**: [ADR/](./ADR/)
