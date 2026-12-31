---
description: "A GearsClock asks the time server first, then the Gear's database, and if neither answers it keeps its estimate while it is good enough and then follows the OS clock, with warnings."
status: proposed
date: 2026-12-20
---

# ADR 0003: Where a GearsClock gets its time

**ID**: `cpt-time-adr-sources`

> **Problem.** A `GearsClock` must correct itself from somewhere. The time
> server is optional, many deployments only have a database, and edge devices
> lose the network for hours.
>
> **Decision.** Ask the time server first, then the Gear's database. If
> neither answers, keep the current estimate while its error is small enough,
> then follow the computer's clock and log a warning.

<!-- toc -->

- [The problem](#the-problem)
- [What we need](#what-we-need)
- [Options](#options)
- [Decision](#decision)
  - [The order](#the-order)
  - [One sync round, step by step](#one-sync-round-step-by-step)
  - [The database as a source](#the-database-as-a-source)
  - [Falling back to the computer clock](#falling-back-to-the-computer-clock)
  - [Planned](#planned)
- [Consequences](#consequences)
- [How we check it](#how-we-check-it)

<!-- tocstop -->

## The problem

[ADR 0002](0002-gears-time.md) says each clock syncs with a shared source. But
which one?

- The time server ([ADR 0004](0004-time-server.md)) is the best source, but a
  deployment does not have to run it.
- Many server deployments have a database (PostgreSQL or MySQL). All Gears
  that use the same rows already talk to it.
- An edge device may be offline for hours.

Whatever happens, `clock.now()` must keep answering, and people must be able
to see that time is less reliable.

## What we need

- Use the best source that answers.
- Gears that share a database should agree with each other even without a time
  server.
- Never stop answering.
- Make problems visible: in every reading, in logs, in metrics.

## Options

- **A. Time server or nothing.** Time stops when the server is missing. Not
  acceptable: the server is optional.
- **B. Time server, then the computer clock.** Gears that share a database
  still disagree by their computer clocks.
- **C. Time server, then the database, then the computer clock** (chosen).

## Decision

Option **C**.

### The order

| Order | Source | Who can use it | Readings are |
| --- | --- | --- | --- |
| 1 | Time server | Every process that can reach it | `Synced` |
| 2 | The Gear's database | Server-side Gears with PostgreSQL or MySQL | `Synced` |
| 3 | The computer's own clock | Everyone | `Unsynced` |

### One sync round, step by step

Every `sync_interval` (64 s by default, 1 s in end-to-end tests):

1. Ask the sources in order. Accept the first answer whose error is within
   `max_error` (3 s). A very slow answer is ignored, not trusted.
2. If no source answered, keep the current estimate while its error is still
   within `max_error`. This is called **holdover**. With the default settings
   it lasts hours.
3. When holdover ends (or the clock never synced), follow the computer's
   clock, mark readings `Unsynced`, and log a warning, at most once a minute.

When a source answers again, the clock goes back to `Synced`. It jumps forward
if needed, or slows down to correct backward. If the computer clock was ahead
by more than `max_error`, it jumps back instead (`JumpReason::Recovery`),
because slowing down to fix hours would take weeks.

### The database as a source

```rust,ignore
clock.add_source(Arc::new(DatabaseSource::new(db)));
```

The clock runs one small query (`SELECT clock_timestamp()` on PostgreSQL,
`UTC_TIMESTAMP(6)` on MySQL) and measures how long it took, exactly like a time
server answer.

- Use the database that holds the shared rows. Then all Gears that share rows
  also share a timeline.
- Do not add SQLite: it reads the same computer clock and adds nothing.
- If Gears use different database servers, they may have different timelines.
- The database connection is already authenticated, so we trust its answer.
- Edge devices usually have no database connection. They use the time server.
- Cost: one tiny query per sync interval per process.

### Falling back to the computer clock

The computer clock is last because on edge devices it may be wrong by hours.
Readings from it have state `Unsynced`, source `Os` and no error bound. Code
that must not act on unreliable time checks the state. A separate watchdog
(`os_watch`) reports computer clock jumps and sleep periods as metrics.

### Planned

- When both the server and the database answer, compare them and warn if they
  disagree by more than `max_error`.
- A small database table that lets tests move time without a time server.

## Consequences

- A deployment without a time server still gets shared time from its database.
- A Gear without any source still runs, and says that it is unsynced.
- The SDK depends on `toolkit-db`, but only behind the `db` feature.

## How we check it

- `time-server-sdk/tests/shared_clock.rs`: with no server, a sync leaves the
  clock `Unsynced`, on the computer clock, with no error bound.
- `time-server/tests/global_time.rs`: an answer signed with an unknown key is
  refused, and the clock follows the computer clock.
