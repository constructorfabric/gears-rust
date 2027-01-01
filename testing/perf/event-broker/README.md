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
consumer groups that read only their own user's events. Both are smoke phases at a fixed rate: a
PASS shows that the broker holds 150 events/s, not how fast it can go. Correctness comes before
numbers: any failed check (refused requests, the planned rate, completeness, order, duplicates, the
auth plane) marks the phase FAIL, and a phase only scores what it delivered correctly. Every run
exercises the auth plane (Keycloak, `oidc-authn`, the PDP); there is no bypass tier.

## Commands

`perf.py` has nine subcommands; `python3 perf.py <command> --help` prints each one's arguments.
Run the commands below from `testing/perf/event-broker/`.

- `validate <profile>`: check a profile, render it in memory and exit; it writes nothing.
- `preflight <profile>`: boot the stack, prove the auth plane and capacity, then remove it.
- `render <profile>`: write a run's compose file and configs, without building or starting.
- `build <profile>`: render a run and build its missing images.
- `up <profile>`: render a run, generate its certificates and start its stack until ready; `--keep`
  leaves a failed stack.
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
sixteen user passwords `EB_PERF_USER_<t>_<i>` (`<t>` and `<i>` from 1 to 4). One that is not set or
empty is refused by name before the first request that needs it. The renderer sets its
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
`{index, name, scenario, verdict, checks, stats}`. The fourteen check ids are `loadgen.exits`,
`producers.progress`, `producers.accepted`, `producers.rate`, `completeness`, `phantoms`,
`partition_order`, `key_order`, `duplicates`, `consumers.ended`, `policy.evaluate_allow`,
`policy.evaluate_deny`, `broker.auth_401` and `broker.auth_401_in_window`. Under `only_mine`,
`completeness` checks each group against the single producer it mirrors, not against every producer.
`stats` carries `acked_events`, `unknown_events`, `rejected_requests`, `late_sends`,
`delivered_events`, `foreign_events`, `publish_events_per_s`, `delivery_events_per_s` and `e2e_ms`.

Two checks compare the load with the plan. `producers.accepted` fails on any publish request that
was not accepted: refused, timed out, lost to a transport error, or never sent because its token
mint failed. `producers.rate` fails a phase with an open rate that acked less than 95% of
`events_per_second x (end - start)`, both from the phase file; exactly 95% passes, and a closed rate
skips the check.

The schedule rounds each producer up to whole batches, so many producers with large batches send
more than the plan, and the 95% bound has that much slack. The validation profile plans 5250 events
per phase. `publish` schedules 5256, and `producers.rate` still passes with 268 of them (5.1%) not
acked; `fan-out` schedules 5312, and it passes with 320 (6.0%) not acked. At the same rate and
duration, 128 producers with batches of 16 would schedule 6144, and it would pass with 1152 (18.75%)
not acked.

The two rates are achieved events per second, `null` in `verdict.json` and `n/a` in `summary.md`
when nothing was acked or delivered. `publish_events_per_s` is the acked events over the time from
the first send to the last ack. `delivery_events_per_s` is the events of all groups over the time
from the first delivery to the last, so it is a sum over the groups: with 8 groups it can be above
the publish rate. Both include the warmup.

`e2e_ms` is the latency from publish to delivery. With an open rate it starts when the request was
due, so the time a request waits in the load generator behind a slow one counts; with a closed rate
it starts at the real send.

`summary.md` opens with `# eb-perf run <id>` and `Profile: <name>. Verdict: PASS.`, then one
`| Check | Status | Summary |` table per phase and a stats line.

The four auth checks read the preflight evidence: `policy.evaluate_allow` and `policy.evaluate_deny`
require one real allow and one real deny per identity class; `broker.auth_401` requires a publish
with no bearer to be refused 401; `broker.auth_401_in_window` requires that no publish request of
the measured identities was refused with a 403 or lost to a failed token mint. A 401 inside the
window is counted as `Other` and fails the phase through `producers.accepted`.

