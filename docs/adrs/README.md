# Cross-cutting ADRs

ADRs that span the ToolKit libraries or the whole repository.

## ToolKit

| ADR | Title | Status |
|-----|-------|--------|
| [0001](toolkit/0001-toolkit-hyper-tower-http-client.md) | Build a first-party HTTP client stack for ToolKit instead of using reqwest directly | accepted |
| [0002](toolkit/0002-toolkit-auth-oauth2-client.md) | Outbound OAuth2 Client Credentials for ToolKit gears | not set (implemented, see its Implementation Status section) |
| [0003](toolkit/0003-toolkit-universal-lazy-layer.md) | Universal Lazy Typed REST Clients for OoP Gears | superseded |
| [0004](toolkit/0004-toolkit-http-proxy-engine.md) | Build an in-house upstream proxy engine on hyper instead of using Pingora | accepted |
| [0005](toolkit/0005-toolkit-client-circuit-breaker.md) | Own client-side circuit breaker in `toolkit-resilience`, counted per attempt below retry | accepted |
| [0006](toolkit/0006-toolkit-shared-macro-model.md) | Give ToolKit attributes a reusable Rust model | proposed |
| [0007](toolkit/0007-toolkit-plugin-model-v1.md) | Select embedded plugins locally in each host | proposed |
| [0008](toolkit/0008-toolkit-data-classification.md) | Classify data next to the field, with one library `toolkit-data-classification` | proposed |
| [0009](toolkit/0009-toolkit-secret-and-pii-strings.md) | Hide secrets and personal data by type, with `SecretString`, `PiiString`, `Secret<T>`, and `Pii<T>` | proposed |
| [0006](toolkit/0006-toolkit-time.md) | Adopt a three-domain time model for Gears | superseded by [time/](time/README.md) |

## Time

How Gears work with time, from timeouts to one shared timeline across
machines. Start at [time/README.md](time/README.md).

| ADR | Question it answers | Status |
|-----|-------|--------|
| [0001](time/0001-one-time-api.md) | How does Gear code read time and wait, without mistakes? | proposed |
| [0002](time/0002-gears-time.md) | How do processes agree on "now"? | proposed |
| [0003](time/0003-sources-and-fallback.md) | Where does a `GearsClock` get its time from? | proposed |
| [0004](time/0004-time-server.md) | What does the time server do, and can we trust it? | proposed |
| [0005](time/0005-time-on-shared-rows.md) | How do workers decide that a shared database row has expired? | proposed |
| [0006](time/0006-crate-layout.md) | Which crate holds what? | proposed |
| [0007](time/0007-utc-and-daylight-saving.md) | Is summer/winter time a problem? | proposed |
| [0008](time/0008-ordering-events.md) | Which event happened first on two machines? | proposed |
| [0009](time/0009-testing-time.md) | How do tests move time, also for many processes? | proposed |

## Tests

| ADR | Title | Status |
|-----|-------|--------|
| [0001](tests/0001-tests-in-separate-files.md) | Enforce test code in separate files via architecture lint DE1101 | accepted |

Other ADRs live next to the design they belong to: `docs/arch/<area>/ADR/` for platform areas, `docs/security/fips/adrs/` for the FIPS build, and `docs/ADR/` inside each gear (e.g. `gears/credstore/docs/ADR/`, `gears/system/oagw/docs/ADR/`).
