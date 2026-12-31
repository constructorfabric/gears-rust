---
description: "Gears time is a shared timeline. Each process has one GearsClock that returns GearsTime values. It syncs in the background, never blocks a read, never goes backward within an epoch, and reports how good each reading is."
status: proposed
date: 2026-12-20
---

# ADR 0002: Gears time, one shared timeline

**ID**: `cpt-time-adr-gears-time`

> **Problem.** Processes on different machines must agree on "now", but their
> computer clocks disagree, sometimes by hours, and can jump backward. We
> cannot fix the clocks on edge devices.
>
> **Decision.** Every process has one `GearsClock`. It keeps its own estimate
> of a shared time, *Gears time*, corrects it regularly from a shared source,
> and never lets it go backward. Reading it is instant.

<!-- toc -->

- [The problem](#the-problem)
- [What we need](#what-we-need)
- [Options](#options)
- [Decision](#decision)
  - [Value and clock](#value-and-clock)
  - [How the clock estimates time](#how-the-clock-estimates-time)
  - [Never backward](#never-backward)
  - [Epochs: moving time on purpose](#epochs-moving-time-on-purpose)
  - [How good is this reading?](#how-good-is-this-reading)
  - [Reading never waits](#reading-never-waits)
- [Consequences](#consequences)
- [How we check it](#how-we-check-it)
- [Further reading](#further-reading)

<!-- tocstop -->

## The problem

Gears run in three kinds of places:

- our data centers in several regions,
- a server with edge clients (programs on customer machines),
- fully on edge devices.

In a data center, NTP keeps computer clocks within milliseconds. On edge
devices we control nothing: NTP may be missing or blocked, the user may set
the clock by hand, and the device may sleep for hours. A device can be an hour
ahead, or jump back a day when the user fixes it.

Gear logic still compares times from different processes: "this heartbeat is
older than 60 seconds", "this invoice is due", "this job expired". When each
process uses its own computer clock, the difference between the clocks becomes
part of every answer ([ADR 0001, example 2](0001-one-time-api.md#example-2-comparing-two-computers-clocks)).

We also learned what is *not* needed:

- Atomic-clock accuracy is not needed. **An error of 1 to 3 seconds is fine.**
- Asking a server on every read is not acceptable. It is slow and fails when
  the network fails.

## What we need

1. One timeline that all processes agree on, within about 3 seconds.
2. **Time never goes backward** in a process, except when someone moves it on
   purpose (tests).
3. Code can see the difference between shared time and the local computer
   clock. They must be different types.
4. Reading the time never waits for the network.
5. Each reading says how good it is, so code can decide what to do when time
   is unreliable.
6. It works, visibly degraded, when no shared source is reachable.

## Options

- **A. Read the computer clock everywhere and trust NTP.** Fails on edge
  devices, and the clock can go backward.
- **B. Ask a server on every read.** Slow, fails offline.
- **C. A clock in each process that syncs from time to time and estimates
  in between** (chosen). This is how NTP itself works.
- **D. Only logical counters (Lamport clocks), no real time.** They can order
  events but cannot answer "is it 09:00 yet?". We use them only for ordering
  ([ADR 0008](0008-ordering-events.md)).

## Decision

Option **C**.

### Value and clock

| | `GearsTime` | `GearsClock` |
| --- | --- | --- |
| What it is | A value: one moment, like `2027-04-05T10:00:05Z` | The object that tells the current Gears time |
| How many | As many as you like | One per process, shared by all Gears in it |
| Changes? | Never | Each `now()` returns a newer value |
| Crate | `toolkit-time` (re-exported by the SDK) | `time-server-sdk` |
| Store it, send it? | Yes, as RFC 3339 text | No |

`GearsTime` is its own type. It wraps a UTC timestamp, but there is no
automatic conversion from a plain timestamp. To read one back from the
database you write `GearsTime::from_timestamp(value)`, so the code says what it
means.

### How the clock estimates time

The clock does not trust the computer's wall clock. It uses the computer's
**boot clock**, a stopwatch that also counts while the machine sleeps.

1. **Sync.** The clock asks a source, "what time is it?" The source answers
   "10:00:00". The question and answer took 40 ms in total, so the clock
   knows the answer is correct within ±20 ms.
2. **Estimate.** Between syncs, the clock adds the time measured on its
   stopwatch: 5 seconds later it answers "10:00:05".
3. **Error grows slowly.** Stopwatches drift a little (we assume at most
   0.02%). After 100 seconds, the error is ±20 ms + 20 ms = ±40 ms.
4. **Sync again** every `sync_interval` (about a minute; 1 second in tests).

The sources and their order are in [ADR 0003](0003-sources-and-fallback.md).

### Never backward

After a sync, the source may disagree with the estimate:

| The source says time is... | What the clock does |
| --- | --- |
| **ahead** of the estimate | Jump forward at once. Time still only increases. |
| **behind** the estimate | Never jump back. Run **slightly slower** (at most 1% slower) until the estimate meets the source. A 1-second correction takes 100 seconds. |

So code that computes "how long ago?" never sees a negative answer.

### Epochs: moving time on purpose

Sometimes we **want** to move time back, for example a test that resets time
after jumping a day ahead. For this, the timeline has a version number, the
**epoch**. The time authority increases the epoch whenever it moves time on
purpose. When a clock sees a new epoch, it moves to the new time at once,
forward or backward.

Only three things can move a clock backward, and each one is logged and sent
as a `ClockEvent::Jump`:

| Reason | When |
| --- | --- |
| `NewEpoch` | Someone moved time on purpose (tests) |
| `FirstSync` | The very first sync replaces the start-up guess from the computer clock |
| `Recovery` | The clock had no source for a long time, followed the computer clock, and that clock was ahead by more than the error budget |

### How good is this reading?

`clock.reading()` returns the time plus its quality:

| State | Meaning | Error bound |
| --- | --- | --- |
| `Synced` | A source answered recently | Known, within `max_error` (3 s) |
| `Holdover` | No recent answer, but the estimate is still within `max_error` | Known |
| `Unsynced` | No usable source; the clock follows the computer's wall clock | Unknown |

Code that must not act on unreliable time checks the state, or calls
`clock.wait_synced(...)` once during start-up.

### Reading never waits

`clock.now()` reads a shared snapshot and does a little arithmetic. It never
waits for the network, the database or a lock held during I/O. A background
task does the syncing. Only two methods wait, and you call them on purpose:
`sync_now()` and `wait_synced()`. `sleep_until(gears_time)` waits by design,
and wakes up again if time jumps.

## Consequences

- Gear code gets one notion of "now", with its quality.
- Computer clock changes no longer move Gears time while it is synced.
- A new process is `Unsynced` until its first sync (usually less than a
  second).
- Rare backward jumps exist, but only for the three reasons above.

## How we check it

- `libs/toolkit-time/tests/gears_time.rs`: the estimate, forward jumps, slow
  backward correction, time never going back over many random corrections,
  epochs.
- `time-server/tests/global_time.rs`: three simulated machines whose clocks
  are wrong by +40 s, −90 s and +2 h all agree with the server; readings never
  go back; moving a machine's clock by one hour does not move Gears time.

## Further reading

The method follows Cristian's algorithm (1989) and NTP (RFC 5905). Related
work: Google Spanner TrueTime, AWS ClockBound, Liskov's "Practical uses of
synchronized clocks" (1991).
