---
description: "toolkit-time holds only values and pure functions. time-server-sdk, next to the time server, holds the GearsClock and all state and I/O. One GearsClock runs per process. Libraries receive time values, never clocks."
status: proposed
date: 2026-12-20
---

# ADR 0006: Which crate holds what

**ID**: `cpt-time-adr-crate-layout`

> **Problem.** The time code is needed at different levels: by low-level
> libraries such as `toolkit-db`, by every Gear, and by the time server. If
> the logic is copied, or the layers depend on each other the wrong way, the
> code becomes hard to change.
>
> **Decision.** `toolkit-time` holds values and pure functions only.
> `time-server-sdk` holds the `GearsClock` and everything with state or I/O,
> and lives next to the time server. Libraries receive time values, not clocks.
> Each process runs one `GearsClock`.

<!-- toc -->

- [The problem](#the-problem)
- [What we need](#what-we-need)
- [Options](#options)
- [Decision](#decision)
  - [The layout](#the-layout)
  - [What goes where](#what-goes-where)
  - [Libraries receive values](#libraries-receive-values)
  - [One clock per process](#one-clock-per-process)
  - [Different SDK versions in one program](#different-sdk-versions-in-one-program)
- [Consequences](#consequences)
- [How we check it](#how-we-check-it)

<!-- tocstop -->

## The problem

Four questions came up:

1. Low-level libraries (`toolkit-db`, the HTTP stack) need time types. In this
   repository, libraries never depend on a Gear's SDK. So where do the types
   live?
2. The time server and the client both need the same math (how to compute an
   answer's error, how to correct a clock). Where does it live, so it is not
   written twice?
3. A program can contain many Gears, and each one uses the SDK. Do they share
   one clock or each run their own?
4. What if two Gears in one program use **different versions** of the SDK?

## What we need

- No copied logic.
- Libraries stay below Gears in the dependency graph.
- One clock per process, so Gears in one process never disagree.

## Options

- **A. Only an SDK, no `toolkit-time`.** Then `toolkit-db` would depend on a
  Gear's SDK. This breaks the layering rule.
- **B. `toolkit-time` with clock traits** (`WallClock`, `SystemClock`), and the
  SDK implements them. This gives two ways to ask for
  "now", and the trait added nothing but indirection.
- **C. `toolkit-time` with values and pure functions only; the SDK holds all
  behavior** (chosen).

## Decision

Option **C**.

### The layout

```text
libs/toolkit-time                   values and pure functions
                                    (no traits, no I/O, never reads the wall clock)
gears/system/time-server/
  time-server-sdk                   GearsClock, sync, sources, signing, test helpers
  time-server                       the server Gear (one instance, own process)
  docs/                             PRD, DESIGN, TIME-LIBRARIES
```

### What goes where

| `toolkit-time` (values and pure functions) | `time-server-sdk` (state and I/O) |
| --- | --- |
| `Timestamp`, `GearsTime`, `Epoch`, `GearsTimeReading` | `GearsClock` and its background sync |
| `Sample`: the math of one question-and-answer | `ServerSource`, `DatabaseSource` |
| `Discipline`: the rules that keep time from going back | fallback to the computer clock, warnings, metrics |
| `Hlc`: the math of [ADR 0008](0008-ordering-events.md) | the HLC state of the process |
| `agree`: which sources agree | answer signing and checking |
| `wait`, `Deadline`, `LeaseRequest`, `Stopwatch` (local waits) | `testing`: simulated machines |

The math exists once, in `toolkit-time`; the server and the client both call
it. State and I/O exist once, in the SDK.

`wait`, `Deadline` and `Stopwatch` use the machine's stopwatch-like clock. They
answer "how long?", never "what time is it?", so they stay in `toolkit-time`
where libraries can use them.

The SDK re-exports all of `toolkit-time`, so Gear code needs only one import
([ADR 0001](0001-one-time-api.md)).

### Libraries receive values

A library never reads a clock and never depends on the SDK. It receives values:

```rust,ignore
// toolkit-db receives a function that returns a timestamp.
let db_clock = DbClock::from_fn(move || clock.now().as_timestamp());
// The SDK has a shortcut for exactly this:
let db_clock = clock.db_clock();
```

### One clock per process

All Gears in a process share **one** `GearsClock`:

- `GearsClock::attach(ctx)` takes a process-wide lock. If a clock is already
  registered in `ClientHub`, it returns that clock. If not, it creates one from
  the process-wide config section `gears.gears-time.config`, registers it and
  returns it.
- Only the first Gear reads the config.
- So a process has one sync loop and one timeline.

Each ToolKit runtime has its own `ClientHub`, so a test can run several
simulated processes in one test program.

### Different SDK versions in one program

- Cargo merges compatible versions (0.3.1 and 0.3.7 become one 0.3.7). In this
  repository all Gears use `workspace = true`, so there is only one version.
- Incompatible versions (0.3 and 0.4) become two separate crates: two
  `GearsClock` types and two clocks.
- **Known issue:** `ClientHub` finds entries by the type's *name*, and the name
  does not include the version. Two incompatible SDK versions would overwrite
  each other's entry. Using the type's `TypeId` instead would fix it. Not done
  yet.
- When Gears from other repositories appear, we can forbid two copies with a
  `links` key in the SDK's `Cargo.toml`, or register adapters for each version.
  The real compatibility promise is the network protocol, not the Rust types.

## Consequences

- `toolkit-time` depends only on `serde`, `thiserror`, `time`, `tokio` and
  `tracing`.
- Every Gear that needs "now" depends on `time-server-sdk`.
- Libraries stay below Gears.

## How we check it

- `cargo tree -p cf-gears-toolkit-time` shows only the dependencies above.
- `time-server-sdk/tests/shared_clock.rs`: two Gears attaching in one process
  get the same clock, and the config is read once.
