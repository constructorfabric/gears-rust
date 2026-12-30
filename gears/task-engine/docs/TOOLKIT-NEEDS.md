# What the Task Engine Needs from the ToolKit (p1)

This page lists what the p1 scope of the Task Engine ([PRD](PRD.md), [DESIGN](DESIGN.md), [DECOMPOSITION](DECOMPOSITION.md)) needs from `toolkit`, `toolkit-db` and `toolkit-taskward`. Later phases are not covered.

State of the list: 2026-12-24. The issue states were read on that day.

## Summary

| # | Need | Crate | Issue | State | Blocks p1 |
|---|---|---|---|---|---|
| 1 | Secure claim, part A: claim a bounded batch of due rows | `toolkit-db` | [#5477](https://github.com/constructorfabric/gears-rust/issues/5477) | Open | No, see below |
| 2 | Secure claim, part B: ordered queue claim with hard limits | `toolkit-db` | [#5478](https://github.com/constructorfabric/gears-rust/issues/5478) | Open | No, see below |
| 3 | Guarded counters | `toolkit-db` | [#5483](https://github.com/constructorfabric/gears-rust/issues/5483) | Open | No, see below |
| 4 | Leases with fencing tokens | `toolkit-db` | [#5479](https://github.com/constructorfabric/gears-rust/issues/5479) | Open | No, see below |
| 5 | Shared idempotency keys | `toolkit-db`, `toolkit-http` | [#5480](https://github.com/constructorfabric/gears-rust/issues/5480) | Open | No, see below |
| 6 | Payload column type with compression | `toolkit-db` | [#5486](https://github.com/constructorfabric/gears-rust/issues/5486) | Open | No, see below |
| 7 | Partitioned retention, fixed partition ring | `toolkit-db` | [#5481](https://github.com/constructorfabric/gears-rust/issues/5481) | Open | No, see below |
| 8 | Sharded background ownership | `toolkit-taskward` | [#5482](https://github.com/constructorfabric/gears-rust/issues/5482) | Open | No, see below |
| 9 | Database clock | `toolkit-db` | none yet | Worked around in the gear | Nothing in phase 1; a helper would make the gear's own read unnecessary |
| 10 | Dialect-aware index helper, public | `toolkit-db` | none yet | Private to the outbox | No |
| 11 | Reuse of authorization decisions | `toolkit` (authorization client) | none yet | Not found | No; needed for the p2 scale (1,000,000 clients) |
| 12 | Consumed clients before `init` ends | `toolkit` | none | Solved: the Types Registry client is there before `init`, the engine looks the others up later | No |
| 13 | Lock and statement timeout per transaction | `toolkit-db` | none yet | Missing | No; the engine bounds its background steps itself, less exactly |
| 14 | A lifecycle entry that can fail the start | `toolkit` | none yet | Missing | No; the node reports not ready instead |
| 15 | Contention retry for a gear with a domain error type, and the SQLite begin mode | `toolkit-db` | none yet | Worked around in the gear, in part | No; on SQLite the retries can be used up |

**"No, see below"** means: the engine has its own implementation of the logic today, behind its repository traits, so p1 can be built and tested without the primitive. The DESIGN still names the ToolKit primitive as the owner. For each of items 1 to 8 one of two things must happen before p1 is declared done:

- the primitive lands and the engine moves to it, or
- the DESIGN and the ADR that name it are changed to say that the engine owns the logic.

[ADR-0008](ADR/0008-atomic-claim-strategy.md) stays `proposed` until this is decided for items 1 to 3.

## Already tracked

### 1 and 2. Secure claim

- **What**: one primitive that runs the claim protocol of ADR-0008: plain scoped candidate reads, reservation of counter rows in a fixed order, guarded take, settle, commit, at `READ COMMITTED` on every backend, with contention retry. Part A claims due rows (timers, scans); part B claims in queue order inside concurrency limits.
- **Why**: no double claim and no deadlock on PostgreSQL, MySQL/MariaDB and SQLite, with every read and write carrying the caller's `AccessScope`. The same logic is needed by Durable Execution and exists a third time, privately, in the outbox (`outbox/dialect.rs`).
- **In the engine today**: `infra/storage/claim_store.rs` and `infra/storage/timers.rs`.
- **Used by**: atomic claim, timers. [ADR-0020](ADR/0020-idle-claim-scalability.md) adds one candidate stream per claim key and an insert into `te_set_claims` inside the take step; part B must allow both.

### 3. Guarded counters

- **What**: counters with a hard limit, changed in the transaction of the row they count, with hot-row sharding and a reconciliation that is safe while writers run.
- **In the engine today**: `infra/storage/counters.rs`.
- **Used by**: queue depth at creation, concurrency slots at claim, reconciliation.

### 4. Leases with fencing tokens

- **What**: a lease bound to its holder, with a random token and an epoch, checked by a guarded update on every write.
- **In the engine today**: the lease columns of `te_task_state` and the worker session row ([ADR-0011](ADR/0011-lease-fencing.md), [ADR-0017](ADR/0017-worker-session-leases.md)), in `claim_store.rs` and `work_store.rs`.

### 5. Shared idempotency keys

- **What**: a store for idempotency keys with a request fingerprint, and support in `OperationBuilder`.
- **In the engine today**: its own `te_dedup` table and replay logic.

### 6. Payload column type

- **What**: a column type that stores JSON compressed, with a codec byte in front, ready for encryption per tenant later.
- **In the engine today**: `infra/storage/payload.rs` ([ADR-0006](ADR/0006-blob-compression.md)).

### 7. Partitioned retention

- **What**: a fixed ring of partitions per history table, and a fast, fenced cleanup of one partition.
- **In the engine today**: `infra/storage/retention.rs`; the ring layout is created by the engine's migrations.

### 8. Sharded background ownership

- **What**: fixed background slots, one advisory lock per shard, automatic takeover when an instance leaves.
- **In the engine today**: `infra/leadership.rs`, on the distributed locks and the cache of the Cluster gear.
- **Also**: the engine runs its background loops itself. `toolkit-taskward` already gives pacing, wake-ups, back-off after failures and bounded shutdown; the engine should use it for its loops. That part needs no ToolKit change.

## New

### 9. Database clock

- **Problem**: the DESIGN writes every lease and deadline check with the database's `NOW()`. The code takes the time from the node (`OffsetDateTime::now_utc()`, 21 places outside tests). With several nodes, a clock that is off by a second on one node moves lease expiry, timer firing and the session scan by a second. The PRD asks for timers within 1 second.
- **Need**: one public helper in `toolkit-db` that gives the current database time as SQL for each dialect (the outbox has `db_now` privately, in `outbox/dead_letter.rs`), usable in guarded updates and in scans through `SecureConn`.
- **Alternative without a ToolKit change**: state a largest allowed clock skew between nodes in the DESIGN (for example 250 ms, with NTP) and widen the timer threshold by it. This is weaker.
- **What the gear does now**: each node reads the database clock at its start and every 30 s through a secure query with a dialect expression (`CURRENT_TIMESTAMP(6)` / `UTC_TIMESTAMP(6)`, `infra/storage/background_state.rs::database_now`) and corrects its own clock by the difference (`domain/clock.rs`, DESIGN §4.6 Time). All lease, deadline and timer times then come from one clock to within half a round trip. A `toolkit-db` helper for the database time as SQL would still be better: it would allow `NOW()` inside the guarded statements, with no window between two readings.

### 10. Dialect-aware index helper

- **Problem**: partial indexes need a second form on MySQL/MariaDB. `toolkit-db` has the helper for this (`plan_create_index` in `outbox/migrations.rs`), but it is private. The engine has its own copy in `infra/storage/migrations/schema.rs`.
- **Need**: make the helper public. A clean-up; it blocks nothing.

### 11. Reuse of authorization decisions

- **Problem**: [ADR-0020](ADR/0020-idle-claim-scalability.md) makes an idle claim a memory lookup. The authorization of the claim is then the largest cost left: about 17,000 PDP calls per second for one million workers that check in once a minute (the p2 scale). At the p1 scale of 10,000 clients it is about 2,000 per second at the default `Retry-After` of 5 s, which the PDP path carries today. No decision cache was found in the authorization client.
- **Need**: a bounded, short-lived cache of compiled access scopes in the authorization client, keyed by subject, tenant, token scopes, action and resource properties, with a configured lifetime and a way to turn it off.
- **In the engine until then**: the claim scope cache of ADR-0020 (`claim_scope_cache_secs`, default 30 s). It needs a security review in either place.
- **Blocks**: nothing in p1; `cpt-cf-task-engine-nfr-capacity-p2`.

### 12. Consumed clients are not available in `init`

- **Problem**: the framework wires `#[toolkit::consumes]` contracts after every gear's `init`. The one exception is the Types Registry client of a gear that publishes types, which it wires before `init`.
- **Need from the ToolKit**: none.
- **In the engine**: it takes the Types Registry in `init`. It looks up the policy decision point with every decision and the Cluster gear in its lifecycle entry, both after the wiring. So the out-of-process profile of DESIGN §3.8 needs no other gear in its process.

### 13. Lock and statement timeout per transaction

- **Problem**: `toolkit-db` sets no `lock_timeout` or `statement_timeout` (PostgreSQL) and no `innodb_lock_wait_timeout` or `max_execution_time` (MySQL/MariaDB) on its connections, and a gear cannot set one for a transaction without raw SQL. A statement that waits for a row lock waits as long as the lock is held. The engine cuts its background steps off after `background_step_timeout_ms` by dropping the call. That frees the round, but not the connection: the driver gives the connection back to the pool only when the database has answered the statement that was dropped.
- **Need**: a way to give one transaction (or one connection option set) a lock timeout and a statement timeout, per dialect, in `toolkit-db`.
- **What the gear does now**: it leaves a task alone for a growing time after a step on it was cut off, and starts no row step at all while 8 tasks wait after a cut-off (`domain/setbacks.rs`, DESIGN §4.6 Timer Wheel). This limits how fast hung statements can take connections; it is not a hard bound. The API calls of the engine have no limit of this kind at all.

### 14. A lifecycle entry that can fail the start

- **Problem**: an error returned by a `lifecycle(entry = ...)` function is only logged, with its last link, and the process keeps running. A gear whose background work cannot start (the Task Engine without an Event Broker in the process while `event_producer.enabled` is set) cannot stop the start of the process from there. It cannot check earlier either: the Event Broker registers its client in `register_rest`, after every `init` and `post_init`.
- **Need**: either a check that runs after the REST phase and whose error is fatal (a hook of the macro lifecycle before the entry is spawned; the `start` of a hand-written `RunnableCapability` already is fatal), or an order of registration in which a client is in the hub when the gears that depend on it run `post_init`.
- **What the gear does now**: it logs the whole error, and its readiness check (`task-engine-readiness`) answers `event_broker_missing`, so the node gets no traffic. A deployment that does not act on `/readyz` still has a node that refuses every change of a task.

### 15. Contention retry for a gear with a domain error type, and the SQLite begin mode

- **Problem**: `Db::transaction_with_retry` needs a function from the error of the gear to the `DbErr` inside it. A gear that follows the domain model rule has no `DbErr` in its error type, so it cannot use the retry. And `transaction_mode=immediate` for SQLite is a setting of the connection that a gear can neither read nor ask for in one transaction (`sqlite_begin_mode` is not public), so a gear cannot make sure that its write transactions take the write lock at `BEGIN`.
- **Need**: a retry that takes "is this error a contention?" as a function of the gear's own error (or a classified error kind that `transaction` hands back), with the backend known to it; and either a transaction option for `BEGIN IMMEDIATE` on SQLite or a public read of the configured mode, so that a gear can refuse to start without it.
- **What the gear does now**: it classifies the error where it is converted, with `toolkit_db::contention::is_retryable_contention` tried for all three backends because the backend is not known there, and runs its request transactions again itself (`domain/service/mod.rs`, `infra/storage/contention.rs`, DESIGN §3.7 Lock ordering, 'Safety net'). On SQLite without the immediate mode two writers can still meet inside a transaction, and waiting does not help a deferred transaction that already read.

## Not needed for p1

- **Durable timers in the ToolKit.** The engine's timers are rows in its own database, found by scans under the shard locks of item 8. They survive restarts. No ToolKit timer primitive is needed.
- **A change feed from the database** (`LISTEN/NOTIFY` or similar). The ready index of ADR-0020 refreshes by polling.
- **The Cluster gear.** p1 needs nothing new from it: its locks and cache share the background shards. Its cache with watches can feed the ready index later (the p2 ready-task cache); a counting semaphore, membership and a broadcast signal do not exist there and are not needed for p1.
