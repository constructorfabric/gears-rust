# Time in Gears: decision records

This folder explains how Gears work with time and why. Each record answers
**one** question. Start with the one that matches your question, or read them
in order.

| ADR | Question it answers | Decision in one line |
| --- | --- | --- |
| [0001](0001-one-time-api.md) | How does Gear code read time and wait, without mistakes? | One import (`time_server_sdk`) for everything; a lint bans the rest |
| [0002](0002-gears-time.md) | How do processes agree on "now"? | A shared timeline, *Gears time*, read from one `GearsClock` per process |
| [0003](0003-sources-and-fallback.md) | Where does a `GearsClock` get its time from? | Time server, then database, then the OS clock with warnings |
| [0004](0004-time-server.md) | What does the time server do, and can we trust it? | One optional server that signs every answer and can move time in tests |
| [0005](0005-time-on-shared-rows.md) | How do workers decide that a shared database row has expired? | Use one "now" per SQL statement, and protect writes with a fence |
| [0006](0006-crate-layout.md) | Which crate holds what? | Values in `toolkit-time`, behavior in `time-server-sdk`, next to the server |
| [0007](0007-utc-and-daylight-saving.md) | Is summer/winter time a problem? | Only UTC instants are stored and compared; time zones only for display |
| [0008](0008-ordering-events.md) | How do we know which event happened first on two machines? | Hybrid logical clocks (HLC) |
| [0009](0009-testing-time.md) | How do tests move time, also for many processes? | Paused time, simulated hosts, and a global shift through the time server |

## The idea in five sentences

1. Every Gear asks **one clock**, the `GearsClock`, "what time is it?", and gets
   a **value**, a `GearsTime`.
2. All `GearsClock`s in all processes are kept close to each other (within
   about 3 seconds) by syncing with a shared source, usually our time server.
3. The answer never goes backward, and asking never makes you wait.
4. Timeouts and sleeps use the machine's own stopwatch-like clock, so changing
   the computer's clock does not affect them.
5. Tests can move Gears time forward or back for all processes at once.

## Words used in these records

| Word | Meaning |
| --- | --- |
| **Wall clock** | The computer's date and time, for example `2027-04-05 10:00:00 UTC`. People and NTP can change it, so it can jump forward or back. |
| **Monotonic clock** | A stopwatch inside the computer. It only counts up and nobody can set it. Its numbers mean nothing outside the machine. |
| **OS clock** | The wall clock of the operating system. |
| **Gears time** (`GearsTime`) | A moment on the timeline that all Gears share. It is a value, like a date written on paper. |
| **Gears clock** (`GearsClock`) | The object you ask for the current Gears time. It is like the clock on the wall: you look at it and write down a value. |
| **Epoch** | A version number of the timeline. It changes only when someone moves time on purpose, for example in a test. |
| **Sync** | Asking a source for its time and correcting the local clock. |
| **Source** | Something that can tell the time: the time server, the database, or the OS clock. |
| **Error bound** (uncertainty) | How far the answer may be from the true shared time, for example ±1.2 s. |
| **Fence** | A number that grows each time a worker takes a job, so an old worker can be stopped from writing. |
| **Edge device** | A computer outside our data center, for example a customer's machine, whose clock we do not control. |

## Where the code is

| Piece | Path |
| --- | --- |
| Values and pure functions | [`libs/toolkit-time`](../../../libs/toolkit-time/README.md) |
| SQL helpers for shared rows | [`libs/toolkit-db/src/time.rs`](../../../libs/toolkit-db/src/time.rs) |
| Client in every Gear (`GearsClock`) | [`time-server-sdk`](../../../gears/system/time-server/time-server-sdk/README.md) |
| Time server Gear | [`time-server`](../../../gears/system/time-server/time-server/README.md) |
| Requirements and design | [PRD](../../../gears/system/time-server/docs/PRD.md), [DESIGN](../../../gears/system/time-server/docs/DESIGN.md) |
| Comparison with `std`, Tokio, chrono, jiff | [TIME-LIBRARIES](../../../gears/system/time-server/docs/TIME-LIBRARIES.md) |
| How-to guide for developers | [Time and clocks](../../toolkit_unified_system/17_time_and_clocks.md) |
