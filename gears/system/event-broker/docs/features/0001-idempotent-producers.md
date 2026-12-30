<!-- Created: 2026-05-11 by Constructor Tech -->
<!-- Revised: 2026-05-12 — aligned to ADR-0003 Event Schema, ADR-0004 Idempotent Producer Protocol, and revised ADR-0002 Partition Selection -->

# Feature: Idempotent Producers

- [ ] `p1` - **ID**: `cpt-cf-evbk-featstatus-idempotent-producers-implemented`

<!-- toc -->

- [1. Feature Context](#1-feature-context)
  - [1.1 Overview](#11-overview)
  - [1.2 Purpose](#12-purpose)
  - [1.3 Actors](#13-actors)
  - [1.4 References](#14-references)
- [2. Choosing a Producer Mode](#2-choosing-a-producer-mode)
  - [2.1 Stateless](#21-stateless)
  - [2.2 Monotonic](#22-monotonic)
  - [2.3 Chained](#23-chained)
  - [2.4 Rule of Thumb](#24-rule-of-thumb)
  - [2.5 Producer Partitions](#25-producer-partitions)
- [3. Wire Shapes (`meta` block)](#3-wire-shapes-meta-block)
- [4. Actor Flows (CDSL)](#4-actor-flows-cdsl)
  - [4.1 Producer Registration](#41-producer-registration)
  - [4.2 Chained Mode Publish](#42-chained-mode-publish)
  - [4.3 Monotonic Mode Publish](#43-monotonic-mode-publish)
  - [4.4 Stateless Mode Publish](#44-stateless-mode-publish)
  - [4.5 Desync Recovery (Restart / DB Restore)](#45-desync-recovery-restart--db-restore)
  - [4.6 Chain Reset (Operator-Driven)](#46-chain-reset-operator-driven)
  - [4.7 Producer Registration TTL (Natural Reset)](#47-producer-registration-ttl-natural-reset)
- [5. Processes / Business Logic (CDSL)](#5-processes--business-logic-cdsl)
  - [5.1 Producer / Outbox Contract](#51-producer--outbox-contract)
  - [5.2 Batch Publish](#52-batch-publish)
- [6. States](#6-states)
- [7. Hard-Error Catalog](#7-hard-error-catalog)
- [8. Definitions of Done](#8-definitions-of-done)
  - [Idempotent Producer Contract](#idempotent-producer-contract)
- [9. Acceptance Criteria](#9-acceptance-criteria)
- [10. Unit Test Plan](#10-unit-test-plan)
- [11. E2E Test Plan](#11-e2e-test-plan)
- [12. Traceability](#12-traceability)

<!-- /toc -->

## 1. Feature Context

### 1.1 Overview

The event broker offers three producer modes - **chained**, **monotonic**, **stateless** - that trade off strictness of idempotent publishing against per-publish overhead. **Mode is declared once at producer registration** (`POST /v1/producers`) and enforced per request by the broker. Producer-protocol fields (`producer`, `previous`, `sequence`) live inside the publish-time `meta` block on the event (marked `writeOnly`, stripped on read); stateless publishes omit `meta` entirely. Chained and monotonic producers maintain ingest-side dedup state in `event_broker_producer_sequence`, keyed by `(producer_id, topic)`. A producer id is not bound to a topic; the partition is the backend's ([feature 0007](0007-storage-backend-api.md)) and is not part of the chain.

### 1.2 Purpose

Idempotent-producer support lets producers retry safely after transport failures, partial commits, or network timeouts without admitting duplicates into the log. Combined with the producer-side transactional outbox (`toolkit-db`), this gives effective exactly-once semantics for in-platform event flows.

### 1.3 Actors

- **Producer SDK** (`cf-gears-event-broker-sdk`): calls `POST /v1/producers` to obtain a producer `id` bound to its principal - `DirectProducer` once, when it is built; the outbox producer (`TxProducerSetup`) one per outbox partition (see §2.5); populates `meta.producer` / `meta.previous` / `meta.sequence` per the registered mode. `DirectProducer` does not retry: a caller re-publishes the same event (same `id`), and the producer resends it with the numbers it carried. The outbox producer's drain retries a message with the same numbers.
- **IngestService** (broker): validates `meta`-shape against the registered mode of `meta.producer`; performs chain check; updates `event_broker_producer_sequence` and `event_broker_producer.last_seen_at` (not yet implemented, tracked in #5651) atomically with the outbox enqueue.
- **Reaper worker** (broker): purges stale `event_broker_producer` rows (per producer-registration TTL, default `P30D`) together with their `event_broker_producer_sequence` rows (not yet implemented, tracked in #5651).
- **Operator**: invokes `POST /v1/producers/{id}:reset` for chain reset on a live producer; reads `GET /v1/producers/{id}/cursors` for diagnostics.

### 1.4 References

- [ADR-0002 Partition Selection (revised)](../ADR/0002-partition-selection.md)
- [ADR-0003 Event Schema](../ADR/0003-event-schema.md)
- [ADR-0004 Idempotent Producer Protocol](../ADR/0004-idempotent-producer-protocol.md)
- DESIGN.md §3.1 Domain Model, §3.2 Producer Modes, §3.7 Two Sequences
- `schemas/gts.cf.core.events.event.v1~.schema.json` — single canonical event schema (publish + read; per-direction semantics via `readOnly` / `writeOnly` markers)
- `migration.sql` - `event_broker_producer`, `event_broker_producer_sequence` DDL
- PRD.md FR `cpt-cf-evbk-fr-producer-modes`

## 2. Choosing a Producer Mode

**Gaps in the producer's sequence are normal.** A producer may legitimately publish `1, 2, 3, 5` — sequence 4 was rolled back in a business transaction, deleted by an operator, or simply skipped for a domain reason; re-sequencing the producer's counter is often not an option. All three modes accept gaps. The modes differ in **whether the broker can detect *unintended* gaps** (events lost in transit, out-of-order arrival, producer's view diverging from the broker's) — and, if so, how the producer recovers.

### 2.1 Stateless

**Use when** one of:

- The consumer's processing is naturally idempotent (UPSERT, set-state-to-X, idempotent task triggers — re-processing the same event is safe).
- The producer is ephemeral and cannot persist local state (lambdas, short-lived workers).
- Events are non-causal between publishes (independent emissions, no order required).

**Properties:**

- No registration required. `POST /v1/producers` is not called. No `meta.producer`. No `meta` block at all on the wire.
- Broker performs no dedup. A publish-retry under stateless results in two persisted events; the consumer absorbs duplicates.
- Cheapest publish path; no broker-side state.

### 2.2 Monotonic

**Use when** the publish path is **reliable / synchronous** and the producer trusts its own counter. The producer can persist `last_sequence` reliably across restarts (e.g., in a local DB, transactional with the business state).

**Properties:**

- One-time `POST /v1/producers { "mode": "monotonic", "client_agent": "<agent>" }` → broker mints its `id`.
- Per publish: `meta = { version, producer, sequence }`. The producer assigns `sequence` strictly increasing per `(producer, topic)`; gaps are allowed.
- Broker check: `meta.sequence > event_broker_producer_sequence.last_sequence` → accept and advance; duplicates (`meta.sequence <= last_sequence`) -> `200 OK`, status only.
- **Recovery on error**: `GET /v1/producers/{producer_id}/cursors` → reconcile local view → resume.
- Cheaper than chained: no `meta.previous` field; broker check is one comparison.

### 2.3 Chained

**Use when** the publish path is **async / unreliable / windowed** AND the producer needs the broker to detect unintended gaps.

**Properties:**

- One-time `POST /v1/producers { "mode": "chained", "client_agent": "<agent>" }` → broker mints its `id`.
- Per publish: `meta = { version, producer, previous, sequence }`. `meta.previous` is the broker's expected `last_sequence` at processing time (i.e., the prior accepted event's `sequence` on this `(producer, topic)`) - **not** "sequence minus one."
- Broker check, over the chain per `(producer, topic)`:
  - **Advance**: `meta.previous == last_sequence` AND `meta.sequence > last_sequence` -> accept and advance -> `202 Accepted`. Gaps between sequences are accepted.
  - **Idempotent duplicate** (lost-ack retry of the current head): `meta.sequence == last_sequence` -> `200 OK` (no body), state unchanged.
  - **Everything else** - a stale/behind sequence (below the head) or a broken link -> `412 SequenceViolation` carrying the broker's known `last_sequence`; the producer must re-read its cursor (`GET /v1/producers/{id}/cursors`) and resume.
- **Bootstrap**: the first accepted publish for a `(producer, topic)` (no stored row) creates the row and takes its numbers: any `meta.previous` is accepted and `last_sequence` is seeded to the event's `sequence`; the conventional first step is `meta.previous = 0, meta.sequence = 1`.

### 2.4 Rule of Thumb

| Need | Mode |
|---|---|
| Consumer is idempotent; no broker dedup needed | **Stateless** |
| Synchronous publish, trust my counter; broker doesn't need to detect gaps for me | **Monotonic** |
| Async / unreliable hops; broker must detect unintended gaps and tell me where I stalled | **Chained** |
| Bulk backfill or replay; mass writes, order across the job not needed | **Stateless**, or a fresh producer id per job; consumers must be idempotent |

### 2.5 Producer Partitions

A producer without partitions uses one producer id for all its topics. A partitioned producer - one whose own work is split into partitions that number their events independently, such as the outbox partitions of the SDK's outbox producer (`TxProducerSetup`) - registers one producer id per producer partition, so each id has exactly one sequence space. One id still serves every topic its producer partition publishes to.

The rule is required. A sequence space shared across producer partitions interleaves on a topic's chain: producer partition 3 sends `sequence = 7` after producer partition 9 sent `sequence = 40` on the same topic. Chained mode answers `412`; monotonic mode treats `7` as a duplicate, answers `200 OK` and drops the event silently. The broker cannot tell such an interleave from a retry.

## 3. Wire Shapes (`meta` block)

The `meta` block lives on the event (`gts.cf.core.events.event.v1~.schema.json`) and is marked `writeOnly` (publish-only). It is **optional**; absence = stateless. The broker strips `meta` from consumer-visible reads regardless of mode.

```jsonc
// Chained
"meta": { "version": 1, "producer": "<uuid>", "previous": 7, "sequence": 8 }

// Monotonic
"meta": { "version": 1, "producer": "<uuid>", "sequence": 8 }

// Stateless
// (meta omitted entirely; no producer on the wire)
```

Bootstrap (first accepted publish for a chained `(producer, topic)`; the conventional numbers, any `previous` is accepted):

```jsonc
"meta": { "version": 1, "producer": "<uuid>", "previous": 0, "sequence": 1 }
```

## 4. Actor Flows (CDSL)

### 4.1 Producer Registration

```python
# Producer fleet startup, single coordinator role (DB lock / leader election)
resp = http.POST("/v1/producers", json={
    "mode":         "chained",
    "client_agent": "myservice/1.0.0 myeventlib/2.0.0",
})
# 201 Created
# Location: /v1/producers/<uuid>
# body: { "id": "<uuid>", "mode": "chained", "client_agent": "<echoed>" }
# 403 TenantIdNotAuthorized - the caller may not produce in its own tenant (asked after the 400s)

producer_id = resp.json["id"]
distribute_to_fleet(producer_id)  # write to DB, ConfigMap, env var, secret store, etc.
```

Both `mode` and `client_agent` are required. `client_agent` is an informational diagnostic hint (RFC 9110 User-Agent grammar; ASCII; 1–256 bytes) — persisted on the producer row, surfaced in logs and metrics, immutable. Validation failure surfaces as the canonical RFC 9457 `400` problem type. The HTTP `User-Agent` request header is captured in access logs independently and is NOT a fallback. See §7 (Hard-Error Catalog).

Re-registration: any subsequent `POST /v1/producers` from the same principal mints a fresh producer id (broker does NOT reuse). Old producer id ages out via the producer-registration TTL Reaper (not yet implemented, tracked in #5651; see §4.7).

### 4.2 Chained Mode Publish

```python
# Producer side — publish a window of events through an unreliable / async path
def publish_chained_window(events, last_acked_sequence):
    seq = last_acked_sequence
    for e in events:
        prev = seq
        seq  = prev + 1
        outbox.enqueue(Event(
            id=uuid4(), type="...", topic=T,
            subject_tenant=current_tenant, source="...",
            subject="...", subject_type="...", occurred_at=now(),
            data=payload,
            meta={ "version": 1, "producer": P, "previous": prev, "sequence": seq },
        ))
    return seq  # the last sequence the producer attempted

# Ack-polling loop (runs independently of publish)
async def chained_ack_poll(producer_id):
    while True:
        resp = await http.GET(f"/v1/producers/{producer_id}/cursors")
        # resp = {id, client_agent, topics: [{topic, last_sequence}]}
        update_local_view(resp["topics"])
        await sleep(POLL_INTERVAL)
        # If last_sequence has not advanced past the producer's window end,
        # re-publish from the broker's last_sequence + 1.

# Broker side - one transaction per event; the head write is a compare-and-set,
# and an attempt whose compare-and-set changes nothing (another writer moved the
# head after this attempt read it) rolls back and runs again (bounded).
loop:
    BEGIN:
        row = SELECT event_broker_producer_sequence WHERE (producer_id, topic) = (meta.producer, topic)

        if row is None:
            # First accepted publish for this chain: takes its numbers, seeds last_sequence.
            outbox.enqueue(event)
            INSERT event_broker_producer_sequence(producer_id, topic, last_sequence=meta.sequence)
              # a concurrent first insert wins on the primary key -> ROLLBACK, retry
            UPDATE event_broker_producer SET last_seen_at=now() WHERE id=meta.producer  # not yet implemented, tracked in #5651
            COMMIT
            return 202_Accepted

        last = row.last_sequence
        if meta.previous == last and meta.sequence > last:
            outbox.enqueue(event)
            UPDATE event_broker_producer_sequence SET last_sequence=meta.sequence
             WHERE (producer_id, topic) = (meta.producer, topic)
               AND last_sequence = last
              # 0 rows changed -> ROLLBACK (the outbox row with it), retry
            UPDATE event_broker_producer SET last_seen_at=now() WHERE id=meta.producer  # not yet implemented, tracked in #5651
            COMMIT
            return 202_Accepted
        elif meta.sequence == last:
            return 200_OK   # idempotent retry of the current head; no body, state unchanged
        else:
            # stale/behind sequence or broken link - producer re-reads its cursor
            return 412_SequenceViolation(index=0, producer=meta.producer,
                                         topic=topic, last_sequence=last)
# Database contention (deadlock, serialization failure, SQLite busy) is retried
# by the same loop; exhausting it answers 503.
```

The head write is a compare-and-set against the head the attempt read. When it changes nothing - another writer moved the head first, or won the first insert on the primary key - the attempt rolls back, the outbox row with it, and runs again from the head read, answering duplicate, `412` or accept against the new head. Database contention (deadlock, serialization failure, `SQLite` busy) is retried the same way. The retry is bounded; exhausting it answers `503`.

### 4.3 Monotonic Mode Publish

```python
# Producer side — synchronous publish; producer trusts its own counter
def publish_monotonic(event_data, next_sequence):
    resp = http.POST("/v1/events", json={
        "id": uuid4(), "type": "...",
        "subject_tenant": current_tenant, "source": "...",
        "subject": "...", "subject_type": "...", "occurred_at": now(),
        "data": event_data,
        "meta": { "version": 1, "producer": P, "sequence": next_sequence },
    })
    if resp.status_code == 200:           # duplicate; status only
        return
    elif resp.status_code in (201, 202):  # new; status only
        persist_local_last_sequence(next_sequence)
        return
    else:                                  # any error
        cursors = http.GET(f"/v1/producers/{P}/cursors")
        reconcile_local_state(cursors)
        raise PublishError(...)            # caller decides retry policy

# Broker side
row = state["event_broker_producer_sequence"].get((meta.producer, topic))

if row is None or meta.sequence > row.last_sequence:   # first accepted publish takes its numbers
    BEGIN:
        outbox.enqueue(event)
        UPSERT event_broker_producer_sequence(producer_id, topic, last_sequence=meta.sequence)
        UPDATE event_broker_producer SET last_seen_at=now() WHERE id=meta.producer  # not yet implemented, tracked in #5651
    COMMIT
    return 202_Accepted
else:
    touch event_broker_producer.last_seen_at      # a duplicate also counts as activity; not yet implemented, tracked in #5651
    return 200_OK                                 # duplicate; status only
```

### 4.4 Stateless Mode Publish

```python
# Producer side — no registration, no meta
http.POST("/v1/events", json={
    "id": uuid4(), "type": "...",
    "subject_tenant": current_tenant, "source": "...",
    "subject": "...", "subject_type": "...", "occurred_at": now(),
    "data": event_data,
    # meta omitted entirely
})

# Broker side - no state lookup, no producer resolution
BEGIN:
    outbox.enqueue(event)
COMMIT
return 202_Accepted

# Two publish attempts that include the same event.id under stateless
# yield TWO persisted events (different event-broker assigned `sequence`s).
# Consumer must be idempotent on event.id or content semantics.
```

### 4.5 Desync Recovery (Restart / DB Restore)

Scenario: producer's local `last_sequence` view is no longer trustworthy (process restarted without persistent state, local DB restored from older backup, suspected divergence).

```python
async def desync_recover(producer_id):
    resp = await http.GET(f"/v1/producers/{producer_id}/cursors")
    # 200 OK: {id, client_agent, topics: [{topic, last_sequence}]}
    # 403 TenantIdNotAuthorized - the caller may not produce in the producer's tenant (after the 404)
    # 403 ProducerNotOwned - calling with a non-owning principal
    # 404 ProducerNotFound - producer aged out by TTL (not yet implemented, tracked in #5651) or never existed

    for t in resp["topics"]:
        local_state[t["topic"]] = t["last_sequence"]
    # Resume publishing from local_state values
```

**Edge case: producer-ahead-of-broker.** If the producer's locally-tracked `last_sequence` is HIGHER than the broker's known `last_sequence` (e.g., broker DB restored from older backup, or a `:reset` the producer did not observe):

- The producer SHOULD log an operator-facing warning. The local view is more advanced than the broker's; either the broker lost state or the producer has stale-but-untrusted local state.
- **Default**: register a fresh producer id and start a new chain. The old producer id ages out per TTL (not yet implemented, tracked in #5651).
- **Alternative**: if the operator confirms the broker's view is authoritative (e.g., disaster-recovery scenario where the older backup is the intended state), rewind the producer's local cursor to the broker's view. Chain continuity is broken; reset semantics apply.

### 4.6 Chain Reset (Operator-Driven)

Scenario: producer's fleet is alive and well, but the chain state needs to be cleared (testing, debugging, manual recovery). The producer id is preserved; the fleet does NOT redistribute a new id.

```python
# Operator (or owner-principal automation)
resp = http.POST(f"/v1/producers/{producer_id}:reset",
                 json={"topic": T})  # body optional; absent = reset all topics of the producer
# 200 OK, no body
# 403 TenantIdNotAuthorized - the caller may not produce in the producer's tenant (after the 404)
# 403 ProducerNotOwned - non-owning principal
# 404 ProducerNotFound

# After reset, the next accepted publish for the affected (producer, topic)
# creates the row and takes its numbers, conventionally:
#   meta = { version: 1, producer: P, previous: 0, sequence: 1 }
```

Audit record: a successful reset emits one `kind = "producer.chain_reset"` record on the `event_broker.events` tracing target, with `actor_subject_id`, `actor_subject_type`, `actor_tenant_id`, `producer_id`, `scope` (`all` or `topic`) and `topic` (the topic id, or `*` for all). A failed reset emits none.

### 4.7 Producer Registration TTL (Natural Reset)

Not yet implemented; tracked in #5651.

Producer rows track `event_broker_producer.last_seen_at`, updated with every publish of the producer id, on any topic. The Reaper purges rows older than the platform-wide producer-registration TTL (default `P30D`).

```python
# Reaper sweep (broker-internal)
async def reap_idle_producers():
    cutoff = now() - PRODUCER_TTL
    for row in event_broker_producer.find(last_seen_at__lt=cutoff):
        BEGIN:
            DELETE FROM event_broker_producer_sequence WHERE producer_id = row.id
            DELETE FROM event_broker_producer          WHERE id = row.id
        COMMIT
        log("reaped idle producer", producer_id=row.id, last_seen_at=row.last_seen_at)

# Producer-side: next publish after age-out
resp = http.POST("/v1/events", json={..., "meta": {"producer": P, ...}})
# 404 ProducerNotFound (names the producer resource)
# Producer re-registers, distributes new id, retires old (which is already gone).
```

A `(producer_id, topic)` state row lives as long as its producer registration and has no retention of its own: a quiet topic's row stays while the producer publishes to other topics, and the reap of the registration row deletes every state row of the same producer id in the same transaction.

## 5. Processes / Business Logic (CDSL)

### 5.1 Producer / Outbox Contract

The "exactly-once via idempotent producer" property is derived from a chain of guarantees:

1. **Producer business transaction → toolkit-db outbox**: the producer's business code writes both its domain state and the outbox row in one transaction. If the business txn rolls back, the outbox row is never persisted.
2. **toolkit-db outbox → SDK publish call**: the outbox pipeline reads pending rows in order and calls the SDK `publish` function. Network failures cause the SDK to retry the same outbox row.
3. **SDK publish call → broker ingest**: the SDK serializes the event with `meta.{producer, previous, sequence}` and POSTs to `/v1/events`. On any non-2xx, the SDK does not advance its outbox cursor.
4. **Broker ingest dedup → atomic enqueue + state update**: the broker checks the chain; if accepted, the ingest outbox enqueue, the `event_broker_producer_sequence.last_sequence` advance, and the `event_broker_producer.last_seen_at` touch (not yet implemented, tracked in #5651) happen in **one transaction**.
5. **Ingest outbox -> storage backend**: every `append` carries a `Fence` - an opaque key ingest builds from the outbox identity and ingest partition, plus the message seq - and the backend stores each fence once ([feature 0007](0007-storage-backend-api.md) §2.2). A backend that declares `Dedup::AtLeastOnce` breaks this link: on it, exactly-once becomes at-least-once.

Failure modes and recovery:

| Failure point | What happens | Recovery |
|---|---|---|
| 1. Producer business txn / outbox enqueue split | Single transaction; rolls back together; no outbox row, no event | Producer retries (business txn re-runs) |
| 2. Outbox → ingest network failure | SDK times out; toolkit-db outbox keeps the row pending; retry on next sweep | Broker dedups via chain check on the next attempt (200 OK if first attempt had succeeded) |
| 3. Ingest crash between enqueue and state update | Single transaction; rolls back; no outbox row visible, no state advance | SDK times out (or sees 5xx); retries; broker re-applies |
| 4. Producer restart with in-flight outbox rows | Outbox pipeline resumes from its cursor; sends pending events with original `(producer, previous, sequence)` | Broker dedups duplicates (200 OK, status only); chain continues from where it left off |

The producer outbox considers an event "delivered" when the broker returns `201 Created`, `202 Accepted` or `200 OK` (the latter for an idempotent duplicate, carrying no body). The `202` does NOT wait for the backend append - that's the broker-side ingest outbox's job.

**Publish is asynchronous by default.** Ingest durably persists the event to its own store, acks the producer `202 Accepted`, then delivers to the storage backend out of band. Synchronous persistence - holding the response until the backend confirms the event is stored - is requested with the standard `Prefer: wait=N` header (RFC 7240; `N` in seconds, capped by broker config). Ingest mints a trace internally (a UUID, never on the wire), subscribes to it and enqueues under it in one transaction, then waits up to `N`: every event stored -> `201 Created`; `N` elapsed first -> `202 Accepted` (the events stay enqueued and are stored later); every event a duplicate -> `200 OK`. `Prefer: respond-async` names the default (async) behaviour and is accepted as a no-op (still `202`).

### 5.2 Batch Publish

`POST /v1/events:batch` targets one topic and carries events of any producer ids, and stateless events, in one request; a batch whose events resolve to more than one topic is rejected with `400 MixedTopics`. Each event's `meta` passes mode-shape enforcement on its own; the broker then splits the chained and monotonic events into runs, one per `(producer, topic)`, each keeping request order. Stateless events belong to no run; a single-event publish is a run of one.

```python
# Broker side - one batch, all-or-nothing
if not batch:
    return 400_EmptyBatch                                         # R1
if (i := first_repeated_event_id(batch)) is not None:
    return 400_DuplicateEventId(index=i)                          # R13
runs = split_runs(batch)        # {(producer, topic): [(index, event), ...]} in request order
for run in runs:                # R3: in-run shape, before any chain state is read
    if (i := first_malformed(run)) is not None:
        return 400_MalformedRun(index=i)
enqueue = [e for e in batch if e.meta is None]                     # stateless
for (pid, topic), run in runs.items():
    last = state["event_broker_producer_sequence"].get((pid, topic)) # None -> first event takes its numbers
    fresh = new_events(run, last, mode_of(pid))                    # R4 / R5; None = violation
    if fresh is None:
        return 412_SequenceViolation(index=run[0].index, producer=pid,
                                     topic=topic, last_sequence=last)   # nothing enqueued
    enqueue += fresh            # duplicates skipped
if not enqueue:
    touch event_broker_producer.last_seen_at       # not yet implemented, tracked in #5651
    return 200_OK               # every event a duplicate; status only
BEGIN: enqueue all, advance each run's row, touch event_broker_producer.last_seen_at (not yet implemented, tracked in #5651); COMMIT
return 202_Accepted             # or 201 / 202 under Prefer: wait=N
```

Rules:

- **R1** - empty batch -> `400 empty_batch`.
- **R3** - in-run shape, checked first: in a chained run every event has `sequence > previous`, and every event after the first has `previous` equal to the prior event's `sequence`; a monotonic run's sequences strictly increase. Violation -> `400 malformed_run`, naming the event at `events[<index>].meta`.
- **R4 (chained run vs `last`)** - advances if the first event's `previous == last`; the whole run is a duplicate if its last event's `sequence == last`; if an event `e[k]` has `sequence == last`, events through `e[k]` are a duplicate prefix and the rest advances; anything else -> `412`.
- **R5 (monotonic run vs `last`)** - the leading events with `sequence <= last` are a duplicate prefix; the rest exceeds `last` and advances.
- **R13** - an `event.id` repeated within the batch -> `400 duplicate_event_id`, naming the event at `events[<index>].id`.
- **Outcome** - the first violation rejects the whole batch with `412`, the canonical error of DESIGN.md §3.3 "Error Response Format": its `sequence_mismatch` violation's `description` names `index`, `producer`, `topic` and `last_sequence` as `key=value` text, not as structured fields; nothing is enqueued. Duplicates are skipped and the rest is enqueued; a batch of only duplicates is answered `200 OK`. Runs are checked independently, and the batch promises no order between runs beyond per-key order (ADR-0002).

## 6. States

`event_broker_producer[producer_id]` (not yet implemented, tracked in #5651):

| State | Meaning |
|---|---|
| Active | `last_seen_at` within the platform's producer-registration TTL window; producer in normal operation |
| Idle | `last_seen_at` approaching but not past the TTL window |
| Reaped | Row deleted by the Reaper; the producer id returns `404 ProducerNotFound` (naming the producer) on subsequent publish |

`event_broker_producer_sequence[(producer_id, topic)]`:

| State | Meaning |
|---|---|
| Absent | No event has been accepted for this pair yet, or `:reset` cleared the row. The next accepted publish creates the row and takes its numbers |
| Present | Row exists with `last_sequence = N`. Next chained event advances with `meta.previous = N` and `meta.sequence > N`, or is a duplicate with `meta.sequence = N`; next monotonic event advances with `meta.sequence > N`. The row lives as long as its `event_broker_producer` row and is reaped with it (not yet implemented, tracked in #5651) |

## 7. Hard-Error Catalog

A publish-path error about the stream names the targeted stream as its resource: `context.resource_type = "gts.cf.core.events.topic.v1~"`, `context.resource_name` = the resolved topic id. A request-level `400` (the batch shape: `empty_batch`, `duplicate_event_id`, `malformed_run`) names the request instead: `context.resource_type = "gts.cf.core.events.request.v1~"`. The specific fault lives in the `field_violations` / `violations` entry. Error bodies never echo submitted content - payloads or field values; identifiers the broker issued (a producer id, a resolved topic id) and request positions (an event `index`) may appear. See DESIGN.md §3.3 "Error Response Format" for the canonical category / `context` shape of each row.

| HTTP | Code | When |
|---|---|---|
| 400 | `InvalidBody` | Top-level forbidden field on publish (`producer`, `previous`, `partition`, `sequence`, `sequence_time`, `created_at`), or any other key the event does not declare; the `detail` names the field |
| 400 | `InvalidMode` | `POST /v1/producers` with mode other than `chained` / `monotonic` |
| 400 | `ChainModeFieldsMissing` | Chained-mode publish missing `meta.previous` or `meta.sequence` |
| 400 | `MonotonicModeFieldsViolation` | Monotonic-mode publish with forbidden `meta.previous` or missing `meta.sequence` |
| 400 | `MetaWithoutProducerId` | `meta` has `previous` / `sequence` but no `producer` |
| 404 | `ProducerNotFound` | `meta.producer` not in registry (or aged out by TTL, not yet implemented, tracked in #5651); names the producer resource, not the topic |
| 400 | `UnknownMetaVersion` | `meta.version > current_supported` |
| 400 | `InvalidEventFieldEncoding` | Non-ASCII bytes in any event field |
| 400 | `EventFieldTooLong` | Event string field exceeds length cap |
| 400 | `EmptyBatch` (reason `empty_batch`) | `POST /v1/events:batch` with no events (§5.2 R1) |
| 400 | `MalformedRun` (reason `malformed_run`) | A batch run's events do not link (chained) or strictly increase (monotonic); names the event at `events[<index>].meta` (§5.2 R3) |
| 400 | `DuplicateEventId` (reason `duplicate_event_id`) | An `event.id` repeated within one batch; names the event at `events[<index>].id` (§5.2 R13) |
| 400 | `MixedTopics` | `POST /v1/events:batch` whose event types resolve to more than one topic (§5.2) |
| 400 | `InvalidTenant` | The event's `subject_tenant` is the nil UUID; refused before any authorization |
| 403 | `ProducerNotOwned` | Cross-principal use of a producer: cursor read, reset and publish (not yet implemented on publish) |
| 403 | `TenantIdNotAuthorized` | The caller may not reach the event's `subject_tenant` (the tenant check denied) and no barrier right admits it (`produce_ignore_barrier` denied); or, on producer register, cursor read and reset, the tenant check (`produce` at the caller's tenant for register, at the producer's tenant for the cursor read and reset) is denied |
| 403 | `NotAuthorizedToProduce` | The caller's own tenant lacks `produce` on the event type (the type check denied) |
| 404 | `ProducerNotFound` | `GET /v1/producers/{id}/cursors` or `POST :reset` for an unknown producer id |
| 412 | `SequenceViolation` | Chained mode: a run neither advances nor duplicates the chain head (a stale/behind sequence or a broken link); the `sequence_mismatch` violation's `description` names `index`, `producer`, `topic` and `last_sequence` as `key=value` text (`last_sequence` is the broker's known head) |
| 422 | `SchemaViolation` | Event `data` does not satisfy the event type's `data_schema`; `(payload)`/`schema_validation` field violation |

## 8. Definitions of Done

### Idempotent Producer Contract

- [ ] `p1` - **ID**: `cpt-cf-evbk-dod-idempotent-producers`

- `event_broker_producer` and `event_broker_producer_sequence` tables created per `migration.sql`.
- `POST /v1/producers` mints a producer `id`, stores `mode` + `owner_id` + `last_seen_at` (not yet implemented, tracked in #5651).
- `POST /v1/events` and `POST /v1/events:batch` enforce mode-shape rules per the registered mode; reject mode mismatches with the documented `400` codes; reject chain mismatches with `412 SequenceViolation`.
- `GET /v1/producers/{producer_id}/cursors` returns per-topic `last_sequence` (`{id, client_agent, topics: [{topic, last_sequence}]}`); principal-bound.
- `POST /v1/producers/{producer_id}:reset` clears state rows (full, or one topic with `{ "topic": "..." }`); emits audit record; principal-bound.
- `POST /v1/events:batch` applies the run rules of §5.2, all-or-nothing.
- `Prefer: wait=N` answers `201` / `202` / `200` per §5.1.
- Reaper deletes stale `event_broker_producer` rows (per platform-wide producer-registration TTL) together with their state rows (not yet implemented, tracked in #5651).
- Ingest performs the outbox-enqueue + state-update + `event_broker_producer.last_seen_at` touch (not yet implemented, tracked in #5651) in one transaction.
- Producer SDK declares mode at startup, registers one producer id per producer partition, sends `meta` per the registered mode.
- Metrics: `evbk_producer_sequence_violation_total`, `evbk_producer_duplicate_total`, `evbk_producer_state_rows`, `evbk_producer_rows`, `evbk_producer_reaper_deleted_total`.

## 9. Acceptance Criteria

- **AC-1**: A chained producer publishes `(previous=0, sequence=1)` then `(previous=1, sequence=2)`; both land; `event_broker_producer_sequence.last_sequence = 2`.
- **AC-2**: A chained producer re-publishes `(previous=1, sequence=2)` (its current head) after a transport timeout; broker returns `200 OK` with no body; no duplicate in the log.
- **AC-3**: A chained producer publishes `(previous=5, sequence=6)` when `last_sequence = 4`; broker returns `412 SequenceViolation` carrying `last_sequence=4`; no row mutation.
- **AC-4**: A monotonic producer publishes `sequence=10` then `sequence=20`; both land; `last_sequence = 20`.
- **AC-5**: A stateless producer publishes 1000 events with no `meta`; all 1000 are persisted distinctly; `event_broker_producer_sequence` has no rows for the principal.
- **AC-6**: One producer id publishes to topics A and B; their chains advance independently, and `GET /cursors` lists both; while the producer keeps publishing to A, B's state row is kept however long B stays quiet.
- **AC-7**: A producer remains idle past the producer-registration TTL; Reaper deletes `event_broker_producer`; the next publish from the producer's fleet using the old `meta.producer` returns `404 ProducerNotFound` (not yet implemented, tracked in #5651).
- **AC-8**: Operator calls `POST /v1/producers/{id}:reset` (full scope); state rows deleted; audit record created; next chained publish with `meta.previous=0` accepted.
- **AC-9**: Operator calls `POST /v1/producers/{id}:reset { "topic": T }`; only the `(producer_id, T)` state row is deleted; the producer's other topic rows untouched.
- **AC-10**: Principal A registers a producer; principal B publishes with A's `meta.producer` → `403 ProducerNotOwned` (not yet implemented on publish).
- **AC-11**: Producer publishes with `meta.version` greater than broker's supported → `400 UnknownMetaVersion`.
- **AC-12**: Producer publishes with `meta` containing `sequence` but no `producer` → `400 MetaWithoutProducerId`.
- **AC-13**: A batch on topic A carries a chained run for `(P, A)` that advances and a chained run for `(Q, A)` that neither advances nor resends Q's head (`last_sequence = 7`: its first `previous` is not 7 and none of its events has `sequence = 7`); broker returns the canonical `412` (DESIGN.md §3.3 "Error Response Format") whose `sequence_mismatch` violation's `description` names `index` (the Q run's first event), `producer=Q`, `topic=A` and `last_sequence=7` as `key=value` text; nothing from the batch is enqueued.
- **AC-14**: A chained producer at `last_sequence = 10` resends the batch `[9->10, 10->11, 11->12]`; the first event is a duplicate prefix, the rest advances; `last_sequence = 12`.
- **AC-15**: A batch in which every event is a duplicate is answered `200 OK`; a batch with no events is answered `400 empty_batch`; a batch repeating an `event.id` is answered `400 duplicate_event_id` naming the repeat at `events[<index>].id`.
- **AC-16**: A publish with `Prefer: wait=5` is answered `201 Created` once the backend stores its events, or `202 Accepted` if 5 seconds pass first.

## 10. Unit Test Plan

- **Mode-shape matrix**: chained / monotonic / stateless × valid / missing-required / forbidden-present / wrong-mode-for-registered-id → each cell produces the documented outcome.
- **Chain check**: parameterize over (`event_broker_producer_sequence` row state × incoming `meta.previous` × incoming `meta.sequence`) → expected (accept / duplicate / chain-broken, row delta); an absent row accepts any first numbers; an advance across a gap is accepted.
- **Batch runs**: batches of one topic mixing producer ids and stateless events → split into runs per `(producer, topic)` in request order; each of R1, R3, R4, R5, R13 produces its documented outcome; a violation leaves nothing enqueued.
- **Monotonic gap acceptance**: `last_sequence = 10`, incoming `sequence = 15` → accepted; rows `11–14` are never delivered.
- **Stateless skip**: event with no `meta` → broker does not touch `event_broker_producer_sequence`.
- **Atomicity**: simulated ingest crash between outbox enqueue and `event_broker_producer_sequence` update → no half-state after recovery.
- **Principal binding**: cross-principal cursor read / reset / publish → `403 ProducerNotOwned` (not yet implemented on publish).
- **TTL Reaper**: producer-row TTL elapses → row deleted on next sweep; cascade purge of orphaned state rows (not yet implemented, tracked in #5651).
- **`meta.version` accept / reject**: `version <= supported` accepted; `version > supported` → `400 UnknownMetaVersion`.
- **Event field encoding**: non-ASCII bytes in any event field → `400 InvalidEventFieldEncoding`.
- **Reset audit**: every successful reset emits an audit record.

## 11. E2E Test Plan

- **E1 - Chained happy path**: producer fleet registers; publishes a chain of 100 events; consumer receives all in order; `last_sequence = 100`; producer-row `last_seen_at` advances (not yet implemented, tracked in #5651).
- **E2 - Retry after timeout**: producer publishes event N; simulated transport timeout; the caller re-publishes the same event (same `id`); consumer sees event N exactly once; broker returns `200 OK` on the re-publish.
- **E3 — Chain break recovery**: producer publishes `(previous=0, sequence=1)`, then `(previous=99, sequence=100)` → `412 SequenceViolation` carrying `last_sequence=1`; producer calls `GET /cursors`, observes `last_sequence=1`, corrects to `(previous=1, sequence=2)`, retries → accepted.
- **E4 — Monotonic recovery**: monotonic producer's local DB is restored to a prior backup; producer calls `GET /cursors`, sees `last_sequence=N` higher than its local view; operator confirms broker is authoritative; producer rewinds local cursor to `N+1` and resumes.
- **E5 — Async windowed publish (chained)**: producer fires 1000 events into an async / lossy channel; ack-poll loop calls `GET /cursors` every 5s; on detecting stalled cursor, re-publishes from stall point; eventually all 1000 land; `last_sequence = 1000`.
- **E6 - Multi-topic producer id**: one chained producer id publishes chains to two topics; each topic's chain advances independently; `GET /cursors` returns both topics; a `412` on one topic leaves the other unaffected.
- **E7 - Producer-registration Reaper (TTL)**: configure producer-registration TTL = `PT10S`; chained producer publishes one event; waits 15s; next publish with same `meta.producer` -> `404 ProducerNotFound`; producer re-registers, distributes new id, resumes (not yet implemented, tracked in #5651).
- **E8 — Operator reset (full)**: operator calls `POST /v1/producers/{id}:reset`; verifies all state rows gone; producer's next chained publish with `meta.previous=0` is accepted; audit record present.
- **E9 - Operator reset (scoped)**: operator calls reset with `{topic}`; only that topic's row deleted; chains on the producer's other topics continue normally.
- **E10 - Cross-principal rejection**: principal B attempts cursor read / reset / publish on principal A's producer → `403 ProducerNotOwned` for all three (not yet implemented on publish).
- **E11 — Stateless duplicate admission**: stateless producer publishes the same `event.id` payload twice (no `meta`); both land; consumer absorbs duplicates by `event.id`.
- **E12 - Tenant authz**: producer publishes with `subject_tenant` outside its principal's grant → `403 TenantIdNotAuthorized` (platform resolver decision); producer with grant → accepted; a nil `subject_tenant` gets `400 InvalidTenant` before any authorization; a self-managed tenant below the caller is accepted only with `produce_ignore_barrier` on the event type.

## 12. Traceability

- **PRD**: [PRD.md](../PRD.md)
  - `cpt-cf-evbk-fr-producer-modes`
  - `cpt-cf-evbk-fr-publish-single`
  - `cpt-cf-evbk-fr-publish-batch`
- **ADRs**:
  - [`0002-partition-selection`](../ADR/0002-partition-selection.md)
  - [`0003-event-schema`](../ADR/0003-event-schema.md)
  - [`0004-idempotent-producer-protocol`](../ADR/0004-idempotent-producer-protocol.md)
- **DESIGN**: [DESIGN.md](../DESIGN.md)
  - §3.1 Domain Model
  - §3.2 Producer Modes (shrunk to summary + link to this feature doc)
  - §3.7 Two Sequences
  - §3.7 Database schemas - `event_broker_producer`, `event_broker_producer_sequence` rows
- **Schemas**:
  - [`schemas/gts.cf.core.events.event.v1~.schema.json`](../schemas/gts.cf.core.events.event.v1~.schema.json) — publish input
  - [`schemas/gts.cf.core.events.event.v1~.schema.json`](../schemas/gts.cf.core.events.event.v1~.schema.json) — single canonical event schema; read responses surface `readOnly` `partition`/`sequence`/`sequence_time` and strip `writeOnly` `meta`
