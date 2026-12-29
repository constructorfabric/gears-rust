---
status: proposed
date: 2026-12-20
description: "A parent task can limit how many of its children are queued, claimed, or running at once. Extra children wait as blocked and are let in by a timer as active children leave, so the claim path does not change."
---

# Limit the Active Children of One Parent Task

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [Hold extra children back before they are queued](#hold-extra-children-back-before-they-are-queued)
  - [Check a per-parent counter at claim time](#check-a-per-parent-counter-at-claim-time)
  - [Let the worker release extra children](#let-the-worker-release-extra-children)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-task-engine-adr-child-concurrency-limit`

## Context and Problem Statement

A job is often one parent task that splits its work into many child tasks (batches). Queue and type concurrency limits (PRD §5.2) are shared by every job in the queue, so one large job can take every slot. Users need a limit per job: "at most N batches of this job at once".

How can one parent limit its active children without making claims slower or changing the claim order?

## Decision Drivers

* Claims and their indexes must not change, and a claim must not read past children it may not take.
* The limit is a hard upper bound on admission, also under concurrent claims, completions, and limit changes: no child becomes active while the active count is at or above the current limit. Lowering the limit stops no child that is already active; those drain.
* Creating a child must never fail because of the limit, and no task is taken from its worker.
* The lock order stays as it is: counters first, then task rows, parent before children (DESIGN §3.7).

## Considered Options

* Hold extra children back before they are queued
* Check a per-parent counter at claim time
* Let the worker release extra children

## Decision Outcome

Chosen option: "Hold extra children back before they are queued". A child counts as **active** while it is `queued`, `claimed`, or `running`. The count lives in a counter row of `te_tenant_concurrency_slots` (dimension `parent_children`, scope = the parent's task ID, one shard). A move of a child into `queued` reserves a place with a guarded `+1`. If the row is full, the child goes to `blocked` with `held_reason = parent_limit` instead. A child that leaves the active set releases its place and adds a `child_admit` timer for the parent. The timer moves the next held children to `queued`, in priority, then age order, while there is room.

The limit can be added only when the parent is created (request field or type trait), so every child of a limited parent is marked when it is created, and no existing child must be found later. The value can change while the parent runs.

### Consequences

* The claim path does not change: claims read only `queued` rows, and a held child is `blocked`.
* Queued children of a limited parent use places of the limit while they wait in the queue, so a parent may have fewer than N children running when the queue is busy. The limit never lets a child in while N or more are active.
* Letting a held child in takes up to one timer tick after a place frees. The maintenance loop re-checks parents with held children, so a lost timer cannot strand them.
* A held child counts toward the deferred limit as `blocked`; engine moves into `blocked` are never refused. A create or manual retry that starts held is admitted against the deferred limit instead of the queued one, so it can still get `429`.
* A parent created without a limit cannot get one later. A client that may need one sets a high value at creation and lowers it later.

### Confirmation

Tests MUST check that:

* a parent with limit N never has more than N children in `queued`, `claimed`, or `running`, also under concurrent claims and completions; after the limit is lowered, no child becomes active while the active count is at or above the new limit, and the children already active are not stopped;
* extra children wait as `blocked` (`parent_limit`) and become `queued` in priority, then age order;
* creating a child never fails because of the limit;
* lowering the limit takes no task from its worker; raising it lets held children in within the timer-accuracy bound;
* a crash between a child leaving and the timer firing does not strand held children.

## Pros and Cons of the Options

### Hold extra children back before they are queued

* Good, because claims, dispatch indexes, and claim order do not change.
* Good, because a job with thousands of batches puts only N of them in the dispatch index.
* Bad, because it adds a `held_reason` column, a counter dimension, and a timer kind, and queued children use places while they wait.

### Check a per-parent counter at claim time

* Good, because only running children use places.
* Bad, because a claim must skip queued children of a full parent. A large job at the head of a tenant's queue makes every claim read past its batches, which uses up the claim budget (DESIGN §4.6). Claims would also take one more counter row per candidate.

### Let the worker release extra children

* Good, because the engine does not change.
* Bad, because each extra child costs a claim and a release, workers poll in a loop, and the limit is not a hard bound across worker processes.

## Traceability

- **PRD**: [PRD.md](../PRD.md)
- **DESIGN**: [DESIGN.md](../DESIGN.md)

This decision supports these requirements and design elements:

* `cpt-cf-task-engine-fr-child-concurrency` — the child limit of one parent.
* `cpt-cf-task-engine-fr-parent-child` — parent and child tasks.
* `cpt-cf-task-engine-design-child-limit` — DESIGN §3.1 Child limit.
