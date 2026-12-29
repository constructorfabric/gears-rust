# Testing, Coverage and CI

Test strategy, coverage thresholds, test commands and the CI jobs that enforce them. How to write unit, E2E and DB-behaviour tests is in [12](12_unit_testing.md), [13](13_e2e_testing.md) and [14](14_db_behavior_testing.md).

Most checks run locally through `make` (or `tools/scripts/ci.py` on Windows) the same way CI runs them; CI adds cross-platform runs, scheduled suites and FIPS lanes. Arrive at review with a locally green build.

---

## 1. Test Pyramid

| Layer | Scope | Tooling | Feature gate | Runs in CI |
|-------|-------|---------|--------------|------------|
| **Unit** | Single function, struct or gear | `make test` | default | [CI](../../.github/workflows/ci.yml) calls the [test suite](../../.github/workflows/test-suite.yml) when selected (§7.3). [macOS and Windows](../../.github/workflows/macos-windows-tests.yml) run separately. |
| **Integration** | Cross-crate or database behavior | `make test-integration LANE=<lane>` | lane-specific | [CI](../../.github/workflows/ci.yml) / `integration` (§4.3) |
| **E2E** | HTTP requests against a running server | pytest and httpx | suite-specific | [E2E](../../.github/workflows/e2e.yml) applies its own path exclusions (§5.3). |
| **Fuzz** | Parser and validator robustness | `cargo-fuzz` | nightly toolchain | [ClusterFuzzLite](../../.github/workflows/clusterfuzzlite.yml) on matching PRs or manual dispatch (§6.1) |
| **Static analysis** | Architecture, correctness and dependency policy | Clippy, architecture lints, cargo-deny | varies | See [§9](#9-static-analysis--safety) for CI and local checks. |

Additional testing categories such as performance (#4054), upgrade / migration (#4117), and long-haul (#4118) or soak testing are expected to be added over time, but they are not yet implemented or enforced as part of the current project test matrix.

```bash
make check                  # full local quality gate (see section 7.2)
```

### Quick-reference commands

```bash
make build                 # whole-project example server release binary
make run                   # default example server
make test                  # unit tests (workspace, all OS)
make test-integration LANE=toolkit-db-sqlite  # integration — SQLite
make test-integration LANE=toolkit-db-sqlite-no-otel  # integration — SQLite, without the outbox metrics
make test-integration LANE=toolkit-db-pg  # integration — PostgreSQL
make test-integration LANE=toolkit-db-pgq  # integration — PostgreSQL 19 SQL/PGQ (Docker)
make test-integration LANE=toolkit-db-mysql  # integration — MySQL
make test-db               # all DB integration tests (sqlite, pg, pgq, mysql)
make test-integration LANE=users-info-pg  # users-info gear integration (Postgres)
make e2e-docker            # E2E — Docker environment
make e2e-docker-smoke      # E2E — Docker environment (smoke subset only)
make e2e-local             # E2E — local: run every shared-server suite against one shared server
make e2e-local-smoke       # E2E — smoke subset only
make e2e-local SUITE=mini-chat  # E2E — mini-chat lane (dedicated binary, offline mode)
make e2e-tr-authz          # E2E — AuthZ -> TR -> RG chain (resource_group/e2e.yaml, profile: tr-authz)
make e2e-usage-collector   # E2E — usage-collector lane, both backends (BACKEND= for one, below)
make e2e-usage-collector BACKEND=timescaledb  # E2E — usage-collector lane, TimescaleDB only (dedicated binary; needs Docker)
make e2e-usage-collector BACKEND=clickhouse  # E2E — usage-collector lane, ClickHouse only (dedicated binary; needs Docker)
make fuzz                  # fuzz — 30 s smoke per target
make check                 # full local quality gate (see section 7.2)
make all                   # check + toolkit-db-sqlite lane + e2e-local + openapi

# CI gate: no database container built outside libs/test-containers (4.4)
cargo xtask check-test-container-pins

make build GEAR=file-parser      # one gear package plus SDK package
make test GEAR=file-parser       # gear + SDK packages and the crates that depend on them
make run GEAR=file-parser        # server with only this gear feature set
make e2e-local SUITE=file-parser # focused run: just this suite's tests
make e2e-local GEAR=credstore    # run every shared-server suite that exercises a gear
make coverage GEAR=file-parser   # unit + E2E coverage for one gear scope
```

---

## 2. Coverage

### 2.1 Thresholds

Coverage is checked in three places:

- **Local report: 80 % line coverage.** `tools/scripts/coverage.py` (`COVERAGE_THRESHOLD`, overridable with `--threshold`) flags every gear or library below it in the per-gear report. It is a report, not a gate.
- **CI floors.** The graph-storage and github-mirror coverage jobs enforce their own line coverage floors. See `--fail-under-lines` and each job's selection conditions in [CI](../../.github/workflows/ci.yml).
- **Codecov PR status checks** (`.codecov.yml`): `patch` requires 85 % coverage of the lines changed in the PR (threshold 0 %); `project` requires overall coverage not to drop below the base commit's (`target: auto`) by more than 1 %.

The workspace `coverage` job itself has no floor and does not fail on a percentage: it uploads the report to Codecov, which reports the two status checks above (see 2.3).

### 2.2 Coverage modes

| Mode | Command | What it measures |
|------|---------|------------------|
| **Unit** | `make coverage-unit` | All `#[test]` functions across the workspace (`cargo llvm-cov --workspace` with the example server's E2E features, not `--all-features`) |
| **E2E** | `make coverage-e2e-local` | Server code exercised by the pytest E2E suite via an instrumented binary |
| **Combined** | `make coverage` | Unit + E2E accumulated into a single report |

> **No "integration" coverage mode.** `make coverage-unit` does not enable the
> `integration` feature, so integration tests are not in the local coverage report.
> CI also produces component reports (§2.3).

### 2.3 CI coverage

When selected (§7.3), the `coverage` job in [CI](../../.github/workflows/ci.yml)
uses `cargo-llvm-cov` and uploads an LCOV report to Codecov for the checks in §2.1.
The graph-storage and github-mirror coverage jobs upload separate reports. The first
runs the gear's PostgreSQL lane. The second does not enable `integration`, so its tests
use `sqlite::memory:`. The PostgreSQL and MariaDB tests of github-mirror
(`make test-github-mirror-db`) run as a conditional step in the integration job, which
uploads no coverage.

### 2.4 Reports

Local coverage commands produce five report files under `coverage/<mode>/`:

| File | Format |
|------|--------|
| `html/index.html` | Interactive HTML (per-file, per-line) |
| `summary.txt` | Text summary |
| `lcov.info` | LCOV (for IDE plugins and CI upload) |
| `coverage.json` | JSON (machine-readable, used by the custom report) |
| `coverage_report.txt` | Custom per-gear/per-library table |

---

## 3. Unit Tests

### 3.1 Expectations

- Every new public function, method, or behaviour **must** have at least one unit test.
- Tests live in a sibling file `<stem>_tests.rs`, included from the module under test with
  `#[cfg(test)] #[path = "<stem>_tests.rs"] mod <stem>_tests;`. Architecture lint DE1101
  (`cargo gears lint`, configured in [`dylint.toml`](../../dylint.toml)) rejects inline test
  blocks over 100 lines; see
  [ADR 0001](../adrs/tests/0001-tests-in-separate-files.md) and
  [`12_unit_testing.md` § Test File Organization](12_unit_testing.md#test-file-organization).
- Name tests after the behaviour they check, in snake_case and without a `test_` prefix:
  `{subject}_{scenario}_{outcome}`, e.g. `stream_events_returns_404_for_unknown_subscription`.
- Prefer deterministic assertions — avoid sleeping or time-dependent checks.

### 3.2 Running

```bash
make test                              # workspace unit tests via nextest
make test GEAR=file-parser             # gear + SDK packages and their reverse dependencies
make test GEAR=file-parser GEAR_FEATURES=integration
cargo test --workspace                 # all unit tests
cargo test -p cf-gears-oagw            # single package
cargo test -p cf-gears-toolkit-db -- cursor  # filtered by name
```

`GEAR=<name>` selects the packages under `GEAR_PKG_DIRS` (default `gears,libs`) whose names match `GEAR_NAME_REGEXP` (`<name>`, `<name>-sdk`, `cf-gears-<name>`, `cf-gears-<name>-sdk`, and a prefixed form such as `bss-ledger`). `make test` adds every workspace crate that depends on them (`cargo gears ls packages ... --include-rdeps` in the `test` target of `.gears-dna/gears.mk`), so a change to a shared crate also runs its consumers' tests. Override `GEAR_NAME_REGEXP` or `GEAR_PKG_DIRS` for non-standard package names, and use `GEAR_FEATURES` or `GEAR_TEST_ARGS` for extra Cargo flags.

---

## 4. Integration Tests

Integration tests verify cross-crate or database-backed behaviour.  They are gated
behind the `integration` Cargo feature so that `cargo test --workspace` (without
`--all-features`) does **not** require a running database.

### 4.1 Feature gates

| Package | Features | Backend |
|---------|----------|---------|
| `cf-gears-toolkit-db` | `sqlite,integration` | SQLite (in-process) |
| `cf-gears-toolkit-db` | `pg,integration` | PostgreSQL (requires running instance) |
| `cf-gears-toolkit-db` | `pgq,integration` | PostgreSQL 19 SQL/PGQ (testcontainers; `make test-integration LANE=toolkit-db-pgq`) |
| `cf-gears-toolkit-db` | `mysql,integration` | MySQL (requires running instance) |
| `users-info` | `integration` | PostgreSQL |
| `cf-gears-event-broker` | `integration` | Gear database on SQLite, PostgreSQL and MySQL (testcontainers, or `EB_TEST_POSTGRES_URL` / `EB_TEST_MYSQL_URL`; `make test-integration LANE=eb-gear-db`) |
| `cf-gears-service-discovery` | `integration` | Shared directory storage on PostgreSQL and Redis (testcontainers; `make test-integration LANE=service-discovery-storage`, including a two-gear PostgreSQL feed/outage recovery check) and k3s (privileged testcontainers; `make test-service-discovery-k8s`) |
| `cf-gears-event-broker-sdk` | `db,integration` | Consumer offset store on SQLite and PostgreSQL (Docker; `make test-integration LANE=eb-sdk-db`) |
| `cf-gears-vault-credstore-plugin` | ignored tests, run with `--run-ignored ignored-only` | credstore Vault plugin against a `hashicorp/vault` dev server (Docker; `make test-integration LANE=credstore-vault`) |

### 4.2 Running

```bash
make test-integration LANE=toolkit-db-sqlite  # quick, no external services needed
make test-integration LANE=toolkit-db-sqlite-no-otel  # the same without the `otel` feature
make test-integration LANE=toolkit-db-pg      # requires Postgres
make test-integration LANE=toolkit-db-pgq     # requires Docker; PostgreSQL 19 SQL/PGQ lane (testcontainers)
make test-integration LANE=toolkit-db-mysql   # requires MySQL
make test-db                                  # all of the above, toolkit-db-pgq included
make test-integration LANE=users-info-pg      # users-info Postgres integration
make test-integration                         # every integration lane (`make help` lists them)
```

### 4.3 CI

The `integration` job in [CI](../../.github/workflows/ci.yml) runs database lanes,
gear tests and macro UI tests when selected (§7.3). Check the step conditions
before assuming a particular database was tested.

### 4.4 Database container images

Every fixture that starts a database container goes through
[`libs/test-containers`](../../libs/test-containers/src/lib.rs) (crate
`cf-gears-test-containers`, imported as `test_containers`). It is the single place image
versions are pinned, so a version change is one reviewed diff instead of a grep across the
workspace.

**Do not call `Postgres::default()` or `Mysql::default()` in a test**, and do not call
`GenericImage::new()` outside that crate. Those constructors take their tag from
`testcontainers-modules`, which pins it transitively through `Cargo.lock` — a dependency bump
then changes the database under every test with nothing in the diff to show it.

`cargo xtask check-test-container-pins` enforces this in CI (the `clippy` job). It parses every
tracked `.rs` file with `syn`, so an import rename (`Postgres as Pg`), a type alias, a
non-literal image name or an oddly wrapped call is caught the same as the plain spelling.

```rust
// Add to [dev-dependencies]:  test-containers = { workspace = true }
use testcontainers::runners::AsyncRunner;

let container = test_containers::postgres().start().await?;

// Non-default database name (POSTGRES_DB is applied at image level):
let container = test_containers::postgres_named("cluster_test").start().await?;

// A suite pinned to a floor of its own, above or below the workspace pin —
// "16-alpine" is just an illustration value here. GEARS_TEST_PG_TAG still
// wins over it, so the suite stays in the CI version matrix; chaining
// `.with_tag(...)` onto `postgres()` would silently opt out of the override.
let container = test_containers::postgres_tagged("16-alpine").start().await?;
```

Helpers: `postgres()`, `postgres_named()`, `postgres_tagged()`, `postgres_graph()`, `mysql()`,
`kafka()`, `redis()`, `k3s()`, `timescaledb()`, `mariadb()`, `clickhouse()`, `vault()`.

`k3s(conf_dir)` returns an unstarted `ContainerRequest` for a privileged single-node Kubernetes
API server; call `.start().await` on it first. Once started it writes its kubeconfig into
`conf_dir`; read it back with `container.image().read_kube_config()`.

`timescaledb()`, `mariadb()`, `clickhouse()` and `vault()` return a `GenericImage` rather than a
`ContainerRequest`: there is no `testcontainers-modules` image module for them, so the caller
still supplies the wait strategy and environment. ClickHouse in particular needs
`WaitFor::Nothing` plus an HTTP readiness poll — that image writes its server log to files under
`/var/log/clickhouse-server`, so a `message_on_stdout` wait can only ever time out.

#### Version-matrix overrides

Each tag can be overridden from the environment, so CI can run a matrix without touching code.
An unset *or empty* variable means "use the pinned constant".

| Variable | Overrides |
|---|---|
| `GEARS_TEST_PG_TAG` | `POSTGRES_TAG` |
| `GEARS_TEST_PG_GRAPH_TAG` | `POSTGRES_GRAPH_TAG` |
| `GEARS_TEST_MYSQL_TAG` | `MYSQL_TAG` |
| `GEARS_TEST_TIMESCALEDB_TAG` | `TIMESCALEDB_TAG` |
| `GEARS_TEST_MARIADB_TAG` | `MARIADB_TAG` |
| `GEARS_TEST_CLICKHOUSE_TAG` | `CLICKHOUSE_TAG` |
| `GEARS_TEST_REDIS_TAG` | `REDIS_TAG` |
| `GEARS_TEST_K3S_TAG` | `K3S_TAG` (the deprecated `K8S_PLUGIN_K3S_TAG` is still honored when this is unset, with a warning) |
| `GEARS_TEST_KAFKA_TAG` | `KAFKA_TAG` |
| `GEARS_TEST_NETSHOOT_TAG` | `NETSHOOT_TAG` |
| `GEARS_TEST_VAULT_TAG` | `VAULT_TAG` |
| `GEARS_TEST_VAULT_IMAGE` | `VAULT_IMAGE` (the repository, not the tag) |

```bash
GEARS_TEST_PG_TAG=16-alpine cargo nextest run -p cf-gears-toolkit-db --features pg,integration
```

`GEARS_TEST_TIMESCALEDB_TAG` and `GEARS_TEST_CLICKHOUSE_TAG` are each read by *both* lanes: the
Rust plugin fixtures via `test_containers::timescaledb()` / `clickhouse()`, and the Python E2E
sidecars via `timescaledb_tag()` / `clickhouse_tag()` in
[`testing/e2e/lib/sidecars.py`](../../testing/e2e/lib/sidecars.py). A matrix run therefore keeps
migrations and E2E on the same image instead of silently testing two different ones.

Because those pins are spelled once per language, each is duplicated across a Rust constant
and a Python one; the same holds for the PostgreSQL pin (`POSTGRES_TAG`, `GEARS_TEST_PG_TAG`,
`postgres_tag()`), which self-managed PostgreSQL E2E lanes use. The unit tests
`e2e_sidecar_pins_the_same_timescaledb_image`, `e2e_sidecar_pins_the_same_postgres_image` and
`e2e_sidecar_pins_the_same_clickhouse_image` in `libs/test-containers` read `sidecars.py` and
fail the build if any copy drifts — so a version bump is still a single reviewed decision even
though it touches two files.

`GEARS_TEST_PG_GRAPH_REQUIRED=1` turns an unavailable PostgreSQL 19 image into a failure rather
than a graceful skip; it is off by default while that tag is pre-GA. Unset, empty, `0`, `false`,
`off` and `no` all mean off.

Only concrete tags belong in the constants — a floating alias such as `lts` or `latest`
re-points under CI with nothing in the diff, which is the drift this crate exists to prevent.

---

## 5. End-to-End (E2E) Tests

E2E tests exercise the full HTTP surface of the gears testing server using Python (pytest +
httpx).

### 5.1 Expectations

- Every user-facing REST endpoint **should** have at least one E2E smoke test.
- Critical flows (CRUD, auth, error responses) **must** have full E2E coverage.
- Mark lightweight, fast tests with `@pytest.mark.smoke`; `make e2e-local-smoke` and
  `make e2e-docker-smoke` run only them. In CI only the `e2e-docker` job selects by the marker; the
  `e2e` job runs the full suite (5.3).

### 5.2 Modes

A **suite** is one E2E scenario under `testing/e2e/suites/` (usually a gear).
A **shared-server suite** (marked `launcher: e2e-launcher` in its `e2e.yaml`) can
run against one common server; a **self-managed suite** (`launcher: pytest`)
starts its own server and must be run on its own.

`make e2e-local GEAR=<gear>` discovers and runs every shared-server suite whose
Cargo `features` (in its `e2e.yaml`, including features pulled in via
`features_file`) include that gear — no separate declaration is needed. `SUITE=`
and `GEAR=` are mutually exclusive.

| Mode | What it does | Use case |
|------|---------|----------|
| **Local, many suites** (`make e2e-local`) | Builds one server and runs **every shared-server suite** against it. Self-managed suites are skipped — run those with their own target (see 5.3). | Development, CI |
| **Local, one suite** (`make e2e-local SUITE=file-parser`) | Builds a server for just that suite and runs only its tests (`testing/e2e/suites/file_parser`). Works for shared-server and self-managed suites. | Focused suite iteration |
| **Local, one gear** (`make e2e-local GEAR=credstore`) | Discovers every shared-server suite whose `e2e.yaml` features include the gear (e.g. `credstore` → the `credstore` and `oagw` suites) and runs each as its own focused build+run. Self-managed suites are skipped. | Gear-scoped iteration |
| **Docker** (`make e2e-docker`) | Builds a Docker image and runs the tests in a container | Isolation, reproducibility |

### 5.3 CI

[E2E](../../.github/workflows/e2e.yml) runs on pull requests to `main` subject to
its path exclusions, on a schedule and by manual dispatch. Use the workflow's job
steps for the current suite commands. The shared-server run and suites that start
their own servers are separate steps. Event Broker process tests run in a separate
job. On PRs, the Docker smoke job also requires a match from `docker-changes`.
Scheduled and manual runs bypass that path check. When the `e2e` job or the Event
Broker job fails in a scheduled run, the workflow opens a GitHub issue or comments on
the open one, and tries to assign it to the last commit author.

The `tr-authz` lane is ordinary local mode with a full-config profile
(`testing/e2e/suites/resource_group/e2e.yaml`, profile `tr-authz`, applied over
`config/e2e-local.yaml`) and a `-k resource_group` selection. The `mini-chat` and
`usage-collector` lanes each build their own `cf-gears-example-server` with a feature
set the default local-mode binary does not carry, so they cannot share the common
server: they are `launcher: pytest` suites that own their server (and, for
usage-collector, a database container) in their own `conftest.py`. A plain
`make e2e-local` (no `SUITE`) runs **only** the shared-server suites (`launcher:
e2e-launcher`) and therefore **skips these** — run them via
`make e2e-local SUITE=mini-chat` and `make e2e-usage-collector`, which CI
invokes as separate steps.

The usage-collector lane additionally needs a reachable Docker daemon — its storage
plugin connects and migrates a real TimescaleDB (or ClickHouse) at gear init, which
`lib/sidecars.py` supplies as a throwaway container on a dynamically mapped port. When
Docker is unreachable the suite skips rather than fails, so verify the skip count before
reading a green run as coverage.

Those containers are labelled per run so that concurrent sessions on one host do not reap
each other's database. The run-identity and reap-age settings (`CF_GEARS_E2E_RUN_ID`,
`CF_GEARS_E2E_REAP_MIN_AGE_SECS`) are documented in
[`testing/e2e/lib/sidecars.py`](../../testing/e2e/lib/sidecars.py).

See [§7.3](#73-ci-pipeline-summary) for the other checks and how CI selects them.

### 5.4 Writing E2E tests

The detailed E2E guide is [`testing/e2e/README.md`](../../testing/e2e/README.md). Use it as
the source of truth for:

- **Adding a new suite** — naming conventions, `testing/e2e/suites/<suite>/` layout,
  `e2e.yaml` fields, focused builds, config pruning, overlays, and profiles.
- **Choosing who starts the server (`launcher`)** — use `launcher: e2e-launcher`
  when tests are only HTTP clients and can run against the standard shared E2E
  server started by the framework; use `launcher: pytest` only when the suite's
  own `conftest.py` must start the server, choose ports/config, or manage sidecars.
- **Running tests** — `make e2e-local` runs all shared-server suites, while
  `make e2e-local SUITE=<suite>` focuses one suite and works for self-managed suites.
- **Writing test files** — pytest/httpx examples, common fixtures, smoke markers,
  deterministic data, and HTTP contract assertions.
- **Validating manifests** — use `python3 tools/scripts/run_e2e.py --suite <suite>
  --dry-run` before relying on a changed `e2e.yaml`.

---

## 6. Fuzz Testing

Fuzz testing targets parsers and validators to catch panics, logic bugs, and complexity
attacks.

### 6.1 When to fuzz

- Before submitting changes to **parsers**, **validators**, or **deserialization** logic.
- For a PR to `main` or `develop`, check both the included and excluded paths in
  [ClusterFuzzLite](../../.github/workflows/clusterfuzzlite.yml). When the branch or paths
  do not qualify, use manual dispatch or run `make fuzz` locally.

### 6.2 Targets

Targets live in [`tools/fuzz/fuzz_targets/`](../../tools/fuzz/fuzz_targets/); `make fuzz-list` prints them.

| Target | Component |
|--------|-----------|
| `fuzz_odata_filter` | OData `$filter` parser |
| `fuzz_odata_cursor` | Cursor pagination decoder |
| `fuzz_odata_orderby` | OData `$orderby` parser |
| `fuzz_http_proxy_sanitize` | HTTP proxy request sanitization |

### 6.3 Running

```bash
make fuzz                                # smoke (30 s per target)
make fuzz-run FUZZ_TARGET=fuzz_odata_filter FUZZ_SECONDS=300  # longer run
make fuzz-list                           # list all available targets
make fuzz-build                          # build without running
make fuzz-clean                          # remove fuzzing artifacts
```

See [`fuzz/README.md`](../../tools/fuzz/README.md) for corpus management and crash reproduction.

---

## 7. CI / Development Commands

Gears uses a unified, cross-platform Python CI script (`tools/scripts/ci.py`).
This is the **primary entry point on Windows** where `make` is not available.
Requires Python 3.9+.

### 7.1 Cross-platform commands (`tools/scripts/ci.py`)

```bash
python tools/scripts/ci.py all            # check + toolkit-db SQLite integration + release build + e2e
python tools/scripts/ci.py check          # fmt, cfs-validate, docker-pins, clippy, test, gts-docs, audit, deny
python tools/scripts/ci.py fmt            # check formatting
python tools/scripts/ci.py fmt --fix      # auto-format code
python tools/scripts/ci.py clippy         # run linter (one pass, default features)
python tools/scripts/ci.py clippy --fix   # attempt to fix warnings
python tools/scripts/ci.py audit          # security audit
python tools/scripts/ci.py deny           # license & dependency checks
python tools/scripts/ci.py e2e-local      # build server + run E2E tests locally
python tools/scripts/ci.py e2e-local --smoke  # E2E smoke subset only
python tools/scripts/ci.py e2e-docker     # E2E in Docker
python tools/scripts/ci.py fuzz-build     # build fuzz targets
python tools/scripts/ci.py fuzz --seconds 60  # fuzz smoke run
python tools/scripts/ci.py fuzz-run fuzz_odata_filter --seconds 300  # single target
```

> On Windows, invoke these helpers with `python` (the `python3` alias is
> frequently absent).

Code coverage is produced by a separate script, `coverage.py`:

```bash
python tools/scripts/coverage.py unit       # unit-test coverage
python tools/scripts/coverage.py e2e-local  # e2e-local coverage
python tools/scripts/coverage.py combined   # unit + e2e-local (== make coverage)
```

Prerequisites (install once; `make setup` handles these on supported hosts):

```bash
pip install -r testing/e2e/requirements.txt   # pytest + httpx (e2e tests)
pip install -r testing/requirements.txt        # PyYAML + requests (coverage.py)
cargo install cargo-llvm-cov                    # coverage backend (works on Windows too)
```

### 7.2 Makefile shortcuts (Unix / Linux / macOS)

The `Makefile` wraps the same operations for convenience:

```bash
make all        # check + integration lane toolkit-db-sqlite + e2e-local + openapi
make check      # full local quality gate: formatting, clippy, architecture lints, security,
                # docs/link/GTS checks, Dockerfile pins, CFS validation, unit tests
                # (prerequisites of `check:` in gears-rust.mk)
make build      # whole-project example server release binary
make run        # default example server
make fmt        # formatting check (cargo fmt --all --check)
make dev-fmt    # auto-format (cargo fmt --all)
make clippy     # linting: the workspace with all features, then the changed packages feature by feature
make lint       # compile with -D warnings
make dylint     # custom architectural lints (cargo gears lint --dylint)
make deny       # cargo deny check
make kani       # Kani formal verification (optional, not run in CI)
make safety     # clippy + kani + lint + dylint
```

Common gear-scoped targets accept `GEAR=<name>` for focused local iteration. `make build GEAR=<name>` selects the gear crate plus its SDK crate; `make test GEAR=<name>` also adds the crates that depend on them (3.2). `make clippy GEAR=<name>` lints the gear's packages with all features and then feature by feature, changed or not. `make run GEAR=<name>` composes `cf-gears-example-server` with the gear feature and the static local development core gears. E2E accepts `GEAR=<name>` (every shared-server suite that includes the gear) or `SUITE=<name>` (5.2): `make e2e-local SUITE=<name>` maps kebab-case suite names to `testing/e2e/suites/<name_with_underscores>` (a suite is often, but not always, a gear).

Gear runtime settings are YAML-driven under `gears:<gear_name>:` with a `config` section and optional gear-owned `database` section. Build-time Cargo features decide which gear code is present in the server binary; runtime YAML decides how those gears are configured.

## 7.3 CI Pipeline Summary

To find out which checks apply to a change, start with the workflow's `on` block,
then check job conditions and the run results.

1. [CI](../../.github/workflows/ci.yml) filters pull requests and pushes by branch and
   path. A change confined to Markdown or `docs/` skips that workflow. Other workflows
   have their own triggers. For example, [CFS](../../.github/workflows/cfs.yml)
   runs directly on documentation PRs to `main` and can also be called by CI.
   The [Docs workflow](../../.github/workflows/docs.yml) runs `make lychee` on PRs to `main`.
2. Inside CI, the `changes` job selects paths. The unit, integration, coverage and
   workspace Clippy jobs check the `rust` and `ci` outputs. Dependency policy checks
   use `deps` and `ci`. Component jobs can also run on shared inputs. Manual dispatch or a failed
   `changes` job can also select these checks unless the run was cancelled.
   The architecture lint job has no change filter.
3. For end-to-end tests, check [§5](#5-end-to-end-e2e-tests) and the
   [E2E workflow](../../.github/workflows/e2e.yml). For fuzzing, check the
   [ClusterFuzzLite filters](../../.github/workflows/clusterfuzzlite.yml).

**Clippy, feature by feature.** A package can build with all features and break with some of them off. So a pull request lints every package that it affects once per feature: the changed packages, those that a changed dependency in the root `Cargo.toml` or in `Cargo.lock` reaches, and all workspace packages that depend on any of these, directly or not. A change of a `clippy.toml` or `.clippy.toml` selects every package below its directory and the packages that depend on them; for the root file, that is every package. A change of `rust-toolchain.toml`, `.cargo/config.toml` or a build-wide setting in the root `Cargo.toml` (for example its lints) selects every package. A change of any other file outside a package's directory, for example one that its build script reads, selects that package only when it depends on the package that holds the file; the nightly run checks every package. The commands are split over one or more runners, and a runner continues after a failure. The job "Clippy features" joins the results into one list in its job summary, with a command to repeat each failure. It is also red when a runner gave no complete result. Cargo stops at the first broken target of a command, so a fixed command can show another error. A manual run of `ci.yml` checks every package of the workspace. `clippy-nightly.yml` runs the same pass on the whole workspace, on 8 runners, and ends with the same list of failures; `make clippy-deep` is its local command. For the local commands see [CONTRIBUTING.md](../../CONTRIBUTING.md#24-run-code-quality-checks).

**Scheduled checks.** Read the `schedule` block in the relevant
[workflow](../../.github/workflows/) for current timing. For example, the
[scheduled Clippy pass](../../.github/workflows/clippy-nightly.yml) checks the full
workspace. [Nightly status](../../.github/workflows/nightly-status.yml) lists which
scheduled runs update the shared status issue. [CodeQL](../../.github/workflows/codeql.yml)
has its own schedule and selection job.

### CI build cache

Self-hosted runners, the shared sccache build cache (`.github/actions/ci-cache`) and its
read/write key policy are documented in [`.github/runners/README.md`](../../.github/runners/README.md).

## 7.4 Local CI Routing — what to run for what you changed

Use the diff to select extra checks. The Studio kit's
[code stage router](../../studio-kit-gears/modules/code-stage-router.md) collects the
change flags. `GearsCodeClose` uses them for each slice and `GearsCodeChainSweep`
checks the completed gear. The table maps changes to local commands. The installed
kit reads the commands from [`{ci_commands}`](../../studio-kit-gears/scripts/ci-commands.toml)
and project paths from [`{project_paths}`](../../studio-kit-gears/scripts/project-paths.toml).
Standalone projects can change those settings without editing the routing rules.

| Changed | Local check | CI comparison |
|---|---|---|
| `Cargo.toml`, `Cargo.lock` or `deny.toml` | `make deny` | [Dependency policy](../../.github/workflows/ci.yml) |
| `Cargo.toml` or `Cargo.lock`, including a version bump | `make shear` | Run the [scheduled dependency check](../../.github/workflows/shear-nightly.yml) locally before review. |
| Rust changes to a gear exposing REST via the example server | `make openapi GEAR=<gear>` | [API contracts](../../.github/workflows/api_contracts.yml) also checks changes outside the REST paths the kit detects. Run this manually for changes outside those paths that affect the API. |
| GTS identifiers, type schemas, well-known instances or `x-gts-traits`, including code-only edits | `make gts-docs` | Check locally even when the [GTS workflow](../../.github/workflows/gts-validation.yml) skips the changed paths. |
| A path matching `fips_lib_paths` in `{project_paths}` | `make test-fips` | [CI](../../.github/workflows/ci.yml) selects FIPS checks for more libraries and for consumers. See its `fips` and `fips_consumers` filters, and its matrix for the applicable platforms and steps. |
| `gears/graph-storage/**`, including the SDK and plugins | `make test-graph-storage` | See [CI](../../.github/workflows/ci.yml) for the PostgreSQL coverage run. |
| Graph storage ONNX plugin, SDK or core crate (see the `onnx_embedding` filter in [CI](../../.github/workflows/ci.yml)) | `cargo test -p cf-gears-graph-storage-onnx-embedding-plugin` and, for core changes, `cargo check -p cf-gears-graph-storage --features onnx` | The [ONNX job](../../.github/workflows/ci.yml) also tests provider wiring with runtime and model files. |
| `gears/file-parser/**` | Set `ORT_DYLIB_PATH` to a compatible ONNX Runtime shared library and run `cargo test -p cf-gears-file-parser --features magika` with a timeout. | Follow the [Magika job](../../.github/workflows/ci.yml) for the library and timeout. A missing or incompatible runtime can hang the test. |
| Shared dependency or CI inputs | Check the component jobs selected by the `deps` and `ci` filters and run their applicable checks above. | See [job conditions](../../.github/workflows/ci.yml). The kit's slice flags do not cover every workflow change. |

These checks supplement `make gear-ci GEAR=<gear>` and `make dylint`. At the end of the
chain, `GearsCodeChainSweep` also runs the configured full check and
`make e2e-local GEAR=<gear>` regardless of the diff. This selects shared-server
suites for the gear. See [§5](#5-end-to-end-e2e-tests) for suites with their own servers.

---

## 8. Custom Architecture Lints

Custom architecture lints are the main project-specific lint layer. Unlike generic
linting tools such as `clippy`, they enforce Gears-specific architectural and repository
rules: layer separation, DTO placement, REST conventions, security-sensitive patterns,
documentation constraints, and GTS-related validation.

The lints are shipped as part of the `cargo-gears` CLI (crate `cargo-gears-lints` in the
separate `cf-cli` repository) and are run via `cargo gears lint`.

Useful local commands include:

```bash
cargo gears lint --dylint # run custom lints across the workspace
make dylint               # Makefile shortcut for the above
make gts-docs             # validate GTS identifiers in docs and schema files
```

The [CI workflow](../../.github/workflows/ci.yml) runs `make dylint` in its `lint` job. Lint settings (for example DE1101's
`max_inline_test_lines` and `excluded_paths`) are in [`dylint.toml`](../../dylint.toml).

---

## 9. Static Analysis & Safety

| Tool | Purpose | Command | CI job |
|------|---------|---------|--------|
| **clippy** | Correctness and performance across feature sets | `make clippy` | [Workspace and per-feature checks](../../.github/workflows/ci.yml) and [scheduled checks](../../.github/workflows/clippy-nightly.yml) |
| **rustfmt** | Formatting | `make fmt` | [Formatting workflow](../../.github/workflows/fmt.yml) |
| **cargo gears lint** | Architecture and test placement rules | `make dylint` | [CI](../../.github/workflows/ci.yml) / `lint` |
| **cargo-deny** | Licenses, advisories and banned crates | `make deny` | [CI](../../.github/workflows/ci.yml) / `security`, subject to §7.3 |
| **cargo-kani** | Formal verification of unsafe code and invariants | `make kani` | Local |
| **cargo-geiger** | Audit of dependency `unsafe` usage | `make geiger` | Local |

---

## 10. Contributor Checklist

Before opening a PR, verify:

- [ ] `make check` passes. For a change scoped to one gear, `make gear-ci GEAR=<gear>` (fmt, clippy, test) and
  `make dylint` are a partial check; add the parts of `make check` they omit when they apply:
  - `make security` (cargo-deny, including the FIPS dependency policy) if dependencies changed
  - `make docker-pins` if a Dockerfile or `rust-toolchain.toml` changed
  - `make gts-docs` if GTS identifiers in `.md` or `.json` files changed
  - `make lychee` if links or documents changed
  - `make cfs-validate` if Studio artifacts (PRD, DESIGN, ADR and similar) changed
- [ ] New code has unit tests
- [ ] Integration tests added/updated if DB logic changed
- [ ] E2E tests added/updated if REST endpoints changed
- [ ] `make coverage-unit` shows no gear you touched newly below the 80 % report threshold
- [ ] Fuzz targets updated if parser/validator logic changed
- [ ] No `#[allow(unused)]` or `#[allow(dead_code)]` without justification

---

## 11. Related Documents

- [CONTRIBUTING.md](../../CONTRIBUTING.md) — development workflow, commit conventions, PR process
- [testing/e2e/README.md](../../testing/e2e/README.md) — E2E test guide, fixtures, advanced usage
- [fuzz/README.md](../../tools/fuzz/README.md) — fuzz target reference, corpus management
- `cargo-gears-lints` (in the `cf-cli` repository) — architecture lint catalog and development notes
- [guidelines/SECURITY.md](../../guidelines/SECURITY.md) — secure coding practices
- [docs/QUICKSTART_GUIDE.md](../QUICKSTART_GUIDE.md) — getting started with the project
