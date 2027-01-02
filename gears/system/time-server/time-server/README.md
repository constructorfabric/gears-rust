# time-server

The optional server that tells all Gears the shared time (*Gears time*).

Run **one** instance, normally in its own process, on a machine whose clock is
kept correct by NTP or PTP. The `GearsClock` in every Gear
([time-server-sdk](../time-server-sdk/README.md)) asks it for the time in the
background, about once a minute.

What it does:

- **Answers "what time is it?"** and signs every answer (ECDSA P-256). The
  answer includes the client's random nonce and the epoch, so it cannot be
  changed or replayed. Route: `POST /time-server/v1/platform/sample`.
- **Shows who is in sync.** Each client sends a short report with its time,
  epoch, and state. `status` returns all reports.
- **Moves time in tests.** In test mode, `adjust` moves Gears time forward or
  back and starts a new epoch. Every Gear follows within one sync interval.
  Never turn on test mode in production.

What it does not do:

- It does not make time more accurate than NTP. Its job is agreement: all
  Gears use the same timeline.
- It is not asked on every read. Gears read their local `GearsClock`.
- It does not need high availability. When it is down, clients keep their
  estimate for hours, then use the database or the OS clock.

More: [PRD](../docs/PRD.md), [DESIGN](../docs/DESIGN.md),
[decisions](../../../../docs/adrs/time/README.md).

## Run

```bash
cargo run -p cf-gears-time-server --features oop --bin time-server-oop -- --config config/time-server.yaml
```

```yaml
gears:
  time-server:
    config:
      signing_key_file: /run/secrets/gears-time.pem   # PKCS#8 PEM, ECDSA P-256
      key_id: "2027-04"
      test_mode: false
      max_clients: 1000
```

Outside test mode, the server does not start without `signing_key_file`. In
test mode, it makes a temporary key at start and shows it in `status`.

## End-to-end tests that move time

1. Run the server with `test_mode: true`. Run every Gear with
   `gears.gears-time.config.sync_interval: 1s`.
2. Copy the public key from `status` into the clients' `trusted_keys`.
3. Move time: `POST /time-server/v1/platform/adjust` with
   `{"shift_micros": 86400000000}` (one day forward) or
   `{"set_to": "2027-05-01T00:00:00Z"}`.
4. After about a second, call `POST /time-server/v1/platform/status` and check
   that every client reports the new epoch.

`tests/global_time.rs` runs the same steps on simulated hosts, in
milliseconds.
