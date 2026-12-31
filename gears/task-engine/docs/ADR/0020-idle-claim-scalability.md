---
status: proposed
date: 2026-12-24
description: "Answer a claim that can get nothing from a per-node ready index, without a database call; address a task to one worker or to a group; create a task set that any N different workers take. The claim protocol of ADR-0008 stays the only place that decides who gets a task."
---

# Serve Idle Claims from a Per-Node Ready Index; Target Tasks and Task Sets

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [The ready index](#the-ready-index)
  - [The idle path of a claim](#the-idle-path-of-a-claim)
  - [Task targets](#task-targets)
  - [Task sets](#task-sets)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [Option 1: Every claim asks the database](#option-1-every-claim-asks-the-database)
  - [Option 2: Queue watcher and claim coalescing only](#option-2-queue-watcher-and-claim-coalescing-only)
  - [Option 3: Per-node ready index refreshed from the database](#option-3-per-node-ready-index-refreshed-from-the-database)
  - [Option 4: Ready set in the Cluster cache with watches](#option-4-ready-set-in-the-cluster-cache-with-watches)
  - [Option 5: A leader gives tasks to nodes](#option-5-a-leader-gives-tasks-to-nodes)
  - [Option 6: One Cluster lock per task](#option-6-one-cluster-lock-per-task)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

**ID**: `cpt-cf-task-engine-adr-scalable-claim`

## Context and Problem Statement

The engine must serve fleets of agents: workers of many tenants, users and machines that ask for work from time to time, while few tasks are claimable. The targets are 10,000 clients and 1,000 tasks running in parallel in p1, and 1,000,000 clients and 100,000 running tasks in p2 (PRD §6.1 Capacity). Almost every claim finds nothing. Some tasks are for exactly one agent, some for any agent of a group, and some must be done by any N different agents of a group.

The atomic claim of [ADR-0008](0008-atomic-claim-strategy.md) is not the problem: 1,000 tasks mean about 1,000 winning claims. The cost is in the claims that win nothing:

- A claim opens or checks its worker session ([ADR-0017](0017-worker-session-leases.md)) before it looks for work: one database read or insert per claim, and one session row per idle worker.
- A claim runs at least one claim round in the database, also when nothing is queued.
- The queue watcher and claim coalescing of [ADR-0013](0013-worker-transport.md) make the cost independent of the number of *parked* claims, but only for workers that share a waiter group (same subject, same queues). A million agents with their own subjects share nothing.
- A task cannot be addressed. The only way to give a task to one agent is a queue per agent, which makes the number of queues, and so the number of watcher probes, grow with the fleet.
- The capacity profile allows 12,000 parallel connections on a node, of which 10,000 may be waiting claims (`claim_parked_max`). So the 10,000 clients of p1 can all hold a long-poll, and a million agents cannot.

How does the engine answer a claim that can get nothing without touching the database, and how does a task say who may take it?

## Decision Drivers

* An idle claim costs no database statement and no row while its queue gets no new work.
* Database load depends on the claimable work and on how often it changes, not on the number of workers.
* No double claim, and no change to the claim protocol of ADR-0008.
* Works on the database alone; the Cluster gear stays optional ([ADR-0013](0013-worker-transport.md), PRD §6.1 Cache Degradation).
* A claimable task reaches a worker that asks for it within the poll interval, as today.
* A task for one agent or for a group needs no queue of its own.
* The same code on PostgreSQL, MySQL/MariaDB and SQLite.

## Considered Options

1. **Every claim asks the database** — what the code does today.
2. **Queue watcher and claim coalescing only** — the design of ADR-0013 as it is.
3. **Per-node ready index refreshed from the database** — each node knows in memory which claim keys have queued work.
4. **Ready set in the Cluster cache with watches** — the same knowledge, shared and pushed.
5. **A leader gives tasks to nodes** — claims are served from a node's own share.
6. **One Cluster lock per task** — replace the database claim.

## Decision Outcome

Chosen option: **Option 3**, with task targets and task sets as new parts of the task model. Option 4 stays what it already is in the PRD: an optional accelerator for the same index (`cpt-cf-task-engine-fr-cluster-cache`, p2), which this decision does not change.

The index is a **hint**. It can only decide that a claim is not worth a database call, or that it is. Who gets a task is still decided by the guarded updates of ADR-0008. A wrong "nothing there" delays a claim by at most one poll interval; a wrong "something there" costs one claim round that takes nothing.

### The ready index

Each node keeps, in memory, one entry per `(queue, access scope)` that a claim asked about. The access scope is the compiled authorization scope of the claim, so workers that may see the same tasks share an entry: one per queue and tenant under tenant-scoped policies. With [task targets](#task-targets) the key gains `target_key`.

An entry says `Ready`, `Empty` or `Blocked`, with the time it was read and the count of local signals it was read at.

- **Refresh on demand.** A claim that asks about an entry that is unknown, older than four fifths of `claim_poll_interval_ms`, or read before the last local signal, first asks the answer for the queue as a whole, which is kept apart from the entries of the scopes and shared by all of them: if that is unknown or stale too, one existence probe under the scope of the engine reads it (the probe of ADR-0013). Only that probe writes it, never a claim round. A queue that is empty as a whole is empty for the claim, with no read of its own. Only when the queue holds work does the claim run the same probe under its scope. Claims that arrive together wait for one probe. There is no background refresher and no watcher task: the queue watcher of ADR-0013 is this probe, run when a claim asks, so a queue nobody claims from costs nothing.
- **Parked claims.** A parked claim looks again when the answer it was given runs out, plus a spread of its own of 0 to one fifth of the interval: together never more than the poll interval. The first claim that wakes reads; the others wait for its answer without an admission permit and find it.
- **Same-node changes.** A local `newTask` or `slotReleased` signal raises the signal count of its queue. Every stored answer of that queue is then stale. One parked claim per ready task wakes and asks again; a claim that may not take the task passes the wake-up on, a bounded number of times (DESIGN §3.2 Signal System).
- **Changes on other nodes.** When the Cluster gear is there, a node tells the others through its cache, and each of them treats the signal like a local one. Without it, the entry is refreshed after `claim_poll_interval_ms`.
- **After a round.** A claim round that took nothing marks the entries it found `Ready` as `Empty`, or as `Blocked` if it skipped a candidate for capacity. A candidate skipped only because this worker already holds a member of its set does not make the entry `Empty`: another worker may take it, so that result goes to the per-worker memo and the shared entry stays `Ready`. Claims for a `Blocked` queue are answered from memory (`429`, as today) until a slot is released or the entry gets too old.
- **Bound.** At most `ready_index_max_entries` entries; the longest unused are dropped.
- **Cost.** Per node and life of an answer (four fifths of the poll interval, so at most 1.25 times per interval): one probe per queue in use, and one more per access scope that asks about a queue that holds queued work (a scope that can take the work runs claim rounds instead). One small record per entry. An idle fleet costs one probe per queue, whatever the number of tenants and workers. Neither number depends on the number of workers.

### The idle path of a claim

1. Validate the request and resolve its queues from the catalog cache. No database call.
2. Authorize. (For p2: the compiled scope of a claim is kept per node for `claim_scope_cache_secs`, default 30, `0` turns it off, under the key (subject, tenant, token scopes, queues, groups); a revoked permission then stops new claims after at most this time. Not part of the first implementation: until then every claim calls the PDP once.)
3. Ask the index about each queue of the claim.
4. If none is `Ready`: no claim round, nothing is written. If the request has a wait time and the node has fewer than `claim_parked_max` parked claims, park it; it wakes on a local signal or after the poll interval and asks the index again. Otherwise answer at once.
5. If one is `Ready`: run the claim round of ADR-0008 over all queues of the claim.
6. **Worker session.** A claim opens no session before it takes a task. The take step of the first winning claim inserts the session row in the same transaction, after the task rows. A `session_id` in the request is checked only then, by a guarded update that also compares the worker's subject and `worker_id`; if it matches no row, the round is rolled back and run once more without a session, and the response carries the new id. An idle worker has no row and sends no heartbeat.
7. **Empty answers.** An empty answer names no session. If the claim did not wait its time (no wait asked, above `claim_parked_max`, or the node stops), it carries `Retry-After` (`claim_idle_retry_after_secs`, default 5, 20% more or less, spread over the claims of the node). The SDK worker loop waits that long before its next claim. A claim that waited its time gets none and parks again at once. A fleet that only checks in sets a larger value per deployment.

### Task targets

A task **MAY** have one target, fixed at creation:

| Target | Who may claim |
|---|---|
| none | any worker that claims from the queue (as today) |
| `worker` | the worker whose authenticated `subject_id` equals the target's `subject_id`; if the target also names a `worker_id`, only that worker process |
| `group` | a worker whose claim names the group |

- `target_key` = UUID v5 over (kind, subject or group name, `worker_id` if given). It does not name the owner tenant: a claim derives its keys from its token and request only, and a platform worker that serves many tenants must find its tasks with one key. Tenant isolation stays with the claim's scope on every candidate read. A tenant-scoped claim reads a targeted key through the tenant dispatch index with its tenant in the prefix, so a large backlog of another tenant under the same group name never uses its scan budget. It is stored on `te_task_state`, never `NULL`, and is the third key column of both dispatch indexes (`queue_id, state_code, target_key, …`). So one index serves tasks with and without a target on every backend, with no partial index, and a read for one key never walks over the tasks of another.
- A claim names up to `claim_max_groups` groups (default 16). The `subject_id` always comes from the token, so a worker target is enforced by the engine. A group name is **routing**: a worker that may claim from the queue may name any group. A deployment that needs groups as a security boundary constrains the PDP property `target_group` of the `claim` action; the engine sends the named groups in the request and applies the returned constraint to every candidate read.
- **Order.** In one queue a claim takes the worker's own tasks first, then the tasks of its groups in the order the groups are named, then tasks without a target. Inside one key the order is `(urgency, priority, created_at, task_id)`. For tasks without a target, tenant fairness follows the queue's mode. A targeted key read by a claim whose scope covers more than one tenant rotates tenants with scoped "next tenant" probes (counted in the claim's probe budget), so other tenants' rows under the same group name are never walked. `critical` first, concurrency limits, queue hold, pause and the blacklist apply to targeted tasks without change.
- A targeted task that nobody asks for is ended by its queue timeout or lifetime timeout like any other task.

### Task sets

"Any N different agents of a group" is a **task set**: a create request with `copies: N` (`2 ≤ N ≤ task_set_copies_max`, default 1,000).

- The engine creates N **member tasks** in one transaction. They share the input, the type, the queue, the target and a `set_id`, and differ in `set_index` (0..N-1). Each member is an ordinary task: its own state, attempts, lease, result and history. Nothing in the lifecycle is special.
- **One worker, one member.** The take step inserts `(set_id, worker_subject, worker_id) → task_id` into `te_set_claims` (primary key on the first three columns). If the row exists for another member, the candidate is skipped and the round goes on; if it exists for the same member, the worker takes its own member again (a retry or a release). A reassignment of a member inserts the row of the new identity in the same way, marked pending until that identity accepts, and is refused (`400`) on a conflict; a pending row is deleted if the hand-off expires or is replaced, so an identity that never took the member keeps no reservation. The key is the worker identity, not the subject, and `worker_id` is not a credential: one subject with several worker processes may hold one member per process, up to the whole set. This is intended (one service subject often runs a fleet of agents); a set that needs N different subjects gives each agent its own subject. Other rows are removed with the set's last member by retention.
- A set **MAY** have any target except `worker`. `copies` is refused (`400`) for a type with a derived dedup identity or supersession. The idempotency key of the request covers the whole set: a replay returns the same members.
- The creator finds the members and their results with a search by `set_id`. Waiting for all members inside another task uses a parent task with a children wait; both are p2 and not part of this decision.

A counter on one task row (`taken < N`) was rejected: every claim of the set would update one row, one task would have N holders, and results, retries and leases per agent would need a second model beside the task.

### Consequences

* Good, because an idle claim is a memory lookup: no statement, no session row, no heartbeat.
* Good, because database load follows the number of active queues and ready keys, not the number of workers.
* Good, because one agent or one group is addressed without a queue per agent.
* Good, because the claim protocol, lease fencing and the worker session lease are unchanged; the index can be wrong without harm.
* Good, because it needs neither the Cluster gear nor a database feature beyond those of ADR-0008; with the Cluster gear, other nodes learn of new work in tens of milliseconds.
* Bad, because without the Cluster gear a task that becomes claimable on another node is seen up to one poll interval later (the bound the PRD already gives).
* Bad, because a permission that is taken away keeps working for new claims for up to `claim_scope_cache_secs`.
* Bad, because the signal count is per queue, not per tenant: a create of one tenant in a shared queue makes every entry of that queue stale, so the next idle claim of another tenant runs one existence probe. The cost is at most one probe per entry in use and signal (claims of one entry share it), so one tenant's create rate sets part of the probe rate of the others on a shared queue. A tenant that must not share this cost uses its own queue.
* Bad, because a group with very many members and a task set with few copies still causes wasted claim rounds while the set is being taken: at most `ready_key_claims_inflight` per node at a time, until the key disappears from the index.
* Bad, because the claim reads one candidate stream per claim key instead of one per queue, and both dispatch indexes get one more key column (16 bytes) on the hottest table.
* Neutral: workers that are told to come back later (`Retry-After`) see new work later than a parked long-poll does. That is the price of a fleet larger than the connection limit.

### Confirmation

* A load test with 10,000 simulated worker identities (p1; 1,000,000 in p2), 1,000 tasks running in parallel (100,000 in p2) and 3 nodes: database statements per second do not change when the check-in rate is doubled; idle claim p99 at the engine ≤ 20 ms; `te_worker_sessions` holds rows only for workers that hold or held a task.
* A test on one node with 10,000 clients of 100 tenants and 1,000 tasks: 100 probes and no claim round while there is no work; 1,100 rounds to give out the 1,000 tasks; no probe and no round for 10,000 more check-ins while the tasks run; 1,000 sessions (`ten_thousand_clients_and_a_thousand_running_tasks`).
* A test in which a task targeted at one worker is created on node A while that worker is parked on node B: claimed within the poll interval.
* A test with a set of 10 copies and 1,000 workers of the group claiming at once on PostgreSQL and MySQL: exactly 10 members are taken, by 10 different worker identities, and no worker holds two.
* A test that the index is only a hint: with the refresher stopped and the index emptied, every task is still claimed after the index is refreshed; with every key forced ready, no task is claimed twice.
* The benchmark of ADR-0008 is run again with targeted tasks: the claim latency and throughput thresholds still hold.

## Pros and Cons of the Options

### Option 1: Every claim asks the database

* Good, because it is simple and always exact.
* Bad, because the load is `claims per second × statements per claim`, whatever the amount of work. A million agents checking in every minute are about 17,000 claims per second, each with a session read and a claim round.
* Bad, because every idle worker has a session row.

### Option 2: Queue watcher and claim coalescing only

* Good, because parked claims cost nothing, and it is already designed.
* Bad, because a claim still runs one round when it arrives; with a million subjects there is nothing to coalesce.
* Bad, because targeting needs a queue per agent, and the watcher cost is per queue.

### Option 3: Per-node ready index refreshed from the database

* Good, because it meets every driver without a new dependency.
* Good, because it reuses the watcher, the signals and the dispatch indexes that exist.
* Bad, because of the staleness of one poll interval across nodes.
* Bad, because each node refreshes by itself: `active queues × nodes ÷ interval` reads.

### Option 4: Ready set in the Cluster cache with watches

* Good, because a change reaches every node in milliseconds and no node polls.
* Good, because it is a drop-in replacement for the refresher of Option 3: the same index, fed by `watch_prefix` instead of a timer.
* Bad, because the write to the cache cannot be in the task's transaction, so a database refresher must stay as the safety net anyway.
* Bad, because it makes the Cluster gear part of the claim path, which ADR-0013 and the availability NFR forbid as a requirement.
* Left as the optional accelerator the PRD already lists for p2.

### Option 5: A leader gives tasks to nodes

* Good, because nodes never compete for a task.
* Bad, because a worker must reach the node that holds its task, which needs routing or a redirect.
* Bad, because of rebalancing when a node leaves, and a leader that is a new single point of slowness.
* Bad, because it is far more than 1,000 claimable tasks need.

### Option 6: One Cluster lock per task

* Bad, because the Cluster lock is not linearizable on every backend and has no fencing token for the database write.
* Bad, because the Cluster rule "no remote I/O inside the critical section" forbids holding it across the claim transaction.
* Bad, because it does nothing for idle claims, which are the problem.

## More Information

```text
claim key      : (queue_id, target_key)            target_key = nil | uuid5(kind, subject|group, worker_id?)
ready index    : per node and domain: key -> (count<=cap, newest queued_at); queue flags: dense, blocked
refresh        : per active queue, every claim_poll_interval_ms:
                   probe  : 1 row WHERE queue_id=? AND state=queued AND target_key = nil
                   targets: target_key, COUNT(*), MAX(queued_at) WHERE queue_id=? AND state=queued
                            AND target_key > nil GROUP BY target_key          (bounded; over the bound -> dense)
idle claim     : keys(worker) ∩ ready = ∅  ->  park (below claim_parked_max) or 200 {claims: []} + Retry-After; no DB
te_set_claims  : (set_id, worker_subject, worker_id) PK -> task_id
```

What this decision needs from outside the gear: nothing new. It uses plain scoped reads and the guarded writes of ADR-0008.

Open points:

* Whether the selection among many eligible workers of a group should be anything but "who asks first" (for example random, or least recently used). This decision keeps "who asks first".
* Whether `claim_scope_cache_secs` is acceptable to security review as a default of 30 s.

See DESIGN §3.2 Ready Index, §3.7 `te_task_state` and `te_set_claims`, §3.9, and §4.6 Task Assignment.

## Traceability

- **PRD**: [PRD.md](../PRD.md)
- **DESIGN**: [DESIGN.md](../DESIGN.md)

This decision directly addresses the following requirements or design elements:

* `cpt-cf-task-engine-fr-idle-claim` — an idle claim is answered without a database call and opens no session.
* `cpt-cf-task-engine-fr-task-target` — a task for one worker or for a group.
* `cpt-cf-task-engine-fr-task-set` — any N different workers take the members of a set.
* `cpt-cf-task-engine-nfr-idle-scale` — the load test of Confirmation.
* `cpt-cf-task-engine-fr-assignment` — the claim protocol and its order are kept; the long-poll gains `Retry-After`.
* `cpt-cf-task-engine-adr-atomic-claim-strategy`, `cpt-cf-task-engine-adr-worker-transport`, `cpt-cf-task-engine-adr-worker-session-leases` — refined, not replaced.
