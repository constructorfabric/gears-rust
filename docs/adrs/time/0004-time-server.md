---
description: "Run one optional time server Gear. It answers 'what time is it?' with a signed answer, keeps a list of what each client reported, and in test mode can move time for every Gear."
status: proposed
date: 2026-12-20
---

# ADR 0004: The time server

**ID**: `cpt-time-adr-time-server`

> **Problem.** Edge devices need a time source that we own and they can check.
> Tests need one place to move time for all processes.
>
> **Decision.** Run one optional time server. It signs every answer so clients
> can check it, collects what each client reports, and in test mode can move
> time for everyone.

<!-- toc -->

- [The problem](#the-problem)
- [What the server is for, and what it is not for](#what-the-server-is-for-and-what-it-is-not-for)
- [What we need](#what-we-need)
- [Options](#options)
- [Decision](#decision)
  - [How it runs](#how-it-runs)
  - [What it offers](#what-it-offers)
  - [Why clients can trust the answer](#why-clients-can-trust-the-answer)
  - [Client reports](#client-reports)
  - [Test mode](#test-mode)
  - [Not built yet](#not-built-yet)
- [Consequences](#consequences)
- [How we check it](#how-we-check-it)

<!-- tocstop -->

## The problem

Every `GearsClock` needs a shared source ([ADR 0003](0003-sources-and-fallback.md)).
Two cases have no good source today:

1. **Edge devices.** Their clocks may be wrong, and we cannot trust them or
   what they tell us. A man-in-the-middle could also send them a false time.
2. **Tests across processes.** A test that wants "30 days later" must move
   time in every process at the same moment.

## What the server is for, and what it is not for

The server is **not** a way to get more accurate time:

- A server on a normal machine is not more accurate than a local clock synced
  by NTP.
- Every answer is already a little old when it arrives.
- It does not stop a slow worker from writing after its job expired. Only a
  fence does that ([ADR 0005](0005-time-on-shared-rows.md)).

The server is for **agreement**: everybody uses the same timeline, edge devices
get a source we own, and tests can move that timeline. Reads stay local
([ADR 0002](0002-gears-time.md)), so the server is asked only once per sync
interval, not on every read.

## What we need

- A source we own, whose answers a client can check.
- Optional: everything must still work without it.
- One instance is enough.
- Use the platform's normal service discovery and authentication.
- Cryptography allowed by our FIPS rules.
- A way to move time that cannot be turned on by accident in production.

## Options

- **A. No server; NTP everywhere.** No source for edge devices, no global test
  control.
- **B. Our own NTP or Roughtime server.** NTP answers are not signed unless we
  also run NTS. Neither protocol fits our discovery and authentication, or can
  carry epochs and client reports.
- **C. A Gear with a REST contract and signed answers** (chosen).
- **D. Special hardware or agents (TrueTime, ClockBound).** We cannot install
  them on edge devices.

## Decision

Option **C**.

### How it runs

- One `time-server` Gear, usually as its own process (`time-server-oop`).
- Put it on a machine whose clock is synced by NTP or PTP. Everyone follows
  this machine, so its accuracy limits everyone's accuracy.
- Its time is the machine's clock plus an offset. The offset is zero unless
  test mode changes it. Its time never goes backward within an epoch.

### What it offers

| Method | REST path | Purpose |
| --- | --- | --- |
| `sample` | `POST /time-server/v1/platform/sample` | One signed answer to "what time is it?" |
| `status` | `POST /time-server/v1/platform/status` | Server time, epoch, public key, and the last report of every client |
| `adjust` | `POST /time-server/v1/platform/adjust` | Test mode only: move time and start a new epoch |

These are "platform" routes: only our own services, which hold a service
credential, can call them. Inside the server's process, Gears call the server
directly. In other processes, the SDK finds it through service discovery.

### Why clients can trust the answer

Two protections:

1. **Platform authentication.** Only our services can call the server.
2. **A signature on every answer.** The client sends a random number (a
   *nonce*). The server signs the nonce, its times and the epoch with its
   private key. The client checks the signature with the server's public key
   from its configuration.

   - The nonce stops an attacker from replaying an old answer.
   - The signature stops an attacker from changing the time.
   - The algorithm is ECDSA P-256, which our FIPS rules allow (Ed25519 is not
     allowed).
   - A signed answer works even when TLS cannot, for example on a device whose
     clock is so wrong that certificates look expired.

Rules:

- Outside test mode, the server does not start without a signing key.
- A client with no configured keys accepts unsigned answers and logs a warning
  once. With `require_signature: true` it refuses them.
- An answer signed by an unknown key is refused.
- To change keys: give clients the new public key first, then switch the
  server to it.

### Client reports

Each client sends a short report with every request: its name, its current
Gears time, epoch and state. The server keeps the latest report per client and
shows them in `status`. So one call shows whether all Gears agree.

### Test mode

`adjust` moves time by an amount or to a moment, and **always starts a new
epoch**. Every client moves to the new time on its next sync, forward or
backward. It works only with `test_mode: true`. Otherwise it returns an error.
The server logs a warning at start-up and on every change. Never turn test mode
on in production.

### Not built yet

- An NTP export for devices that only speak NTP.
- A public route for edge devices that have no service credential. It would
  rely on the signature alone and need rate limits.
- Sending the epoch in request headers, so a process notices a time move
  before its next sync.

## Consequences

- One more Gear to run where shared time matters. Nothing breaks without it.
- Clients need the server's public key in their configuration.
- Test environments get one switch to move time for every Gear.

## How we check it

- `time-server/tests/global_time.rs`: clients agree with the server; time
  moves +1 day and back for all clients; an unknown key is refused; `adjust` is
  refused outside test mode.
- `time-server-sdk/tests/signing.rs`: changed answers, replayed answers and
  unknown keys are refused.
