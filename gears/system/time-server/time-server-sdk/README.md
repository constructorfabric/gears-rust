# time-server-sdk

**The one import for time in Gear code.** Every Gear that needs the current
time, a timeout, or a sleep uses this crate, and nothing else.

It contains:

- **`GearsClock`**: the object you ask "what time is it?". There is one per
  process, shared by all Gears in that process.
- **`GearsTime`**: the answer. A value, like a date written on paper.
- **`wait`**: `sleep`, `timeout`, `interval`, re-exported from `toolkit-time`.
  A thin wrapper over Tokio.
- Everything else from [`toolkit-time`](../../../../libs/toolkit-time/README.md)
  (`Timestamp`, `Deadline`, `Stopwatch`, ...), re-exported.
- **`TimeServerApi`**: the contract of the optional
  [time server](../time-server/README.md).

More: [DESIGN](../docs/DESIGN.md), [decisions](../../../../docs/adrs/time/README.md),
[comparison with `std`, Tokio, chrono and jiff](../docs/TIME-LIBRARIES.md).

## Clock and time: what is the difference?

| | `GearsClock` | `GearsTime` |
| --- | --- | --- |
| What it is | An object that knows the time | A value: one moment |
| Like | The clock on the wall | A time written on paper |
| How many | One per process | As many as you want |
| Changes by itself | Yes, it keeps running and syncs | No, never |
| Where you keep it | In your Gear, from `GearsClock::attach` | In variables, database rows, messages |

## Which function to use

| You want to... | Use |
| --- | --- |
| Know the current time, to store it or compare it with another process | `clock.now()` → `GearsTime` |
| Also know how good that time is | `clock.reading()` → epoch, state, error bound |
| Wait 5 seconds | `time_server_sdk::wait::sleep(Duration::from_secs(5))` |
| Give up after 2 seconds | `wait::timeout(Duration::from_secs(2), fut)` or a `Deadline` |
| Run something every minute | `wait::interval(Duration::from_secs(60))` |
| Measure how long something took | `Stopwatch` |
| Wait until a moment in Gears time (for example "at 10:00") | `clock.sleep_until(time)` |
| Use "now" in a SQL statement on shared rows | `clock.db_clock()` (feature `db`) |
| Order events across machines | `clock.hlc_tick()`, `clock.hlc_observe(..)` |

`sleep`, `timeout`, and `interval` use the machine's monotonic clock (a
stopwatch nobody can set). So changing the computer's clock, or summer/winter
time, does not change how long they wait.

## Use in a Gear

```rust,ignore
use time_server_sdk::{wait, Duration, GearsClock};

#[toolkit::consumes(contract = time_server_sdk::TimeServerApi, from = "time-server")]
#[toolkit::gear(name = "billing", capabilities = [db])]
pub struct Billing { /* ... */ }

async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
    let clock = GearsClock::attach(ctx)?;   // the process's one clock
    let now = clock.now();                   // a GearsTime; never waits
    let reading = clock.reading();           // also: epoch, state, error bound
    let repo = InvoiceRepository::with_clock(clock.db_clock()); // feature `db`

    // Waiting uses the same import.
    wait::sleep(Duration::from_millis(100)).await;
    Ok(())
}
```

When no time server is deployed, the clock can sync from the Gear's database:

```rust,ignore
clock.add_source(Arc::new(time_server_sdk::DatabaseSource::new(ctx.db_required()?)));
```

## Configuration

One section for the whole process (not one per Gear):

```yaml
gears:
  gears-time:
    config:
      sync_interval: 64s     # how often to sync; use 1s in e2e tests that move time
      max_error: 3s          # samples with a larger error are ignored
      trusted_keys:          # public keys of the time server (from its status)
        - { key_id: "2027-04", public_key: "<base64 SEC1 P-256>" }
      require_signature: true
```

All keys and their defaults are in [DESIGN §3.8](../docs/DESIGN.md#38-deployment-topology).

## Where the time comes from

The clock tries these sources, in this order:

1. The time server, if one is registered.
2. The database, if you added a `DatabaseSource`.
3. The OS clock. Readings are then marked `Unsynced`, and the clock logs a
   warning (at most once a minute).

## Features

| Feature | Default | Adds |
| --- | --- | --- |
| `rest-client` | yes | REST client used by `#[toolkit::consumes]` |
| `rest-server` | no | Route registration, used by the time server |
| `db` | no | `DatabaseSource`, `GearsClock::db_clock()` |
| `testing` | no | `SimHost`, `run_simulation` (simulated hosts on paused time) |

## Promises and limits

| Promise | Limit |
| --- | --- |
| Reading the time never waits | `sync_now`, `wait_synced`, and `sleep_until` wait, because that is their job |
| Time never goes backward within an epoch | It can jump on a new epoch (a test moved time), on the first sync, and when leaving the OS fallback. Each jump is logged and published as an event |
| Synced readings are within `max_error` of the server | Only as correct as the server's clock |
| Works without a server | Uses the database, then the OS clock; OS readings are `Unsynced` |
