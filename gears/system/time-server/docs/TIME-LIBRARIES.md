# Time libraries compared

Which tool to use for which time question in Gears, what each tool can do, and
where it stops. The decisions behind the Gears tools are in
[docs/adrs/time/](../../../../docs/adrs/time/README.md).

Gear code imports only `time_server_sdk`. It re-exports `toolkit-time`,
including the `wait` module (a thin wrapper over `tokio::time`). The other
libraries below are here to explain why, and for the few places where they are
still the right tool (time zones at the edges).

## Short answer

| You need | Use |
| --- | --- |
| "What time is it?", to store or compare with another process | `GearsClock::now()` → `GearsTime` |
| Sleep, timeout, or repeat every N seconds | `wait::sleep`, `wait::timeout`, `wait::interval` |
| A deadline shared by several steps or services | `Deadline` |
| How long something took, for metrics | `Stopwatch` (wraps `std::time::Instant`) |
| A time value to store, send, or pass to a library | `Timestamp` / `GearsTime` |
| "Now" inside a SQL statement on shared rows | `GearsClock::db_clock()` → `toolkit_db::time::DbClock` |
| Which event came first, across processes | `GearsClock::hlc_tick` / `hlc_observe` (`Hlc`) |
| Show a time in a user's zone, or a rule like "09:00 Berlin" | `jiff` (or `chrono` + `chrono-tz`) at the edge, then convert to UTC |

## What each tool is

| Tool | Kind | Reads clocks? | Depends on |
| --- | --- | --- | --- |
| `toolkit-time` | Values and pure functions for Gears time, plus `wait` (thin wrapper over Tokio timers) | Only monotonic clocks: Tokio in `wait`, `Deadline`, `LeaseRequest`; `std` in `Stopwatch`. Never the wall clock | `time`, `tokio`, `serde` |
| `time-server-sdk` | The per-process `GearsClock`, its sync and sources | Yes: boot clock and OS clock, in one module | `toolkit-time`, ToolKit, crypto facade, optional `toolkit-db` |
| `std::time` | `Instant` (monotonic), `SystemTime` (wall), `Duration` | Yes | — |
| `tokio::time` | Async timers on a monotonic `Instant`, pausable in tests | Yes | Tokio runtime |
| `chrono` | Calendar types, formatting, time zones with `chrono-tz` | `Utc::now`, `Local::now` | optional `chrono-tz` |
| `jiff` | Calendar types with built-in IANA zones, DST-correct arithmetic | `Timestamp::now`, `Zoned::now` | bundled or system tz database |

## Capabilities

✅ does it · ⚠️ partly or with care · ❌ does not · — not applicable