`preflight` writes `policy.resolved.capacity` and `auth.resolved.json`:
`policy.resolved.capacity` is `{declared_evals_per_s, window_seconds, connections, replicas,
floor_evals_per_s}`;
`auth.resolved.json` is the four allow/deny decisions plus `broker.unauthorized == 401`. The user
is also probed with a publish of its own event, which must be allowed, and of another owner's event
in the same tenant, which must be denied; either one going wrong fails the preflight, and neither is
in the file. `run` and `preflight` first remove the evidence, `verdict.json`, `summary.md` and each
phase's `loadgens.json` and loadgen reports that an earlier run left in the same `--out`; a
symlinked `phases` or `phase-*` directory is left alone.

A publish ack is a 202 at enqueue, so `acked_events` is an accept rate, not a store rate, until the
inter-phase stored barrier lands (PR 2).

## Adding a profile

A profile is a YAML document checked by `profile.schema.json` (structure) and `runner/validate.py`
(rules the schema cannot state). Check one with `python3 perf.py validate <profile>`. The rules:

- identity and ownership: consumers need `ownership: only_mine` and `user_scoped` producers in the
  same phase. Consumers in a `tenant_wide` phase, and consumers with `ownership: entire_tenant`, the
  default, are refused until #7061. `validate` also refuses consumers in a phase without producers.
- tenants: `auth.tenants` needs at least two different ids, because the preflight's deny probe names
  another tenant.
- tenant pool: a `user_scoped` phase draws users within `users.per_tenant x len(auth.tenants)`; a
  `tenant_wide` phase needs `topics.tenants` equal to the tenant count.
- issuer and audience: the broker's `trusted_issuers` and `expected_audience` are rendered from the
  profile, so the token issuer and audience match. An issuer that ends in `/` is refused: Keycloak's
  own issuer has none.
- cluster cache: a standalone profile takes only `cluster_cache.provider: standalone`; the
  standalone broker always runs the in-memory one.
- group `env`: it goes into the group's service and wins over the default `RUST_LOG`. Names are
  upper case letters, digits and `_`. A name the suite sets itself, the platform secret included, is
  refused, and so is a parent or child of it (parts are separated by `__`).
- phase `topics`: `all`, or a list of 0-based indexes below `topics.count`; an empty list is
  refused.
- replicas: a standalone profile takes 1 for the broker, `topology.flight_control`,
  `topology.infrastructure.postgres` and `auth.topology.idp`.
- PDP budget: `2 x total_publish_ev_s <= policy.replicas x capacity_evals_per_s`. The declared
  capacity is the rate the profile counts on from one replica. `preflight` measures each replica
  alone and refuses one that serves less to 4 connections kept open at once. The measured value is a
  lower bound, not the most a replica can do: the probe's own client may be the limit.
- token lifetime: `access_token_lifetime` must exceed `measure + drain_timeout + consumer_lead`, so
  that a token minted at the start is still valid at the end. The sum leaves out `warmup` and the
  10 s in which the load generators start, so leave room for both.

`profiles/validation.yaml` is the worked example.

## Identity classes

Two identity classes, both minted through Keycloak:

- worker: the `client_credentials` grant with a tenant client id and secret. A worker publishes
  tenant-wide, as an unowned event. Every event of a `tenant_wide` batch has the same tenant, the
  one its worker token is for; the producer's keys rotate from batch to batch. A worker does not
  consume yet: a `tenant_wide` phase has no consumers until #7061.
- user: the password grant for `eb-perf-u<t>-<i>` with `EB_PERF_USER_<t>_<i>`. A user-scoped phase
  publishes owned events and reads `OnlyMine`, so a group sees only its own user's events.

The load generator mints every token of a phase before it starts, and renews one on use once half
its lifetime has passed, so a renewal inside the measured window is possible.

## Derived from #6172

`testing/perf/event-broker/pdp/` and `config/policy.yaml` are derived from the policy of `#6172`:
they are the suite's own deliverable, annotated `Derived from PR #6172 (eb-oop-showcase); keep on
merge`. The broker's `oidc-authn` feature and the SDK's token provider are the repository's own.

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
