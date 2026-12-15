# Security Scanning Coverage

> Source: [`.github/workflows/`](../../.github/workflows/), [`deny.toml`](../../deny.toml), [`deny-fips.toml`](../../deny-fips.toml), [`clippy.toml`](../../clippy.toml), [`dylint.toml`](../../dylint.toml) · Scanner overview: [SECURITY.md §11](./SECURITY.md#11-security-scanners-in-ci) · Reporting a vulnerability: [`SECURITY.md`](../../SECURITY.md)
> Prepared for [#6563](https://github.com/constructorfabric/gears-rust/issues/6563). Framework anchors: [OWASP SAMM V-ST-A](https://owaspsamm.org/model/verification/security-testing/stream-a/) · NIST SSDF [PO.3.1](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=16) / [PW.7.2](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=23) · NIST SP 800-53 [RA-05](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-53r5.pdf#page=269) / [SA-11(01)](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-53r5.pdf#page=304) · OpenSSF Scorecard/Best Practices: SAST.

This document states which security scanner applies to which part of the repository, measures how
much of the period's pull requests and release builds each scanner actually executed — including the
runs a path filter skipped — and documents the step that reviews the results.

## 1. Measurement period and counting rules

Each edition of this report covers one full calendar week in UTC (Monday 00:00 to the following
Monday 00:00). This edition covers **2026-12-07 through 2026-12-13** and was measured from the
GitHub Actions REST API on **2026-12-15** with the queries in [§7](#7-methodology). Run logs expire,
so the counts are point-in-time observations, not live queries.

- **Eligible pull request** — a pull request merged in the period, including automated
  release-automation PRs. The period's population is listed in [Appendix A](#appendix-a-per-pr-results).
- **Executed** — a workflow run for the PR's final head (or the push to `main`) ran the scanner's
  job to a conclusion (green or red).
- **Skipped by path filter** — the run happened but the job's changed-path condition excluded it
  (job conclusion `skipped`), or a workflow-level `paths` filter meant no run was created at all.
  Both forms are counted here as skipped, which is what makes the coverage number honest: a check
  that did not run supplies no assurance for the paths it would have covered.
- **No run recorded** — no run of that scanner exists for the head or push in question.

## 2. Scanner applicability matrix

Which scanner examines what, and when. Job-level path filters are quoted from the workflow files at
this revision; a change to any of these files is itself a `ci`-filter change and runs CI
([ci.yml:139-140](../../.github/workflows/ci.yml#L139-L140)).

| Scanner | What it examines | Trigger | Path filter |
|---|---|---|---|
| [CodeQL](https://codeql.github.com/) ([codeql.yml](../../.github/workflows/codeql.yml#L9-L15)) | Rust (non-test sources), Python, GitHub Actions workflows | PRs to `main` (opened / synchronize / reopened / ready for review), daily schedule, manual | Draft PRs are not scanned ([codeql.yml:60](../../.github/workflows/codeql.yml#L60)); a full Rust analysis runs only when a non-test `.rs` file changes ([codeql.yml:85-92](../../.github/workflows/codeql.yml#L85-L92)); otherwise a stub Rust analysis keeps the configuration uploaded. Rust analysis excludes tests, benches, examples and fuzz targets ([codeql.yml:143-152](../../.github/workflows/codeql.yml#L143-L152)) |
| [cargo-deny](https://embarkstudios.github.io/cargo-deny/) ([ci.yml:1327-1355](../../.github/workflows/ci.yml#L1327-L1355), `make deny` at [.gears-dna/gears.mk:750](../../.gears-dna/gears.mk#L750), [deny.toml](../../deny.toml)) | RustSec advisories, license allow-list, banned crates, source restrictions over the whole Cargo workspace | Every CI run (PR and push) | Runs when `**/Cargo.toml`, `Cargo.lock`, `deny.toml` or CI files change ([ci.yml:135-140](../../.github/workflows/ci.yml#L135-L140)); the whole CI workflow is skipped for markdown/docs-only changes ([ci.yml:4-16](../../.github/workflows/ci.yml#L4-L16)) |
| FIPS dependency policy ([deny-fips.toml](../../deny-fips.toml), `make fips-policy` at [.gears-dna/gears.mk:760](../../.gears-dna/gears.mk#L760)) | Bans non-FIPS-validated crypto crates from the `--features fips` graph | `make fips-policy` / `make security` | A make target; no workflow file references it at this revision |
| Clippy ([ci.yml:148-282](../../.github/workflows/ci.yml#L148-L282), `make clippy`; [Cargo.toml:240-255](../../Cargo.toml#L240-L255), [clippy.toml](../../clippy.toml)) | All Rust code: `unsafe_code = "forbid"`, 90+ deny-level rules including the `pedantic` group ([SECURITY.md §6](./SECURITY.md#6-compile-time-linting--clippy)), disallowed methods/types for the secure-query path | Every CI run | Rust or CI files ([ci.yml:151-156](../../.github/workflows/ci.yml#L151-L156)); workflow-level docs skip as above |
| Architecture lints ([ci.yml:1577-1621](../../.github/workflows/ci.yml#L1577-L1621), `cargo gears lint --dylint` via [cargo-gears](https://github.com/constructorfabric/cargo-gears); [dylint.toml](../../dylint.toml)) | Layer boundaries and the security lint series — direct `sqlx` (DE0706), zeroizing `Drop` (DE0707), non-FIPS hashers (DE0708), GTS correctness (DE0901/02), print macros (DE1301) ([SECURITY.md §7](./SECURITY.md#7-compile-time-linting--custom-architecture-lints)) | Every CI run, no path gate ([ci.yml:1577-1581](../../.github/workflows/ci.yml#L1577-L1581)) | — |
| Crypto-facade check ([ci.yml:274-277](../../.github/workflows/ci.yml#L274-L277)) | Application crypto stays behind the facade (`tools/scripts/check_crypto_facade.py`) | Inside the Clippy job | Same as Clippy |
| Container image pin check ([ci.yml:271-272](../../.github/workflows/ci.yml#L271-L272)) | Test-fixture database images are digest/version-pinned (`cargo xtask check-test-container-pins`) | Inside the Clippy job | Same as Clippy |
| [ClusterFuzzLite](https://google.github.io/clusterfuzzlite/) ([clusterfuzzlite.yml](../../.github/workflows/clusterfuzzlite.yml#L4-L19)) | The fuzz targets in `tools/fuzz` (parsers and decoders), address sanitizer, 10 minutes per target in code-change mode | PRs to `main`/`develop`, manual | Runs only for `**/*.rs`, manifests, `.cargo/**`, `.clusterfuzzlite/**`, `tools/fuzz/**` or the workflow file; `tests/`, `testing/`, docs and `guidelines/` are excluded |
| [Dependabot](https://docs.github.com/en/code-security/dependabot) ([dependabot.yml](../../.github/dependabot.yml)) | Dependency and action updates with alerts — including [malware alerts](https://docs.github.com/en/code-security/concepts/supply-chain-security/malware-alerts) — for cargo, three docker directories, GitHub Actions and the example UI's npm ecosystem | Weekly (Monday 02:00 UTC) per ecosystem; security updates bypass grouping and cooldown ([dependabot.yml:11](../../.github/dependabot.yml#L11)) | — |
| [OpenSSF Scorecard](https://scorecard.dev/) ([scorecard.yml](../../.github/workflows/scorecard.yml#L11-L14)) | Repository supply-chain posture (SAST, pinned actions, branch protection, ...) | Weekly (Sunday), on branch-protection rule changes, manual; results published ([scorecard.yml:57](../../.github/workflows/scorecard.yml#L57)) | — |
| Release artifact integrity ([publish-artifacts.yml:134-136](../../.github/workflows/publish-artifacts.yml#L134-L136)) | Per released component: [SLSA](https://slsa.dev/) provenance (`mode=max`), [SPDX](https://spdx.dev/) SBOM attestation, keyless [cosign](https://docs.sigstore.dev/) signatures on image ([publish-artifacts.yml:144](../../.github/workflows/publish-artifacts.yml#L144)) and chart ([publish-artifacts.yml:226](../../.github/workflows/publish-artifacts.yml#L226)) digests | On each release with publishable artifacts ([release-plz.yml:384-429](../../.github/workflows/release-plz.yml#L384-L429)) | — |

[Snyk](https://snyk.io/) and [Aikido](https://www.aikido.dev/) are documented in
[SECURITY.md §11](./SECURITY.md#11-security-scanners-in-ci) as configured at repository or
organization level; they have no workflow file in this repository and are outside the counts below.

## 3. Coverage report — 2026-12-07 to 2026-12-13

### 3.1 Pull requests

24 pull requests merged. "Executed" = the scanner's job ran to a conclusion on the merged head;
"skipped" = path filter, as defined in §1. Per-PR detail: [Appendix A](#appendix-a-per-pr-results).

| Scanner | Executed | Skipped by path filter | No run recorded |
|---|---|---|---|
| CodeQL | 18 — 16 with all three analysis legs green (13 of them a full Rust analysis, 3 in stub mode), 2 with a red Rust analysis leg | 5 — declined by its selection job: 2 test-only, 2 release-automation manifest-only, 1 docs-only | 1 — [#6113](https://github.com/constructorfabric/gears-rust/pull/6113) (docs-only) |
| cargo-deny | 12 (all green) | 9 — code-only PRs that touched no manifest | 3 — workflow-level docs/`main` skip (below) |
| Clippy | 21 (all green) | 0 | 3 — workflow-level skip |
| Architecture lints | 21 (all green) | 0 | 3 — workflow-level skip |
| FIPS verification (3-OS matrix) | 13 — 11 with all three legs green, 1 with one red leg ([#6446](https://github.com/constructorfabric/gears-rust/pull/6446)), 1 with one cancelled leg ([#6256](https://github.com/constructorfabric/gears-rust/pull/6256)) | 8 | 3 — workflow-level skip |
| ClusterFuzzLite | 17 (all green) | 7 — PRs whose paths did not match the fuzz trigger | 0 |

The 3 "no run recorded" rows for the CI-hosted scanners are [#6113](https://github.com/constructorfabric/gears-rust/pull/6113)
and [#6404](https://github.com/constructorfabric/gears-rust/pull/6404) (docs-only — the CI workflow's
workflow-level `paths-ignore` skips them entirely, [ci.yml:4-16](../../.github/workflows/ci.yml#L4-L16)),
and [#6421](https://github.com/constructorfabric/gears-rust/pull/6421) (release automation; see §3.2).
One counting detail: the head commit of
[#6412](https://github.com/constructorfabric/gears-rust/pull/6412) was shared with a second pull
request, the draft [#6413](https://github.com/constructorfabric/gears-rust/pull/6413)
("[DO NOT MERGE] verify #6412 on GitHub-hosted runners", closed unmerged). A head-SHA run query for
this change therefore also returns that draft's runs — its declined CodeQL run (the selection job
logged `Draft PR: skipping CodeQL.`) and its red CI run — which belong to the draft, not to the
merged PR counted here and in Appendix A.

### 3.2 Pushes to `main` and release builds

- 21 completed push-to-main CI runs: 12 green, 7 red, 2 cancelled. Six of the red runs failed
  test/coverage jobs only (integration tests, the nextest suite, the workspace Code Coverage job);
  one red run (48408615109 — the push that carried the period's releases, below) also failed the
  FIPS verification (windows-latest) leg, which is the one red FIPS leg counted in the next bullet.
- On those 21 runs: cargo-deny executed 11, skipped 10 (path filter); Clippy and the architecture
  lints executed 21 of 21; FIPS verification executed 12 (11 fully green, 1 with one red leg),
  skipped 9.
- 23 release-workflow runs ([release-plz.yml](../../.github/workflows/release-plz.yml#L33-L43)) —
  one per push, green when there is nothing to publish (21 green; 2 cancelled amid the concurrent
  merges of one release burst). One run performed all of the period's
  releases (run 48408614904, 2026-12-09): **94 crate releases** and **4 components × image + chart**
  (`api-contracts` 0.1.9, `api-contracts-consumer` 0.1.9, `flight-control` 0.1.10, `hello` 0.1.9 —
  8 artifact builds, all green), each attested with SLSA provenance and an SPDX SBOM and signed with
  keyless cosign ([publish-artifacts.yml:134-136](../../.github/workflows/publish-artifacts.yml#L134-L136),
  [144](../../.github/workflows/publish-artifacts.yml#L144)).
- Two design facts that bound what the release build inherits from the scanners above, both stated
  in the workflow itself: the publish job runs `cargo publish` (which compiles every crate) but
  does not take a green main-CI run as a prerequisite
  ([release-plz.yml:116-119](../../.github/workflows/release-plz.yml#L116-L119)), and an interrupted
  or skipped publish is self-healing on the next push
  ([release-plz.yml:28-32](../../.github/workflows/release-plz.yml#L28-L32)). In this period the
  publishing push's own CI run was red (run 48408615109) while the publish succeeded; for
  [#6421](https://github.com/constructorfabric/gears-rust/pull/6421) no push-event run of any
  workflow is recorded, and the pending versions were published by the next release run the same day.

### 3.3 Scheduled and nightly scanners

| Scanner | Runs in the period | Outcome |
|---|---|---|
| CodeQL (daily schedule) | 7 | 7 green |
| Clippy, full feature matrix ([clippy-nightly.yml:9-10](../../.github/workflows/clippy-nightly.yml#L9-L10)) | 7 | 4 green, 3 red |
| Unused dependencies, cargo-shear ([shear-nightly.yml:25-26](../../.github/workflows/shear-nightly.yml#L25-L26)) | 7 | 5 red, 2 cancelled — its tracking issue [#5854](https://github.com/constructorfabric/gears-rust/issues/5854) was open at measurement time |
| OpenSSF Scorecard ([scorecard.yml:12-13](../../.github/workflows/scorecard.yml#L12-L13)) | 1 | green |

ClusterFuzzLite has no schedule trigger at this revision — it fuzzes PRs only
([clusterfuzzlite.yml:4-19](../../.github/workflows/clusterfuzzlite.yml#L4-L19)).

Runs from some fork PRs sit in `action_required` until a maintainer approves them
([GitHub's workflow-run approval for public forks](https://docs.github.com/en/actions/managing-workflow-runs-and-deployments/managing-workflow-runs/approving-workflow-runs-from-public-forks);
13 CI, 12 CodeQL and 13 ClusterFuzzLite runs in the period, counted with paginated queries); none
of them belonged to a merged head in this sample.

## 4. How results are reviewed

1. **On the pull request.** Every scanner result appears on the PR as a check (CodeQL legs,
   `Security (cargo-deny on Ubuntu)`, `Clippy`, `Architecture Lints`, `FIPS verification`,
   ClusterFuzzLite) and as inline annotations — CodeQL's diff-aware alerts, and clippy/lint/compiler
   diagnostics annotated by [`tools/scripts/with_rust_annotations.sh`](../../tools/scripts/with_rust_annotations.sh).
   A red security check is resolved in review before merge; the active
   [`Protect main` ruleset](https://github.com/constructorfabric/gears-rust/rules/23993432) requires
   a pull request and one approving review from the maintainer team for every file
   (observed 2026-12-15 via the public [rulesets API](https://api.github.com/repos/constructorfabric/gears-rust/rulesets);
   it does not currently name required status checks).
2. **After merge.** The same scanners run again on every push to `main`, path filters as in §2, so
   a merged change is scanned on the integrated tip even when two PRs merged minutes apart.
3. **Nightlies.** The four nightly workflows (e2e, Clippy full matrix, macOS/Windows tests, unused
   dependencies) update a single kept issue, "Nightly status"
   ([#5753](https://github.com/constructorfabric/gears-rust/issues/5753)), after every scheduled run
   ([nightly-status.yml:9-15](../../.github/workflows/nightly-status.yml#L9-L15)) — a red or
   cancelled nightly is visible there without opening Actions. A red unused-deps scan additionally
   opens or comments on its dedicated tracking issue and mentions a named maintainer
   ([shear-nightly.yml:48](../../.github/workflows/shear-nightly.yml#L48)), and the next green run
   closes it ([shear-nightly.yml:202-221](../../.github/workflows/shear-nightly.yml#L202-L221)).
4. **Code scanning alerts.** CodeQL and Scorecard results upload to the repository's code scanning
   dashboard (Security tab); CodeQL alerts on a PR also surface as annotations on that PR
   ([About alerts in pull requests](https://docs.github.com/en/code-security/code-scanning/managing-code-scanning-alerts/about-code-scanning-alerts#about-alerts-in-pull-requests),
   GitHub code scanning documentation).
5. **Dependency advisories.** Known RustSec advisories are a hard error in `cargo deny check`
   ([deny.toml](../../deny.toml) `[advisories]`); Dependabot security updates ignore grouping and
   cooldown and are proposed immediately ([dependabot.yml:11](../../.github/dependabot.yml#L11)).
6. **Fuzzing.** A ClusterFuzzLite crash fails the PR run, uploads SARIF and retains the crash
   artifacts for 30 days ([clusterfuzzlite.yml:64-76](../../.github/workflows/clusterfuzzlite.yml#L64-L76)).
7. **External vulnerability reports** follow [`SECURITY.md`](../../SECURITY.md): private GitHub
   security advisories or direct maintainer contact, acknowledged within 48 hours.
8. **This document.** The owner of record re-runs the §7 queries for each period and raises an
   issue against this file when coverage regresses or the applicability matrix drifts from the
   workflow files. The `ci` path filter guarantees every workflow edit is itself CI-checked.

## 5. Document control

| Field | Value |
|---|---|
| Owner of record | [@ainetx](https://github.com/ainetx) (assignee and requester of [#6563](https://github.com/constructorfabric/gears-rust/issues/6563)) |
| Re-measurement cadence | At least quarterly; and whenever a scanner workflow file changes |
| Acknowledgement | Recorded by the merge of the pull request that adds this document — the merge commit is the dated record. No acknowledgement is claimed before that merge; the owner of record is the assignee of [#6563](https://github.com/constructorfabric/gears-rust/issues/6563), whose timeline records the assignment. |

## 6. Scope notes

- Counts are of GitHub Actions runs; Snyk and Aikido (organization-level, per
  [SECURITY.md §11](./SECURITY.md#11-security-scanners-in-ci)) and Dependabot's alert stream are not
  Actions workflows and are not counted.
- `make fips-policy` ([deny-fips.toml](../../deny-fips.toml)) is part of the release/FIPS build
  process ([SECURITY.md §9](./SECURITY.md#9-cryptographic-stack--fips-140-3)); at this revision no
  workflow invokes it, so it appears in the matrix without a CI count.
- A skipped check is counted as skipped, not as covered — the denominator in §3 is always the full
  population (24 merged PRs; 21 push runs), never only the runs a filter happened to select.

## 7. Methodology

Reproduce the §3 counts for a period `FROM..TO` (the counts below were read 2026-12-15):

```sh
# Eligible PRs (merged in the period)
gh api --paginate 'search/issues?q=repo:constructorfabric/gears-rust+is:pr+is:merged+merged:FROM..TO'

# Per scanner, per PR head: workflow runs and job conclusions
gh api 'repos/constructorfabric/gears-rust/actions/runs?head_sha=<sha>'
gh api 'repos/constructorfabric/gears-rust/actions/runs/<run-id>/jobs'

# Push-to-main CI runs and their security jobs
gh api 'repos/constructorfabric/gears-rust/actions/workflows/ci.yml/runs?event=push&created=FROM..TO'
gh api 'repos/constructorfabric/gears-rust/actions/runs/<run-id>/jobs'

# Release builds (the release workflow has no path filter, so its push runs count the pushes)
gh api 'repos/constructorfabric/gears-rust/actions/workflows/release-plz.yml/runs?created=FROM..TO'
gh api 'repos/constructorfabric/gears-rust/actions/runs/<run-id>/jobs'   # "Publish (...)" jobs

# Scheduled and nightly scanners
gh api 'repos/constructorfabric/gears-rust/actions/workflows/codeql.yml/runs?event=schedule&created=FROM..TO'
gh api 'repos/constructorfabric/gears-rust/actions/workflows/clippy-nightly.yml/runs?created=FROM..TO'
gh api 'repos/constructorfabric/gears-rust/actions/workflows/shear-nightly.yml/runs?created=FROM..TO'
gh api 'repos/constructorfabric/gears-rust/actions/workflows/scorecard.yml/runs?created=FROM..TO'

# Crate releases published in the period (§3.2)
gh api --paginate 'repos/constructorfabric/gears-rust/releases?per_page=100'   # filter .published_at

# Merge requirements (review step, §4.1)
gh api repos/constructorfabric/gears-rust/rulesets
```

## Sources

- Repository files (cited at line level throughout): [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml), [`codeql.yml`](../../.github/workflows/codeql.yml), [`clusterfuzzlite.yml`](../../.github/workflows/clusterfuzzlite.yml), [`clippy-nightly.yml`](../../.github/workflows/clippy-nightly.yml), [`shear-nightly.yml`](../../.github/workflows/shear-nightly.yml), [`nightly-status.yml`](../../.github/workflows/nightly-status.yml), [`scorecard.yml`](../../.github/workflows/scorecard.yml), [`release-plz.yml`](../../.github/workflows/release-plz.yml), [`publish-artifacts.yml`](../../.github/workflows/publish-artifacts.yml), [`.github/dependabot.yml`](../../.github/dependabot.yml), [`deny.toml`](../../deny.toml), [`deny-fips.toml`](../../deny-fips.toml), [`clippy.toml`](../../clippy.toml), [`dylint.toml`](../../dylint.toml), [`Cargo.toml`](../../Cargo.toml) (`[workspace.lints]`), the `deny`/`fips-policy` targets in [`.gears-dna/gears.mk`](../../.gears-dna/gears.mk) and the `dylint`/`lychee` targets in [`gears-rust.mk`](../../gears-rust.mk)
- Repository documents: [`SECURITY.md`](../../SECURITY.md) (reporting route and response timeline) and [`docs/security/SECURITY.md`](./SECURITY.md) §6, §7, §9, §11
- GitHub records: the [`Protect main` ruleset](https://github.com/constructorfabric/gears-rust/rules/23993432) and the [rulesets API](https://api.github.com/repos/constructorfabric/gears-rust/rulesets); the kept [Nightly status issue #5753](https://github.com/constructorfabric/gears-rust/issues/5753) and the unused-deps tracking issue [#5854](https://github.com/constructorfabric/gears-rust/issues/5854); the [Actions runs API](https://docs.github.com/en/rest/actions/workflow-runs) behind every §3 count and the [releases API](https://docs.github.com/en/rest/releases/releases) behind the §3.2 release counts; [code-scanning alerts on pull requests](https://docs.github.com/en/code-security/code-scanning/managing-code-scanning-alerts/about-code-scanning-alerts#about-alerts-in-pull-requests); [workflow-run approval for public forks](https://docs.github.com/en/actions/managing-workflow-runs-and-deployments/managing-workflow-runs/approving-workflow-runs-from-public-forks)
- Tool documentation: [CodeQL](https://codeql.github.com/), [cargo-deny](https://embarkstudios.github.io/cargo-deny/) over the [RustSec advisory DB](https://github.com/RustSec/advisory-db), [cargo-gears](https://github.com/constructorfabric/cargo-gears) architecture lints, [ClusterFuzzLite](https://google.github.io/clusterfuzzlite/), [OpenSSF Scorecard](https://scorecard.dev/), [Dependabot](https://docs.github.com/en/code-security/dependabot) ([malware alerts](https://docs.github.com/en/code-security/concepts/supply-chain-security/malware-alerts)), [SLSA](https://slsa.dev/), [SPDX](https://spdx.dev/), [Sigstore cosign](https://docs.sigstore.dev/)
- Framework anchors: [OWASP SAMM V-ST-A](https://owaspsamm.org/model/verification/security-testing/stream-a/), NIST SSDF [PO.3.1](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=16) / [PW.7.2](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=23), NIST SP 800-53 [RA-05](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-53r5.pdf#page=269) / [SA-11(01)](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-53r5.pdf#page=304)

## Appendix A: per-PR results

Legend: **green** / **red** = executed and passed / failed; **skip** = skipped by path filter;
**declined** = CodeQL selection job decided not to scan; **no run** = no run recorded.
"FIPS" is the three-OS matrix (a `3/3`-style figure counts green legs).

| PR | Title | CI | cargo-deny | Clippy | Arch. lints | FIPS | CodeQL | Fuzzing |
|---|---|---|---|---|---|---|---|---|
| [#6100](https://github.com/constructorfabric/gears-rust/pull/6100) | chore(file-parser): drop kreuzberg and docx-rust | green | green | green | green | 3/3 | full: green | green |
| [#6113](https://github.com/constructorfabric/gears-rust/pull/6113) | docs: fix stale facts in top-level docs | no run | no run | no run | no run | no run | no run | no run |
| [#6172](https://github.com/constructorfabric/gears-rust/pull/6172) | examples: event-broker-expense-reports | green | green | green | green | 3/3 | full: green | green |
| [#6177](https://github.com/constructorfabric/gears-rust/pull/6177) | test(bss): remove flakes | green | green | green | green | 3/3 | full: green | green |
| [#6189](https://github.com/constructorfabric/gears-rust/pull/6189) | test: derive PartialEq | green | skip | green | green | 3/3 | full: green | green |
| [#6209](https://github.com/constructorfabric/gears-rust/pull/6209) | eventctl: the Event Broker CLI | green | green | green | green | 3/3 | full: green | green |
| [#6256](https://github.com/constructorfabric/gears-rust/pull/6256) | chore: release | red | green | green | green | 2/3 (1 cancelled) | declined | green |
| [#6320](https://github.com/constructorfabric/gears-rust/pull/6320) | feat(usage-collector)!: managed types registry | green | green | green | green | 3/3 | full: green | green |
| [#6322](https://github.com/constructorfabric/gears-rust/pull/6322) | docs(grpc): Windows-only crate-public fields | green | skip | green | green | skip | full: green | green |
| [#6325](https://github.com/constructorfabric/gears-rust/pull/6325) | feat(pricing): plan currency | green | skip | green | green | skip | full: green | green |
| [#6329](https://github.com/constructorfabric/gears-rust/pull/6329) | fix(github-mirror): repeat sync | green | skip | green | green | skip | full: green | green |
| [#6339](https://github.com/constructorfabric/gears-rust/pull/6339) | Fix: odata filters in uc clickhouse plugin | green | skip | green | green | skip | full: green | green |
| [#6389](https://github.com/constructorfabric/gears-rust/pull/6389) | feat(bss)!: managed types registry | red | green | green | green | 3/3 | full: green | green |
| [#6391](https://github.com/constructorfabric/gears-rust/pull/6391) | feat(api-gateway): platform-plane authenticator | red | skip | green | green | skip | full: red | green |
| [#6404](https://github.com/constructorfabric/gears-rust/pull/6404) | docs(fips): ADR 0006 post-quantum scope | no run | no run | no run | no run | no run | declined | no run |
| [#6405](https://github.com/constructorfabric/gears-rust/pull/6405) | chore(file-parser): bump cfb to 0.17 | green | green | green | green | 3/3 | full: green | green |
| [#6412](https://github.com/constructorfabric/gears-rust/pull/6412) | ci(cfs): per-user pipx state | green | green | green | green | 3/3 | stub: green ² | no run |
| [#6421](https://github.com/constructorfabric/gears-rust/pull/6421) | chore: release | no run | no run | no run | no run | no run | declined | no run |
| [#6423](https://github.com/constructorfabric/gears-rust/pull/6423) | fix(fips): drop macOS 26 from the OE list | red | green | green | green | 3/3 | full: red | green |
| [#6426](https://github.com/constructorfabric/gears-rust/pull/6426) | test(event-broker): ingress cutover flake | green | skip | green | green | skip | declined | no run |
| [#6432](https://github.com/constructorfabric/gears-rust/pull/6432) | ci(github-mirror): Docker picks host ports | red | skip | green | green | skip | declined | no run |
| [#6446](https://github.com/constructorfabric/gears-rust/pull/6446) | fix(ci): ClusterFuzzLite artifacts paging | red | green | green | green | 2/3 | stub: green | green |
| [#6464](https://github.com/constructorfabric/gears-rust/pull/6464) | feat(products,pricing): price per unit | green | skip | green | green | skip | full: green | green |
| [#6465](https://github.com/constructorfabric/gears-rust/pull/6465) | ci(e2e): event-broker process steps | green | green | green | green | 3/3 | stub: green | no run |

² The head commit of this PR was shared with draft
  [#6413](https://github.com/constructorfabric/gears-rust/pull/6413) ("[DO NOT MERGE] verify #6412
  on GitHub-hosted runners", closed unmerged): the declined CodeQL run and the red CI run that a
  head-SHA query returns for this head belong to that draft, whose selection job logged the draft
  skip ([codeql.yml:60](../../.github/workflows/codeql.yml#L60)).
