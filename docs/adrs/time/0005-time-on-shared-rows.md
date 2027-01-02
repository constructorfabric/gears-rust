---
description: "When workers decide that a shared database row has expired, the write and the check use the same 'now', bound into the SQL statement: Gears time by default, or the database clock when chosen. Every protected write checks a fence."
status: proposed
date: 2026-12-20
---

# ADR 0005: Time on shared database rows

**ID**: `cpt-time-adr-shared-rows`

> **Problem.** Several workers share database rows that expire: job claims,
> leases, heartbeats. If one worker writes a time with its clock and another
> checks it with a different clock, a live job can look dead. And even with
> perfect clocks, a slow worker can write after another worker took over its
> job.
>
> **Decision.** Put "now" into each SQL statement from one source: Gears time
> by default, or the database's own clock if chosen. Protect every write with a
> *fence*, so a worker that lost its job cannot write.

<!-- toc -->

- [The problem](#the-problem)
  - [Problem 1: two clocks in one comparison](#problem-1-two-clocks-in-one-comparison)
  - [Problem 2: the slow worker](#problem-2-the-slow-worker)
  - [Problem 3: tests must move this time too](#problem-3-tests-must-move-this-time-too)
- [What we need](#what-we-need)
- [Options](#options)
- [Decision](#decision)
  - [Two ways to put "now" into SQL](#two-ways-to-put-now-into-sql)
  - [Why Gears time is the default](#why-gears-time-is-the-default)
  - [The SQL helpers](#the-sql-helpers)
  - [Fences](#fences)
  - [The worker's own view of its lease](#the-workers-own-view-of-its-lease)
  - [Database differences](#database-differences)
- [Consequences](#consequences)
- [How we check it](#how-we-check-it)

<!-- tocstop -->

## The problem

### Problem 1: two clocks in one comparison

Worker A writes `last_progress_at = 10:00:00` using its clock. Watchdog B runs
`WHERE last_progress_at < now - 60 s` with its clock. If B's clock is a minute
ahead, B marks A's job as dead while A is still working. We found this bug in
the Mini Chat orphan watchdog.

People often ask: "Can we sync with the database?" No. The database reads the
clock of its own machine, and we cannot change that clock from our code or
tests. We can only choose **which value** goes into the SQL.

### Problem 2: the slow worker

Even with perfect clocks:

1. Worker A checks: "I still own this job."
2. A pauses for 40 seconds (garbage collection, a moved virtual machine).
3. The job expires. Worker B takes it.
4. A wakes up and writes its result over B's work.

No clock can prevent this. Only a check **inside the write itself** can.

### Problem 3: tests must move this time too

A test that moves Gears time one day ahead expects old jobs to expire. If the
SQL uses the database's own clock, the test cannot move it.

## What we need

- One source of "now" per comparison.
- A worker that lost its job can never overwrite the new owner's work.
- Tests can move this time.
- No extra network call per decision.
- Works on PostgreSQL, MySQL and SQLite.

## Options

- **A. Each worker's own computer clock, plus a safety margin.** The margin
  only moves the bug to a bigger clock difference. No help for problem 2.
- **B. The database clock inside the statement.** Exact, because one clock
  decides. But tests cannot move it.
- **C. Gears time, sent as a value in the statement** (chosen default). Tests
  can move it. Two Gears may differ by up to about 6 s.
- **D. A separate lock service (etcd).** A new critical system, and a second
  place for data that already lives in the database.

All options except A also need fences (problem 2).

## Decision

**C by default, B when you choose it, fences always.**

### Two ways to put "now" into SQL

```sql
-- B. The database clock decides. Exact, but cannot be moved by tests.
UPDATE turns SET last_progress_at = clock_timestamp() WHERE id = $1;
SELECT ... WHERE last_progress_at <= clock_timestamp() - INTERVAL '60 seconds';

-- C. Gears time is sent as a value. The database only stores it.
UPDATE turns SET last_progress_at = $1 WHERE id = $2;   -- $1 = clock.now()
SELECT ... WHERE last_progress_at <= $1;                -- $1 = clock.now() - 60 s
```

In Rust, a repository keeps a `DbClock`:

```rust,ignore
let repo = TurnRepository::with_clock(clock.db_clock()); // C: Gears time
let repo = TurnRepository::with_clock(DbClock::database()); // B: database clock
```

`toolkit-db` never reads a clock itself, and never depends on the SDK. It only
receives values.

### Why Gears time is the default

A test moves time one day ahead:

| Real time | What happens | Result |
| --- | --- | --- |
| 10:00:00 | Worker A reports progress | `last_progress_at` = Monday 10:00:00 |
| 10:00:05 | The test moves time +1 day (new epoch) | |
| 10:00:06 | All Gears sync and jump to Tuesday | Their clocks say Tuesday 10:00:06 |
| 10:00:07 | Watchdog B checks `last_progress_at <= Tuesday 10:00:07 − 60 s` | Monday's row matches: the job is dead |

The database clock was never touched. The **values** moved, so the check moved.

The cost: two synced Gears may differ by up to 2 × `max_error` (about 6 s).
So **make timeouts and grace periods at least 2 × `max_error`**. Fences keep
ownership correct anyway.

Use option B for deployments without a time server that need one exact clock.

Warning for tests: after moving time **backward**, old rows look like they are
in the future. Heartbeats look fresh and leases look held. Move time backward
only to reset, or with clean data.

### The SQL helpers

`DbNow` (from `db_clock.at(runner)`) builds SQL expressions:

| Method | SQL meaning | Use it to |
| --- | --- | --- |
| `value()` | now | store a heartbeat |
| `after(d)` | now + d | store an expiry time |
| `reached(col)` | `col <= now` | ask "has this time passed?" |
| `not_reached(col)` | `col > now` | ask "is this still in the future?" |
| `older_than(col, age)` | `col <= now - age` | find dead heartbeats |
| `past_retention(col, keep, grace)` | `col <= now - (keep + grace)` | find rows to delete forever |

Put the condition on the search **and** again on the update that follows,
because another worker may change the row in between.

### Fences

A table that hands out jobs (leases) has three columns:

| Column | Meaning |
| --- | --- |
| `holder` | A new random ID for each claim (not the worker ID) |
| `fence` | A number that grows by one with each claim |
| `expires_at` | When the claim ends, written with the same `DbNow` as the checks |

Every write by the job owner includes `WHERE holder = <my claim id> AND
expires_at > now`, and checks that exactly **one row** changed. If zero rows
changed, someone else owns the job now: throw the result away. This solves
problem 2. External systems can also reject writes with an old `fence` number.

`LeaseColumns` provides `claimable`, `claim`, `held_by`, `renew` and `release`.

### The worker's own view of its lease

A worker also needs to know when to stop, without asking the database every
second. `LeaseRequest::begin()` notes the moment **before** sending the claim.
The database computes the expiry after receiving it, so the worker's own end
time (`sent_at + ttl − margin`) is always earlier than the real one. This
only tells the worker when to stop. The fence still decides who may write.

### Database differences

| Database | "now" in option B | Notes |
| --- | --- | --- |
| PostgreSQL | `clock_timestamp()` | Not `CURRENT_TIMESTAMP`, which is the start of the transaction. Use exact intervals like `INTERVAL '60 seconds'`, not `'1 day'` ([ADR 0007](0007-utc-and-daylight-saving.md)). |
| MySQL | `CURRENT_TIMESTAMP(6)` | Depends on the session time zone. sqlx sets UTC by default. **Known weak spot:** should become `UTC_TIMESTAMP(6)`. |
| SQLite | `strftime(..., 'now')` | Precision about 1 ms. Uses the computer clock. |

## Consequences

- Clock differences between workers cannot make a live job look dead (beyond
  the margin).
- A slow worker can never overwrite a new owner's work.
- Tests can move time for shared rows.
- Each protected write needs one extra condition and a row-count check.
- Job tables need `holder`, `fence` and `expires_at` columns.

## How we check it

- `libs/toolkit-db/tests/db_time.rs`: claim, renew, take over an expired job,
  refuse the old worker's write, age limits and retention, on SQLite (and
  PostgreSQL and MySQL with the `integration` feature).
- Mini Chat turn repository tests: orphan timeout limits, and the re-check
  inside the final update.
