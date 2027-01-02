---
description: "To know which of two events on different machines happened first, use hybrid logical clocks (HLC): a time part from Gears time plus a counter. Values from peers that are too far ahead are refused."
status: proposed
date: 2026-12-20
---

# ADR 0008: Ordering events across machines

**ID**: `cpt-time-adr-ordering`

> **Problem.** Gears time is correct within about 3 seconds. That is too
> coarse to say which of two events, 10 ms apart on two machines, came first.
>
> **Decision.** Use hybrid logical clocks (HLC). An HLC value is Gears time
> plus a counter. If event A could have caused event B, A's value is always
> smaller than B's.

<!-- toc -->

- [The problem](#the-problem)
- [Options](#options)
- [Decision](#decision)
  - [How an HLC value works](#how-an-hlc-value-works)
  - [Protection against a wrong peer](#protection-against-a-wrong-peer)
  - [Not built yet](#not-built-yet)
- [Consequences](#consequences)
- [How we check it](#how-we-check-it)

<!-- tocstop -->

## The problem

Machine A sends a message at 10:00:00.010 (its Gears time). Machine B receives
it, and its Gears time reads 09:59:59.000, because the two clocks are one
second apart (allowed by the 3 s budget). If B stamps its reply with its own
time, the reply looks **older** than the message it answers.

For "is the invoice due?" one second does not matter. For "which update is
newer?" it does.

## Options

- **A. Gears time only.** Wrong order for events closer than the error budget.
- **B. Lamport clocks or vector clocks.** Correct order, but the values have no
  relation to real time, and vector clocks grow with the number of machines.
- **C. Hybrid logical clocks** (chosen). Correct order for related events,
  values stay close to Gears time, fixed size.

## Decision

Option **C**, as described by Kulkarni and others (2014) and used by
CockroachDB and MongoDB.

### How an HLC value works

An HLC value has two parts: a time in microseconds and a counter. Text form:
`<microseconds>.<counter>`, for example `1806310800000000.3`.

| Action | API | Rule |
| --- | --- | --- |
| Local event or sending a message | `clock.hlc_tick()` | Use Gears time if it is larger than the last value; otherwise keep the time and add 1 to the counter |
| Receiving a message | `clock.hlc_observe(received)` | Take the largest of: Gears time, the last value, the received value; add 1 to the counter if needed |

The result is always larger than both the last local value and the received
value. So in the example above, B's reply is newer than A's message.

The math is in `toolkit_time::Hlc` (pure functions). The SDK keeps the last
value of the process.

### Protection against a wrong peer

A peer with a clock far in the future could push every HLC value forward.
`hlc_observe` refuses values more than 2 × `max_error` ahead of local Gears
time and returns `HlcError::TooFarAhead`. The caller logs it or rejects the
message.

### Not built yet

Sending HLC values in request headers (`x-gears-hlc`) automatically. Today, code
that needs ordering adds the value to its own messages.

## Consequences

- Code that needs "which came first" stores an HLC value next to the time.
- HLC orders only events that are connected by messages. Two unrelated events
  may still get any order; that is fine, because neither caused the other.

## How we check it

- `libs/toolkit-time/tests/gears_time.rs`: ticks, merging a value from a
  slightly faster clock, refusing a value too far ahead, text format.
- `time-server/tests/global_time.rs`: a message between two simulated machines
  is ordered correctly.
