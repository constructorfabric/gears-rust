---
status: proposed
date: 2026-12-19
description: "The owner of a task, or a tenant administrator, can pause and resume one task. A pause flag on the live row, plus a paused state used instead of queued. A separate pause action, limited to owners by PDP constraints on created_by / owner_id."
---

# Pause and Resume One Task by Its Owner

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [Pause flag with a paused state](#pause-flag-with-a-paused-state)
  - [Pause flag only](#pause-flag-only)
  - [Cancel and create again in the client](#cancel-and-create-again-in-the-client)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-task-engine-adr-task-pause`

## Context and Problem Statement

A user or API client that started a long job needs to stop it from taking new work, and continue it later. Most job systems call this pause and resume. The engine did not have it. A queue hold (PRD §5.2) stops a whole queue for all tenants and needs the queue `configure` action. Only the worker that holds the lease can set a wait (PRD §5.4). Cancelling the task and creating it again loses its history, its checkpoint, and its place in the queue.

How can the owner of a task, or a tenant administrator, pause one task without changing the claim path, the lease rules, or the authorization model?

## Decision Drivers

* Claims and their indexes must not change, and claims must not read paused rows.
* A pause never takes a task away from its worker. Cancellation already does that.
* Pausing must not free backlog capacity. Otherwise a tenant could pause, fill the queue again, and flood it on resume (PRD §5.2). A pause moves the task's charge from the queued limit to the deferred limit, so the tenant's queued plus deferred total stays charged and pausing is refused when the deferred limit is full. A resume is a hand-over like `scheduled` → `queued`: it is never refused and may pass the queued limit for a short time, as other hand-overs do, by at most the deferred limit.
* Only the owner (`created_by` or `owner_id`) or a tenant administrator may pause. The engine does not hard-code roles; the PDP decides (ADR-0016).

## Considered Options

* Pause flag with a paused state
* Pause flag only
* Cancel and create again in the client

## Decision Outcome

Chosen option: "Pause flag with a paused state". The column `te_task_state.paused_at` marks a paused task in any state that is not terminal. A paused task that would be `queued` is in the `paused` state instead. It is not in the dispatch indexes, and it counts toward `tenant_deferred`. A leased task keeps its lease and sees `pause_requested` in the heartbeat response. Pause and resume need the new task action `pause`. For owners, the PDP limits it with constraints on `created_by` / `owner_id`. For tenant administrators, it allows it with no subject constraint.

This changes ADR-0002: the state machine now has eleven states. `paused` is a new state that is not terminal.

### Consequences

* The claim path does not change, because it reads only `state_code = queued`.
* `paused` counts toward the deferred limit, like `scheduled`, `blocked`, and `waiting`. Pausing a `queued` task is an admission and can fail with `429` when the limit is full. Resume, and engine moves into `paused` (including each step of a pause cascade to children, which moves a `queued` child to `paused`), never fail.
* An owner-only policy needs a PDP plugin that can check subject constraints. With the bundled plugins, which check only the tenant, every holder of `pause` can pause any task in the tenant.
* A client that does not know `paused` shows it as `Unknown` (enum evolution, PRD §5.12).
* Each paused task records its pause root (`pause_root_id`): itself when it is paused on its own, else its paused parent's root. A task without a pause of its own follows its parent: each cascade step copies the parent's current pause, so a late batch cannot undo a newer pause or resume. A pause of its own wins: it survives the parent's resume, also when it was set after the parent's pause. When a paused task ends, its children follow it as if it were resumed, so no child keeps a pause that no live task can end.

### Confirmation

Tests MUST check that:

* no worker can claim a paused task, and a resumed task keeps its priority and age;
* a leased task keeps its lease and shows `pause_requested`;
* while a task is paused, every move into `queued` goes to `paused`, including the admit of a held child and the create of a child under a paused parent;
* resuming a parent leaves a child that was paused on its own paused, whether that pause came before or after the parent's, and resume on a child paused through its parent changes nothing and names the root;
* resuming such a child while its parent is still paused keeps it paused through the parent;
* when a paused parent ends, children paused through it are resumed and children paused on their own stay paused;
* pausing a `queued` task when the deferred limit is full fails and changes nothing;
* the creator, the owner subject, and a tenant administrator can pause, and another subject of the tenant without `pause` cannot.

## Pros and Cons of the Options

### Pause flag with a paused state

* Good, because dispatch indexes and claims do not change.
* Good, because leased, waiting, and scheduled tasks need only the flag, with no extra transitions.
* Bad, because it adds a state, an enum value, and transitions into and out of it: pause and resume, create under a paused parent, and every move that would enter `queued` while the flag is set.

### Pause flag only

* Good, because there is no new state.
* Bad, because paused rows stay in the `queued` part of the dispatch index. Every claim would read past them. A large paused job at the head of a queue would use up the claim budget, and all three databases would need the flag in the dispatch index key.

### Cancel and create again in the client

* Good, because the engine does not change.
* Bad, because the task loses its history, checkpoint, attempt count, and place in the queue, and the client needs a new idempotency key.

## Traceability

- **PRD**: [PRD.md](../PRD.md)
- **DESIGN**: [DESIGN.md](../DESIGN.md)

This decision supports these requirements and design elements:

* `cpt-cf-task-engine-fr-task-pause` — pause and resume of one task.
* `cpt-cf-task-engine-fr-state-result-enums` — the `paused` state.
* `cpt-cf-task-engine-fr-authz` — the `pause` action.
* `cpt-cf-task-engine-design-task-pause` — DESIGN §3.1 Task pause.
