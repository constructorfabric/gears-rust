---
description: "Test time at four levels: pure functions with values, simulated machines on paused Tokio time, database tests with a hand-set time, and end-to-end tests that move time for every Gear through the time server."
status: proposed
date: 2026-12-20
---

# ADR 0009: Testing time

**ID**: `cpt-time-adr-testing`

> **Problem.** Tests must move time: past a timeout, 30 days ahead for billing,
> back to reset. In a distributed system they must move it for every process
> at once, and then check that all processes agree.
>
> **Decision.** Four test levels. The most important new one: in end-to-end
> tests, the time server moves time for every Gear, and its status shows
> whether they all followed.

<!-- toc -->

- [The problem](#the-problem)
- [What we need](#what-we-need)
- [Decision](#decision)
  - [Four levels](#four-levels)
  - [A trap: paused time and real network calls](#a-trap-paused-time-and-real-network-calls)
  - [Simulated machines](#simulated-machines)
  - [Moving time for all Gears in end-to-end tests](#moving-time-for-all-gears-in-end-to-end-tests)
- [Options we did not choose](#options-we-did-not-choose)
- [Consequences](#consequences)
- [How we check it](#how-we-check-it)

<!-- tocstop -->

## The problem

- Waiting 30 real days in a test is impossible.
- Moving the clock in one process leaves the other processes on real time.
- Some tests need real network calls or databases, which do not work with
  "fake" time.

## What we need

- Control all timers in a component, also inside libraries.
- Move time for many processes together, forward and back.
- Fast tests that cannot hang forever.

## Decision

### Four levels

| Level | What runs | How time is controlled |
| --- | --- | --- |
| 1. Pure functions | Code that receives a `GearsTime` value; `Discipline`, `Hlc` | Pass different values |
| 2. Components and simulated clusters | In-memory fakes; several `GearsClock`s on simulated machines with an in-process time server | `run_simulation`: paused Tokio time, with a real-time limit |
| 3. Database tests | A real database, real time | `DbClock::from_fn` with a time the test sets by hand |
| 4. End to end | Real processes and one `time-server` in test mode | `adjust` on the time server, `sync_interval: 1s` |

### A trap: paused time and real network calls

Tokio can pause time in a test. Paused time jumps forward automatically when
all tasks are waiting, **also while waiting for a real network answer**. So a
one-hour timeout around a real socket fires at once. Therefore level 2 must not
use real sockets or database connections. Levels 3 and 4 use real time.

`run_simulation(limit, body)` runs the test on paused time in its own thread
and fails if it takes longer than `limit` in real time, so a stuck test cannot
hang the whole test run.

### Simulated machines

```rust,ignore
let edge = SimHost::new("edge", start + SignedDuration::hours(2)); // its clock is 2 h ahead
let clock = edge.clock(GearsClock::builder(config).server(server)).start()?;
edge.step_os_clock(-SignedDuration::hours(1)); // someone changes its clock
```

Each `SimHost` is a pretend machine with its own wrong computer clock. Many of
them can run in one test with one in-process time server.

### Moving time for all Gears in end-to-end tests

Configuration:

```yaml
gears:
  time-server:
    config: { test_mode: true }      # creates a temporary key, shown in status
  gears-time:
    config:
      sync_interval: 1s
      trusted_keys: [{ key_id: default, public_key: "<from status>" }]
```

Steps:

1. Call `adjust` with `shift_micros` (for example one day) or `set_to` (a
   moment). The server starts a new epoch.
2. Within one second every Gear moves to the new time, forward or back, and
   sends a `ClockEvent::Jump`. Code waiting in `sleep_until` wakes up and
   checks again.
3. Call `status`. Every client must report the new epoch and a small offset.

Move time back only to reset, or with clean data (see
[ADR 0005](0005-time-on-shared-rows.md#why-gears-time-is-the-default)).

## Options we did not choose

- **libfaketime in each container.** Not reliable for static binaries, and it
  cannot move all processes at the same moment while they run.
- **A control endpoint in every process.** The test would have to call each
  one. The time server does it with one call.
- **Simulation frameworks** (`turmoil`, `madsim`). Useful for network faults;
  we may add them later for level 2.

## Consequences

- One switch, test mode only, moves time for every Gear.
- Libraries that read the computer clock directly are not moved. Document such
  places.

## How we check it

`time-server/tests/global_time.rs` checks:

- three simulated machines with wrong clocks all agree, and `status` lists them;
- time moves +1 day for all machines, then back;
- a `sleep_until` 12 hours ahead wakes up when time moves one day ahead;
- changing a machine's clock does not change Gears time;
- readings never go back;
- an unknown signing key is refused;
- HLC orders a message correctly;
- `adjust` is refused outside test mode.
