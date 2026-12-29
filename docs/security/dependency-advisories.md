# Dependency advisory decisions

[@ainetx](https://github.com/ainetx) owns the decisions in this register and
the snapshot below. Review them quarterly and when a scan reports a new
advisory. The next review is due 2027-03-15. The merge commit records
acknowledgement. The first Security run that reads the merged files records use.

## Where to look

The [Security job](../../.github/workflows/ci.yml) runs on changes selected
by its dependency filter. Its logs show what matched on that run.
For each new match, record the package, where it is used and the decision.
Update the dependency when possible. Otherwise explain why the affected use
is absent or who accepts the risk until which date. Remove obsolete exceptions.

- [Rust decisions](../../deny.toml) apply to the [workspace](../../Cargo.toml).
  [make deny](../../.gears-dna/gears.mk) runs cargo-deny. A vulnerability in
  the selected dependency graph without an ignore entry fails the check.
  Notice handling depends on the configured scope. Comments record review
  decisions without silencing the check. Rust ignores have no automatic expiry.
- [OSV exceptions](../../osv-scanner.toml) apply to the [test requirements](../../testing/requirements.txt),
  [E2E requirements](../../testing/e2e/requirements.txt) and
  [example UI lockfile](../../examples/event-broker-expense-reports/ui/package-lock.json).
  The OSV step fails on a reported advisory without a matching, unexpired
  exception. An expired exception matters only if the advisory still matches.
  Neither scanner checks the quality of a reason.
- Run `cargo audit -f Cargo.lock` and `cargo audit -f tools/fuzz/Cargo.lock`
  to include packages outside the selected graph. The [fuzz lockfile](../../tools/fuzz/Cargo.lock)
  is separate. Neither step enforces its decisions. Check Dependabot separately.

## Snapshot for 2026-12-13

The [Scorecard workflow](../../.github/workflows/scorecard.yml) Vulnerabilities
result for [the reviewed commit](https://github.com/constructorfabric/gears-rust/commit/b2dd47b2a35a31194a988e5dbcacfbf0d0a26b41)
reported 84 groups after grouping aliases. The review for [#6559](https://github.com/constructorfabric/gears-rust/issues/6559)
recorded 22 RustSec groups across both lockfiles. Their decisions are in
[deny.toml](../../deny.toml), including the review comments. The two open
Dependabot alerts recorded on December 15 for the result date both mapped to
the rsa decision (RUSTSEC-2023-0071).

The remaining 58 PYSEC and 4 GHSA groups applied to Python test dependencies.
The release artifacts were unaffected because these requirements install test
tools. This decision covers every ID below. It makes no claim about the safety
of the test environment.

- **aiohttp** — PYSEC-2026-2094, PYSEC-2026-2095, PYSEC-2026-2096, PYSEC-2026-2097, PYSEC-2026-2098, PYSEC-2026-2099, PYSEC-2026-2100, PYSEC-2026-2101, PYSEC-2026-2102, PYSEC-2026-2103, PYSEC-2026-2104, PYSEC-2026-2105, PYSEC-2026-2106, PYSEC-2026-2107, PYSEC-2026-2108, PYSEC-2026-2109, PYSEC-2026-2110, PYSEC-2026-2111, PYSEC-2026-2112, PYSEC-2026-2113, PYSEC-2026-237, PYSEC-2026-3545, PYSEC-2026-3546, PYSEC-2026-3547, PYSEC-2026-4365, PYSEC-2026-4366, PYSEC-2026-4367, PYSEC-2026-4368, PYSEC-2026-4369, PYSEC-2026-4370, PYSEC-2026-4371, PYSEC-2026-4389, PYSEC-2026-4391, PYSEC-2026-4392, PYSEC-2026-4393, PYSEC-2026-4394, PYSEC-2026-4395, PYSEC-2026-4397, PYSEC-2026-4398, PYSEC-2026-4399, PYSEC-2026-4400
- **anyio** — PYSEC-2026-4024, PYSEC-2026-4025
- **cryptography** — GHSA-537c-gmf6-5ccf, GHSA-h4gh-qq45-vh27, GHSA-jm77-qphf-c4w8, GHSA-v8gr-m533-ghj9, PYSEC-2023-112, PYSEC-2023-254, PYSEC-2024-225, PYSEC-2026-1283, PYSEC-2026-1285, PYSEC-2026-2141, PYSEC-2026-35, PYSEC-2026-3553, PYSEC-2026-3554
- **requests** — PYSEC-2026-2275
- **urllib3** — PYSEC-2026-141, PYSEC-2026-142, PYSEC-2026-4175, PYSEC-2026-4176, PYSEC-2026-4177

On 2026-12-29 the OSV step without exceptions reported anyio, certifi and
idna in the test requirements. Only the matching groups have active exceptions.
The installed versions can vary because the requirements allow ranges.
To repeat the comparison, run the workflow's scan command without
`--config osv-scanner.toml` and compare IDs and aliases with the register.

## Sources

- [Dependency policy](SECURITY.md) and [testing and CI](../toolkit_unified_system/15_testing_and_ci.md)
- [Scanner inputs and commands](../../.github/workflows/ci.yml)
- [Rust policy and decisions](../../deny.toml) and [OSV decisions](../../osv-scanner.toml)
