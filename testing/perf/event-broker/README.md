# Event-broker performance suite

`testing/perf/event-broker/` is an external harness that measures the event broker's ingest and
fan-out at scales the e2e suite does not reach. It drives a real stack (the broker, Keycloak, the
PDP, `flight-control` and a load generator) through the production auth path, so no measurement
bypasses authentication or authorization. It is an external harness, not a gear feature: it adds no
feature doc to the gear. Run it from `perf.py`, or use `make perf-eb` for its own tests.

## What it measures

The validation tier runs scenario S1 in both identity classes at validation size. Phase 0 `publish`
(`ingest-throughput`) sends tenant-wide, one event per batch, from 8 producers at 150 events/s.
Phase 1 `fan-out` sends user-scoped events in batches of 16 from 4 producers at 150 events/s, with 8
consumer groups that read only their own user's events. Correctness comes before numbers: any
failed check (completeness, order, duplicates, the auth plane) marks the phase FAIL, and a phase
only scores what it delivered correctly. Every run exercises the auth plane (Keycloak,
`oidc-authn`, the PDP); there is no bypass tier.

## Commands

`perf.py` has nine subcommands; `python3 perf.py <command> --help` prints each one's arguments.
Run the commands below from `testing/perf/event-broker/`.

- `validate <profile>`: check a profile and exit.
- `preflight <profile>`: boot the stack, prove the auth plane and capacity, then remove it.
- `render <profile>`: write a run's compose file and configs, without building or starting.
- `build <profile>`: render a run and build its missing images.
- `up <profile>`: render a run and start its stack until ready; `--keep` leaves a failed stack.
- `run <profile>`: run end to end (up, phases, down, verify, report); `--keep` leaves the stack.
- `down <run_dir>`: save a run's logs and remove its stack.
- `verify <run_dir>`: check a finished run and write `verdict.json`.
- `report <run_dir>`: write `summary.md` from a run's `verdict.json`.

`preflight`, `render`, `build`, `up` and `run` take `--run-id`, `--image-tag` and `--out`. A refused
profile, a failed stack or a failed preflight exits 1; a refused verify exits 2; `run` exits 0 only
when the verdict is `pass`. `make perf-eb` runs the suite's own pytest tests.

## Environment

A run needs 22 caller environment variables, generated per run and never written to a file: the
Keycloak admin pair `KC_BOOTSTRAP_ADMIN_USERNAME` and `KC_BOOTSTRAP_ADMIN_PASSWORD`; the four worker
client secrets the profile names (`EB_PERF_WORKER_A_SECRET` .. `EB_PERF_WORKER_D_SECRET`); and the
sixteen user passwords `EB_PERF_USER_<t>_<i>` (`<t>` and `<i>` from 1 to 4). The renderer sets its
own variables, which are not caller input: `EB_PERF_AUTH` and `EB_PERF_IDP_CA` on each load
generator, and `TOOLKIT_DIRECTORY_ENDPOINT` on the broker and policy services. The Keycloak image is
pinned to the digest the profile names. The run's one platform secret (`toolkit_internal_secret`) is
generated once, stored `0600` in the run dir and handed to services by environment name only.

## Reading a run

A run writes to `<repo>/target/eb-perf/<run_id>/`. `render` writes eight files there:
`compose.yaml`, `loadgen.yaml`, `eb-standalone-1.yaml`, `policy.yaml`, `flight-control.yaml`,
`profile.resolved.yaml`, `keycloak/realm.json` and `auth.json`. `run` writes `env/*.env` and
`toolkit_internal_secret` before them; `env/` and that secret are the run's secrets and are never
copied out or logged. Inspect collection is `runner/run.py::collect_inspect`; there is no separate
`runner/collect.py`.

`verdict.json` is `{run_id, profile, verdict, phases}`; each phase is
`{index, name, scenario, verdict, checks, stats}`. The twelve check ids are `loadgen.exits`,
`producers.progress`, `completeness`, `phantoms`, `partition_order`, `key_order`, `duplicates`,
`consumers.ended`, `policy.evaluate_allow`, `policy.evaluate_deny`, `broker.auth_401` and
`broker.auth_401_in_window`. Under `only_mine`, `completeness` checks each group against the single
producer it mirrors, not against every producer. `stats` carries `acked_events`,
`unknown_events`, `rejected_requests`, `late_sends`, `delivered_events`, `foreign_events` and
`e2e_ms`.

