---
status: proposed
date: 2026-12-19
description: "Let the owner of a task, or a tenant administrator, pause and resume one task: a pause flag on the live row plus a paused state that replaces queued, authorized by a dedicated pause action whose owner rule is a PDP constraint on created_by / owner_id."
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
  - [Cancel and recreate in the client](#cancel-and-recreate-in-the-client)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-task-engine-adr-task-pause`

## Context and Problem Statement

A user or API client that submitted a long job needs to stop it from taking new work and continue it later. Job systems usually offer this as pause and resume. The engine had no such path. A queue hold (PRD §5.2) stops a whole queue for every tenant and needs the queue `configure` action. Only the worker that holds the lease can set a wait (PRD §5.4). Cancelling and creating the task again loses its history, its checkpoint, and its place in the queue.

How do we let the task's owner, or a tenant administrator, pause one task without changing the claim path, the lease rules, or the authorization model?

## Decision Drivers

* Claims and their indexes must not change, and must not scan paused rows.
* A pause never takes a task from its worker; cancellation already does that.
* Pausing must not free queue capacity that a tenant could refill and later flood (PRD §5.2).
* Only the owner (`created_by` or `owner_id`) or a tenant administrator may pause. The engine does not hard-code roles; the PDP decides (ADR-0016).

## Considered Options

* Pause flag with a paused state
* Pause flag only
* Cancel and recreate in the client

## Decision Outcome

Chosen option: "Pause flag with a paused state". `te_task_state.paused_at` marks a paused task in any non-terminal state. A paused task that would be `queued` is `paused` instead: it leaves the dispatch indexes and counts against `tenant_deferred`. Leased tasks keep their lease and see `pause_requested` on the heartbeat. Pause and resume need the new task action `pause`. The PDP limits it to the owner with constraints on `created_by` / `owner_id`, and grants it with no subject constraint to tenant administrators.

This amends ADR-0002: the state machine has eleven states, with `paused` as an extra non-terminal state.

### Consequences

* The claim path is unchanged, because it reads only `state_code = queued`.
* `paused` joins `scheduled`, `blocked`, and `waiting` in the deferred limit. Pausing a `queued` task is an admission (`429` when full); resume and engine moves into `paused` are never refused.
* Owner-only policies need a PDP plugin that evaluates subject constraints. With the bundled tenant-only plugins, `pause` is tenant-wide for whoever holds it.
* Clients that do not know `paused` show it as `Unknown` (enum evolution, PRD §5.12).

### Confirmation

Tests MUST check that a paused task is never claimed and keeps its priority and age when resumed; that a leased task keeps its lease and reports `pause_requested`; that moves into `queued` land in `paused` while paused; that pausing a `queued` task at the deferred limit is refused and changes nothing; and that the creator, the owner subject, and a tenant administrator can pause while another subject of the tenant without `pause` cannot.

## Pros and Cons of the Options

### Pause flag with a paused state

* Good, because dispatch indexes and claims stay untouched.
* Good, because leased, waiting, and scheduled tasks need only the flag, with no extra transitions.
* Bad, because it adds a state, an enum value, and two transition rows.

### Pause flag only

* Good, because there is no new state.
* Bad, because paused rows stay in the `queued` dispatch range. Every claim would scan past them, a large paused job at the head of a queue would use up the claim budget, and all three backends would need the flag in the dispatch index key.

### Cancel and recreate in the client

* Good, because the engine does not change.
* Bad, because history, checkpoint, attempt count, and queue position are lost, and the idempotency key must change.

## Traceability

- **PRD**: [PRD.md](../PRD.md)
- **DESIGN**: [DESIGN.md](../DESIGN.md)

This decision supports these requirements and design elements:

* `cpt-cf-task-engine-fr-task-pause` — pause and resume of one task.
* `cpt-cf-task-engine-fr-state-result-enums` — the `paused` state.
* `cpt-cf-task-engine-fr-authz` — the `pause` action.
* `cpt-cf-task-engine-design-task-pause` — DESIGN §3.1 Task pause.
