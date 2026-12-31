# toolkit-time

Time **values and pure functions** for Gears.

- A *value* is something like a date written on paper: [`Timestamp`],
  [`GearsTime`], [`Deadline`]. You can create one in a test.
- A *pure function* gives a result that depends only on its arguments. For
  example, [`Discipline::apply`] takes a clock state and a new sample and
  returns the corrected state.

This crate does **not** read the computer's date and time, does no I/O, and
defines no traits. The only exception is the small [`wait`] module, a thin
wrapper over Tokio's timers (see below).

Things that need state, I/O, or a background task are in
[`time-server-sdk`](../../gears/system/time-server/time-server-sdk/README.md):
the `GearsClock`, syncing with the time server or the database, and the
fallback to the OS clock. The reasons for this split are in
[ADR 0006](../../docs/adrs/time/0006-crate-layout.md).

## Do not import this crate in Gear code

Gear code imports `time_server_sdk` only. The SDK re-exports everything in this
crate, so `time_server_sdk::Timestamp` and `time_server_sdk::wait::sleep` work.
One import means fewer ways to make a mistake
([ADR 0001](../../docs/adrs/time/0001-one-time-api.md)). Libraries such as
`toolkit-db` use this crate directly, because they only need values.

## Which time to use

| You want to... | Use |
|---|---|
| Wait, or give up after some time | [`wait::sleep`], [`wait::timeout`], [`wait::interval`], [`Deadline`] |
| Measure how long something took (metrics, logs) | [`Stopwatch`] |
| Know if a lease you got from another service is still safe to use | [`LeaseRequest`], [`LocalLease`] |
| Know the current time, to store it or compare it with another process | `GearsClock::now()` → [`GearsTime`] (in the SDK) |
| Use "now" in a SQL statement on shared rows | `toolkit_db::time::DbClock` |
| Know if event A happened before event B on another machine | [`Hlc`], through `GearsClock::hlc_*` |

## The `wait` module

[`wait`] has the Tokio functions that Gears need, and nothing more:
[`wait::now`], [`wait::sleep`], [`wait::sleep_until`], [`wait::timeout`],
[`wait::interval`].

- They use Tokio's monotonic clock. Changing the computer's date, NTP, or
  summer/winter time does not change how long they wait.
- They work with paused time in tests (`#[tokio::test(start_paused = true)]`).
- [`wait::timeout`] returns our [`TimeError::Timeout`], not a Tokio type.
- [`wait::interval`] skips ticks it missed (for example after the process was
  paused) instead of firing them all at once.

The clock lint (`make check-clock-lint`, rules in
`tools/clock-lint/rules.toml`) bans direct `tokio::time` calls, and reads of
the OS clock, in the crates it checks.

## Contents

| Item | Kind | Purpose |
|---|---|---|
| [`Timestamp`] | value | UTC instant, RFC 3339 on the wire, no `now()` |
| [`GearsTime`] | value | A moment on the shared timeline; a distinct type so it is not mixed up with OS time |
| [`Epoch`] | value | Timeline generation; increments on deliberate jumps (test shifts) |
| [`GearsTimeReading`], [`SyncState`], [`SourceKind`] | values | One reading with its error bound and where it came from |
| [`LocalTime`] | value | A position on the process-local, never-jumping timeline |
| [`Sample`] | value + pure fns | One answer from a source, with its error bound. `from_exchange` does the NTP-style math: the answer was made between sending and receiving, so the error is half the round trip |
| [`Discipline`], [`DisciplinePolicy`], [`Correction`] | value + pure fns | Maps local time to Gears time and keeps it monotonic: step forward, slew back, jump on a new epoch |
| [`Hlc`] | value + pure fns | Hybrid logical clock: `tick`, `observe` with a maximum offset |
| [`Interval`], [`agree`] | value + pure fn | Finds the time most sources agree on (Marzullo's algorithm) |
| [`wait`] | module | Thin wrapper over Tokio timers: `sleep`, `timeout`, `interval` |
| [`Deadline`], [`encode_timeout`], [`decode_timeout`] | value | Local deadlines on Tokio time; the `x-request-timeout` header |
| [`LeaseRequest`], [`LocalLease`] | value | A lease is valid from when *we sent* the request, not when the answer came, so it is never too long (Gray and Cheriton) |
| [`Stopwatch`] | value | Elapsed time for metrics only |

## Features

| Feature | Adds |
|---|---|
| `chrono` | Conversions between [`Timestamp`] and `chrono::DateTime<Utc>` |

## Examples

Gears time is monotonic. A sample that is behind never moves it back; the
clock runs up to 1% slow until it meets the sample's timeline:

```rust
use toolkit_time::{
    Correction, Discipline, DisciplinePolicy, Duration, Epoch, LocalTime, Sample, SourceKind,
    Timestamp,
};

let at = |s: &str| Timestamp::parse_rfc3339(s).unwrap();
let local = |s: u64| LocalTime::from_elapsed(Duration::from_secs(s));
let sample = |t: &str, l: u64| Sample {
    source_time: at(t),
    local: local(l),
    error: Duration::from_millis(5),
    epoch: Epoch::INITIAL,
    source: SourceKind::Server,
};

let policy = DisciplinePolicy::default();
let clock = Discipline::new(sample("2027-04-05T10:00:00Z", 0));
// Ten seconds later the server says only nine have passed.
let (clock, correction) = clock.apply(sample("2027-04-05T10:00:09Z", 10), local(10), policy);
assert!(matches!(correction, Correction::Slew { .. }));
assert_eq!(clock.read(local(10)), at("2027-04-05T10:00:10Z"));
assert!(clock.read(local(11)) > clock.read(local(10)));
```

A local deadline that also travels to the next service:

```rust
use toolkit_time::{Deadline, Duration};

# #[tokio::main(flavor = "current_thread")]
# async fn main() {
let deadline = Deadline::after(Duration::from_secs(2));
let header = deadline.to_header_value();
let result = deadline.run(async { 42 }).await;
assert_eq!(result, Ok(42));
assert!(header.ends_with('m') || header.ends_with('u') || header.ends_with('S'));
# }
```

## Daylight saving time

Nothing in this crate is affected by summer and winter time. [`Timestamp`] and
[`GearsTime`] are UTC instants, and [`Deadline`], [`Stopwatch`] and
[`LocalTime`] measure elapsed time. Time zones belong only in presentation and
in rules that people define in local time; see
[ADR 0007](../../docs/adrs/time/0007-utc-and-daylight-saving.md).
