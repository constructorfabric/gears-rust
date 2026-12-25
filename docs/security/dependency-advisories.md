# Dependency Advisory Dispositions

> Dispositions: [`osv-scanner.toml`](../../osv-scanner.toml) (non-Rust ecosystems) · [`deny.toml`](../../deny.toml) `[advisories]` (RustSec) · Dependency policy: [SECURITY.md §8](./SECURITY.md#8-dependency-security--cargo-deny) · Scanner overview: [SECURITY.md §11](./SECURITY.md#11-security-scanners-in-ci)
> Prepared for [#6559](https://github.com/constructorfabric/gears-rust/issues/6559). Framework anchors: [OWASP SAMM I-SB-B](https://owaspsamm.org/model/implementation/secure-build/stream-b/) · NIST SSDF [PW.4.4](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=22) / [RV.1.1](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=25) · NIST SP 800-53 [RA-05](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-53r5.pdf#page=269) · OpenSSF Scorecard/Best Practices: Vulnerabilities.

This document is the method for dependency-advisory dispositions in this
repository: who decides, how a decision is recorded, and when it is re-decided.
The decisions themselves are not prose here — each advisory has one
machine-readable entry in one of the two files below, and each scanner fails
CI on any advisory it scans that has no entry, so those files are the source
of truth and this document records only the method they follow.

## Where a disposition lives

| Surface | File and form | Enforced by |
|---|---|---|
| RustSec advisories against the workspace lockfile ([`Cargo.lock`](../../Cargo.lock)) | [`deny.toml`](../../deny.toml#L41) — one `ignore` entry per advisory, the decision as its reason comment | `cargo deny check advisories` ([`make deny`](../../.gears-dna/gears.mk#L750)), the Security job of [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml#L1334) |
| RustSec advisories against the fuzz harness's own lockfile ([`tools/fuzz/Cargo.lock`](../../tools/fuzz/Cargo.lock)) | the same [`deny.toml`](../../deny.toml#L77) `ignore` entries, each reason naming that lockfile | recorded dispositions only — not enforced by CI: the crate is excluded from the workspace ([`Cargo.toml`](../../Cargo.toml#L237)), so the workspace scan does not read the lockfile ([`deny.toml` note](../../deny.toml#L75)), and the osv-scanner step scans only the three non-Rust sources of the next row |
| Advisories against the non-Rust package sources — the two PyPI test-toolchain requirements files and the example UI's npm lockfile | [`osv-scanner.toml`](../../osv-scanner.toml#L13) — one `[[IgnoredVulns]]` entry per advisory with `id`, `reason` and `effectiveUntil` | the `osv-scanner` step of the same Security job ([`ci.yml` line 1374](../../.github/workflows/ci.yml#L1374)) |

The split follows the tools' reads: cargo-deny audits the Rust dependency graph
([advisories check](https://embarkstudios.github.io/cargo-deny/checks/advisories/)), osv-scanner
scans package manifests and lockfiles of every ecosystem
([its configuration file](https://google.github.io/osv-scanner/configuration/)). Within the Rust
surface, cargo-deny fails on any advisory in the scanned graph without an
`ignore` entry; unmaintained and unsound notices fail only for direct
dependencies of workspace crates — the `unmaintained` / `unsound` = `workspace`
scoping ([cargo-deny advisories configuration](https://embarkstudios.github.io/cargo-deny/checks/advisories/cfg.html)).
The osv-scanner gate scans exactly the three non-Rust sources and fails on any
advisory among them that has no `[[IgnoredVulns]]` entry in effect.

## How a decision is made and recorded

The owner of record (see [document control](#document-control)) decides every
disposition and records it as one entry in the file that owns the advisory's
ecosystem. The reason text is the decision — an entry without it is not a
disposition. Three decisions exist:

1. **Update** — the advisory has a fix and the affected lockfile should move:
   apply it through the normal dependency-update flow (a `cargo update` of the
   named lockfile or a Dependabot version-update PR) and remove the entry once
   the bump merges and the advisory no longer matches.
2. **Accepted** — no usable fix (semver-incompatible, unmaintained with no fixed
   release) or the affected code is not reachable as the advisory describes: the
   reason states which, until when, and the pull-in path.
3. **Not affected** — the advisory matches only material that ships nothing
   (today: the PyPI test toolchain — the two requirements files feed the local
   setup, the `make` targets and the e2e workflow, no release build consumes
   them; see [the methodology](#methodology) for the checked consumers): the
   reason states the scope.

No advisory is recorded twice. A RustSec advisory dispositioned in `deny.toml`
is not also listed in `osv-scanner.toml`, and a decision is never duplicated in
this document — the two files are the register, this document the method.

## What the named result covers

**The named, dated result.** The Vulnerabilities check of [OpenSSF Scorecard](https://scorecard.dev/)
([check documentation](https://github.com/ossf/scorecard/blob/main/docs/checks.md#vulnerabilities),
run by [`.github/workflows/scorecard.yml`](../../.github/workflows/scorecard.yml)) for commit
[`b2dd47b2a35a31194a988e5dbcacfbf0d0a26b41`](https://github.com/constructorfabric/gears-rust/commit/b2dd47b2a35a31194a988e5dbcacfbf0d0a26b41)
(merged on 2026-12-13) reports **"84 existing vulnerabilities detected"** with score 0: 84
advisory groups — 58 with a PYSEC id, 22 with a RUSTSEC id and 4 with a GHSA id — after the
check merges the OSV records that share aliases
([grouping code](https://github.com/ossf/scorecard/blob/v5.6.0/probes/hasOSVVulnerabilities/group.go)).
[The methodology](#methodology) reproduces the check.

Every id on that list has a recorded decision and owner:

- the **22 RUSTSEC** groups are the 22 `ignore` entries of [`deny.toml`](../../deny.toml#L41)
  (five carried rationales from the dependency policy before this register; the
  remaining seventeen were added with their decisions at the same review);
- the **62 non-Rust** groups (58 PYSEC + 4 GHSA) are the first 62 `[[IgnoredVulns]]`
  entries of [`osv-scanner.toml`](../../osv-scanner.toml#L13);
- two further entries in that file cover advisories the osv-scanner gate itself
  reports (the scan engine's [deps.dev](https://deps.dev/) resolution of the requirements
  files differs from the check's invocation): certifi `PYSEC-2026-4320` and
  idna `PYSEC-2026-215`, same decision as the rest of that table.

The scan at the result's commit read five package sources: the two Cargo lockfiles, the two
requirements files and the example UI's npm lockfile (72 packages, no open advisory in this
result); the requirements files are not lockfiles, so each engine resolves them and the
resolved version differs per engine ([the methodology](#methodology)).

**RustSec alerts on the result date** — an advisory in the
[RustSec advisory database](https://github.com/RustSec/advisory-db) matching a package version in
a checked-in Cargo lockfile at that commit, whether or not [`deny.toml`](../../deny.toml) ignores
it: `cargo audit` at the commit cross-checks the 22 RustSec entries exactly (10 vulnerabilities
and 8 informational warnings in the workspace lockfile, 4 and 2 in the fuzz lockfile —
[the methodology](#methodology)).

**Dependabot alerts on the result date** — read on 2026-12-15, the repository's
[Dependabot alerts](https://docs.github.com/en/code-security/dependabot/dependabot-alerts/about-dependabot-alerts)
hold 2 open (both created 2026-12-06, both the rsa advisory
[`RUSTSEC-2023-0071`](https://osv.dev/RUSTSEC-2023-0071) whose disposition is its
[`deny.toml`](../../deny.toml#L43) entry) and 19 fixed, the last of them on 2026-12-08 — so the
open set on the result date is that one advisory ([the methodology](#methodology) carries the
queries).

**The check and the config file.** The Scorecard check invokes osv-scanner as a
library without a config override ([`clients/osv.go`](https://github.com/ossf/scorecard/blob/v5.6.0/clients/osv.go),
`scannerActions` sets no `ConfigOverridePath`), and osv-scanner's library mode
still loads `osv-scanner.toml` per scanned file's directory
([`config.Manager.Get`](https://github.com/google/osv-scanner/blob/v2.7.1/internal/config/manager.go),
[no propagation to child directories](https://google.github.io/osv-scanner/configuration/)),
dropping ignored ids and their aliases from the results it returns
([`filterPackageVulns`](https://github.com/google/osv-scanner/blob/v2.7.1/pkg/osvscanner/filter.go)).
A root-level `osv-scanner.toml` therefore reaches the check's root-level sources — here the
workspace `Cargo.lock`, whose advisories are all RUSTSEC ids this register keeps in
[`deny.toml`](../../deny.toml) alone — so the check's result for the named commit is unchanged
by this register; per-directory configs under `testing/` and `examples/` that would also filter
the check's non-Rust sources are deliberately not added: the CI gate is the osv-scanner step,
and the check keeps reporting the full list its methodology reproduces.

## Review cadence and expiry

- At least **quarterly** — next review **2027-03-15**, which is the `effectiveUntil` of every
  [`osv-scanner.toml`](../../osv-scanner.toml) entry and the re-decide date in the
  [`deny.toml`](../../deny.toml#L41) reasons — and after any dependency-graph change that adds
  an advisory.
- An entry whose `effectiveUntil` has passed stops applying and the gate goes red on purpose:
  the entry is re-decided (with a new date) or removed, never silently carried over.
- Each osv-scanner run logs the entries that matched nothing ("unused ignores",
  [logged per config file](https://github.com/google/osv-scanner/blob/v2.7.1/pkg/osvscanner/osvscanner.go)):
  that list is the review's prune list — an entry whose advisory no longer matches any
  resolution has either been fixed by an update (remove the entry) or moved out of every
  scanned resolution (re-decide).
- Accepted rows are re-decided at every review; one whose reason no longer holds becomes an
  update row.

## Document control

| Field | Value |
|---|---|
| Owner of record | [@ainetx](https://github.com/ainetx) (assignee of [#6559](https://github.com/constructorfabric/gears-rust/issues/6559)) — decides every disposition in both files |
| Review cadence | At least quarterly, next review 2027-03-15; and after any dependency-graph change that adds an advisory |
| Acknowledgement | Recorded by the merge of the pull request that adds this method and the two register files — the merge commit is the dated record, and the CI gate it turns on reads the files from that commit. No acknowledgement is claimed before that merge |

## Methodology

Reproduce the named result (run 2026-12-15; OpenSSF Scorecard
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

Run the gates the register answers to (at the reviewed commit):

```sh
# The RustSec gate (deny.toml): fails on any advisory without an ignore entry
cargo deny check advisories

# The non-Rust gate (osv-scanner.toml): the exact command the Security job runs
osv-scanner scan source --config osv-scanner.toml \
  testing/requirements.txt testing/e2e/requirements.txt \
  examples/event-broker-expense-reports/ui/package-lock.json
```

Cross-checks and per-row facts:

```sh
# RustSec alerts (the deny.toml RustSec entries): 10 vulnerabilities + 8 informational warnings
# (workspace), 4 vulnerabilities + 2 warnings (tools/fuzz) — the 22 RUSTSEC entries.
cd /tmp/gears-pin          && cargo audit --json
cd /tmp/gears-pin/tools/fuzz && cargo audit --json

# Per-row package, version, fix and alias data (api.osv.dev):
curl -s https://api.osv.dev/v1/vulns/RUSTSEC-2023-0071

# Reachability statements in the deny.toml reasons (graph vs lockfile-only entries):
cargo tree --offline --locked --target all -i <crate>

# Dependabot alerts: open and fixed, with timestamps
gh api 'repos/constructorfabric/gears-rust/dependabot/alerts?state=open&per_page=100'
gh api 'repos/constructorfabric/gears-rust/dependabot/alerts?state=fixed&per_page=100'

# The consumers of the PyPI requirements files (the "not affected" scope of the register):
# the local setup (README.md line 268, docs/TESTING.md line 429), the make targets
# (gears-rust.mk lines 65 and 125) and the e2e workflow's install steps
# (.github/workflows/e2e.yml lines 248 and 556); the published crates and images
# are listed in the "Publish crates" job of release-plz.yml and built by
# publish-artifacts.yml from deploy/components.yaml.
```

Two counting notes. A standalone `osv-scanner` CLI run over the same checkout
reports a different, smaller count than the check (31 ids at the result's
commit) because the standalone CLI resolves the requirements files differently
from the library invocation inside the check — the check's own `--show-details`
output is the authority for the named result, and the gate's resolution is what
`osv-scanner.toml` must satisfy in CI. The check merges OSV records that share
aliases before counting
([grouping code](https://github.com/ossf/scorecard/blob/v5.6.0/probes/hasOSVVulnerabilities/group.go));
the register's files each carry one id per group.

## Sources

- The register files: [`osv-scanner.toml`](../../osv-scanner.toml) (non-Rust dispositions, `[[IgnoredVulns]]` with `id`/`reason`/`effectiveUntil`), [`deny.toml`](../../deny.toml) (RustSec dispositions, `[advisories] ignore` with reason comments, lines 41–81)
- Repository files: [`Cargo.lock`](../../Cargo.lock), [`tools/fuzz/Cargo.lock`](../../tools/fuzz/Cargo.lock), [`testing/requirements.txt`](../../testing/requirements.txt), [`testing/e2e/requirements.txt`](../../testing/e2e/requirements.txt), [`gears-rust.mk`](../../gears-rust.mk) (lines 65, 125), [`README.md`](../../README.md) (line 268), [`docs/TESTING.md`](../TESTING.md) (line 429), [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml) (Security job, lines 1334–1377), [`.github/workflows/e2e.yml`](../../.github/workflows/e2e.yml) (lines 248, 556), [`.github/workflows/release-plz.yml`](../../.github/workflows/release-plz.yml), [`.github/workflows/publish-artifacts.yml`](../../.github/workflows/publish-artifacts.yml), [`deploy/components.yaml`](../../deploy/components.yaml), [`.github/workflows/scorecard.yml`](../../.github/workflows/scorecard.yml), [`.gears-dna/gears.mk`](../../.gears-dna/gears.mk) (the `deny` target, line 750)
- Repository documents: [SECURITY.md §8](./SECURITY.md#8-dependency-security--cargo-deny) (dependency policy) and [§11](./SECURITY.md#11-security-scanners-in-ci) (scanner overview); the issue this method answers, [#6559](https://github.com/constructorfabric/gears-rust/issues/6559)
- The named result: OpenSSF Scorecard [v5.6.0](https://github.com/ossf/scorecard/releases/tag/v5.6.0), Vulnerabilities [check documentation](https://github.com/ossf/scorecard/blob/main/docs/checks.md#vulnerabilities), its [grouping code](https://github.com/ossf/scorecard/blob/v5.6.0/probes/hasOSVVulnerabilities/group.go), its [osv-scanner invocation](https://github.com/ossf/scorecard/blob/v5.6.0/clients/osv.go) and bundled [OSV-Scanner v2.5.1](https://github.com/google/osv-scanner/releases/tag/v2.5.1), for commit [`b2dd47b2a35a…`](https://github.com/constructorfabric/gears-rust/commit/b2dd47b2a35a31194a988e5dbcacfbf0d0a26b41)
- The gates: cargo-deny [advisories check](https://embarkstudios.github.io/cargo-deny/checks/advisories/) and its [configuration](https://embarkstudios.github.io/cargo-deny/checks/advisories/cfg.html) (`unmaintained`/`unsound` scoping); osv-scanner [configuration](https://google.github.io/osv-scanner/configuration/) and, at [v2.7.1](https://github.com/google/osv-scanner/releases/tag/v2.7.1), its [per-directory config loading](https://github.com/google/osv-scanner/blob/v2.7.1/internal/config/manager.go) and [ignore filtering](https://github.com/google/osv-scanner/blob/v2.7.1/pkg/osvscanner/filter.go)
- Advisory data: the [OSV database](https://osv.dev/) records behind every entry (api.osv.dev/v1/vulns/<osv id>, read 2026-12-15) over the [RustSec advisory database](https://github.com/RustSec/advisory-db) and the PyPI/GHSA records; [cargo-audit](https://rustsec.org/) as the RustSec cross-check; [deps.dev](https://deps.dev/) as the osv-scanner gate's resolution source
- Dependabot: [about Dependabot alerts](https://docs.github.com/en/code-security/dependabot/dependabot-alerts/about-dependabot-alerts) and the alerts API queries of the methodology section
- Framework anchors: [OWASP SAMM I-SB-B](https://owaspsamm.org/model/implementation/secure-build/stream-b/), NIST SSDF [PW.4.4](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=22) / [RV.1.1](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=25), NIST SP 800-53 [RA-05](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-53r5.pdf#page=269)