`summary.md` opens with `# eb-perf run <id>` and `Profile: <name>. Verdict: PASS.`, then one
`| Check | Status | Summary |` table per phase and a stats line.

The four auth checks read the preflight evidence: `policy.evaluate_allow` and `policy.evaluate_deny`
require one real allow and one real deny per identity class; `broker.auth_401` requires a publish
with no bearer to be refused 401; `broker.auth_401_in_window` requires zero 401s for the measured
identities inside the window.

`preflight` writes `policy.resolved.capacity` and `auth.resolved.json`:
`policy.resolved.capacity` is `{declared_evals_per_s, window_seconds, replicas, floor_evals_per_s}`;
`auth.resolved.json` is the four allow/deny decisions plus `broker.unauthorized == 401`.

A publish ack is a 202 at enqueue, so `acked_events` is an accept rate, not a store rate, until the
inter-phase stored barrier lands (PR 2).

## Adding a profile

A profile is a YAML document checked by `profile.schema.json` (structure) and `runner/validate.py`
(rules the schema cannot state). Check one with `python3 perf.py validate <profile>`. The rules:

- identity and ownership: `tenant_wide` implies `ownership: entire_tenant`; `user_scoped` implies
  `ownership: only_mine`.
- tenant pool: a `user_scoped` phase draws users within `users.per_tenant x len(auth.tenants)`; a
  `tenant_wide` phase needs `topics.tenants` equal to the tenant count.
- issuer and audience: the broker's `trusted_issuers` and `expected_audience` are rendered from the
  profile, so the token issuer and audience match.
- PDP budget: `2 x total_publish_ev_s <= policy.replicas x capacity_evals_per_s`, using the declared
  capacity; `preflight` measures it and refuses a floor below the declaration.
- token lifetime: `access_token_lifetime` must exceed `measure + drain_timeout + consumer_lead`, so
  no token refreshes inside the measured window.

`profiles/validation.yaml` is the worked example.

## Identity classes

Two identity classes, both minted through Keycloak:

- worker: the `client_credentials` grant with a tenant client id and secret. A worker publishes
  tenant-wide, as an unowned event, and reads `EntireTenant`.
- user: the password grant for `eb-perf-u<t>-<i>` with `EB_PERF_USER_<t>_<i>`. A user-scoped phase
  publishes owned events and reads `OnlyMine`, so a group sees only its own user's events.

Tokens are minted before warmup and between phases, never inside the measured window.

## Copied #6172 files

The broker's `oidc-authn` auth path is copied now from the `#6172` showcase branch
(eb-oop-showcase), so the suite builds and measures without waiting for that PR. Each copied file or
hunk carries one of two notes, in `//` (Rust) or `#` (YAML, TOML) form:

- `Copied from PR #6172 (eb-oop-showcase). temporary: replaced when #6172 merges.`
- `Derived from PR #6172 (eb-oop-showcase); keep on merge: ...`

Eleven copied files (the broker's copied config and auth-path files and the SDK client tests) leave
when `#6172` merges. `testing/perf/event-broker/pdp/` is derived, not copied: it is the suite's own
`perf-pdp` deliverable and stays on merge, annotated `Derived from PR #6172 (eb-oop-showcase); keep
on merge`.

## Not built yet in this PR

These belong to later PRs and are not available yet:

- `perf.py matrix` and the stress and longhaul tiers (profiles): PR 6, tiers and backend matrix.
- the shape catalog under `schemas/`: PR 7, shape catalog.
- the `health/` checks: PR 8, health core.
- the `observability/` stack (collector, Prometheus, Grafana, dashboards): PR 3.

## CI

The pytest suite binds `127.0.0.1` in `tests/test_env.py`, so it must run on an unsandboxed
runner; a sandboxed run errors those loopback tests. The server integration target
`event-broker-server/tests/perf_suite_config.rs` is inert without `--features oidc-authn`, so any CI
job that runs it passes that feature.
