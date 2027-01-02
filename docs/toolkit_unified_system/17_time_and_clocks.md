# Time and clocks in Gears

How to read the time, wait, store times, and test time in a Gear.

**The one rule:** Gear code imports time only from `time_server_sdk`. It has
the clock (`GearsClock`), the time values (`GearsTime`, `Timestamp`,
`Deadline`, ...), and the waiting functions (`wait::sleep`, `wait::timeout`,
`wait::interval`). A lint bans the other ways.

Why: [docs/adrs/time/](../adrs/time/README.md). Comparison with `std::time`,
`tokio::time`, chrono, and jiff:
[TIME-LIBRARIES](../../gears/system/time-server/docs/TIME-LIBRARIES.md).

<!-- toc -->

- [What do you need?](#what-do-you-need)
- [Understanding clocks](#understanding-clocks)
- [Gears time](#gears-time)
  - [Attach the clock](#attach-the-clock)
  - [Read now](#read-now)
  - [Wait for a Gears time](#wait-for-a-gears-time)
  - [Order events across processes](#order-events-across-processes)
  - [Store and exchange timestamps](#store-and-exchange-timestamps)
  - [Configure](#configure)
- [Waiting and timeouts](#waiting-and-timeouts)
  - [Share a deadline](#share-a-deadline)
  - [Schedule periodic work](#schedule-periodic-work)
  - [Hold a lease locally](#hold-a-lease-locally)
- [Time on shared state](#time-on-shared-state)
  - [Compare in the database](#compare-in-the-database)
  - [Fenced leases](#fenced-leases)
  - [Retention](#retention)
  - [Database specifics](#database-specifics)
- [Operational time](#operational-time)
- [Daylight saving and time zones](#daylight-saving-and-time-zones)
- [Testing](#testing)
  - [Test tiers](#test-tiers)
  - [Simulate a cluster](#simulate-a-cluster)
  - [Simulate clock changes](#simulate-clock-changes)
  - [Database tests](#database-tests)
  - [Shift time end to end](#shift-time-end-to-end)
- [Observability](#observability)
- [Clock lint](#clock-lint)
- [Common mistakes](#common-mistakes)
- [Developer checklist](#developer-checklist)

<!-- /toc -->

## What do you need?

All names below come from `time_server_sdk`.

| You want to... | Use | Section |
| --- | --- | --- |
| Know the current time, to store it or compare it with another process | `clock.now()` → `GearsTime` | [Gears time](#gears-time) |
| Wait, give up after some time, or repeat something | `wait::sleep`, `wait::timeout`, `wait::interval`, `Deadline` | [Waiting and timeouts](#waiting-and-timeouts) |
| Know if a lease is still safe to use | `LeaseRequest`, `LocalLease` | [Hold a lease locally](#hold-a-lease-locally) |
| Know if a shared database row has expired | `clock.db_clock()` → `toolkit_db::time::DbClock` | [Time on shared state](#time-on-shared-state) |
| Measure how long something took, for metrics | `Stopwatch` | [Operational time](#operational-time) |
| Know if event A happened before event B on another machine | `clock.hlc_tick()`, `clock.hlc_observe(..)` | [Order events](#order-events-across-processes) |

`GearsClock` and `GearsTime` are different things:

- `GearsClock` is the **object** you ask. Like the clock on the wall. There is
  one per process.
- `GearsTime` is the **answer**. Like a time written on paper. It never
  changes.

## Understanding clocks

A **wall clock** gives a date and time in UTC. The system corrects it, so it
can jump forward or backward. A **monotonic clock** works like a stopwatch:
corrections leave it alone, but its readings mean nothing outside the process.

A 30-second timeout with a correction after 10 seconds (each `-` is 10 s,
`|` marks the correction):

```text
Clock change       Wait using wall time      Wait using elapsed time
No change          -|--        30 s          -|--   30 s
Forward 60 s       -|          10 s          -|--   30 s
Backward 60 s      -|--------  90 s          -|--   30 s
```

So for waiting we use the monotonic clock. That is what `wait::*` does.

Two machines have two wall clocks. When machine A writes a time and machine B
compares it with its own clock, the answer includes the difference between the
two clocks. Gears time removes most of that difference: every process syncs
with one shared source. And Gears time does not jump when the OS clock jumps.

## Gears time

### Attach the clock

```rust,ignore
use time_server_sdk::GearsClock;

#[toolkit::consumes(contract = time_server_sdk::TimeServerApi, from = "time-server")]
#[toolkit::gear(name = "billing", capabilities = [db])]
pub struct Billing { clock: OnceLock<GearsClock> }

async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
    let clock = GearsClock::attach(ctx)?; // the process's one clock
    // Optional, for deployments without a time server:
    // clock.add_source(Arc::new(time_server_sdk::DatabaseSource::new(ctx.db_required()?)));
    // Only if this Gear must not start on unsynced time:
    // clock.wait_synced(Duration::from_secs(10)).await.ok();
    self.clock.set(clock).ok();
    Ok(())
}
```

Every Gear in the process gets the same clock. `#[toolkit::consumes]` lets the
clock find a time server in another process. Without a server, the clock uses
the database source (if you added it), then the OS clock.

### Read now

```rust,ignore
let now: GearsTime = clock.now();           // never waits
let reading = clock.reading();              // + epoch, state, source, uncertainty
match reading.state {
    SyncState::Synced | SyncState::Holdover => { /* within max_error */ }
    SyncState::Unsynced => { /* OS clock; decide whether to act */ }
}
// Where acting early is unsafe, use the lower bound:
let safe_to_expire = reading.earliest().is_some_and(|t| t >= expires_at);
```

Within an epoch, Gears time never goes backward. It can jump in three cases:

- the time server started a new epoch (a test moved time);
- the first sync after start;
- the first good sync after running on the OS clock.

`clock.subscribe()` reports each jump as a `ClockEvent`.

Tip: read the clock once and pass the `GearsTime` value into your decision
functions. Then you can test those functions with plain values.

### Wait for a Gears time

```rust,ignore
clock.sleep_until(invoice.due_at).await;   // re-checks after every jump
```

- To wait **for some time** ("30 seconds"), use `wait::sleep`.
- To wait **until a moment** ("at 2027-05-01T00:00Z"), use
  `clock.sleep_until`. When a test moves time, it wakes and checks again.

### Order events across processes

```rust,ignore
let stamp = clock.hlc_tick();                       // outgoing message / local event
let merged = clock.hlc_observe(received_stamp)?;    // incoming message
```

Gears time is correct within seconds, so it cannot tell which of two events a
few milliseconds apart came first. An HLC (hybrid logical clock) can, when one
event caused the other. See
[ADR 0008](../adrs/time/0008-ordering-events.md).

### Store and exchange timestamps

- `GearsTime` and `Timestamp` are written as RFC 3339 in UTC, with `Z`, for
  example `2027-04-05T10:00:00.123Z`.
- Databases often keep only microseconds. Round on purpose: `ceil_to_micros`
  (up) for expiry times, `floor_to_micros` (down) for "last seen alive".
- To read Gears time back from storage, use `GearsTime::from_timestamp`.
- Libraries take values, not clocks: pass `clock.now().as_timestamp()` or
  `clock.db_clock()`.

### Configure

One section for the whole process. The first Gear that attaches reads it:

```yaml
gears:
  gears-time:
    config:
      sync_interval: 64s        # 1s in e2e tests that shift time
      max_error: 3s
      trusted_keys: [{ key_id: "2027-04", public_key: "<base64 SEC1 P-256>" }]
      require_signature: true
```

All keys: [DESIGN § Deployment Topology](../../gears/system/time-server/docs/DESIGN.md#38-deployment-topology).

## Waiting and timeouts

Use `time_server_sdk::wait`:

```rust,ignore
use time_server_sdk::{wait, Duration};

wait::sleep(Duration::from_secs(1)).await;
let answer = wait::timeout(Duration::from_secs(2), call()).await?; // Err(TimeError::Timeout)
let mut ticks = wait::interval(Duration::from_secs(60));           // skips missed ticks
```

These are thin wrappers over Tokio. They use the monotonic clock, so changing
the computer's clock does not change how long they wait. Tests can pause them
(`#[tokio::test(start_paused = true)]`). Libraries that use Tokio inside (for
example hyper or sqlx) follow the same paused time.

Why a wrapper and not Tokio directly: one import, our error type, and a safe
default for `interval`. See [ADR 0001](../adrs/time/0001-one-time-api.md).

### Share a deadline

Create one `Deadline` at the start of a request and pass the value to every
step. For a five-second limit, a lookup that takes two seconds leaves three
seconds for the next step.

```rust,ignore
use time_server_sdk::{Deadline, Duration, TimeError};

async fn handle() -> Result<(), TimeError> {
    let deadline = Deadline::after(Duration::from_secs(5));
    let customer = deadline.run(lookup()).await?;
    // Give the provider at most 500 ms, never more than the request has left.
    deadline.within(Duration::from_millis(500)).run(notify(customer)).await?;
    Ok(())
}
# async fn lookup() -> u32 { 1 }
# async fn notify(_: u32) {}
```

To pass it to another service, send `deadline.to_header_value()` in the
`x-request-timeout` header and rebuild it with `Deadline::from_header_value`.
The header carries the **remaining duration**, so the clocks of the two
machines never need to agree. When `run` times out it drops the future; the
other service may already have done the work, so retry only with an
idempotency key.

### Schedule periodic work

Use `wait::interval`. It uses `MissedTickBehavior::Skip`. If you need another
behavior, call `set_missed_tick_behavior` on the result.

What "missed ticks" means: an interval starts at 09:00 with a one-minute
period. The process is paused until 09:03:30, so three checks are due. Every
behavior runs one check at once. Then:

| `MissedTickBehavior` | The other two checks | Next scheduled check |
| --- | --- | --- |
| `Skip` | Discarded | 09:04:00 |
| `Delay` | Discarded, schedule restarts | 09:04:30 |
| `Burst` (Tokio's default) | Run back to back | 09:04:00 |

`Skip` is right when each run handles everything that is due. When many
workers start at the same time, add a random delay at start. Tie periodic work to the Gear's
[cancellation token](08_lifecycle_stateful_tasks.md#cancellationtoken-usage).
For schedules at a calendar time, see
[Daylight saving and time zones](#daylight-saving-and-time-zones).

### Hold a lease locally

Record the moment **before** sending the claim:

```rust,ignore
use time_server_sdk::{Duration, LeaseRequest};

let ttl = Duration::from_secs(30);
let request = LeaseRequest::begin();
// ... send the claim; the authority grants it for `ttl` ...
let lease = request.granted(ttl, Duration::from_secs(3));
lease.renew_at(1.0 / 3.0).sleep().await; // time to renew
if !lease.is_valid() { /* stop working */ }
```

Why before sending: the other side starts the lease when it *receives* the
request, which is later. So our deadline, `sent_at + ttl − margin`, is always
earlier than the real one. The local lease only tells you when to stop. Only a
[fenced write](#fenced-leases) proves you still own the job.

## Time on shared state

### Compare in the database

The write and the check must use the same "now". Keep a `DbClock` in the
repository and give it Gears time:

```rust,ignore
use toolkit_db::time::DbClock;

let repo = TurnRepository::with_clock(clock.db_clock()); // Gears time (default for Gear code)
// or DbClock::database(): the database server's clock, exact but cannot be shifted

// In a statement
let now = self.clock.at(runner);
update.col_expr(Column::LastProgressAt, now.value());          // write
query.filter(now.older_than(Column::LastProgressAt, timeout)); // check
```

- With Gears time, when an end-to-end test moves time, these checks move too.
- Two synced Gears can differ by up to about twice `max_error`. So timeouts
  and grace periods must be at least that long.
- `DbNow` offers `value`, `after`, `shifted`, `reached`, `not_reached`,
  `older_than`, and `past_retention`.
- Put the check on the `SELECT` **and** on the `UPDATE` that follows it. The
  row may change between the two.
- Example: the Mini Chat turn repository.

Why, and when to use the database clock instead:
[ADR 0005](../adrs/time/0005-time-on-shared-rows.md).

### Fenced leases

A *fence* stops an old worker from writing after another worker took its job.
The table needs three columns:

- `holder`: a new UUID for every claim;
- `fence`: a number that grows on every claim;
- `expires_at`: when the claim ends.

```rust,ignore
use toolkit_db::time::{LeaseColumns, assign};

const LEASE: LeaseColumns<Column> = LeaseColumns {
    holder: Column::Holder,
    fence: Column::Fence,
    expires_at: Column::ExpiresAt,
};

// Claim
let claim_id = Uuid::new_v4();
let request = LeaseRequest::begin();
let now = clock.at(&conn);
let claimed = assign(Entity::update_many(), LEASE.claim(&now, claim_id, ttl))
    .filter(Column::Id.eq(id))
    .filter(LEASE.claimable(&now))
    .secure().scope_with(&scope).exec(&conn).await?
    .rows_affected == 1;
let lease = request.granted(ttl, margin);

// Every protected write
let now = clock.at(&conn);
let written = Entity::update_many()
    .col_expr(Column::Result, Expr::value(result))
    .filter(Column::Id.eq(id))
    .filter(LEASE.held_by(&now, claim_id))
    .secure().scope_with(&scope).exec(&conn).await?
    .rows_affected == 1;
if !written { /* another worker took over; discard the result */ }
```

Send the `fence` to other systems too, so they can refuse a request with a
lower one. Use `LEASE.renew` and `LEASE.release` to renew and give back a
lease.

### Retention

Deleting data cannot be undone, so use
`now.past_retention(column, retention, grace)` with a grace period above zero.
The grace covers clock error and rows written before a migration.

### Database specifics

- PostgreSQL: database-clock mode uses `clock_timestamp()` (the real time),
  not the start of the transaction.
- MySQL: uses `CURRENT_TIMESTAMP(6)`, which depends on the session time zone.
  sqlx sets UTC by default. Changing to `UTC_TIMESTAMP(6)` is a known issue.
- SQLite: writes RFC 3339 text and compares with `julianday()`, about 1 ms
  precise.
- Use exact intervals (seconds), never calendar intervals ("1 day").
- `toolkit_db::time::database_time(runner)` reads the database clock once.
  The SDK's `DatabaseSource` uses it.

## Operational time

Use `Stopwatch` for latency metrics, benchmarks, and watchdogs. It reads the
real monotonic clock, so paused Tokio time does not affect it. Do not use it
for business decisions.

```rust,ignore
use time_server_sdk::Stopwatch;

let watch = Stopwatch::start();
// ... the measured work ...
let elapsed_seconds = watch.elapsed().as_secs_f64();
# let _ = elapsed_seconds;
```

## Daylight saving and time zones

Summer and winter time do not change UTC, Unix time, Gears time, `wait::*`, or
`Stopwatch`. Store, send, and compare only UTC times and exact durations.

- Never use `OffsetDateTime::now_local` or `chrono::Local::now` (the clock lint
  bans them).
- Never use calendar units ("1 day") in SQL intervals on shared rows; on
  PostgreSQL they follow the session zone and can be 23 or 25 hours.
- For "every day at 09:00 Europe/Berlin": each time, compute the next run as a
  UTC time with `jiff`, then `clock.sleep_until` it.
  - In spring, the clock skips an hour. A time inside that hour runs at the
    first valid time after it.
  - In autumn, an hour repeats. A time inside that hour runs once, the first
    time.

Details: [ADR 0007](../adrs/time/0007-utc-and-daylight-saving.md).

## Testing

### Test tiers

| Tier | What runs | Time control |
| --- | --- | --- |
| 1. Pure functions | Decisions taking a `GearsTime`; `Discipline`, `Hlc` | Pass values |
| 2. Components and simulated clusters | In-memory fakes; `GearsClock`s on `SimHost`s with an in-process time server | `run_simulation`: paused Tokio with a real-time limit |
| 3. Database integration | Real database on real Tokio time | `DbClock::from_fn` / `DbClock::fixed` |
| 4. End to end | Separate processes, `time-server` in test mode | `adjust`, `sync_interval: 1s` |

Warning: paused Tokio time jumps forward when all tasks are waiting, **also
when they wait for real I/O**. So tier 2 tests must not use sockets or
database pools: their timeouts would fire at once.

### Simulate a cluster

```rust,ignore
use time_server_sdk::testing::{SimHost, run_simulation};

run_simulation(Duration::from_secs(60), || async {
    let server = /* TimeService + TimeServerLocalClient, test mode */;
    let edge = SimHost::new("edge", t0 + SignedDuration::hours(2)); // OS clock 2 h ahead
    let clock = edge
        .clock(GearsClock::builder(GearsTimeConfig::for_tests()).server(server.clone()))
        .start()?;
    wait::sleep(Duration::from_secs(2)).await;
    assert_eq!(clock.reading().state, SyncState::Synced);
});
```

The full reference is `gears/system/time-server/time-server/tests/global_time.rs`.

### Simulate clock changes

- `host.step_os_clock(delta)` steps a simulated host's OS clock; synced Gears
  time must not move.
- `adjust` on the in-process server shifts Gears time with a new epoch; every
  clock jumps on its next sync.
- Cover just before, at and after each boundary, and both directions.

### Database tests

Run on real time (tier 3) and bind a hand-set time with `DbClock::from_fn`
over an `Arc<Mutex<Timestamp>>` to jump past expirations, as
`libs/toolkit-db/tests/db_time.rs` and the Mini Chat turn repository tests do.
This is the same path Gears time takes in production.

### Shift time end to end

1. `time-server` with `test_mode: true`; all Gears with `sync_interval: 1s` and
   the server's public key from `status` in `trusted_keys`.
2. `POST /time-server/v1/platform/adjust` with `shift_micros` or `set_to`.
3. After a second, `status` must list every client on the new epoch.

Move time back only to reset, or with clean data: after moving back, older
rows look like they are in the future. Details:
[ADR 0009](../adrs/time/0009-testing-time.md).

## Observability

| Metric | Meaning |
| --- | --- |
| `gears_time.sync.rounds` (`source`, `outcome`) | Sync attempts; `outcome="fallback"` means following the OS clock |
| `gears_time.corrections` (`kind`) | Steps, slews, jumps, stale epochs |
| `gears_time.jumps` (`reason`) | `new_epoch`, `first_sync`, `recovery` |
| `gears_time.os_clock.steps`, `.step.size` | OS clock steps seen by the process (`watch_os_clock`) |
| `gears_time.process.suspensions`, `.suspension.duration` | Periods the process did not run |

Logs: a warning at most every `warn_every` while unsynced; info on jumps and on
syncing again. Host synchronization status comes from the node exporter's
`timex` collector. The time server's `status` shows every client's epoch and
offset.

## Clock lint

The clock lint makes the one rule automatic. Crates listed in
`tools/clock-lint/rules.toml` get a generated `clippy.toml` with two levels:

- **Base** (`crates`): bans direct reads of the OS clock, such as
  `SystemTime::now`, `OffsetDateTime::now_utc`, `chrono::Utc::now`,
  `std::time::Instant::now`, and `std::thread::sleep`. Today:
  `event-broker-server`.
- **Strict** (`strict_crates`): the base rules, plus direct `tokio::time`
  calls (`sleep`, `sleep_until`, `timeout`, `timeout_at`, `interval`,
  `interval_at`, `Instant::now`). Use `wait::*` instead. Today:
  `toolkit-time`, `time-server-sdk`, `time-server`.

To add a crate, put its path in the list and run `make clock-lint`.
`make check-clock-lint` fails when a generated file is out of date. When an
exception is justified, mark it where it happens, with a reason:

```rust,ignore
#[allow(clippy::disallowed_methods, reason = "operational latency metric")]
let started = std::time::Instant::now();
```

## Common mistakes

- **Reading `SystemTime::now` or `Utc::now` for a value another process
  compares.** Use `GearsClock::now()`.
- **Ignoring `SyncState::Unsynced`** for a decision that must not run on OS
  time. Check the reading or `wait_synced` in `init`.
- **Waiting until a moment with `wait::sleep`.** When a test moves time, it
  does not wake. Use `clock.sleep_until`.
- **Importing `tokio::time` or `toolkit_time` in Gear code.** Use
  `time_server_sdk`.
- **A simulated test touches a database or socket.** Timeouts fire instantly.
  Move it to tier 3.
- **A heartbeat is written with one clock and checked with another.** Both
  sides use the same `DbClock`.
- **A protected write ignores `rows_affected`.** Fencing then protects nothing.
- **A deadline is sent as a wall-clock time.** Send the remaining duration.
- **Calendar intervals in SQL.** Use exact durations.

## Developer checklist

- [ ] Time comes only from `time_server_sdk` (no `tokio::time`, no OS clock).
- [ ] Each use of time matches a row in [What do you need?](#what-do-you-need).
- [ ] "Now" comes from `GearsClock` (or a passed `GearsTime`), never the OS.
- [ ] Shared-row expiry is written and checked with the same `DbClock`.
- [ ] Protected writes filter on `held_by` and check `rows_affected`.
- [ ] Margins are at least twice `max_error`.
- [ ] "Until a moment" uses `clock.sleep_until`; "for some time" uses `wait::sleep`.
- [ ] Only UTC instants and exact durations are stored and compared.
- [ ] Tests cover just before, at and after each boundary, both shift
      directions, and an OS clock step.
- [ ] Operational measurements use `Stopwatch`.
