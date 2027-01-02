---
description: "Design of Gears time: values in toolkit-time, the shared GearsClock in time-server-sdk with its sync loop, sources and monotonic discipline, and the time server Gear with signed samples, client reports and test-mode adjustment."
---

<!-- cpt:
version: 1.0.0
status: draft
module: time-server
system: cf
-->

# Technical Design — Time Server and Gears Time

<!-- toc -->

- [1. Architecture Overview](#1-architecture-overview)
  - [1.1 Architectural Vision](#11-architectural-vision)
  - [1.2 Architecture Drivers](#12-architecture-drivers)
  - [1.3 Architecture Layers](#13-architecture-layers)
- [2. Principles & Constraints](#2-principles--constraints)
  - [2.1 Design Principles](#21-design-principles)
  - [2.2 Constraints](#22-constraints)
- [3. Technical Architecture](#3-technical-architecture)
  - [3.1 Domain Model](#31-domain-model)
  - [3.2 Component Model](#32-component-model)
  - [3.3 API Contracts](#33-api-contracts)
  - [3.4 Internal Dependencies](#34-internal-dependencies)
  - [3.5 External Dependencies](#35-external-dependencies)
  - [3.6 Interactions & Sequences](#36-interactions--sequences)
  - [3.7 Database schemas & tables](#37-database-schemas--tables)
  - [3.8 Deployment Topology](#38-deployment-topology)
- [4. Additional context](#4-additional-context)
  - [Observability](#observability)
  - [Testing](#testing)
  - [Phases](#phases)
  - [Known issues](#known-issues)
- [5. Traceability](#5-traceability)

<!-- /toc -->

## 1. Architecture Overview

### 1.1 Architectural Vision

Gears time is one timeline that all Gears share. The design has three parts:

1. **`toolkit-time`** holds values (`GearsTime`, `Timestamp`, `Deadline`, ...)
   and pure functions (the math of syncing, the "never backward" rules). It
   reads no clock and does no I/O, so it is easy to test.
2. **`time-server-sdk`** is compiled into every Gear. It holds the
   `GearsClock`: one per process. The clock answers reads locally and never
   blocks. In the background it syncs with the best source it can reach: the
   time server, the Gear's database, or, as a last resort, the OS clock (with
   warnings). The SDK is also the one import for waiting: `sleep`, `timeout`,
   `interval` (a thin wrapper over Tokio).
3. **`time-server`** is a small Gear. It signs every answer, and in test mode it
   can move time for all clients by starting a new epoch.

Short version: values below, behavior above, one clock per process, and one
optional server for agreement.

### 1.2 Architecture Drivers

#### Functional Drivers

| Requirement | Design Response |
| --- | --- |
| `cpt-cf-time-server-fr-distinct-type` | `GearsTime` in `toolkit-time`, no `From<Timestamp>` (§3.1) |
| `cpt-cf-time-server-fr-non-blocking` | `ArcSwap` state, atomic floor; only `sync_now`/`wait_synced` wait (§3.2, §3.6) |
| `cpt-cf-time-server-fr-monotonic` | `Discipline` step/slew/jump rules plus per-generation floor (§3.1, §3.6) |
| `cpt-cf-time-server-fr-quality` | `GearsTimeReading` with epoch, state, source, uncertainty (§3.1) |
| `cpt-cf-time-server-fr-one-clock` | `GearsClock::attach` reuses the clock in `ClientHub` under a process-wide lock (§3.2) |
| `cpt-cf-time-server-fr-hlc` | `Hlc` values and per-process HLC state with an offset cap (§3.1, §3.2) |
| `cpt-cf-time-server-fr-sources` | `TimeSource` list sorted server → database; OS fallback (§3.2, §3.6) |
| `cpt-cf-time-server-fr-warnings` | Rate-limited warning, `Unsynced` event, fallback metric (§4) |
| `cpt-cf-time-server-fr-signed-samples` | ECDSA P-256 over a fixed payload with nonce and epoch (§3.3) |
| `cpt-cf-time-server-fr-contract` | Platform-plane `TimeServerApi` with REST projection (§3.3) |
| `cpt-cf-time-server-fr-client-reports` | Reports in sample requests, kept per client, returned by `status` (§3.2, §3.3) |
| `cpt-cf-time-server-fr-key` | Start refused without `signing_key_file` outside test mode (§3.2) |
| `cpt-cf-time-server-fr-global-shift` | `adjust` changes the offset and starts a new epoch (§3.6) |
| `cpt-cf-time-server-fr-simulation` | `SimHost`, `run_simulation` in the SDK `testing` feature (§4) |

#### NFR Allocation

| NFR ID | NFR Summary | Allocated To | Design Response | Verification Approach |
| --- | --- | --- | --- | --- |
| `cpt-cf-time-server-nfr-agreement` | ≤ `max_error` from the server | `GearsClock` | Samples above the budget are discarded; holdover ends when the drift-widened bound exceeds the budget | `global_time.rs` convergence and shift tests |
| `cpt-cf-time-server-nfr-read-cost` | Atomic load and arithmetic | `GearsClock` | `ArcSwap` load, `Discipline::read`, one `fetch_max` | Code review; no I/O in `reading()` |
| `cpt-cf-time-server-nfr-shift-propagation` | New epoch within one interval | Sync loop | Every sample carries the epoch | `a_global_shift_moves_every_host_forward_then_back` |
| `cpt-cf-time-server-nfr-sync-load` | One request per interval | Sync loop | One round per interval under a sync lock | Code review |

#### Key ADRs

| ADR | Decision |
| --- | --- |
| [0001](../../../../docs/adrs/time/0001-one-time-api.md) | One import (`time_server_sdk`) for reading time and waiting; a lint bans the rest |
| [0002](../../../../docs/adrs/time/0002-gears-time.md) | Gears time: one shared timeline, one `GearsClock` per process, never backward, reads never wait |
| [0003](../../../../docs/adrs/time/0003-sources-and-fallback.md) | Sources: time server, then database, then the OS clock with warnings |
| [0004](../../../../docs/adrs/time/0004-time-server.md) | One optional time server; signed answers; moves time only in test mode |
| [0005](../../../../docs/adrs/time/0005-time-on-shared-rows.md) | One "now" per SQL statement; fences protect writes |
| [0006](../../../../docs/adrs/time/0006-crate-layout.md) | Values in `toolkit-time`; behavior in `time-server-sdk`, next to the server |
| [0007](../../../../docs/adrs/time/0007-utc-and-daylight-saving.md) | Only UTC instants are stored and compared; time zones only for display |
| [0008](../../../../docs/adrs/time/0008-ordering-events.md) | Hybrid logical clocks order events across machines |
| [0009](../../../../docs/adrs/time/0009-testing-time.md) | Paused time, simulated hosts, and a global shift through the server |

### 1.3 Architecture Layers

```text
┌──────────────────────────── Gear code ─────────────────────────────┐
│ clock.now() · clock.db_clock() · hlc_tick() · wait::{sleep,timeout}│
└───────────────┬────────────────────────────────────────────────────┘
                │
┌───────────────▼──────────── time-server-sdk ───────────────────────┐
│ GearsClock (one per process, in ClientHub)                         │
│   ArcSwap<State{Discipline, synced_at, generation}> + atomic floor │
│   sync loop ─▶ ServerSource ─▶ dyn TimeServerApi (local or REST)   │
│             └▶ DatabaseSource ─▶ toolkit_db::time::database_time   │
│             └▶ OS fallback (LocalClock::os_now)                    │
│ signing · os_watch · testing (SimHost, run_simulation)             │
└───────────────┬──────────────────────────────┬─────────────────────┘
                │ values, pure functions       │ platform-plane REST
┌───────────────▼────── toolkit-time ─────┐  ┌─▼──── time-server ─────┐
│ Timestamp GearsTime Epoch Sample        │  │ TimeService            │
│ Discipline Hlc agree Deadline Stopwatch │  │  OS clock + offset     │
└─────────────────────────────────────────┘  │  epoch, signing key    │
                ▲                            │  client reports        │
┌───────────────┴──── toolkit-db ─────────┐  └────────────────────────┘
│ DbClock::{Provided, Database}, DbNow    │
└─────────────────────────────────────────┘
```

How to read the picture:

- Gear code talks only to `time_server_sdk`. The SDK re-exports everything
  from `toolkit-time`, so one import is enough.
- Arrows show who calls whom. `toolkit-time` calls nobody.
- The SDK talks to the server through a contract (`dyn TimeServerApi`). The
  same code works when the server is in the same process or in another one.

Decision: [ADR 0006](../../../../docs/adrs/time/0006-crate-layout.md).

## 2. Principles & Constraints

### 2.1 Design Principles

#### Values below, behavior above

- [ ] `p1` - **ID**: `cpt-cf-time-server-principle-values-below`

`toolkit-time` holds only values and pure functions. Other libraries (for
example `toolkit-db`) take time **values** as parameters, never a clock. All
state and I/O are in `time-server-sdk`.

#### Never block a read

- [ ] `p1` - **ID**: `cpt-cf-time-server-principle-never-block`

Reading the time is a memory load and some arithmetic. Code waits only when it
calls a function whose purpose is to wait (`sync_now`, `wait_synced`,
`sleep`).

#### Agreement over accuracy

- [ ] `p1` - **ID**: `cpt-cf-time-server-principle-agreement`

The goal is that everybody uses the same timeline, within a known error. It is
not the goal to be exactly on UTC. On shared database rows, a fence, not an
accurate clock, stops an old worker from writing.

#### Degrade visibly

- [ ] `p1` - **ID**: `cpt-cf-time-server-principle-degrade-visibly`

When no source is reachable, the clock keeps working on the OS clock. It says
so in every reading (state `Unsynced`), in logs, and in metrics.

### 2.2 Constraints

#### FIPS-compatible cryptography

- [ ] `p1` - **ID**: `cpt-cf-time-server-constraint-fips`

Samples are signed with ECDSA P-256 and SHA-256, through
`toolkit_security::crypto`. Our FIPS policy does not allow Ed25519.

#### ToolKit contracts and OoP runtime

- [ ] `p1` - **ID**: `cpt-cf-time-server-constraint-toolkit`

The server is a ToolKit Gear with a platform-plane contract. So it can run in
the same process or in its own process, and ToolKit gives discovery and
service authentication.

#### Clock reads in one place

- [ ] `p1` - **ID**: `cpt-cf-time-server-constraint-clock-reads`

In the SDK, only `time-server-sdk/src/local.rs` reads clocks. In
`toolkit-time`, only `wait.rs` calls Tokio time functions. Each place has an
`#[allow]` with a reason. The clock lint
([`tools/clock-lint/rules.toml`](../../../../tools/clock-lint/rules.toml))
checks the rest.

Other rules:

- `toolkit-time` has no traits, reads no clock (except through `wait`), and
  does no I/O.
- Within one epoch, readings in a process never go backward.

## 3. Technical Architecture

### 3.1 Domain Model

Main types in `toolkit-time`:

| Item | What it is |
| --- | --- |
| `GearsTime` | A moment on the shared timeline (a value) |
| `Epoch` | Version number of the timeline |
| `GearsTimeReading` | A `GearsTime` plus its epoch, state, source, and error bound |
| `SyncState`, `SourceKind` | Synced / holdover / unsynced; server / database / OS / simulated |
| `LocalTime` | A position on this process's monotonic clock. It means nothing in another process |
| `Sample` | One answer from a source. `from_exchange` computes it from a request and its answer, like NTP: the answer was made somewhere between sending and receiving, so the error is half the round trip |
| `Discipline` | Turns local time into Gears time and applies corrections without going backward |
| `Hlc` | A hybrid logical clock value ([ADR 0008](../../../../docs/adrs/time/0008-ordering-events.md)) |
| `agree` | Finds the time most sources agree on (Marzullo's algorithm) |
| `wait` | Thin wrapper over Tokio: `sleep`, `timeout`, `interval`, `now` |

What `Discipline::apply` does with a new sample:

| Situation | Action | Event |
| --- | --- | --- |
| First real sample after start | Use the sample's timeline | `Jump(FirstSync)` |
| Sample has a newer epoch (time was moved) | Use the sample's timeline | `Jump(NewEpoch)` |
| Sample has an older epoch | Ignore the sample | — |
| Sample is ahead of our estimate | Move forward at once (step) | — (info log if > 1 s) |
| Sample is behind our estimate | Run slower, at most `max_slew_ppm` (1%), until we match (slew) | — (info log if > 100 ms) |
| We ran on the OS clock, and it was ahead by more than `max_error` | Use the sample's timeline | `Jump(Recovery)` |
| We were unsynced before | — | `Synced(source)` |

Example of a slew: the clock is 2 s ahead. At 1%, it loses 10 ms per second,
so it matches after 200 s. Time never goes backward during this.

Which state a reading has:

- `Synced`: the last real sample is younger than 3 × `sync_interval`, and the
  error bound is within `max_error`.
- `Holdover`: the sample is older, but the error bound is still within
  `max_error`. (The bound grows with time, by `drift_ppm`.)
- `Unsynced`: anything else, and always when the source is the OS clock.

### 3.2 Component Model

#### GearsClock

- [ ] `p1` - **ID**: `cpt-cf-time-server-component-gears-clock`

- `attach(ctx)` / `attach_to(hub, config, client, cancel)`: returns the
  process's clock. Under a process-wide mutex, it reuses the clock already in
  `ClientHub`, or starts one and registers it. So every Gear in the process
  gets the same clock.
- State: an `ArcSwap<State>`. The sync task writes a new `State`; readers load
  it without a lock.
- `floor` (`AtomicI64`) is the largest time any reader has returned. Each read
  returns at least the floor (`fetch_max`), so two threads never see time go
  backward. `generation` grows on every jump, which resets the floor, so a
  test can move time back.
- `events` (`broadcast`) publishes `ClockEvent`s. `changed` (`Notify`) wakes
  `sleep_until` after every correction, so a sleeper notices a time shift.
- HLC state is behind a short `parking_lot::Mutex`, never held during I/O.
- The background task holds a `Weak` reference. It stops on cancellation, or
  when the last handle is dropped.
- Optional `os_watch` task: reports OS clock steps and process suspensions as
  metrics.

What a read does:

```text
state = ArcSwap::load()
raw   = state.discipline.read(local.now())
time  = floor guard (fetch_max within generation)
bound = discipline.uncertainty(local, policy)   // sample error + drift + pending slew
```

#### Sources

- [ ] `p1` - **ID**: `cpt-cf-time-server-component-sources`

Each source implements the `TimeSource` trait (`kind`, `sample(probe)`). The
clock tries them in this order: server, database, others.

| Source | Sample | Epoch |
| --- | --- | --- |
| `ServerSource` | Signed exchange; nonce; verification against `trusted_keys` | Server's |
| `DatabaseSource` (feature `db`) | One read of `database_time` | Client's current |
| OS fallback | `LocalClock::os_now()` | Client's current |

`ServerSource::from_hub` looks up `dyn TimeServerApi` in `ClientHub` every
round. So a server that is registered later is still found. When there is no
server, the source returns `NotConfigured`, which is not logged as an error.

Why the database sample keeps the client's epoch: the database cannot move
time, so it has no epochs of its own.

#### Time server

- [ ] `p1` - **ID**: `cpt-cf-time-server-component-server`

- `TimeService` keeps `Mutex<Timeline{offset, epoch, last}>`. Its time is the
  OS clock plus `offset`, and never below `last` (the last time it returned).
- `sample`: check the nonce, read `received_at`, store the client's report,
  read `sent_at`, sign the payload. If time was moved between the two reads,
  it uses `received_at = sent_at`, so the two times are on the same epoch.
- `status`: time, epoch, offset, test mode, key id and public key, client
  reports (bounded by `max_clients`, oldest evicted).
- `adjust` (test mode only): change `offset` by `shift_micros`, or so that the
  time is `set_to`. Then `epoch + 1`, and reset `last` so time can go back.
- Gear: `#[toolkit::provides(transports = [local, rest])]`, REST routes from
  the SDK's projection, OoP binary `time-server-oop`.
- Key: a PKCS#8 PEM file at `signing_key_file`. In test mode, if there is no
  file, the server makes a new key at start. Outside test mode the file is
  required.

### 3.3 API Contracts

Request `POST /time-server/v1/platform/sample`:

```json
{ "nonce": "<base64 16–64 bytes>",
  "report": { "client": "billing/<uuid>", "gears_time": "2027-04-05T10:00:00.123Z",
              "epoch": 7, "state": "synced" } }
```

Response:

```json
{ "nonce": "...", "received_at": "...", "sent_at": "...", "epoch": 7,
  "key_id": "2027-04", "signature": "<base64 DER>" }
```

Signed payload (`signing::sample_payload`):

```text
gears-time/v1/sample\nnonce=..\nreceived_at=<nanos>\nsent_at=<nanos>\nepoch=..\nkey_id=..
```

What the client checks, in this order:

1. The nonce in the answer is the one it sent (stops replay of old answers).
2. The `key_id` is in its `trusted_keys`.
3. The signature is valid (stops changed answers).
4. `Sample::from_exchange` computes the sample; its error must be within
   `max_error`.

Why sign at all, when platform authentication exists? Authentication proves
who the *caller* is. The signature proves the *answer* comes from our server
and was not changed, also on paths where TLS cannot help, for example a device
whose clock is so wrong that certificates look expired. See
[ADR 0004](../../../../docs/adrs/time/0004-time-server.md).

Security:

- Platform plane: service credential required for every route.
- Signed samples with nonces; pinned keys; refusal of unknown keys.
- `adjust` only in test mode; loud warnings.
- No secrets in client config (public keys only). The server's private key is
  read from a file; integration with credential storage is a follow-up.
- `hlc_observe` caps how far a peer can push the HLC.

### 3.4 Internal Dependencies

| Dependency | Use |
| --- | --- |
| `toolkit-time` | Values and pure functions |
| `toolkit`, `toolkit-contract` | Gear runtime, `ClientHub`, contract and REST projection, OoP bootstrap |
| `toolkit-security` | `PlatformSecurityContext`, ECDSA P-256, CSPRNG |
| `toolkit-db` (feature `db`) | `database_time`, `DbClock` |

### 3.5 External Dependencies

`arc-swap`, `parking_lot`, `rustix` (boot clock), `opentelemetry` (metrics),
`base64`. No external time service is required.

### 3.6 Interactions & Sequences

#### Sync round

**ID**: `cpt-cf-time-server-seq-sync-round`

1. Take the sync lock, so the loop and an explicit `sync_now` never run at the
   same time.
2. Build a report (name, time, epoch, state) from the current reading.
3. Try the sources in order. The first good sample within `max_error` wins.
4. Apply it with `Discipline::apply` (see §3.1).
5. If no source worked and the reading is now `Unsynced`: apply a sample from
   the OS clock, log a warning (at most once per `warn_every`), and publish
   `Unsynced` if the state just changed.
6. Sleep `sync_interval`.

#### Global shift

**ID**: `cpt-cf-time-server-seq-global-shift`

1. The test calls `adjust` (test mode). The server changes its offset and
   starts a new epoch.
2. On its next sync, each client gets a sample with the new epoch.
   `Discipline::apply` uses the new timeline (`Jump(NewEpoch)`). The
   `generation` grows, so the floor resets. The clock publishes
   `ClockEvent::Jump` and wakes all `sleep_until` waiters.
3. The client's next report has the new epoch, and `status` shows it. The
   test waits until all clients show the new epoch.

### 3.7 Database schemas & tables

The time server stores nothing. Client reports are in memory, bounded by
`max_clients`. Gears that use Gears time on shared rows follow:

- `GearsClock::db_clock()` returns `DbClock::from_fn(|| clock.now())`.
- Repositories keep a `DbClock` and build one `DbNow` per SQL statement, so
  the whole statement uses one "now".
- Time margins (for example "expired if older than 60 s") must be at least
  2 × `max_error`, because two clients can each be `max_error` off.
- `DbClock::database()` uses the database's own clock instead. It is for
  deployments that want one exact clock and do not need to move time.

See [ADR 0005](../../../../docs/adrs/time/0005-time-on-shared-rows.md).

### 3.8 Deployment Topology

- One `time-server` process (binary `time-server-oop`), one instance, on a
  machine whose clock is kept correct by NTP or PTP.
- Every other process runs one `GearsClock`.

Client configuration. It is one section for the whole process, not per Gear:
`gears.gears-time.config`.

| Key | Default | e2e |
| --- | --- | --- |
| `sync_interval` | 64s | 1s |
| `max_error` | 3s | 3s |
| `sample_timeout` | 2s | 2s |
| `trusted_keys` | [] | key from server status |
| `require_signature` | false | true |
| `max_slew_ppm` | 10000 | |
| `drift_ppm` | 200 | |
| `warn_every` | 60s | |
| `watch_os_clock` | true | false |

Server configuration, `gears.time-server.config`: `signing_key_file`, `key_id`
(default `default`), `test_mode` (default false), `max_clients` (default
1000).

Gears that use the server declare
`#[toolkit::consumes(contract = time_server_sdk::TimeServerApi, from = "time-server")]`
and may set `clients.consumes.time-server.endpoint`.

## 4. Additional context

### Observability

| Metric | Labels |
| --- | --- |
| `gears_time.sync.rounds` | `source`, `outcome` (`ok`, `failed`, `fallback`) |
| `gears_time.corrections` | `kind` (`step`, `slew`, `jump`, `stale_epoch`) |
| `gears_time.jumps` | `reason` (`new_epoch`, `first_sync`, `recovery`) |
| `gears_time.os_clock.steps`, `.step.size` | `direction` |
| `gears_time.process.suspensions`, `.suspension.duration` | |

Logs: client start; first sync; jumps (info); unsynced (warn, rate-limited);
unsigned samples (warn once); test mode and adjustments on the server (warn).

### Testing

| Test | Covers |
| --- | --- |
| `toolkit-time/tests/gears_time.rs` | Exchange math, discipline rules and monotonicity, epochs, HLC, Marzullo |
| `time-server-sdk/tests/signing.rs` | Valid, tampered, replayed, unknown key |
| `time-server-sdk/tests/shared_clock.rs` | One clock per hub, OS fallback state, invalid config |
| `time-server-sdk/tests/os_watch.rs` | Step and suspension classification |
| `time-server/tests/global_time.rs` | Simulated cluster: convergence, global shifts, wake on shift, OS step, monotonic, bad key, HLC, test-mode guard |
| `toolkit-db/tests/db_time.rs` | Statements with provided time and database time, fencing |

### Phases

| Phase | Content | Status |
| --- | --- | --- |
| 1 | `toolkit-time` values; SDK clock, sources, signing; server with sample/status/adjust; simulation tests | done |
| 2 | Header propagation of epoch and HLC (`x-gears-epoch`, `x-gears-hlc`) so clients notice a new epoch before the next sync | planned |
| 2 | Database control table for shifts without a server; server/database cross-check metric | planned |
| 3 | SNTP export on UDP 123 for NTP-only devices (unauthenticated; NTS later) | planned |
| 3 | Edge-facing public route relying on signatures, with rate limits | planned |
| 3 | Several servers with Marzullo intersection on the client | planned |
| — | Migrate Gears from OS clock reads to `GearsClock`; opt crates into the clock lint | ongoing |

### Known issues

- `ClientHub` uses the type name as the key. Two major versions of the SDK in
  one binary would use the same key.
- On MySQL, `DbNow` uses `CURRENT_TIMESTAMP(6)`, which depends on the session
  time zone. It should use `UTC_TIMESTAMP(6)`.
- Mini Chat and the Event Broker are not yet wired to `GearsClock`
  (Mini Chat's repository already accepts any `DbClock`).

## 5. Traceability

- **PRD**: [PRD.md](./PRD.md)
- **ADRs**: [docs/adrs/time](../../../../docs/adrs/time/README.md)
- **Comparison**: [TIME-LIBRARIES.md](./TIME-LIBRARIES.md)

| PRD ID | Type | DESIGN Section(s) |
| --- | --- | --- |
| `cpt-cf-time-server-fr-distinct-type` | FR | §1.2, §3.1 |
| `cpt-cf-time-server-fr-non-blocking` | FR | §3.2 |
| `cpt-cf-time-server-fr-monotonic` | FR | §3.1, §3.2 |
| `cpt-cf-time-server-fr-quality` | FR | §3.1 |
| `cpt-cf-time-server-fr-one-clock` | FR | §3.2 |
| `cpt-cf-time-server-fr-hlc` | FR | §3.1 |
| `cpt-cf-time-server-fr-sources` | FR | §3.2, §3.6 |
| `cpt-cf-time-server-fr-warnings` | FR | §4 |
| `cpt-cf-time-server-fr-signed-samples` | FR | §3.3 |
| `cpt-cf-time-server-fr-contract` | FR | §3.3 |
| `cpt-cf-time-server-fr-client-reports` | FR | §3.2, §3.3 |
| `cpt-cf-time-server-fr-key` | FR | §3.2 |
| `cpt-cf-time-server-fr-global-shift` | FR | §3.6 |
| `cpt-cf-time-server-fr-simulation` | FR | §4 |