| Case | toolkit-time | time-server-sdk | std::time | tokio::time | chrono | jiff |
| --- | --- | --- | --- | --- | --- | --- |
| **Wall-clock "now"** | ❌ by design (no `now()`) | ✅ `GearsClock::now()` → `GearsTime` | ⚠️ `SystemTime::now`: OS clock, can jump | ❌ | ⚠️ `Utc::now`: OS clock | ⚠️ `Timestamp::now`: OS clock |
| **Shared timeline across processes** | ✅ types and math (`GearsTime`, `Sample`, `Discipline`) | ✅ synced to the time server, database or OS | ❌ | ❌ | ❌ | ❌ |
| **Distinct type for shared vs local time** | ✅ `GearsTime` vs `Timestamp` | ✅ | ❌ | — | ❌ | ❌ |
| **Monotonic** | ✅ `Discipline` guarantees it per epoch; `Deadline` and `Stopwatch` are monotonic | ✅ per process, per epoch | ✅ `Instant`; ❌ `SystemTime` | ✅ | ❌ | ❌ |
| **Tolerant to OS clock steps (timeouts, durations)** | ✅ `Deadline`, `LocalLease`, `Stopwatch` | ✅ Gears time ignores OS steps while synced | ✅ `Instant`; ❌ `SystemTime` | ✅ | ❌ | ❌ |
| **Counts time while the machine sleeps** | — | ✅ boot clock (Linux `CLOCK_BOOTTIME`, Apple `CLOCK_MONOTONIC`) | ⚠️ platform-dependent for `Instant` | ⚠️ like `std::Instant` | — | — |
| **Never blocks a read** | ✅ pure | ✅ atomic load; only `sync_now`/`wait_synced` wait | ✅ | ✅ | ✅ | ✅ (zone lookups may read files once) |
| **Error bound and quality per reading** | ✅ `GearsTimeReading` type | ✅ synced / holdover / unsynced, uncertainty, source | ❌ | ❌ | ❌ | ❌ |
| **Works offline** | — | ✅ holdover, then OS fallback with warnings | ✅ | ✅ | ✅ | ✅ |
| **Verifiable time from an untrusted network** | — | ✅ signed samples with nonces (ECDSA P-256, FIPS) | ❌ | ❌ | ❌ | ❌ |
| **Move time globally for all processes (e2e)** | ✅ epoch type | ✅ time server `adjust`, new epoch, all clients jump | ❌ | ❌ (per runtime only) | ❌ | ❌ |
| **Move time in one test process** | ✅ pass values | ✅ `SimHost` on paused Tokio time | ❌ | ✅ `pause`/`advance` | ❌ | ❌ |
| **Simulate several hosts with skewed clocks** | — | ✅ `SimHost::new`, `step_os_clock` | ❌ | ❌ | ❌ | ❌ |
| **Timers and sleeps** | ✅ `wait::sleep`, `wait::timeout`, `wait::interval`, `Deadline` (Tokio inside) | ✅ re-exports `wait`; also `sleep_until(GearsTime)`, which wakes on jumps | ⚠️ `thread::sleep` blocks | ✅ | ❌ | ❌ |
| **Safe default for missed interval ticks** | ✅ `wait::interval` skips | ✅ same | — | ⚠️ default `Burst` runs them all at once | — | — |
| **Deadline propagation between services** | ✅ `x-request-timeout` header | — | ❌ | ⚠️ manual | ❌ | ❌ |
| **Lease validity from send time** | ✅ `LeaseRequest`/`LocalLease` | — | ⚠️ manual | ⚠️ manual | ❌ | ❌ |
| **"Now" in SQL on shared rows** | — | ✅ `db_clock()` | ❌ | ❌ | ❌ | ❌ |
| **Causal order across processes (HLC)** | ✅ `Hlc` values | ✅ per-process HLC state | ❌ | ❌ | ❌ | ❌ |
| **Agreement between sources (Marzullo)** | ✅ `agree` | ⚠️ planned cross-check | ❌ | ❌ | ❌ | ❌ |
| **UTC instant type** | ✅ `Timestamp` (on `time::UtcDateTime`) | ✅ re-exports | ⚠️ `SystemTime` (opaque) | ❌ | ✅ `DateTime<Utc>` | ✅ `Timestamp` |
| **RFC 3339 parse/format** | ✅ | ✅ | ❌ | ❌ | ✅ | ✅ |
| **Serde as RFC 3339** | ✅ | ✅ | ❌ | ❌ | ✅ (feature) | ✅ (feature) |
| **Time zones (IANA)** | ❌ by design | ❌ | ❌ | ❌ | ⚠️ with `chrono-tz` | ✅ built in |
| **DST-correct calendar arithmetic** ("+1 day" across a transition) | ❌ (UTC only; exact durations) | ❌ | ❌ | — | ⚠️ easy to get wrong | ✅ |
| **Gap/overlap handling for local times** | — | — | — | — | ⚠️ `LocalResult` | ✅ disambiguation options |
| **Affected by DST** | ❌ never | ❌ never | ❌ (`SystemTime` is UTC) | ❌ | ⚠️ only `Local` and zone arithmetic | ⚠️ only zoned values, handled correctly |
| **Leap seconds** | ⚠️ follows source (step or smear); monotonic discipline absorbs ≤ 1 s | ⚠️ same | ⚠️ OS-dependent | — | ⚠️ partial representation | ⚠️ not represented |
| **Precision** | ns in memory; µs in HLC and SQL rounding helpers | ns | ns | ns (timer resolution ~1 ms) | ns | ns |
| **No I/O, no globals** | ✅ | ❌ (background task, network) | ✅ | ⚠️ runtime | ✅ | ⚠️ tz database |
| **Allowed in Gear code** | ⚠️ through the SDK re-export | ✅ the one import | ❌ `Instant::now`, `SystemTime::now`, `thread::sleep` banned | ⚠️ banned at the strict lint level; use `wait` | ⚠️ `Utc::now`, `Local::now` banned | ⚠️ `now()` not yet in the rule list; treat as banned |

