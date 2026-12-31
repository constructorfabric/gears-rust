---
description: "Store, send and compare only UTC instants and exact durations. Use time zones only to show times to people and for rules people set in local time; turn those into UTC instants with the IANA time zone database."
status: proposed
date: 2026-12-20
---

# ADR 0007: UTC only; time zones only at the edges

**ID**: `cpt-time-adr-utc-dst`

> **Problem.** Twice a year, many countries move their clocks one hour
> (daylight saving time, DST). Does this break database checks, Rust code or
> Gears time?
>
> **Decision.** No, as long as we store, send and compare only UTC moments and
> exact durations. Time zones are used only to show times to people, and for
> rules people write in local time ("every day at 09:00 in Berlin").

<!-- toc -->

- [The problem](#the-problem)
- [What DST affects](#what-dst-affects)
- [Decision](#decision)
  - [Rules](#rules)
  - [Rules written in local time](#rules-written-in-local-time)
  - [Leap seconds](#leap-seconds)
  - [Edge devices with the wrong time zone](#edge-devices-with-the-wrong-time-zone)
  - [Known weak spot](#known-weak-spot)
- [Consequences](#consequences)
- [How we check it](#how-we-check-it)

<!-- tocstop -->

## The problem

DST does **not** change the real clock. UTC and Unix time keep counting
evenly. Only the *local display* of a moment moves: `01:00 UTC` is shown as
`03:00` in Berlin in summer and `02:00` in winter.

So DST causes bugs only where code uses local time instead of UTC.

## What DST affects

| Thing | Affected? | Why |
| --- | --- | --- |
| `Timestamp`, `GearsTime`, `SystemTime` | No | UTC |
| `wait`, `Deadline`, `Stopwatch`, Tokio timers | No | They measure elapsed time |
| Sync, `Discipline`, HLC | No | They use Unix nanoseconds |
| PostgreSQL `TIMESTAMPTZ`, `clock_timestamp()` | No | Stored as UTC |
| PostgreSQL `timestamptz + INTERVAL '1 day'` | **Yes** | "1 day" follows the session time zone and can be 23 or 25 hours |
| MySQL `CURRENT_TIMESTAMP(6)` | **Yes, if** the session time zone is not UTC | It returns local time of the session |
| SQLite `strftime(..., 'now')` | No | UTC |
| `OffsetDateTime::now_local`, `chrono::Local::now` | **Yes** | The offset changes; the lint forbids them |
| "Run every day at 02:30 local time" | **Yes** | In spring 02:30 does not exist; in autumn it happens twice |

Gears time has no jump, no warning and no new epoch at a DST change.

## Decision

### Rules

1. Store, send and compare only UTC moments: `Timestamp`, `GearsTime`,
   `TIMESTAMPTZ` on PostgreSQL, UTC `DATETIME(6)` on MySQL.
2. Use time zones only to show times to people, and for rules people write in
   local time.
3. Write durations in exact units (seconds), never "1 day" or "1 month" in SQL
   or in arithmetic on shared rows.
4. Do not use `timestamp without time zone` in new tables (a CI check is
   planned).

### Rules written in local time

For "every day at 09:00 Europe/Berlin":

1. Compute the next run as a UTC moment with a time zone library (`jiff` is
   recommended, see [TIME-LIBRARIES](../../../gears/system/time-server/docs/TIME-LIBRARIES.md)).
2. Wait for it with `clock.sleep_until(...)`.
3. Compute again after each run.

On DST days:

- A time that does not exist (spring) runs at the first valid moment after it.
- A time that happens twice (autumn) runs once, the first time.

`toolkit-time` does not include a time zone library, to stay small.

### Leap seconds

A leap second is a real one-second step in UTC. Some time sources step, others
spread it over many hours, so sources may disagree by up to 1 second on that
day. This fits inside the error budget, and Gears time does not go backward.
Leap seconds are planned to end by 2035.

### Edge devices with the wrong time zone

A device with the correct local time but the wrong time zone has a UTC clock
that is wrong by whole hours. This only matters while the `GearsClock` follows
the computer clock (`Unsynced`). The first sync fixes Gears time.

### Known weak spot

On MySQL, the database-clock mode of `DbNow` uses `CURRENT_TIMESTAMP(6)`. This
is correct only because sqlx sets the session time zone to UTC by default. If a
deployment changes the `timezone` connection option, stored times would follow
local time and jump twice a year. The fix (use `UTC_TIMESTAMP(6)`) is a
follow-up. The default mode, Gears time as a value
([ADR 0005](0005-time-on-shared-rows.md)), does not read the database clock at
all.

## Consequences

- No part of the time model depends on a time zone.
- Rules in local time must handle the two DST cases on purpose.

## How we check it

- All time model tests use UTC values; `GearsTime` is written with a `Z`.
- Planned: database tests with a `Europe/Berlin` session time zone, and a
  schedule test across both DST changes.
