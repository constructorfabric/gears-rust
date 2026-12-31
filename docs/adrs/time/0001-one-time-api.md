---
description: "Gear code gets every time API from one import, time_server_sdk: GearsClock for the current time, and the re-exported toolkit-time for durations, deadlines and waits (a thin wrapper over Tokio). A clock lint bans direct calls to std, Tokio and chrono clocks."
status: proposed
date: 2026-12-20
---

# ADR 0001: One time API for Gear code

**ID**: `cpt-time-adr-one-api`

> **Problem.** Gear code reads time through six different libraries. Each one
> behaves differently when the computer's clock changes or when a test pauses
> time. Developers pick the wrong one and get bugs that only appear in
> production.
>
> **Decision.** Gear code imports time from one crate, `time_server_sdk`. It
> asks a `GearsClock` for the current time, and uses `wait`, `Deadline` and
> `Stopwatch` for waiting and measuring. A lint forbids the other APIs.

<!-- toc -->

- [The problem](#the-problem)
  - [Example 1: a timeout that is too short](#example-1-a-timeout-that-is-too-short)
  - [Example 2: comparing two computers' clocks](#example-2-comparing-two-computers-clocks)
  - [Example 3: a test that cannot move time](#example-3-a-test-that-cannot-move-time)
- [What we need](#what-we-need)
- [Options](#options)
- [Decision](#decision)
  - [The four questions about time](#the-four-questions-about-time)
  - [One import](#one-import)
  - [Why a wrapper over Tokio](#why-a-wrapper-over-tokio)
  - [The lint](#the-lint)
- [Consequences](#consequences)
- [How we check it](#how-we-check-it)

<!-- tocstop -->

## The problem

A computer has two kinds of clock:

- The **wall clock** tells the date and time. NTP, an administrator or a user
  can change it, so it can **jump** forward or back.
- The **monotonic clock** is a stopwatch. It only counts up, and nobody can
  set it. Its numbers mean nothing on another machine.

Rust gives us many ways to read them: `std::time::SystemTime` and
`std::time::Instant`, `tokio::time`, the `time` crate, `chrono`, and now our
own `toolkit-time` and `time-server-sdk`. When every developer chooses freely,
three kinds of bugs appear.

### Example 1: a timeout that is too short

A worker waits 30 seconds for an answer, measured with the wall clock. After
10 seconds, NTP moves the clock forward by 60 seconds. The code now thinks 70
seconds have passed and gives up after only 10 real seconds.

```text
Clock change      Wait measured with the wall clock   Wait measured with the stopwatch
none              30 s                                30 s
forward 60 s      10 s   (too short)                  30 s
backward 60 s     90 s   (too long)                   30 s
```

### Example 2: comparing two computers' clocks

Worker A writes "last seen at 10:00:00" using **its** clock. Watchdog B checks
"is it older than 60 seconds?" using **its own** clock. If B's clock is 61
seconds ahead, B thinks A is dead while A is working. We found this exact bug
in the Mini Chat orphan watchdog.

### Example 3: a test that cannot move time

A test wants to check what happens after 30 days. Some code reads
`SystemTime::now()`, some reads `chrono::Utc::now()`, some uses Tokio timers.
The test can control only one of them, so the test is incomplete.

There are about 1,955 direct calls like `SystemTime::now()` in our code today.

## What we need

- A clear answer to "which API do I use?" that a junior developer can follow.
- Timeouts and sleeps that the wall clock cannot break (example 1).
- One shared notion of "now" for values that other processes compare
  (example 2). [ADR 0002](0002-gears-time.md) designs it.
- Tests that control all time in a process (example 3).
- A rule a machine can check.

## Options

- **A. No rule.** Everyone uses whatever library they like.
- **B. One big clock trait.** Every component receives a `Clock` object that
  does everything, with its own timers. Tokio timers inside libraries
  (hyper, sqlx) would ignore it, so tests would still run partly on real time.
- **C. Use Tokio directly for waits and our SDK for "now"** (no wrapper).
- **D. One import with a thin wrapper over Tokio** (chosen).

## Decision

Option **D**.

### The four questions about time

Every time-related line of Gear code answers one of four questions. Each
question has exactly one API:

| Question | Example | API | Can a clock change break it? |
| --- | --- | --- | --- |
| **What time is it?** (for anything another process may see or compare) | "write `last_seen_at`", "is the invoice due?" | `clock.now()` on the `GearsClock` → a `GearsTime` value | No |
| **How long should I wait?** | timeout, retry delay, polling interval | `wait::sleep`, `wait::timeout`, `wait::interval`, `Deadline` | No |
| **How long did it take?** | a latency metric | `Stopwatch` | No |
| **Is this shared database row expired?** | job claims, leases | `DbClock` from `clock.db_clock()` ([ADR 0005](0005-time-on-shared-rows.md)) | No |

`GearsClock` and `GearsTime` are different things:

- A **`GearsTime`** is a **value**: one moment, such as `2027-04-05T10:00:05Z`.
  You can store it, send it and compare it. It never changes.
- A **`GearsClock`** is the **object you ask**. Each call to `clock.now()`
  returns a new `GearsTime`. There is one clock per process.

Think of a clock on the wall (`GearsClock`) and the time you write on paper
after looking at it (`GearsTime`).

### One import

```rust,ignore
use time_server_sdk::{GearsClock, GearsTime, Deadline, Stopwatch, wait};

let now: GearsTime = clock.now();                  // what time is it?
wait::sleep(Duration::from_secs(1)).await;        // how long should I wait?
let deadline = Deadline::after(Duration::from_secs(5));
let watch = Stopwatch::start();                   // how long did it take?
```

`time_server_sdk` re-exports everything from `toolkit-time`, so Gear code
never needs another time crate. Libraries below the Gears (for example
`toolkit-db`) use `toolkit-time` directly, because they must not depend on a
Gear's SDK ([ADR 0006](0006-crate-layout.md)).

### Why a wrapper over Tokio

`toolkit_time::wait` has `now`, `sleep`, `sleep_until`, `timeout` and
`interval`. Each one only forwards to Tokio. We still wrap them because:

1. **One place to look.** A developer learns one module, not two.
2. **A lint can check it.** With the wrapper, "never call `tokio::time`
   directly" is a simple rule. Without it, the lint cannot tell good Tokio
   calls from bad ones.
3. **Safer defaults.** Tokio's `interval` runs all missed ticks back to back
   after a pause. That repeats work. `wait::interval` skips missed ticks.
4. **Errors match.** `wait::timeout` returns our `TimeError::Timeout`, like
   `Deadline`.

What the wrapper does **not** change:

- Paused Tokio time in tests still controls these waits, because they *are*
  Tokio waits.
- Libraries such as hyper and sqlx keep using Tokio inside. That is fine: they
  only measure durations.

We considered a full wrapper with our own timer engine. We rejected it: it
would break paused-time tests and duplicate Tokio.

### The lint

The clock lint (`tools/clock-lint/rules.toml`) has two levels:

| Level | Forbids | Crates today |
| --- | --- | --- |
| Base | `SystemTime::now`, `std::time::Instant::now`, `OffsetDateTime::now_utc`/`now_local`, `UtcDateTime::now`, `chrono::Utc::now`/`Local::now`, `std::thread::sleep` | `event-broker-server` |
| Strict | Base, plus `tokio::time::sleep`, `sleep_until`, `timeout`, `timeout_at`, `interval`, `interval_at`, `Instant::now` | `toolkit-time`, `time-server-sdk`, `time-server` |

A crate moves to strict once its direct Tokio calls are replaced. An exception
needs `#[allow(clippy::disallowed_methods, reason = "...")]` at the call site.

## Consequences

- New developers learn one import and four questions.
- Existing crates must migrate step by step; the lint shows what is left.
- The Event Broker still has 117 direct Tokio timer calls, so it stays on the
  base level for now.
- Third-party code that reads the wall clock directly is outside our control.
  Document such places.

## How we check it

- `make check-clock-lint` and `cargo clippy` enforce the rules.
- `libs/toolkit-time/tests/behavior.rs` checks deadlines, the timeout error
  and that `wait::interval` skips missed ticks.
- `time-server/tests/global_time.rs` checks that moving the OS clock by one
  hour does not move Gears time.
