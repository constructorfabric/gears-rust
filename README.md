# Constructor Fabric Gears (Rust)
[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/constructorfabric/gears-rust/badge)](https://scorecard.dev/viewer/?uri=github.com/constructorfabric/gears-rust) [![OpenSSF Best Practices](https://www.bestpractices.dev/projects/12050/badge)](https://www.bestpractices.dev/projects/12050)

Nightly: [![e2e nightly](https://github.com/constructorfabric/gears-rust/actions/workflows/e2e.yml/badge.svg?event=schedule)](https://github.com/constructorfabric/gears-rust/actions/workflows/e2e.yml?query=event%3Aschedule) [![clippy nightly](https://github.com/constructorfabric/gears-rust/actions/workflows/clippy-nightly.yml/badge.svg?event=schedule)](https://github.com/constructorfabric/gears-rust/actions/workflows/clippy-nightly.yml?query=event%3Aschedule) [![macOS/Windows tests nightly](https://github.com/constructorfabric/gears-rust/actions/workflows/macos-windows-tests.yml/badge.svg?event=schedule)](https://github.com/constructorfabric/gears-rust/actions/workflows/macos-windows-tests.yml?query=event%3Aschedule) [![unused deps nightly](https://github.com/constructorfabric/gears-rust/actions/workflows/shear-nightly.yml/badge.svg?event=schedule)](https://github.com/constructorfabric/gears-rust/actions/workflows/shear-nightly.yml?query=event%3Aschedule) · [open nightly issues](https://github.com/constructorfabric/gears-rust/issues?q=is%3Aissue%20is%3Aopen%20label%3Anightly)

<p align="center">
  <img src="docs/img/gears.png" style='max-width: 800px' alt="Constructor Fabric Gears diagram">
</p>

**Gears** is a secure, modular XaaS framework and middleware, developed in Rust by the [Constructor Fabric Foundation](https://www.constructorfabric.org). It provides composable building blocks, domain components, and APIs with defense-in-depth security, multi-tenancy, and fine-grained access control built into every layer.

Gears is not a ready-to-use service. Instead, it is a set of well-integrated libraries that XaaS vendors can compose into their own products. Vendors decide which gears to include, how to combine them into services, and where to run them—from edge devices to Kubernetes clusters.

Gears span three broad categories:
- **Core** gears for platform foundations such as API gateway, authentication/authorization, account management, etc;
- **Serverless** gears for functions, workflows, and event-driven execution;
- **GenAI** gears for chat, retrieval, prompt orchestration, and related AI capabilities.

See also:
- [WHY_GEARS](docs/WHY_GEARS.md) explaining why to choose Gears as the foundation for your XaaS product (for technical decision-makers).
- [WHY_RUST](docs/WHY_RUST.md) comparing Rust + Gears with Go and C# (technical deep dive for developers).
- [OVERVIEW](docs/slides/1_OVERVIEW.md) HTML slides explaining the key Constructor Fabric Gears concepts.
- [GEARS](docs/GEARS.md) for gears overview.

**Five defining Gears characteristics:**

1. **Secure XaaS framework with defense-in-depth** — Every API handler enforces authentication, authorization, tenant isolation, and scoped DB access by default. Security is structural, not opt-in, validated at build time using integrated dynamic lints.

2. **Three-tier gear hierarchy** — *Gears Toolkit* (`libs/` — ToolKit, DB access, error model, API middleware), *Core gears* (`gears/system/` — API gateway, authn/authz, tenancy, event system, resource groups, type registry), and *Service gears* (`gears/` — serverless runtime, GenAI subsystems, and domain-specific libraries).

3. **Composable libraries, vendor-controlled deployment** — Each gear owns its API surface and database, communicates via a Rust-native SDK that facades local vs. remote calls, and is fully infrastructure-agnostic. Vendors choose which gears to bundle and whether to deploy single-process (edge/on-prem), multi-node (bare metal), or on Kubernetes.

4. **Pre-integrated XaaS backbone** — Deep integration with multi-tenancy, licensing and quota management, usage collection, and event systems. Gears provides its own backbone capabilities, but each can be replaced or integrated with existing vendor infrastructure via plugins (e.g. subscription management, product catalog, provisioning, or license enforcement).

5. **Extensible domain model via Global Type System** — Gears expose extensible domain objects whose metadata and types are customizable through [GTS](https://github.com/globaltypesystem/gts-spec) — define new event types, user settings, LLM model attributes, etc. CRUD API handlers support customization via hooks and callbacks as serverless functions and workflows.

**Engineering principles:**
- **Spec-Driven Development**: [Specification templates](studio-kit-gears/artifacts/README.md) (PRD, Design, ADR, Feature) define what gets built *before* code is written. Every gear is well documented.
- **Shift Left**: Custom architecture lints (via `cargo gears lint`) enforce design rules at compile time, alongside Clippy, [tests](#testing), fuzzing, and security audits in CI
- **Quality First**: unit, integration, E2E, performance, and security testing; Codecov requires 85% coverage on changed lines, and the local coverage report flags crates below 80% (see [Testing, Coverage and CI § 2](docs/toolkit_unified_system/15_testing_and_ci.md#2-coverage))
- **Core in Rust**: Compile-time safety, deep static analysis including project-specific lints, so more issues are prevented before review/runtime
- **Monorepo**: All the core gears and contracts in one place for atomic refactors, consistent tooling/CI, and realistic local build + E2E testing

See the full architecture [MANIFEST](docs/ARCHITECTURE_MANIFEST.md) for more details, including rationales behind Rust and Monorepo choice.

See also [REPO_PLAYBOOK](docs/REPO_PLAYBOOK.md) with the registry of repository-wide artifacts (guidelines, rules, conventions, etc).

## Quick Start

### Prerequisites and installation

See [SETUP.md](SETUP.md) for clean-install and run instructions for macOS, Linux, and Windows. It covers Rust and Cargo through rustup, native build prerequisites, `make setup`, and optional Constructor Studio installation.

A MariaDB, PostgreSQL, SQLite, or in-memory database is required for the corresponding runtime configuration.

### CI/Development Commands

```bash
make build      # Build the whole-project example server release binary
make test       # Run workspace tests
make check      # Run formatting, validation, linting, security, docs, and tests
make all        # Build + check + SQLite integration + local E2E + OpenAPI
make run        # Run the default example server
make example    # Run the example server with the default E2E feature set
```

Most top-level development targets can also be scoped to one gear:

```bash
make build GEAR=file-parser      # Build cf-gears-file-parser and its SDK crate
make test GEAR=file-parser       # Test cf-gears-file-parser and its SDK crate
make run GEAR=file-parser        # Run the example server with only this gear feature set
make e2e-local SUITE=file-parser  # Run this one E2E suite plus the default E2E target
make e2e-local GEAR=credstore    # Run every shared-server E2E suite that exercises a gear
make coverage GEAR=file-parser   # Collect unit + E2E coverage for this gear scope
```

`GEAR=<name>` defaults package names to `cf-gears-<name>` and `cf-gears-<name>-sdk`. Use `GEAR_PKG`, `GEAR_SDK_PKG`, `GEAR_FEATURES`, `GEAR_BUILD_ARGS`, `GEAR_TEST_ARGS`, or `GEAR_RUN_ARGS` when a gear uses non-default package names or needs extra Cargo/server flags.

### Running the Server

The Gears repository comes with an example server illustrating the gears APIs:

```bash
# Run an example server, see the API docs @ http://127.0.0.1:8087/cf/docs
make example

# See API documentation:
# $ make example
# visit: http://127.0.0.1:8087/cf/docs

# Readiness (detailed JSON) and liveness ("ok"). The example runs with prefix_path=/cf,
# and in the default health.serve=main mode the probes ride the main listener, so they
# sit under the same prefix as every other route.
curl http://127.0.0.1:8087/cf/health     # detailed JSON, all component checks
curl http://127.0.0.1:8087/cf/readyz      # readiness: 200 ready / 503 not ready
curl http://127.0.0.1:8087/cf/healthz     # liveness: "ok"
```

Other quick start examples:

```bash
# Option 1: Run with SQLite database (recommended for development)
cargo run --bin cf-gears-example-server -- --config config/quickstart.yaml run

# Option 2: Run without a persistent database (in-memory SQLite for Types Registry)
cargo run --bin cf-gears-example-server -- --config config/no-db.yaml run
```

### Example Configuration (config/quickstart.yaml)

An excerpt of [config/quickstart.yaml](config/quickstart.yaml); see the file for the full set of gears and comments:

```yaml
server:
  home_dir: "~/.cf-gears"

database:
  servers:
    sqlite_users:            # shared template that gears reference by name
      engine: "sqlite"
      params:
        WAL: "true"
        synchronous: "NORMAL"
        busy_timeout: "5000"
      pool:
        max_conns: 5
        acquire_timeout: "30s"

logging:
  default:
    console_level: info
    file: "logs/cf-gears.log"
    file_level: info

gears:
  api-gateway:
    config:
      bind_addr: "127.0.0.1:8087"
      enable_docs: true
      cors_enabled: false
      prefix_path: "/cf"
      auth_disabled: true    # local development only
  resource-group:
    database:
      server: "sqlite_users"
      file: "resource_group.db"
    config: {}
```

### Creating Your First Gear

See [TOOLKIT UNIFIED SYSTEM](docs/toolkit_unified_system/README.md) and [ToolKit plugins](docs/toolkit_unified_system/03_clienthub_and_plugins.md#plugins) for details.

Individual gears live under `gears/<name>/`, usually with a gear crate and an SDK crate. The Makefile builds a single gear by selecting those packages, while `make run GEAR=<name>` composes the example server with `--no-default-features` and the gear feature plus the static local development core gears. Runtime settings stay in YAML under `gears:<gear_name>:` with separate `config` and optional gear-owned `database` sections.

## Documentation

- **[Architecture manifest](docs/ARCHITECTURE_MANIFEST.md)** - High-level overview of the architecture
- **[Gears](docs/GEARS.md)** - List of all gears and their roles
- **[TOOLKIT UNIFIED SYSTEM](docs/toolkit_unified_system/README.md) and [ToolKit plugins](docs/toolkit_unified_system/03_clienthub_and_plugins.md#plugins)** - how to add new gears.
- **[Contributing](CONTRIBUTING.md)** - Development workflow and coding standards

## Security

Gears apply defense-in-depth security across the entire development lifecycle — from Rust's compile-time safety guarantees and custom architectural lints, through compile-time tenant isolation and PDP/PEP authorization enforcement, to continuous fuzzing, dependency auditing, and automated security scanning in CI.

See **[Security Overview](docs/security/SECURITY.md)** for the full breakdown, including: Secure ORM with compile-time tenant scoping, authentication/authorization architecture (NIST SP 800-162 PDP/PEP model), 90+ Clippy deny-level rules, custom architecture lints (via `cargo gears lint`), cargo-deny advisory checks, ClusterFuzzLite continuous fuzzing, CodeQL/Scorecard/Snyk/Aikido scanners, and AI-powered PR review bots.

## FIPS 140-3 support

> **Experimental. Release 1.0 makes no FIPS 140-3 claim.**

Built with `--features fips`, Gears route TLS and the application crypto in `toolkit_security::crypto` through the operating system's FIPS cryptographic module — AWS-LC FIPS (Linux), Apple corecrypto (macOS), or Microsoft Windows CNG (Windows) — behind a single `rustls 0.23` state machine. On macOS and Windows `toolkit_security::crypto` has no AES-256-GCM route (`Aes256Gcm::new` returns `UnsupportedAlgorithm`). Certificate coverage depends on the OS version and the module version. Gears are *consumers* of those modules, not a CMVP-listed module themselves.

See **[Security Overview §9 — Cryptographic Stack & FIPS-140-3](docs/security/SECURITY.md#9-cryptographic-stack--fips-140-3)** for algorithm scope, build prerequisites, runtime/verification gates, and the full "what this does and does not claim" breakdown.

## Configuration

### YAML Configuration Structure

The top-level keys are fixed by `AppConfig` in `libs/toolkit/src/bootstrap/config/mod.rs`: `server`, `database`,
`logging`, `opentelemetry`, `gears_dir`, `gears`, `vendor` and `oop_http`. Unknown keys are rejected
(`deny_unknown_fields`).

Each entry under `gears:` is keyed by the kebab-case gear name (`api-gateway`, `resource-group`) and may contain only
`config` (the gear's own settings), `database`, `runtime`, `metadata` and `clients` (`GearConfig` in the same file).
The example under [Quick Start](#example-configuration-configquickstartyaml) shows the common shape.

### Environment Variable Overrides

Configuration supports environment variable overrides with the `APP__` prefix,
using `__` to separate nesting levels. Keys are case-insensitive. In the segment after `GEARS`, `_` maps to `-`, so
`API_GATEWAY` addresses the `api-gateway` gear (`remap_gear_env_key`):

```bash
export APP__SERVER__HOME_DIR="/var/lib/cf-gears"
export APP__GEARS__API_GATEWAY__CONFIG__BIND_ADDR="0.0.0.0:8080"
export APP__LOGGING__DEFAULT__CONSOLE_LEVEL="debug"
export APP__OPENTELEMETRY__TRACING__ENABLED=true
```

Gear files in `gears_dir` are merged after these overrides and replace the whole gear entry: if
`gears_dir` contains `api-gateway.yaml`, an `APP__GEARS__API_GATEWAY__...` variable has no effect and
the file's values win.

`${VAR}` placeholders in YAML are expanded from the environment in database `dsn`, `password` and `params`, and in gear
`config` fields marked `#[expand_vars]`. A database `password` is expanded only when the whole value is one `${VAR}`;
`prefix_${DB_PASSWORD}` stays literal (see [guidelines/SECURITY.md](guidelines/SECURITY.md#secrets)). Use them to
keep secrets out of config files.

## Testing

```bash
make check           # full quality gate (fmt + clippy + test + security)
```

Other tests:

```bash
make test            # unit tests (workspace)
make test GEAR=file-parser  # unit tests for one gear and its SDK crate
make test-integration LANE=toolkit-db-sqlite  # integration tests (SQLite, no external DB required)
make e2e-local       # end-to-end tests (builds + starts server automatically)
make e2e-local SUITE=file-parser  # suite E2E scope plus the default E2E target
make e2e-docker      # end-to-end tests (builds + starts server in Docker)
make coverage-unit   # unit test code coverage
make coverage GEAR=file-parser  # unit + E2E coverage for one gear scope
make fuzz            # fuzz smoke tests (30 s per target)
```

On **Windows** (no `make`), use the cross-platform Python scripts directly
(invoke them with `python`; `python3` is often absent on Windows):

```bash
python tools/scripts/ci.py check          # full CI suite
python tools/scripts/ci.py e2e-local      # end-to-end tests
python tools/scripts/ci.py e2e-local -- testing/e2e/suites/file_parser/  # targeted end-to-end scope
python tools/scripts/ci.py fuzz --seconds 60  # fuzz smoke run

python tools/scripts/coverage.py unit      # unit-test code coverage
python tools/scripts/coverage.py combined  # unit + e2e-local coverage
```

These scripts need a few prerequisites on Windows:

```bash
pip install -r testing/e2e/requirements.txt   # pytest + httpx (e2e tests)
pip install -r testing/requirements.txt        # PyYAML + requests (coverage.py)
cargo install cargo-llvm-cov                    # coverage backend (or run `make setup`)
```

For the complete test strategy, coverage policy, CI pipeline details, and all
available commands see **[Testing, Coverage and CI](docs/toolkit_unified_system/15_testing_and_ci.md)**.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for detailed guidelines.

## License

This project is licensed under the Apache 2.0 License - see the [LICENSE](LICENSE) file for details.
