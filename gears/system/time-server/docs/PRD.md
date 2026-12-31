---
description: "Product requirements for Gears time: one shared, monotonic, never-blocking timeline for all Gears, anchored by an optional time server, with a test-only control to move time for the whole distributed system."
---

<!-- cpt:
version: 1.0.0
status: draft
module: time-server
system: cf
-->

# PRD — Time Server and Gears Time

<!-- toc -->

- [1. Overview](#1-overview)
  - [1.1 Purpose](#11-purpose)
  - [1.2 Background / Problem Statement](#12-background--problem-statement)
  - [1.3 Goals (Business Outcomes)](#13-goals-business-outcomes)
  - [1.4 Glossary](#14-glossary)
- [2. Actors](#2-actors)
  - [2.1 Human Actors](#21-human-actors)
  - [2.2 System Actors](#22-system-actors)
- [3. Operational Concept & Environment](#3-operational-concept--environment)
- [4. Scope](#4-scope)
  - [4.1 In Scope](#41-in-scope)
  - [4.2 Out of Scope](#42-out-of-scope)
- [5. Functional Requirements](#5-functional-requirements)
  - [5.1 Gears Time in Every Process](#51-gears-time-in-every-process)
  - [5.2 Sources and Fallback](#52-sources-and-fallback)
  - [5.3 Time Server](#53-time-server)
  - [5.4 Testing](#54-testing)
- [6. Non-Functional Requirements](#6-non-functional-requirements)
  - [6.1 Module-Specific NFRs](#61-module-specific-nfrs)
  - [6.2 NFR Exclusions](#62-nfr-exclusions)
- [7. Public Library Interfaces](#7-public-library-interfaces)
  - [7.1 Public API Surface](#71-public-api-surface)
  - [7.2 External Integration Contracts](#72-external-integration-contracts)
- [8. Use Cases](#8-use-cases)
  - [Heartbeat on shared rows](#heartbeat-on-shared-rows)
  - [Edge device wakes after a night](#edge-device-wakes-after-a-night)
  - [Billing test over 30 days](#billing-test-over-30-days)
- [9. Acceptance Criteria](#9-acceptance-criteria)
- [10. Dependencies](#10-dependencies)
- [11. Assumptions](#11-assumptions)
- [12. Risks](#12-risks)
- [13. Open Questions](#13-open-questions)

<!-- /toc -->

## 1. Overview

### 1.1 Purpose

Give every Gear one answer to the question "what time is it now?". The answer
must be:

- **the same** in all Gears, on all machines, within a few seconds;
- **never backward**: a later reading is never earlier than a previous one;
- **instant**: reading the time never waits for the network or the database;
- **movable in tests**: a test can move time forward or back for all Gears at
  once.

### 1.2 Background / Problem Statement

Gears run in three kinds of places:

- our data centers in several regions;
- a server with edge clients (programs on customer machines);
- fully on edge devices.

Today every Gear reads the clock of the computer it runs on (the *OS clock*).
In a data center, NTP keeps these clocks within milliseconds of each other. On
edge devices we control nothing:

- NTP may be missing or blocked;
- the user can set the clock by hand, for example one hour ahead;
- the device can sleep for hours;
- we cannot trust what the device reports.

Gear logic often compares times written by different machines. Example: a
worker on machine A writes "last heartbeat at 10:00:00". A watchdog on machine
B reads it and asks "is it older than 60 seconds?". If B's clock is 2 minutes
ahead, B thinks the heartbeat is 2 minutes old and kills a healthy worker. The
difference between the two clocks has become part of the answer.

Tests have a second problem. A test can move time inside one process, but the
other processes keep real time. So we cannot test, end to end, things that take
days: expiry, retention, monthly billing.

The decisions and their reasons are in
[docs/adrs/time/](../../../../docs/adrs/time/README.md).

### 1.3 Goals (Business Outcomes)

- All Gears in a deployment agree on time within 1 to 3 seconds.
- No incident is caused by time going backward in Gear logic.
- An end-to-end test can move time forward or back for all Gears and check,
  within seconds, that they all moved.
- A deployment without a time server still works. It shows clearly, in logs
  and metrics, that its time is less reliable.

### 1.4 Glossary

| Term | Meaning |
| --- | --- |
| OS clock | The date and time of the computer. People and NTP can change it, so it can jump. |
| Gears time (`GearsTime`) | A **value**: one moment on the timeline that all Gears share. Like a date written on paper. |
| Gears clock (`GearsClock`) | The **object** you ask for the current Gears time. There is one per process. Like the clock on the wall. |
| Time server | The `time-server` Gear. It tells clients the shared time. It is optional. |
| Sync | The clock asks a source (time server, database) for its time and corrects itself. |
| Sample | One answer from a source: its time, plus how wrong it may be (the error bound). |
| Error bound | How far a reading may be from the shared time, for example ±1.2 s. |
| Epoch | A version number of the timeline. It changes only when someone moves time on purpose (tests). |
| Holdover | The clock has no fresh sample, but the last one is still good enough. |
| Slew | To fix a clock that is ahead, it runs a little slower (at most 1%) until it is correct, instead of going back. |
| Edge device | A computer outside our data center whose clock we do not control. |

## 2. Actors

### 2.1 Human Actors

#### Platform Operator

**ID**: `cpt-cf-time-server-actor-operator`

Deploys the time server, manages its signing key, distributes the public key
to clients, watches sync metrics.

#### Test Engineer

**ID**: `cpt-cf-time-server-actor-test-engineer`

Moves time in test environments and checks that all Gears agree.

### 2.2 System Actors

#### Consuming Gear

**ID**: `cpt-cf-time-server-actor-consuming-gear`

Any Gear that reads Gears time through `time-server-sdk`, in a server process
or on an edge device.

#### Database

**ID**: `cpt-cf-time-server-actor-database`

The Gear's PostgreSQL or MySQL server, used as a time source when no time
server is reachable.

## 3. Operational Concept & Environment

How it works in a normal deployment:

1. One `time-server` runs as its own process (out of process, "OoP"), on a
   machine whose clock is kept correct by NTP or PTP.
2. Every other process includes the `time-server-sdk` library. The library
   creates **one** `GearsClock` per process.
3. In the background, the clock asks the server for the time every
   `sync_interval`: about once a minute, or once a second in end-to-end tests.
   It uses the platform REST contract and checks the server's signature.
4. Between syncs, the clock estimates the time from the machine's monotonic
   clock (a stopwatch that nobody can set). So reading the time is local and
   instant.
5. If there is no time server, the clock asks the Gear's database instead. If
   that fails too, it uses the OS clock and logs warnings.

## 4. Scope

### 4.1 In Scope

- The `GearsTime` value and the per-process `GearsClock` (in the SDK).
- Signed samples, the "never backward" rule, epochs, holdover, OS fallback.
- The database as a time source.
- The time server Gear with three operations: `sample`, `status`, and
  `adjust` (test mode only).
- Hybrid logical clock (HLC) values, to order events across machines.
- Simulated hosts for tests.

### 4.2 Out of Scope

- Exact UTC with guaranteed bounds, like Google TrueTime or AWS ClockBound.
  We need agreement, not accuracy.
- Changing the OS clock of any machine.
- An NTP/SNTP interface and a public route for edge devices (later phases,
  see DESIGN).
- Time zones and calendars (see the
  [time libraries comparison](TIME-LIBRARIES.md)).

## 5. Functional Requirements

### 5.1 Gears Time in Every Process

#### Distinct type

- [ ] `p1` - **ID**: `cpt-cf-time-server-fr-distinct-type`

Gears time **MUST** have its own type, different from a timestamp read from
the OS clock. A plain timestamp **MUST NOT** turn into Gears time by accident.

- **Rationale**: A reader of the code must see at once which time is used.
- **Actors**: `cpt-cf-time-server-actor-consuming-gear`

#### Non-blocking reads

- [ ] `p1` - **ID**: `cpt-cf-time-server-fr-non-blocking`

Reading Gears time **MUST NOT** wait for the network, the database, or a lock
that someone holds during I/O. Only calls whose purpose is to sync (for
example `sync_now`) may wait.

- **Rationale**: Code reads the time very often, also on fast paths.
- **Actors**: `cpt-cf-time-server-actor-consuming-gear`

#### Monotonic within an epoch

- [ ] `p1` - **ID**: `cpt-cf-time-server-fr-monotonic`

Within one epoch, a reading in a process **MUST NOT** be earlier than a
previous reading in the same process, whatever the OS clock or the samples do.

There are two exceptions, and both **MUST** be logged and published as
events:

- the first sync after the process starts;
- the first good sync after the clock ran on the OS clock.

- **Rationale**: Code that computes ages ("how old is this?") or orders events
  breaks when time goes backward.
- **Actors**: `cpt-cf-time-server-actor-consuming-gear`

#### Reading quality

- [ ] `p1` - **ID**: `cpt-cf-time-server-fr-quality`

Every reading **MUST** say:

- its epoch;
- its state: synced, holdover, or unsynced;
- its source: server, database, OS, or simulated;
- its error bound, when it has one.

- **Rationale**: The caller can decide what to do when time is unreliable,
  for example skip a cleanup job.
- **Actors**: `cpt-cf-time-server-actor-consuming-gear`

#### One clock per process

- [ ] `p1` - **ID**: `cpt-cf-time-server-fr-one-clock`

All Gears in one process **MUST** share one clock and one background sync
task.

- **Rationale**: Two Gears in the same process must never disagree about the
  time.
- **Actors**: `cpt-cf-time-server-actor-consuming-gear`

#### Causal order

- [ ] `p2` - **ID**: `cpt-cf-time-server-fr-hlc`

The clock **MUST** provide hybrid logical clock (HLC) values. If event A
caused event B (for example, B handles a message sent by A), B's HLC value is
larger, even on another machine. The clock **MUST** refuse a remote value that
is more than twice the error budget ahead of its own time.

- **Rationale**: Gears time is correct within seconds, so it cannot tell which
  of two events a few milliseconds apart came first.
- **Actors**: `cpt-cf-time-server-actor-consuming-gear`

### 5.2 Sources and Fallback

#### Source priority

- [ ] `p1` - **ID**: `cpt-cf-time-server-fr-sources`

The clock **MUST** try the time server first, then a configured database, and
use the OS clock only when both fail. It **MUST** ignore samples whose error
bound is larger than the budget (`max_error`).

- **Rationale**: Use the best source we can reach, and never stop working.
- **Actors**: `cpt-cf-time-server-actor-consuming-gear`, `cpt-cf-time-server-actor-database`

#### Visible degradation

- [ ] `p1` - **ID**: `cpt-cf-time-server-fr-warnings`

When the clock uses the OS clock, it **MUST** mark readings as unsynced, log
a warning (at most once per `warn_every`), and export metrics.

- **Rationale**: Operators must see that time is less reliable.
- **Actors**: `cpt-cf-time-server-actor-operator`

### 5.3 Time Server

#### Signed samples

- [ ] `p1` - **ID**: `cpt-cf-time-server-fr-signed-samples`

The server **MUST** sign each sample with a FIPS-approved algorithm. The
signature covers the client's random nonce, the time the request arrived, the
time the answer left, and the epoch. When a client has trusted keys in its
configuration, it **MUST** check the signature against them.

- **Rationale**: On edge devices we cannot trust the network path, and TLS may
  not work on a device whose clock is very wrong.
- **Actors**: `cpt-cf-time-server-actor-consuming-gear`, `cpt-cf-time-server-actor-operator`

#### Platform-plane contract

- [ ] `p1` - **ID**: `cpt-cf-time-server-fr-contract`

The server **MUST** offer its operations as a platform-plane ToolKit contract.
It works in the same process and, over REST, from another process.

- **Rationale**: We reuse ToolKit discovery, authentication, and the
  out-of-process runtime instead of building our own.
- **Actors**: `cpt-cf-time-server-actor-consuming-gear`

#### Client reports

- [ ] `p2` - **ID**: `cpt-cf-time-server-fr-client-reports`

The server **MUST** keep the latest report of each client (name, Gears time,
epoch, state) and return all reports in its status.

- **Rationale**: A test or an operator can check in one place that all clients
  agree.
- **Actors**: `cpt-cf-time-server-actor-test-engineer`, `cpt-cf-time-server-actor-operator`

#### Key handling

- [ ] `p1` - **ID**: `cpt-cf-time-server-fr-key`

Outside test mode, the server **MUST NOT** start without a signing key.

- **Rationale**: Without signatures, clients cannot check that the time comes
  from us.
- **Actors**: `cpt-cf-time-server-actor-operator`

### 5.4 Testing

#### Global shift

- [ ] `p1` - **ID**: `cpt-cf-time-server-fr-global-shift`

In test mode, the server **MUST** let a caller move Gears time by an amount
(shift) or to a given time (set). This starts a new epoch. Every client then
moves to the new time on its next sync, forward or back. Outside test mode the
server **MUST** refuse this operation.

- **Rationale**: End-to-end tests of behavior that takes days.
- **Actors**: `cpt-cf-time-server-actor-test-engineer`

#### Simulation

- [ ] `p2` - **ID**: `cpt-cf-time-server-fr-simulation`

The SDK **MUST** support simulated hosts. Each simulated host has its own wrong
OS clock, and all of them run on paused Tokio time. A test can then run
several clients and one server in one process.

- **Rationale**: Distributed tests that are fast and give the same result
  every time.
- **Actors**: `cpt-cf-time-server-actor-test-engineer`

## 6. Non-Functional Requirements

### 6.1 Module-Specific NFRs

#### Agreement

- [ ] `p1` - **ID**: `cpt-cf-time-server-nfr-agreement`

Synced clients **MUST** stay within `max_error` (default 3 s) of the server's
time.

- **Threshold**: ≤ 3 s. It can be configured lower, down to about the network
  round trip.
- **Architecture Allocation**: DESIGN § Sync and discipline.

#### Read cost

- [ ] `p1` - **ID**: `cpt-cf-time-server-nfr-read-cost`

A reading **MUST** cost only an atomic load, some arithmetic, and one more
atomic operation.

- **Threshold**: no memory allocation, and no system call except reading the
  machine's monotonic clock.

#### Propagation of a shift

- [ ] `p1` - **ID**: `cpt-cf-time-server-nfr-shift-propagation`

After time is moved, every client that can reach the server **MUST** be on the
new epoch within one sync interval plus one round trip.

#### Sync load

- [ ] `p2` - **ID**: `cpt-cf-time-server-nfr-sync-load`

Each process **MUST** send at most one sample request per sync interval, plus
the syncs that code asks for explicitly.

### 6.2 NFR Exclusions

The time server does not need high availability. If it is down, clients keep
their estimate for hours (holdover), then use the database or the OS clock.

## 7. Public Library Interfaces

### 7.1 Public API Surface

#### GearsClock

- [ ] `p1` - **ID**: `cpt-cf-time-server-interface-gears-clock`

`time_server_sdk::GearsClock`: `attach`, `now`, `reading`, `epoch`,
`subscribe`, `sync_now`, `wait_synced`, `sleep_until`, `hlc_tick`,
`hlc_observe`, `add_source`, `db_clock`.

### 7.2 External Integration Contracts

#### TimeServerApi

- [ ] `p1` - **ID**: `cpt-cf-time-server-contract-api`

`time_server_sdk::TimeServerApi`: `sample`, `status`, `adjust`; REST under
`/time-server/v1/platform`.

## 8. Use Cases

### Heartbeat on shared rows

**ID**: `cpt-cf-time-server-usecase-heartbeat`

A worker writes `last_progress_at` using `GearsClock::db_clock()`. A watchdog
on another machine checks "older than 60 s" using its own clock. Both use Gears
time, so the age is correct within twice `max_error`, even if the two OS
clocks are hours apart.

### Edge device wakes after a night

**ID**: `cpt-cf-time-server-usecase-edge-wake`

The device slept for 10 hours. The clock's monotonic source counted the sleep,
so the estimate is still close. The clock is in holdover until the next sync.
That sync checks a signed sample and corrects the clock: forward at once, or
back slowly (slew).

### Billing test over 30 days

**ID**: `cpt-cf-time-server-usecase-billing-test`

The test configures `sync_interval: 1s`. It calls `adjust` with "+30 days",
waits about a second, and checks with `status` that all clients are on the new
epoch. Then it checks the invoices.

## 9. Acceptance Criteria

- Hosts whose OS clocks are wrong by minutes or hours get within the budget.
- Moving time forward and back moves every host, and each host publishes a
  jump event.
- Changing a host's OS clock does not change its synced Gears time.
- While synced, a reading is never earlier than the previous one.
- A sample signed with an unknown key is refused; the clock falls back and
  logs why.
- `adjust` is refused outside test mode.

## 10. Dependencies

- ToolKit contracts and the out-of-process runtime.
- `toolkit-security`, for signing and checking signatures.
- `toolkit-db` (optional), for the database source.
- `toolkit-time`, for the time values.

## 11. Assumptions

- The time server's machine has a correct clock (NTP or PTP).
- Clients can reach the server over the platform plane, or they have a
  database.

## 12. Risks

- **The server's clock is wrong**, so every client is wrong. Mitigation: keep
  the server's machine on NTP or PTP. Later: several servers, and take the
  time they agree on (Marzullo's algorithm).
- **Test mode is turned on in production.** Mitigation: loud warnings, config
  review, and later a check that refuses test mode in production profiles.
- **Moving time back in a test** leaves rows with times in the future.
  Mitigation: documented; reset test data after moving back.
- **Two major versions of the SDK in one binary** use the same `ClientHub`
  key. Mitigation: one version per workspace; later, keys based on `TypeId`.

## 13. Open Questions

- Public route for edge devices: which rate limits and abuse protection?
- NTP interface: which clients need it?
- How to refuse test mode in production profiles?
