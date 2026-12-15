# Dependency Advisory Dispositions

> Source: [`deny.toml`](../../deny.toml), [`deny-fips.toml`](../../deny-fips.toml), [`Cargo.lock`](../../Cargo.lock), [`tools/fuzz/Cargo.lock`](../../tools/fuzz/Cargo.lock), [`testing/requirements.txt`](../../testing/requirements.txt), [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) · Dependency policy: [SECURITY.md §8](./SECURITY.md#8-dependency-security--cargo-deny) · Scanner overview: [SECURITY.md §11](./SECURITY.md#11-security-scanners-in-ci)
> Prepared for [#6559](https://github.com/constructorfabric/gears-rust/issues/6559). Framework anchors: [OWASP SAMM I-SB-B](https://owaspsamm.org/model/implementation/secure-build/stream-b/) · NIST SSDF [PW.4.4](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=22) / [RV.1.1](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=25) · NIST SP 800-53 [RA-05](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-53r5.pdf#page=269) · OpenSSF Scorecard/Best Practices: Vulnerabilities.

This document records, for every advisory the OpenSSF Scorecard Vulnerabilities check reports for
one named, dated result, the affected artifact, a decision and an owner — and the same for every
RustSec and Dependabot alert that was open on that date. It is the disposition register the
dependency policy of [SECURITY.md §8](./SECURITY.md#8-dependency-security--cargo-deny) is reviewed
against.

## The named result and what it counts

**The named, dated result.** The Vulnerabilities check of [OpenSSF Scorecard](https://scorecard.dev/)
([check documentation](https://github.com/ossf/scorecard/blob/main/docs/checks.md#vulnerabilities),
run by [`.github/workflows/scorecard.yml`](../../.github/workflows/scorecard.yml)) for commit
[`b2dd47b2a35a31194a988e5dbcacfbf0d0a26b41`](https://github.com/constructorfabric/gears-rust/commit/b2dd47b2a35a31194a988e5dbcacfbf0d0a26b41)
(merged on 2026-12-13) reports **"84 existing vulnerabilities detected"** with score 0. This
document reproduces the check on 2026-12-15 with the commands in [the methodology](#methodology) and obtains
the same 84; the reproduction is deterministic for a given commit and check version.

**What the count is.** The check runs [OSV-Scanner](https://google.github.io/osv-scanner/) over the
checked-out tree and merges the returned OSV records that share aliases before counting
([grouping code](https://github.com/ossf/scorecard/blob/v5.6.0/probes/hasOSVVulnerabilities/group.go)).
The check counts **84 advisory groups**: 58 with a PYSEC id, 22 with a RUSTSEC id and 4 with a GHSA
id — the split is visible in the check's own `--show-details` output reproduced by
[the methodology](#methodology). Every group is listed with a decision in the two dispositions tables.

**What the scan reads.** At that commit the scan detects five package sources: the workspace
[`Cargo.lock`](../../Cargo.lock), [`testing/requirements.txt`](../../testing/requirements.txt),
[`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt), the example UI's
[`examples/event-broker-expense-reports/ui/package-lock.json`](../../examples/event-broker-expense-reports/ui/package-lock.json)
(72 packages, no open advisory in this result) and [`tools/fuzz/Cargo.lock`](../../tools/fuzz/Cargo.lock).
The two requirements files are not lockfiles: the scan resolves them transitively, and the version
shown per row is the scan engine's resolution, not what a fresh `pip install` picks. The npm
example lockfile contributes no row.

**RustSec alerts on the result date.** "Open RustSec alert" here means an advisory in the
[RustSec advisory database](https://github.com/RustSec/advisory-db) matching a package version in a
checked-in Cargo lockfile at the result's commit, whether or not [`deny.toml`](../../deny.toml)
ignores it. `cargo audit` at that commit cross-checks the RustSec dispositions rows exactly: 10
vulnerabilities and 8 informational warnings in the workspace lockfile, plus 4 vulnerabilities and
2 warnings in the `tools/fuzz` lockfile ([the methodology](#methodology)).

**Dependabot alerts on the result date.** An alert is "open on 2026-12-13" when its `created_at`
is on or before that date and it was neither fixed nor dismissed before it. Read on 2026-12-15, the
repository's [Dependabot alerts](https://docs.github.com/en/code-security/dependabot/dependabot-alerts/about-dependabot-alerts)
hold 21 alerts: 2 open (both created 2026-12-06) and 19 fixed, the last of them on 2026-12-08 — so
the open set on the result date is the two alerts recorded below.

## Dispositions — crates.io (RustSec), 22 rows

Owner for every row: [@ainetx](https://github.com/ainetx) (assignee of [#6559](https://github.com/constructorfabric/gears-rust/issues/6559)).
"Fixed in" is the first fix the [OSV record](https://osv.dev/) lists for the row's major version,
read on 2026-12-15. "Accepted until" rows are re-decided at the review cadence of the document-control section; "Update" rows
are applied through the normal dependency-update flow (a `cargo update` of the named lockfile or a
 Dependabot version-update PR) and stay recorded here until the bump merges.

| Advisory | Package (version at the result's commit) | Affected artifact | Fixed in | Decision | Owner |
|---|---|---|---|---|---|
| [`RUSTSEC-2023-0071`](https://osv.dev/RUSTSEC-2023-0071) | rsa 0.9.10 | [`Cargo.lock`](../../Cargo.lock) | 0.10.0 | Accepted — rationale at [`deny.toml` line 43](../../deny.toml#L43) (dev-only dependency; no semver-compatible fix) | [@ainetx](https://github.com/ainetx) |
| [`RUSTSEC-2024-0436`](https://osv.dev/RUSTSEC-2024-0436) | paste 1.0.15 | [`Cargo.lock`](../../Cargo.lock) | — | Accepted until 2027-03-15 — unmaintained (informational, no fixed release); a compile-time proc-macro, so no code from it is linked into the built artifacts; enters the graph through clickhouse (a normal dependency of the clickhouse usage-collector plugin) and tokenizers (the graph-storage onnx-embedding plugin) | [@ainetx](https://github.com/ainetx) |
| [`RUSTSEC-2024-0449`](https://osv.dev/RUSTSEC-2024-0449) | unsafe-libyaml 0.2.11 | [`Cargo.lock`](../../Cargo.lock) | — | Accepted until 2027-03-15 — unmaintained (informational, no fixed release); enters the graph through serde_yaml 0.9.34+deprecated under figment (configuration loading) | [@ainetx](https://github.com/ainetx) |
| [`RUSTSEC-2026-0221`](https://osv.dev/RUSTSEC-2026-0221) | event-listener 5.4.1 | [`Cargo.lock`](../../Cargo.lock) | 5.4.2 | Update — unsound notice; fixed in 5.4.2 (semver-compatible); reached through kube → async-broadcast and through sqlx-core | [@ainetx](https://github.com/ainetx) |
| [`RUSTSEC-2026-0338`](https://osv.dev/RUSTSEC-2026-0338) | quinn-proto 0.11.16 | [`Cargo.lock`](../../Cargo.lock) | 0.11.18 | Update — fixed in 0.11.18; the lockfile entry is kept for reqwest's HTTP/3 stack and is not reached by the workspace's feature set (`cargo tree --target all -i quinn-proto` prints nothing) | [@ainetx](https://github.com/ainetx) |
| [`RUSTSEC-2026-0339`](https://osv.dev/RUSTSEC-2026-0339) | quinn-proto 0.11.16 | [`Cargo.lock`](../../Cargo.lock) | 0.11.17 | Update — fixed in 0.11.17; same lockfile-only reachability as RUSTSEC-2026-0338 | [@ainetx](https://github.com/ainetx) |
| [`RUSTSEC-2026-0340`](https://osv.dev/RUSTSEC-2026-0340) | quinn-proto 0.11.16 | [`Cargo.lock`](../../Cargo.lock) | 0.11.18 | Update — fixed in 0.11.18; same lockfile-only reachability as RUSTSEC-2026-0338 | [@ainetx](https://github.com/ainetx) |
| [`RUSTSEC-2026-0341`](https://osv.dev/RUSTSEC-2026-0341) | quinn-proto 0.11.16 | [`Cargo.lock`](../../Cargo.lock) | 0.11.17 | Update — fixed in 0.11.17; same lockfile-only reachability as RUSTSEC-2026-0338 | [@ainetx](https://github.com/ainetx) |
| [`RUSTSEC-2026-0342`](https://osv.dev/RUSTSEC-2026-0342) | quinn-proto 0.11.16 | [`Cargo.lock`](../../Cargo.lock) | 0.11.17 | Update — fixed in 0.11.17; same lockfile-only reachability as RUSTSEC-2026-0338 | [@ainetx](https://github.com/ainetx) |
| [`RUSTSEC-2026-0440`](https://osv.dev/RUSTSEC-2026-0440) | astral-tokio-tar 0.6.2 | [`Cargo.lock`](../../Cargo.lock) | — | Accepted until 2027-03-15 — unmaintained (informational, no fixed release); only dev-dependency edges reach it in the workspace (`cargo tree -e normal,build -i astral-tokio-tar` ends at cf-gears-test-containers, a `publish = false` test-support crate the workspace crates take as a dev-dependency) | [@ainetx](https://github.com/ainetx) |
| [`RUSTSEC-2026-0442`](https://osv.dev/RUSTSEC-2026-0442) | arrow-data 58.4.0 | [`Cargo.lock`](../../Cargo.lock) | 58.4.1 | Update — unsound notice; fixed in 58.4.1; the lockfile entry is kept for sea-orm's optional arrow feature and is not reached by the workspace's feature set | [@ainetx](https://github.com/ainetx) |
| [`RUSTSEC-2026-0459`](https://osv.dev/RUSTSEC-2026-0459) | libsqlite3-sys 0.35.0 | [`Cargo.lock`](../../Cargo.lock) | 0.39.0 | Accepted — rationale at [`deny.toml` line 48](../../deny.toml#L48) (no semver-compatible fix; not reachable as described there) | [@ainetx](https://github.com/ainetx) |
| [`RUSTSEC-2026-0523`](https://osv.dev/RUSTSEC-2026-0523) | quinn-proto 0.11.16 | [`Cargo.lock`](../../Cargo.lock) | 0.11.19 | Update — fixed in 0.11.19; same lockfile-only reachability as RUSTSEC-2026-0338 | [@ainetx](https://github.com/ainetx) |
| [`RUSTSEC-2026-0524`](https://osv.dev/RUSTSEC-2026-0524) | quinn-proto 0.11.16 | [`Cargo.lock`](../../Cargo.lock) | 0.11.19 | Update — fixed in 0.11.19; same lockfile-only reachability as RUSTSEC-2026-0338 | [@ainetx](https://github.com/ainetx) |
| [`RUSTSEC-2026-0538`](https://osv.dev/RUSTSEC-2026-0538) | quinn-udp 0.5.14 | [`Cargo.lock`](../../Cargo.lock) | 0.5.16 | Update — fixed in 0.5.16; same lockfile-only reachability as RUSTSEC-2026-0338 | [@ainetx](https://github.com/ainetx) |
| [`RUSTSEC-2026-0542`](https://osv.dev/RUSTSEC-2026-0542) | humantime 2.4.0 | [`Cargo.lock`](../../Cargo.lock) | — | Accepted — rationale at [`deny.toml` line 51](../../deny.toml#L51) (unmaintained, informational, no fix) | [@ainetx](https://github.com/ainetx) |
| [`RUSTSEC-2026-0543`](https://osv.dev/RUSTSEC-2026-0543) | chrono 0.4.43 / 0.4.45 | [`Cargo.lock`](../../Cargo.lock) · [`tools/fuzz/Cargo.lock`](../../tools/fuzz/Cargo.lock) | — | Accepted — rationale at [`deny.toml` line 49](../../deny.toml#L49) (unmaintained, informational, no fix) | [@ainetx](https://github.com/ainetx) |
| [`RUSTSEC-2026-0555`](https://osv.dev/RUSTSEC-2026-0555) | chrono-tz 0.10.4 | [`Cargo.lock`](../../Cargo.lock) · [`tools/fuzz/Cargo.lock`](../../tools/fuzz/Cargo.lock) | — | Accepted — rationale at [`deny.toml` line 50](../../deny.toml#L50) (unmaintained, informational, no fix) | [@ainetx](https://github.com/ainetx) |
| [`RUSTSEC-2026-0592`](https://osv.dev/RUSTSEC-2026-0592) | url 2.5.8 | [`tools/fuzz/Cargo.lock`](../../tools/fuzz/Cargo.lock) | 2.5.9 | Update — fixed in 2.5.9; `tools/fuzz` lockfile only (the workspace lockfile already pins url 2.5.9 at the time of writing) | [@ainetx](https://github.com/ainetx) |
| [`RUSTSEC-2026-0649`](https://osv.dev/RUSTSEC-2026-0649) | serde_json 1.0.149 | [`tools/fuzz/Cargo.lock`](../../tools/fuzz/Cargo.lock) | 1.0.157 | Update — fixed in 1.0.157; `tools/fuzz` lockfile only (the workspace lockfile already pins serde_json 1.0.157 at the time of writing) | [@ainetx](https://github.com/ainetx) |
| [`RUSTSEC-2026-0650`](https://osv.dev/RUSTSEC-2026-0650) | serde_json 1.0.149 | [`tools/fuzz/Cargo.lock`](../../tools/fuzz/Cargo.lock) | 1.0.157 | Update — fixed in 1.0.157; `tools/fuzz` lockfile only (the workspace lockfile already pins serde_json 1.0.157 at the time of writing) | [@ainetx](https://github.com/ainetx) |
| [`RUSTSEC-2026-0659`](https://osv.dev/RUSTSEC-2026-0659) | serde_json 1.0.149 | [`tools/fuzz/Cargo.lock`](../../tools/fuzz/Cargo.lock) | 1.0.156 | Update — fixed in 1.0.156; `tools/fuzz` lockfile only (the workspace lockfile already pins serde_json 1.0.157 at the time of writing) | [@ainetx](https://github.com/ainetx) |

## Dispositions — Python test toolchain, 62 rows

### Shared rationale for this table

Every row below is a Python-package advisory matched against a resolved requirement of
[`testing/requirements.txt`](../../testing/requirements.txt) or
[`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt). Those two files are consumed
only by the repository's test tooling: the local setup documented in [`README.md` line 268](../../README.md#L268)
and [`docs/TESTING.md` line 429](../../docs/TESTING.md#L429), the `make` target at
[`gears-rust.mk` lines 65 and 125](../../gears-rust.mk#L65), and the e2e workflow's install steps
([`e2e.yml` lines 248 and 556](../../.github/workflows/e2e.yml#L248)). No release build consumes
them: the published crates are the workspace release crates
([`release-plz.yml` "Publish crates"](../../.github/workflows/release-plz.yml)), and the published
images and charts are the components of [`deploy/components.yaml`](../../deploy/components.yaml)
built by [`publish-artifacts.yml`](../../.github/workflows/publish-artifacts.yml).

The versions in the table are the scan engine's transitive resolution of the requirements files.
The floors the files pin sit above earlier advisories — `aiohttp>=3.13.3` (the OAGW e2e mock
server), `cryptography>=41.0`, and, with explicit "pinned … to avoid a vulnerability" notes,
`h11>=0.16.0`, `anyio>=4.4.0` and `zipp>=3.19.1`
([`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt)). For every row below, the
advisory's fix is a release below the package's current PyPI release (read 2026-12-15: aiohttp
3.14.5, cryptography 51.0.1, anyio 4.16.0, requests 2.34.2, urllib3 2.8.1), so a current install of
any of these packages resolves outside every listed advisory range.

**Decision for every row: not affected — the advisory matches the test toolchain only; no shipped
artifact (published crate, image or chart) contains any of these packages.** The floor pins are
reviewed on the documented review cadence.

Owner for every row: [@ainetx](https://github.com/ainetx).

| Advisory | Package (resolved version) | Affected artifact | Fixed in | Decision | Owner |
|---|---|---|---|---|---|
| [`PYSEC-2026-2094`](https://osv.dev/PYSEC-2026-2094) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.13.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-2095`](https://osv.dev/PYSEC-2026-2095) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.13.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-2096`](https://osv.dev/PYSEC-2026-2096) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.13.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-2097`](https://osv.dev/PYSEC-2026-2097) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.13.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-2098`](https://osv.dev/PYSEC-2026-2098) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.13.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-2099`](https://osv.dev/PYSEC-2026-2099) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.13.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-2100`](https://osv.dev/PYSEC-2026-2100) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.13.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-2101`](https://osv.dev/PYSEC-2026-2101) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.13.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-2102`](https://osv.dev/PYSEC-2026-2102) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.13.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-2103`](https://osv.dev/PYSEC-2026-2103) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.13.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-2104`](https://osv.dev/PYSEC-2026-2104) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.0 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-2105`](https://osv.dev/PYSEC-2026-2105) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.0 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-2106`](https://osv.dev/PYSEC-2026-2106) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.0 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-2107`](https://osv.dev/PYSEC-2026-2107) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.1 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-2108`](https://osv.dev/PYSEC-2026-2108) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.1 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-2109`](https://osv.dev/PYSEC-2026-2109) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.1 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-2110`](https://osv.dev/PYSEC-2026-2110) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.1 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-2111`](https://osv.dev/PYSEC-2026-2111) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.1 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-2112`](https://osv.dev/PYSEC-2026-2112) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.1 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-2113`](https://osv.dev/PYSEC-2026-2113) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.1 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-237`](https://osv.dev/PYSEC-2026-237) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.1 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-3545`](https://osv.dev/PYSEC-2026-3545) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.3 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-3546`](https://osv.dev/PYSEC-2026-3546) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.2 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-3547`](https://osv.dev/PYSEC-2026-3547) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.2 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-4365`](https://osv.dev/PYSEC-2026-4365) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-4366`](https://osv.dev/PYSEC-2026-4366) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-4367`](https://osv.dev/PYSEC-2026-4367) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-4368`](https://osv.dev/PYSEC-2026-4368) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-4369`](https://osv.dev/PYSEC-2026-4369) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-4370`](https://osv.dev/PYSEC-2026-4370) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-4371`](https://osv.dev/PYSEC-2026-4371) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-4389`](https://osv.dev/PYSEC-2026-4389) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-4391`](https://osv.dev/PYSEC-2026-4391) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-4392`](https://osv.dev/PYSEC-2026-4392) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-4393`](https://osv.dev/PYSEC-2026-4393) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-4394`](https://osv.dev/PYSEC-2026-4394) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-4395`](https://osv.dev/PYSEC-2026-4395) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-4397`](https://osv.dev/PYSEC-2026-4397) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-4398`](https://osv.dev/PYSEC-2026-4398) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-4399`](https://osv.dev/PYSEC-2026-4399) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-4400`](https://osv.dev/PYSEC-2026-4400) | aiohttp 3.13.3 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 3.14.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-4024`](https://osv.dev/PYSEC-2026-4024) | anyio 4.4.0 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) · [`testing/requirements.txt`](../../testing/requirements.txt) | 4.14.2 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-4025`](https://osv.dev/PYSEC-2026-4025) | anyio 4.4.0 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) · [`testing/requirements.txt`](../../testing/requirements.txt) | 4.14.2 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`GHSA-537c-gmf6-5ccf`](https://osv.dev/GHSA-537c-gmf6-5ccf) | cryptography 41.0 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 48.0.1 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`GHSA-h4gh-qq45-vh27`](https://osv.dev/GHSA-h4gh-qq45-vh27) | cryptography 41.0 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 43.0.1 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`GHSA-jm77-qphf-c4w8`](https://osv.dev/GHSA-jm77-qphf-c4w8) | cryptography 41.0 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 41.0.3 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`GHSA-v8gr-m533-ghj9`](https://osv.dev/GHSA-v8gr-m533-ghj9) | cryptography 41.0 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 41.0.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2023-112`](https://osv.dev/PYSEC-2023-112) | cryptography 41.0 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 41.0.2 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2023-254`](https://osv.dev/PYSEC-2023-254) | cryptography 41.0 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 41.0.6 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2024-225`](https://osv.dev/PYSEC-2024-225) | cryptography 41.0 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 42.0.4 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-1283`](https://osv.dev/PYSEC-2026-1283) | cryptography 41.0 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 42.0.0 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-1285`](https://osv.dev/PYSEC-2026-1285) | cryptography 41.0 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 42.0.2 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-2141`](https://osv.dev/PYSEC-2026-2141) | cryptography 41.0 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 46.0.5 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-35`](https://osv.dev/PYSEC-2026-35) | cryptography 41.0 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 46.0.6 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-3553`](https://osv.dev/PYSEC-2026-3553) | cryptography 41.0 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 49.0.0 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-3554`](https://osv.dev/PYSEC-2026-3554) | cryptography 41.0 | [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt) | 49.0.0 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-2275`](https://osv.dev/PYSEC-2026-2275) | requests 2.32.4 | [`testing/requirements.txt`](../../testing/requirements.txt) | 2.33.0 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-141`](https://osv.dev/PYSEC-2026-141) | urllib3 2.6.3 | [`testing/requirements.txt`](../../testing/requirements.txt) | 2.7.0 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-142`](https://osv.dev/PYSEC-2026-142) | urllib3 2.6.3 | [`testing/requirements.txt`](../../testing/requirements.txt) | 2.7.0 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-4175`](https://osv.dev/PYSEC-2026-4175) | urllib3 2.6.3 | [`testing/requirements.txt`](../../testing/requirements.txt) | 2.8.0 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-4176`](https://osv.dev/PYSEC-2026-4176) | urllib3 2.6.3 | [`testing/requirements.txt`](../../testing/requirements.txt) | 2.8.0 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |
| [`PYSEC-2026-4177`](https://osv.dev/PYSEC-2026-4177) | urllib3 2.6.3 | [`testing/requirements.txt`](../../testing/requirements.txt) | 2.8.0 | Not affected — test toolchain ([the shared rationale](#shared-rationale-for-this-table)) | [@ainetx](https://github.com/ainetx) |

## Dependabot alerts open on the result date

| Alert | Dependency | Manifest | Advisory | Decision | Owner |
|---|---|---|---|---|---|
| Dependabot alert 21 (repository alerts UI; access-gated) | rsa (cargo) | [`Cargo.lock`](../../Cargo.lock) | [RUSTSEC-2023-0071](https://osv.dev/RUSTSEC-2023-0071) / CVE-2023-49092, medium, fixed in 0.10.0 | Accepted — the same advisory as the RustSec dispositions row; rationale at [`deny.toml` line 43](../../deny.toml#L43). The fixed release 0.10.0 is semver-incompatible with the 0.9 line | [@ainetx](https://github.com/ainetx) |
| Dependabot alert 22 (repository alerts UI; access-gated) | rsa (cargo) | [`libs/rustls-corecrypto-provider/Cargo.toml`](../../libs/rustls-corecrypto-provider/Cargo.toml) | [RUSTSEC-2023-0071](https://osv.dev/RUSTSEC-2023-0071) / CVE-2023-49092, medium, fixed in 0.10.0 | Accepted — same rationale as alert 21 | [@ainetx](https://github.com/ainetx) |

Both alerts were opened on 2026-12-06 and were open on the result date; the 19 fixed alerts in the
repository's history all closed between 2026-07-13 and 2026-12-08 ([the methodology](#methodology)).

## How this register stays current

- **Cadence** — the methodology commands re-run against the current `main` at least quarterly, and after any
  dependency-graph change that adds an advisory. Each edition records its result date here.
- **Update rows** — applied by the owner of record through the normal dependency-update flow
  (`cargo update` of the named lockfile, or a Dependabot version-update PR); the row is removed
  here when the bump merges and the advisory no longer matches.
- **Accepted rows** — folded into [`deny.toml`](../../deny.toml) rationales as they are resolved,
  and re-decided at every review; an accepted row whose reason no longer holds becomes an update
  row, not a silent carry-over.

## Document control

| Field | Value |
|---|---|
| Owner of record | [@ainetx](https://github.com/ainetx) (assignee of [#6559](https://github.com/constructorfabric/gears-rust/issues/6559)) |
| Review cadence | At least quarterly, next review 2027-03-15; and after any dependency-graph change that adds an advisory |
| Acknowledgement | Recorded by the merge of the pull request that adds this document — the merge commit is the dated record. No acknowledgement is claimed before that merge |

## Methodology

Reproduce the result this document records (run 2026-12-15; OpenSSF Scorecard
[v5.6.0](https://github.com/ossf/scorecard/releases/tag/v5.6.0), which bundles OSV-Scanner
[v2.5.1](https://github.com/google/osv-scanner/releases/tag/v2.5.1)):

```sh
# A plain clone of the repository at the result's commit, outside any directory
# a parent repository's .gitignore excludes (a nested checkout can scan empty).
git clone https://github.com/constructorfabric/gears-rust /tmp/gears-pin
git -C /tmp/gears-pin checkout --detach b2dd47b2a35a31194a988e5dbcacfbf0d0a26b41

# The check and its per-advisory detail (84 ids):
scorecard --local /tmp/gears-pin --checks Vulnerabilities --show-details 2>/dev/null |
  grep -o 'osv.dev/[A-Za-z0-9-]*' | sort -u
# Reason: "84 existing vulnerabilities detected", score 0 — deterministic for this commit.
```

Cross-checks and per-row facts:

```sh
# RustSec alerts (the RustSec dispositions table): 10 vulnerabilities + 8 informational warnings (workspace),
# 4 vulnerabilities + 2 warnings (tools/fuzz) — the 22 RUSTSEC rows.
cd /tmp/gears-pin          && cargo audit --json
cd /tmp/gears-pin/tools/fuzz && cargo audit --json

# Per-row package, version, fix and alias data (the dispositions tables, "Fixed in"):
curl -s https://api.osv.dev/v1/vulns/RUSTSEC-2023-0071

# Reachability statements in the RustSec table (graph vs lockfile-only entries):
cargo tree --offline --locked --target all -i <crate>

# Dependabot alerts (the named-result section and the Dependabot section): open and fixed, with timestamps
gh api 'repos/constructorfabric/gears-rust/dependabot/alerts?state=open&per_page=100'
gh api 'repos/constructorfabric/gears-rust/dependabot/alerts?state=fixed&per_page=100'
```

One counting note. A standalone `osv-scanner` CLI run over the same checkout reports a different,
smaller count (31 ids at this commit) because the standalone CLI handles the requirements files
differently from the library invocation inside the check; the check's own `--show-details` output is
the authority for this record, and it counts alias-merged groups
([grouping code](https://github.com/ossf/scorecard/blob/v5.6.0/probes/hasOSVVulnerabilities/group.go)).

## Sources

- Repository files (cited at line level throughout): [`deny.toml`](../../deny.toml) (advisory ignore rationales, lines 43–51), [`deny-fips.toml`](../../deny-fips.toml), [`Cargo.lock`](../../Cargo.lock), [`tools/fuzz/Cargo.lock`](../../tools/fuzz/Cargo.lock), [`testing/requirements.txt`](../../testing/requirements.txt), [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt), [`gears-rust.mk`](../../gears-rust.mk) (lines 65, 125), [`README.md`](../../README.md) (line 268), [`docs/TESTING.md`](../TESTING.md) (line 429), [`.github/workflows/e2e.yml`](../../.github/workflows/e2e.yml) (lines 248, 556), [`.github/workflows/release-plz.yml`](../../.github/workflows/release-plz.yml), [`.github/workflows/publish-artifacts.yml`](../../.github/workflows/publish-artifacts.yml), [`deploy/components.yaml`](../../deploy/components.yaml), [`.github/workflows/scorecard.yml`](../../.github/workflows/scorecard.yml), [`.github/dependabot.yml`](../../.github/dependabot.yml)
- Repository documents: [SECURITY.md §8](./SECURITY.md#8-dependency-security--cargo-deny) (dependency policy) and [§11](./SECURITY.md#11-security-scanners-in-ci) (scanner overview); the issue this register answers, [#6559](https://github.com/constructorfabric/gears-rust/issues/6559)
- The named result: OpenSSF Scorecard [v5.6.0](https://github.com/ossf/scorecard/releases/tag/v5.6.0), Vulnerabilities [check documentation](https://github.com/ossf/scorecard/blob/main/docs/checks.md#vulnerabilities), its [grouping code](https://github.com/ossf/scorecard/blob/v5.6.0/probes/hasOSVVulnerabilities/group.go) and bundled [OSV-Scanner v2.5.1](https://github.com/google/osv-scanner/releases/tag/v2.5.1), for commit [`b2dd47b2a35a…`](https://github.com/constructorfabric/gears-rust/commit/b2dd47b2a35a31194a988e5dbcacfbf0d0a26b41)
- Advisory data: the [OSV database](https://osv.dev/) records behind every RustSec and Python row (api.osv.dev/v1/vulns/<osv id>, read 2026-12-15) over the [RustSec advisory database](https://github.com/RustSec/advisory-db) and the PyPI/GHSA records; [cargo-audit](https://rustsec.org/) as the RustSec cross-check
- Dependabot: [about Dependabot alerts](https://docs.github.com/en/code-security/dependabot/dependabot-alerts/about-dependabot-alerts) and the repository alerts API queries of the methodology section
- Framework anchors: [OWASP SAMM I-SB-B](https://owaspsamm.org/model/implementation/secure-build/stream-b/), NIST SSDF [PW.4.4](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=22) / [RV.1.1](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=25), NIST SP 800-53 [RA-05](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-53r5.pdf#page=269)