## Limitations in detail

### toolkit-time

- It never answers "what time is it?". That is on purpose: libraries take
  values, not clocks.
- No time zones or calendars. Use jiff at the edges.
- `wait`, `Deadline`, and `LeaseRequest` use Tokio time, so they need a Tokio
  runtime. In paused tests they follow paused time.

### time-server-sdk

- It is only as correct as its source: if the server's clock is wrong, every
  client is wrong.
- A new process is unsynced until its first sync. Use `wait_synced` if that
  matters.
- Unsynced readings come from the OS clock and can be hours wrong on edge
  devices. They are marked, but code must check the state.
- Rare jumps: `FirstSync`, `NewEpoch` (tests), `Recovery`.
- Two synced Gears can differ by up to about twice `max_error`.
- Sending epochs in headers, and the public route for edge devices, are not
  built yet.

### std::time

- `SystemTime` jumps with every change of the OS clock, and says nothing about
  how good it is.
- On some platforms, `Instant` stops while the machine sleeps.
- `thread::sleep` blocks an async runtime and ignores paused time.

### tokio::time

- Pausing works for one runtime only. Other processes keep real time.
- Paused time jumps forward while the runtime waits on real I/O, so tests with
  sockets or database pools cannot use it.
- It has no wall clock at all.
- `interval` runs all missed ticks at once by default (`Burst`), and `timeout`
  returns Tokio's own error type. `toolkit_time::wait` fixes both.

### chrono

- `Utc::now` and `Local::now` read the OS clock directly.
- Zone support needs `chrono-tz`; arithmetic on local times across DST is easy
  to get wrong.
- No notion of shared time or quality.

### jiff

- The best choice for zones and calendars: `Zoned`, DST-aware spans, explicit
  disambiguation for gaps and overlaps.
- Still reads the OS clock for `now()`; convert from `GearsTime` instead
  (`jiff::Timestamp::from_nanosecond(gears.as_timestamp().unix_nanos())`).
- Needs a time zone database (bundled or system); a lookup may touch the file
  system the first time.

## The four checks

1. **Toolkit libraries work with toolkit-time values.** `toolkit-db` takes
   `Timestamp` values (`DbNow::value_at`, `DbClock::from_fn`,
   `DbClock::fixed`) and never reads a clock. `GearsClock::db_clock()` connects
   the two. The HTTP stack uses `Deadline` and the `x-request-timeout` header.
   No library depends on the SDK
   ([ADR 0006](../../../../docs/adrs/time/0006-crate-layout.md)).
2. **Time can move forward and back for the whole distributed system.** The
   time server's `adjust` starts a new epoch. Every client jumps on its next
   sync, forward or back, and `status` shows every client's epoch. Tested in
   `time-server/tests/global_time.rs`
   ([ADR 0009](../../../../docs/adrs/time/0009-testing-time.md)).
3. **Timeouts and durations do not change when the wall clock moves.**
   `wait::*` and `Deadline` use Tokio's monotonic clock, metrics use
   `std::time::Instant`, and Gears time counts on the machine's boot clock and
   ignores OS clock steps while synced. Tested in
   `an_os_clock_step_does_not_move_gears_time`
   ([ADR 0001](../../../../docs/adrs/time/0001-one-time-api.md)).
4. **Summer/winter time does not matter.** Every value is a UTC instant or an
   exact duration. The one weak spot is MySQL `CURRENT_TIMESTAMP(6)` in `DbNow`
   when the session time zone is not UTC (known issue)
   ([ADR 0007](../../../../docs/adrs/time/0007-utc-and-daylight-saving.md)).
