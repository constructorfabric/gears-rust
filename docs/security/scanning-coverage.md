# Security Scanning Coverage

> Source: [`.github/workflows/`](../../.github/workflows/), [`deny.toml`](../../deny.toml), [`deny-fips.toml`](../../deny-fips.toml), [`clippy.toml`](../../clippy.toml), [`dylint.toml`](../../dylint.toml) · Scanner overview: [SECURITY.md §11](./SECURITY.md#11-security-scanners-in-ci) · Reporting a vulnerability: [`SECURITY.md`](../../SECURITY.md)
> Prepared for [#6563](https://github.com/constructorfabric/gears-rust/issues/6563). Framework anchors: [OWASP SAMM V-ST-A](https://owaspsamm.org/model/verification/security-testing/stream-a/) · NIST SSDF [PO.3.1](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=16) / [PW.7.2](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=23) · NIST SP 800-53 [RA-05](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-53r5.pdf#page=269) / [SA-11(01)](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-53r5.pdf#page=304) · OpenSSF Scorecard/Best Practices: SAST.

This document states which security scanner applies to which part of the repository, measures how
much of the period's pull requests and release builds each scanner actually executed — including the
runs a path filter skipped — and documents the step that reviews the results.

## 1. Measurement period and counting rules

Each edition of this report covers one full calendar week in UTC (Monday 00:00 to the following
Monday 00:00). This edition covers **2026-12-07 through 2026-12-13** and was measured from the
GitHub Actions REST API on **2026-12-15**. On **2026-12-29** the
[§7 queries](#7-methodology) were checked against retained activity, run, job and
release records. These are dated observations. Links to line numbers open the
files at the measured commit, [`2a0f1c776`](https://github.com/constructorfabric/gears-rust/commit/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99).

- **Eligible pull request** — a pull request merged in the period, including automated
  release-automation PRs. The period's population is listed in [Appendix A](#appendix-a-per-pr-results).
- **Executed** — a workflow run for the PR's final head (or the push to `main`) ran the scanner's
  job to a conclusion (green or red). For a matrix, count the head once if at least one
  leg finished green or red and report partial results separately. A green Rust stub
  is a CodeQL job result, not a scan of the workspace’s Rust sources.
- **Skipped by path filter** — the run happened but the job's changed-path condition excluded it
  (job conclusion `skipped`), or a workflow-level `paths` filter meant no run was created at all.
  Count a path skip only after checking the selection or changed files against the filter.
- **No run recorded** — no matching run is visible and a path skip has not been established.

## 2. Scanner applicability matrix

The matrix records scanner scope and path filters as observed on 2026-12-15.
For current applicability, check the [workflows](../../.github/workflows/) at the
revision under review and compare their triggers and job conditions with the actual
run results. Apply [§1](#1-measurement-period-and-counting-rules) even if the workflow
has changed since measurement. A skipped or missing job provides no coverage.

At the measured revision, [CI](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L3-L17)
accepts PRs to `main` and `develop`, pushes to `main` and manual dispatch. A PR or push
changing only `**/*.md` or `docs/**` does not start CI. The job filters below use the
[changed-path groups](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L80-L141).
For Clippy, cargo-deny and FIPS verification, manual dispatch or unsuccessful change
detection also selects the job unless the run is cancelled.

| Scanner | What it examines | Trigger | Path filter |
|---|---|---|---|
| [CodeQL](https://codeql.github.com/) ([codeql.yml](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/codeql.yml#L9-L15)) | Rust (non-test sources), Python, GitHub Actions workflows | PRs to `main` (opened / synchronize / reopened / ready for review), daily schedule, manual | Draft PRs are not scanned ([codeql.yml:60](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/codeql.yml#L60)); scheduled and manual runs always select the full analysis ([codeql.yml:59](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/codeql.yml#L59)); on a pull request, a full Rust analysis runs when a non-test `.rs` file changes, when this workflow file itself changes, or when the changed-file list is unavailable — the selection fails closed to a full scan ([codeql.yml:75-92](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/codeql.yml#L75-L92)); otherwise a PR matching the Python or `.github` filters runs those legs with a stub Rust analysis (a one-line crate) that keeps the Rust configuration uploaded ([codeql.yml:88-89](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/codeql.yml#L88-L89), [codeql.yml:114-133](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/codeql.yml#L114-L133)); other PRs with a complete change list skip analysis ([codeql.yml:90-91](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/codeql.yml#L90-L91), [codeql.yml:96](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/codeql.yml#L96)). Rust analysis excludes tests, benches, examples and fuzz targets ([codeql.yml:143-152](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/codeql.yml#L143-L152)) |
| [cargo-deny](https://embarkstudios.github.io/cargo-deny/) ([ci.yml:1327-1355](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L1327-L1355), `make deny` at [.gears-dna/gears.mk:750](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.gears-dna/gears.mk#L750), [deny.toml](../../deny.toml)) | RustSec advisories, license allow-list, banned crates, source restrictions over the whole Cargo workspace | CI | [`deps` or `ci`](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L1327-L1335) |
| FIPS verification | Three-OS verification matrix, distinct from the dependency policy below | CI | [`fips`, `deps` or `ci`](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L638-L654) |
| FIPS dependency policy ([deny-fips.toml](../../deny-fips.toml), `make fips-policy` at [.gears-dna/gears.mk:760](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.gears-dna/gears.mk#L760)) | Bans non-FIPS-validated crypto crates from the `--features fips` graph | `make fips-policy` / `make security` | A make target; no workflow file references it at this revision |
| Clippy ([ci.yml:148-282](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L148-L282), `make clippy`; [Cargo.toml:240-255](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/Cargo.toml#L240-L255), [clippy.toml](../../clippy.toml)) | CI-selected Rust targets under the workspace lint policy: `unsafe_code = "forbid"`, 90+ deny-level rules including the `pedantic` group ([SECURITY.md §6](./SECURITY.md#6-compile-time-linting--clippy)), disallowed methods/types for the secure-query path | CI | [`rust` or `ci`](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L148-L156) |
| Architecture lints ([ci.yml:1577-1621](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L1577-L1621), `cargo gears lint --dylint` via [cargo-gears](https://github.com/constructorfabric/cargo-gears); [dylint.toml](../../dylint.toml)) | Layer boundaries and the security lint series — direct `sqlx` (DE0706), zeroizing `Drop` (DE0707), non-FIPS hashers (DE0708), GTS correctness (DE0901/02), print macros (DE1301) ([SECURITY.md §7](./SECURITY.md#7-compile-time-linting--custom-architecture-lints)) | CI, no additional job path gate ([ci.yml:1577-1581](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L1577-L1581)) | — |
| Crypto-facade check ([ci.yml:274-277](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L274-L277)) | Application crypto stays behind the facade (`tools/scripts/check_crypto_facade.py`) | Inside the Clippy job | Same as Clippy |
| Container image pin check ([ci.yml:271-272](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L271-L272)) | Test-fixture database images are digest/version-pinned (`cargo xtask check-test-container-pins`) | Inside the Clippy job | Same as Clippy |
| [ClusterFuzzLite](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/clusterfuzzlite.yml#L3-L20) | [Address sanitizer in code-change mode](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/clusterfuzzlite.yml#L57-L67) | PRs to `main` or `develop` and manual dispatch | Only PRs use the linked path filter. It includes `**/*.rs`, `**/Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `.cargo/**`, `.clusterfuzzlite/**`, `tools/fuzz/**` and this workflow, excluding `**/tests/**`, `testing/**`, `**/*.md`, `docs/**` and `guidelines/**`. |
| [Dependabot](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/dependabot.yml) | Configured Cargo, Docker, GitHub Actions and npm version updates | Weekly per ecosystem | Ecosystem directories in the configuration. This schedule does not measure security alerts. |
| [OpenSSF Scorecard](https://scorecard.dev/) ([scorecard.yml](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/scorecard.yml#L6-L14)) | Repository supply-chain posture (SAST, pinned actions, branch protection, ...) | Weekly (Sunday), on branch-protection rule changes, manual. The [analysis job](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/scorecard.yml#L25) requires the default branch ref. Publication requested ([scorecard.yml:57](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/scorecard.yml#L57)) | — |
| Release artifact integrity | [Images](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/publish-artifacts.yml#L120-L145) request provenance and an SBOM and sign the digest. [Charts](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/publish-artifacts.yml#L152-L226) sign their own digest. | [Reusable call or manual dispatch](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/publish-artifacts.yml#L12-L40) | [Release planning](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/release-plz.yml#L384-L429) selects matching component tags. Image and chart jobs depend on the resolved recipe. A chart-only component can skip the image job. |

[Snyk](https://snyk.io/) and [Aikido](https://www.aikido.dev/) are documented in
[SECURITY.md §11](./SECURITY.md#11-security-scanners-in-ci) as configured at repository or
organization level; they have no workflow file in this repository and are outside the counts below.

## 3. Coverage report — 2026-12-07 to 2026-12-13

### 3.1 Pull requests

24 pull requests merged. "Executed" = the scanner's job ran to a conclusion on the merged head;
"skipped" = path filter, as defined in §1. Per-PR detail: [Appendix A](#appendix-a-per-pr-results).

| Scanner | Executed | Skipped by path filter | No run recorded |
|---|---|---|---|
| CodeQL | 18 — 16 with all three analysis legs green (13 of them a full Rust analysis, 3 in stub mode), 2 with a red Rust analysis leg | 5 — declined by its selection job: 1 test-only, 1 `gears-rust.mk`-only, 2 release-automation, 1 docs-only | 1 — [#6113](https://github.com/constructorfabric/gears-rust/pull/6113) (below) |
| cargo-deny | 12 (all green) | 11 — 9 job-level skips outside the `deps` and `ci` filters, 1 docs-only and 1 CHANGELOG-only (both workflow-level `paths-ignore`, below) | 1 — [#6113](https://github.com/constructorfabric/gears-rust/pull/6113) (below) |
| Clippy | 21 (all green) | 2 — workflow-level skip: 1 docs-only, 1 CHANGELOG-only (below) | 1 — [#6113](https://github.com/constructorfabric/gears-rust/pull/6113) |
| Architecture lints | 21 (all green) | 2 — workflow-level skip: 1 docs-only, 1 CHANGELOG-only (below) | 1 — [#6113](https://github.com/constructorfabric/gears-rust/pull/6113) |
| FIPS verification (3-OS matrix) | 13 — 11 with all three legs green, 1 with one red leg ([#6446](https://github.com/constructorfabric/gears-rust/pull/6446)), 1 with one cancelled leg ([#6256](https://github.com/constructorfabric/gears-rust/pull/6256)) | 10 — 8 path filter, 2 workflow-level (1 docs-only, 1 CHANGELOG-only, below) | 1 — [#6113](https://github.com/constructorfabric/gears-rust/pull/6113) |
| ClusterFuzzLite | 17 (all green) | 6 — PRs whose paths did not match the fuzz trigger | 1 — [#6113](https://github.com/constructorfabric/gears-rust/pull/6113) (below) |

Both the container pin and crypto-facade steps passed in all 21 PR Clippy jobs
and all 21 push Clippy jobs. The two workflow-level skips among PRs are
[#6404](https://github.com/constructorfabric/gears-rust/pull/6404) (docs-only — the CI workflow's
`paths-ignore` covers it, [ci.yml:4-16](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L4-L16)) and
[#6421](https://github.com/constructorfabric/gears-rust/pull/6421) (its only change is
`CHANGELOG.md`, which the same `paths-ignore` ignores). [#6113](https://github.com/constructorfabric/gears-rust/pull/6113)
has no CI run recorded because it merged into a side branch: its base is
`mikefalcon77/docs/toolkit-correctness`, outside the `branches: [main, develop]` filters of the CI
and ClusterFuzzLite pull_request triggers ([ci.yml:5](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L5),
[clusterfuzzlite.yml:5](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/clusterfuzzlite.yml#L5)) and the
`branches: ["main"]` filter of CodeQL ([codeql.yml:11](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/codeql.yml#L11)) —
none of them ran on the pull request, and its content sits on that side branch, not on `main`.
One counting detail: the head commit of
[#6412](https://github.com/constructorfabric/gears-rust/pull/6412) was shared with a second pull
request, the draft [#6413](https://github.com/constructorfabric/gears-rust/pull/6413)
("[DO NOT MERGE] verify #6412 on GitHub-hosted runners", closed unmerged). A head-SHA run query for
this change therefore also returns that draft's runs — its declined CodeQL run (the selection job
logged `Draft PR: skipping CodeQL.`) and its red CI run — which belong to the draft, not to the
merged PR counted here and in Appendix A.

### 3.2 Pushes to `main` and release builds

- **Push population.** The [repository activity API](https://docs.github.com/en/rest/repos/repos#list-repository-activities)
  returned **23 updates to `main`**, all `pr_merge` events. The 23 distinct `after`
  SHAs match the first-parent history and the 23 release push runs one-to-one.
  The 21 CI push runs match 21 of those SHAs. Neither workflow has an unmatched
  push run in the week. [Appendix B](#appendix-b-per-push-results) records the join.
  Of the 21 CI runs, 12 succeeded, seven failed and two were cancelled. The two
  updates without a CI run matched the workflow’s `paths-ignore` filter, namely the
  docs-only merge of [#6404](https://github.com/constructorfabric/gears-rust/pull/6404) and the
  CHANGELOG-only merge of [#6421](https://github.com/constructorfabric/gears-rust/pull/6421). Six
  of the red runs failed test/coverage jobs only (integration tests, the nextest suite, the
  workspace Code Coverage job); one red run (48408615109 — the push that carried the period's
  releases, below) also failed the FIPS verification (windows-latest) leg, which is the one red
  FIPS leg counted in the next bullet.
- Over the full population of 23 pushes (§6): cargo-deny executed 11, skipped 12 (10 job-level
  path filters on the 21 CI runs, plus the two workflow-level skips); Clippy and the architecture
  lints executed 21, skipped 2 (the two workflow-level skips); FIPS verification executed 12 (11
  fully green, 1 with one red leg), skipped 11 (9 job-level, plus the two workflow-level skips).
  [Appendix B](#appendix-b-per-push-results) lists every push, including the two without a CI run.
- **Release builds.** Of the 23 [release workflow](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/release-plz.yml#L3-L16)
  push runs, 21 succeeded and two were cancelled. Only
  [run 48408614904](https://github.com/constructorfabric/gears-rust/actions/runs/48408614904)
  on 2026-12-09 ran image and chart jobs. All eight succeeded, one pair each for
  `api-contracts` 0.1.9, `api-contracts-consumer` 0.1.9, `flight-control` 0.1.10 and
  `hello` 0.1.9. No direct dispatch of `publish-artifacts.yml` was recorded.
  The [release API](https://docs.github.com/en/rest/releases/releases) separately
  lists **94 published GitHub Releases** in the week. This counts release pages,
  not crates.io uploads. [Framework crates share a page](../RELEASING.md#what-gets-a-changelog-and-a-github-release)
  and Git-only packages can have one.
- **Scanner coverage.** None of the eight artifact jobs ran the source scanners.
  The image jobs requested provenance and SBOMs and both job types signed digests
  (§2). Job success alone does not verify the registry contents. The same push’s
  [CI run](https://github.com/constructorfabric/gears-rust/actions/runs/48408615109)
  passed cargo-deny, Clippy and architecture lints and failed Windows FIPS verification.
  [Publication](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/release-plz.yml#L33-L43)
  does not wait for CI. [Retry and tag recovery](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/tools/scripts/release_retry.py#L14-L26)
  can recover part of an interrupted release without recreating a missing Release page.
  CodeQL and ClusterFuzzLite have no push trigger.

### 3.3 Scheduled and nightly scanners

Only `schedule` events count here. Manual dispatch is also available for all four
workflows. Scorecard also listens for branch-protection rule events.

| Scanner | Scheduled runs created in the period | Outcome |
|---|---|---|
| CodeQL (daily schedule) | 7 | 7 green |
| Clippy, full feature matrix ([clippy-nightly.yml:9-11](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/clippy-nightly.yml#L9-L11)) | 7 | 4 green, 3 red |
| Unused dependencies, cargo-shear ([shear-nightly.yml:25-27](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/shear-nightly.yml#L25-L27)) | 7 | 5 red, 2 cancelled — its tracking issue [#5854](https://github.com/constructorfabric/gears-rust/issues/5854) was open at measurement time |
| OpenSSF Scorecard ([scorecard.yml:12-13](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/scorecard.yml#L12-L13)) | 1 | green |

ClusterFuzzLite runs on matching PRs and manual dispatch, with no scheduled trigger
([clusterfuzzlite.yml:4-20](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/clusterfuzzlite.yml#L4-L20)).

A separate count of `pull_request` runs created in the week with conclusion
`action_required` found 13 CI, 12 CodeQL and 13 ClusterFuzzLite runs. None matched a
merged head in this sample. This status can indicate a
[pending fork approval](https://docs.github.com/en/actions/managing-workflow-runs-and-deployments/managing-workflow-runs/approving-workflow-runs-from-public-forks).

## 4. How results are reviewed

1. **On the pull request.** Review the checks that ran on the final head (CodeQL legs,
   `Security (cargo-deny on Ubuntu)`, `Clippy`, `Architecture Lints`, `FIPS verification`,
   ClusterFuzzLite) and any available inline annotations — CodeQL's diff-aware alerts, and clippy/lint/compiler
   diagnostics annotated by [`tools/scripts/with_rust_annotations.sh`](../../tools/scripts/with_rust_annotations.sh).
   At measurement, the
   [`Protect main` ruleset](https://github.com/constructorfabric/gears-rust/rules/23993432) required
   a pull request and one approving review from the maintainer team for every file
   (observed 2026-12-15 via the public [rulesets API](https://api.github.com/repos/constructorfabric/gears-rust/rulesets);
   it named no required status checks). Review failed checks and decide whether to
   fix or accept each result before approving. Check the live ruleset for current requirements. Of the
   24 merged PRs, 21 had no recorded failure in the scanner jobs counted in §3.1.
   Three merged with a red security leg and an approving review, and the PR thread records no
   resolution of it —
   [#6391](https://github.com/constructorfabric/gears-rust/pull/6391) and
   [#6423](https://github.com/constructorfabric/gears-rust/pull/6423) (the CodeQL `Analyze (rust)`
   leg failed) and [#6446](https://github.com/constructorfabric/gears-rust/pull/6446) (the FIPS
   verification `windows-latest` leg failed). GitHub's managed code-scanning check (the default
   setup) is not one of the counted workflows and is outside these counts. In each case the same
   scanner's next run on the integrated `main` was green: the daily CodeQL schedule's next runs
   after each merge ([§3.3](#33-scheduled-and-nightly-scanners); 2026-12-09 on `7ff69df`,
   2026-12-12 on `c24a612`), and the third PR's merge-push CI run
   ([Appendix B](#appendix-b-per-push-results), `8260be7`, FIPS 3/3). This document is the standing
   record of the three exceptions.
2. **After merge.** Check the CI jobs selected by [the push and job filters](#2-scanner-applicability-matrix).
   A push changing only Markdown or `docs/**` skips CI. Neither CodeQL nor ClusterFuzzLite has a push trigger.
   CodeQL’s daily schedule scans the integrated tip. ClusterFuzzLite runs on
   [matching PRs or manual dispatch](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/clusterfuzzlite.yml#L3-L20).
   See [§3.2](#32-pushes-to-main-and-release-builds) for the measured pushes.
3. **Nightlies.** [Nightly status](../../.github/workflows/nightly-status.yml) updates
   [#5753](https://github.com/constructorfabric/gears-rust/issues/5753) after scheduled
   runs of its listed workflows complete, or on manual refresh. The
   [unused-dependency workflow](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/shear-nightly.yml#L202-L221)
   opens or updates its tracking issue on scheduled failure and closes it on
   scheduled success. Manual scans do not drive those issue steps.
4. **Code scanning alerts.** Review uploaded CodeQL and Scorecard results on the code scanning
   dashboard (Security tab) and check PR annotations for CodeQL alerts
   ([About alerts in pull requests](https://docs.github.com/en/code-security/code-scanning/managing-code-scanning-alerts/about-code-scanning-alerts#about-alerts-in-pull-requests),
   GitHub code scanning documentation).
5. **Dependency advisories.** Review `cargo deny check` failures against the
   [advisory policy](../../deny.toml), including scope and ignored IDs. Review
   Dependabot security alerts separately from scheduled version updates.
6. **Fuzzing.** Review failed runs for crashes. The
   [workflow](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/clusterfuzzlite.yml#L57-L76)
   requests SARIF output and attempts a `build-out/` artifact upload on failure
   with 30 days of retention.
7. **External vulnerability reports** follow [`SECURITY.md`](../../SECURITY.md): private GitHub
   security advisories or direct maintainer contact, acknowledged within 48 hours.
8. **Coverage review.** Each quarter, the owner compares scanner and filter changes
   with the preceding report's matrix, using §2 only as the initial baseline.
   The owner runs the [§7 queries](#7-methodology) for the latest
   complete UTC week and records the matrix and results in a [security report issue](SECURITY.md#security-reports).
   Raise an issue for any coverage regression or discrepancy between expected and actual runs.

## 5. Document control

| Field | Value |
|---|---|
| Owner of record | [@ainetx](https://github.com/ainetx) (assignee and requester of [#6563](https://github.com/constructorfabric/gears-rust/issues/6563)) |
| Re-measurement cadence | Publish the quarterly [§4 results](#4-how-results-are-reviewed) in a [report issue](SECURITY.md#security-reports). Keep this edition as the record for its measurement period. |
| Acknowledgement | Recorded by the merge of the pull request that adds this document — the merge commit is the dated record. No acknowledgement is claimed before that merge; the owner of record is the assignee of [#6563](https://github.com/constructorfabric/gears-rust/issues/6563), whose timeline records the assignment. |

## 6. Scope notes

- Scanner outcomes come from Actions runs and jobs. Push activity and GitHub Releases
  are counted independently. Snyk and Aikido (organization-level, per
  [SECURITY.md §11](./SECURITY.md#11-security-scanners-in-ci)) and Dependabot's alert stream are not
  Actions workflows and are not counted.
- `make fips-policy` ([deny-fips.toml](../../deny-fips.toml)) is part of the release/FIPS build
  process ([SECURITY.md §9](./SECURITY.md#9-cryptographic-stack--fips-140-3)); at this revision no
  workflow invokes it, so it appears in the matrix without a CI count.
- A skipped check is counted as skipped, not as covered — the denominator for PR and push coverage is the full
  population (24 merged PRs; 23 pushes to `main`), never only the runs a filter happened to select.

## 7. Methodology

Use a complete UTC week. The commands show this edition’s dates. Keep each ID once
and use the latest attempt observed at measurement. Split large searches into shorter
intervals if they reach the API result cap. Pagination alone cannot recover capped,
deleted or expired records.

### Pushes and builds

Start with repository activity, independently of Actions. Filter by ref and UTC
timestamp, keeping each branch update’s type and before/after pair. The command asks
for a rolling year. Confirm the returned history spans the target week before using it.
The Git example uses a post-period `main` commit.
For another week, use a `main` revision covering that week and change the dates.
If retention no longer covers the week, use an archived activity list or label first-parent history as a **proxy**. A commit
timestamp is not a push timestamp. One push can carry several commits, a squash merge
collapses its source commits, and rewritten history can lose earlier tips.

```bash
r=repos/constructorfabric/gears-rust
week=2026-12-07..2026-12-13
gh api --paginate "$r/activity?ref=refs%2Fheads%2Fmain&time_period=year&per_page=100" |
  jq -r '.[] | select(.ref=="refs/heads/main" and
    .timestamp>="2026-12-07T00:00:00Z" and .timestamp<"2026-12-14T00:00:00Z") |
    [.timestamp,.activity_type,.before,.after] | @tsv'
git log --first-parent --format='%cI %H' --since='2026-12-07T00:00:00Z' \
  --until='2026-12-13T23:59:59Z' 2a0f1c776

for w in ci release-plz; do
  gh api --paginate "$r/actions/workflows/$w.yml/runs?event=push&branch=main&created=$week&per_page=100" \
    --jq '.workflow_runs[] | [.head_sha,.id,.created_at,.conclusion] | @tsv'
done
gh api --paginate "$r/actions/workflows/publish-artifacts.yml/runs?event=workflow_dispatch&created=$week&per_page=100" \
  --jq '.workflow_runs[].id'
```

Join each update’s `after` to `head_sha` separately for each workflow. Preserve
unmatched updates and runs. For a missing match, repeat without `created` using
`head_sha` to catch runs created across the week boundary. Check timestamps for
repeated SHAs and leave ambiguous matches unresolved. Check the diff from `before`
to `after` before attributing an absence to a path filter.

For every matched release run and direct artifact dispatch, list jobs as below.
Count jobs with ` / Image (` or ` / Chart (` in the name and a success or failure
conclusion. Exclude resolve, plan and skipped jobs.
For GitHub Releases use publication time, independent of workflow creation time.

```bash
gh api --paginate "$r/releases?per_page=100" --jq '.[] |
  select(.draft==false and .published_at>="2026-12-07T00:00:00Z"
    and .published_at<"2026-12-14T00:00:00Z") | [.published_at,.tag_name] | @tsv'
```

### Merged PRs and jobs

Include all base branches. For each merged PR use its final head without filtering
run creation to the week. Match PR number when present. When GitHub omits the PR
association, cross-check head branch, title and run details before assigning a run.
For #6412 the head branch distinguishes its runs from #6413’s. Keep only the scanner
workflows in the matrix of the report you are writing (§2 in this edition).
Substitute the workflow paths, PR number, SHA and run ID below.

```bash
gh api --paginate "search/issues?q=repo:constructorfabric/gears-rust+is:pr+is:merged+merged:$week&per_page=100" \
  --jq '.items[].number'
gh api "$r/pulls/$number" --jq '[.number,.base.ref,.head.ref,.head.sha,.title]'
gh api --paginate "$r/pulls/$number/files?per_page=100" --jq '.[].filename'
gh api --paginate "$r/actions/runs?event=pull_request&head_sha=$sha&per_page=100" \
  --jq '.workflow_runs[] | select(.path==".github/workflows/ci.yml" or
    .path==".github/workflows/codeql.yml" or .path==".github/workflows/clusterfuzzlite.yml") |
    [.id,.path,.head_branch,.display_title,[.pull_requests[].number]]'
gh api --paginate "$r/actions/runs/$id/jobs?filter=latest&per_page=100" \
  --jq '.jobs[] | [.name,.conclusion,[.steps[]? | [.name,.conclusion]]]'
```

Inspect CodeQL selection and the `Create Rust stub crate` step to distinguish a
declined scan, stub and full analysis. Use the same jobs query for both push
workflows. For the review policy, read the rule details and their effective scope
with `gh api "$r/rulesets/23993432"`. Live rules can differ from the dated record.

### Scheduled runs and pending approvals

Count scheduled runs by creation date and conclusion. Separately count PR runs
created that week whose conclusion was `action_required` at observation, regardless
of merge status. Compare their heads against the merged PR list.

```bash
for w in codeql clippy-nightly shear-nightly scorecard; do
  gh api --paginate "$r/actions/workflows/$w.yml/runs?event=schedule&created=$week&per_page=100" \
    --jq '.workflow_runs[] | [.id,.created_at,.conclusion,.head_sha] | @tsv'
done
for w in ci codeql clusterfuzzlite; do
  gh api --paginate "$r/actions/workflows/$w.yml/runs?event=pull_request&created=$week&per_page=100" \
    --jq '.workflow_runs[] | select(.conclusion=="action_required") | [.id,.head_sha] | @tsv'
done
```

## Sources

- Repository files (cited at line level throughout): [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml), [`codeql.yml`](../../.github/workflows/codeql.yml), [`clusterfuzzlite.yml`](../../.github/workflows/clusterfuzzlite.yml), [`clippy-nightly.yml`](../../.github/workflows/clippy-nightly.yml), [`shear-nightly.yml`](../../.github/workflows/shear-nightly.yml), [`nightly-status.yml`](../../.github/workflows/nightly-status.yml), [`scorecard.yml`](../../.github/workflows/scorecard.yml), [`release-plz.yml`](../../.github/workflows/release-plz.yml), [`publish-artifacts.yml`](../../.github/workflows/publish-artifacts.yml), [`.github/dependabot.yml`](../../.github/dependabot.yml), [`deny.toml`](../../deny.toml), [`deny-fips.toml`](../../deny-fips.toml), [`clippy.toml`](../../clippy.toml), [`dylint.toml`](../../dylint.toml), [`Cargo.toml`](../../Cargo.toml) (`[workspace.lints]`), the `deny`/`fips-policy` targets in [`.gears-dna/gears.mk`](../../.gears-dna/gears.mk) and the `dylint`/`lychee` targets in [`gears-rust.mk`](../../gears-rust.mk)
- Repository documents: [`SECURITY.md`](../../SECURITY.md) (reporting route and response timeline) and [`docs/security/SECURITY.md`](./SECURITY.md) §6, §7, §9, §11
- GitHub records: the [`Protect main` ruleset](https://github.com/constructorfabric/gears-rust/rules/23993432) and the [rulesets API](https://api.github.com/repos/constructorfabric/gears-rust/rulesets); the kept [Nightly status issue #5753](https://github.com/constructorfabric/gears-rust/issues/5753) and the unused-deps tracking issue [#5854](https://github.com/constructorfabric/gears-rust/issues/5854); the [Actions runs API](https://docs.github.com/en/rest/actions/workflow-runs) for scanner outcomes and the §4.1 exception record, and the [releases API](https://docs.github.com/en/rest/releases/releases) behind the §3.2 release counts; [code-scanning alerts on pull requests](https://docs.github.com/en/code-security/code-scanning/managing-code-scanning-alerts/about-code-scanning-alerts#about-alerts-in-pull-requests); [workflow-run approval for public forks](https://docs.github.com/en/actions/managing-workflow-runs-and-deployments/managing-workflow-runs/approving-workflow-runs-from-public-forks)
- Tool documentation: [CodeQL](https://codeql.github.com/), [cargo-deny](https://embarkstudios.github.io/cargo-deny/) over the [RustSec advisory DB](https://github.com/RustSec/advisory-db), [cargo-gears](https://github.com/constructorfabric/cargo-gears) architecture lints, [ClusterFuzzLite](https://google.github.io/clusterfuzzlite/), [OpenSSF Scorecard](https://scorecard.dev/), [Dependabot](https://docs.github.com/en/code-security/dependabot) ([malware alerts](https://docs.github.com/en/code-security/concepts/supply-chain-security/malware-alerts)), [SLSA](https://slsa.dev/), [SPDX](https://spdx.dev/), [Sigstore cosign](https://docs.sigstore.dev/)
- Framework anchors: [OWASP SAMM V-ST-A](https://owaspsamm.org/model/verification/security-testing/stream-a/), NIST SSDF [PO.3.1](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=16) / [PW.7.2](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=23), NIST SP 800-53 [RA-05](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-53r5.pdf#page=269) / [SA-11(01)](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-53r5.pdf#page=304)

## Appendix A: per-PR results

Legend: **green** / **red** = executed and passed / failed; **skip** = skipped by path filter (the
job's changed-path condition excluded it, or a workflow-level `paths` filter created no run);
**declined** = CodeQL selection job decided not to scan; **no run** = no run recorded with no path
filter involved (§3.1 explains the one case, [#6113](https://github.com/constructorfabric/gears-rust/pull/6113)'s
base branch).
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
| [#6404](https://github.com/constructorfabric/gears-rust/pull/6404) | docs(fips): ADR 0006 post-quantum scope | skip | skip | skip | skip | skip | declined | skip |
| [#6405](https://github.com/constructorfabric/gears-rust/pull/6405) | chore(file-parser): bump cfb to 0.17 | green | green | green | green | 3/3 | full: green | green |
| [#6412](https://github.com/constructorfabric/gears-rust/pull/6412) | ci(cfs): per-user pipx state | green | green | green | green | 3/3 | stub: green ² | skip |
| [#6421](https://github.com/constructorfabric/gears-rust/pull/6421) | chore: release | skip | skip | skip | skip | skip | declined | skip |
| [#6423](https://github.com/constructorfabric/gears-rust/pull/6423) | fix(fips): drop macOS 26 from the OE list | red | green | green | green | 3/3 | full: red | green |
| [#6426](https://github.com/constructorfabric/gears-rust/pull/6426) | test(event-broker): ingress cutover flake | green | skip | green | green | skip | declined | skip |
| [#6432](https://github.com/constructorfabric/gears-rust/pull/6432) | ci(github-mirror): Docker picks host ports | red | skip | green | green | skip | declined | skip |
| [#6446](https://github.com/constructorfabric/gears-rust/pull/6446) | fix(ci): ClusterFuzzLite artifacts paging | red | green | green | green | 2/3 | stub: green | green |
| [#6464](https://github.com/constructorfabric/gears-rust/pull/6464) | feat(products,pricing): price per unit | green | skip | green | green | skip | full: green | green |
| [#6465](https://github.com/constructorfabric/gears-rust/pull/6465) | ci(e2e): event-broker process steps | green | green | green | green | 3/3 | stub: green | skip |

² The head commit of this PR was shared with draft
  [#6413](https://github.com/constructorfabric/gears-rust/pull/6413) ("[DO NOT MERGE] verify #6412
  on GitHub-hosted runners", closed unmerged): the declined CodeQL run and the red CI run that a
  head-SHA query returns for this head belong to that draft, whose selection job logged the draft
  skip ([codeql.yml:60](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/codeql.yml#L60)).


## Appendix B: per-push results

The 23 observed `main` updates in chronological order, joined to CI and release
push runs by `after` SHA (§7). Each has one release run in this sample. CodeQL and
ClusterFuzzLite do not subscribe to push events.
"—" = the push has no CI run, so no job state exists.

| Push (merge commit) | Merged PR | CI run | cargo-deny | Clippy | Arch. lints | FIPS | Release run |
|---|---|---|---|---|---|---|---|
| [`4b1ea27`](https://github.com/constructorfabric/gears-rust/commit/4b1ea27e55eb9c2b1ffc31d6c56b2c1c830a30c8) | [#6325](https://github.com/constructorfabric/gears-rust/pull/6325) | red | skip | green | green | skip | green |
| [`2484aa7`](https://github.com/constructorfabric/gears-rust/commit/2484aa7efd9578ce09762d1f8586a3eef475f001) | [#6339](https://github.com/constructorfabric/gears-rust/pull/6339) | green | skip | green | green | skip | green |
| [`cfe5f88`](https://github.com/constructorfabric/gears-rust/commit/cfe5f88b3f851eb6a89ba7056464549adf20d9c1) | [#6177](https://github.com/constructorfabric/gears-rust/pull/6177) | green | skip | green | green | skip | green |
| [`03a826f`](https://github.com/constructorfabric/gears-rust/commit/03a826f5100054b354fc79230bb531e887f97a7b) | [#6329](https://github.com/constructorfabric/gears-rust/pull/6329) | green | skip | green | green | skip | green |
| [`c41555a`](https://github.com/constructorfabric/gears-rust/commit/c41555a2fd2d06262601549d77faa9335434d4be) | [#6100](https://github.com/constructorfabric/gears-rust/pull/6100) | green | green | green | green | 3/3 | green |
| [`7ff69df`](https://github.com/constructorfabric/gears-rust/commit/7ff69dfc4727c60d88d63448bffe70529f4afb6d) | [#6391](https://github.com/constructorfabric/gears-rust/pull/6391) | green | skip | green | green | skip | green |
| [`d427204`](https://github.com/constructorfabric/gears-rust/commit/d4272049c3e5f7f993f516e293f3cf4e1f3130f9) | [#6389](https://github.com/constructorfabric/gears-rust/pull/6389) | green | green | green | green | 3/3 | green |
| [`f9595b6`](https://github.com/constructorfabric/gears-rust/commit/f9595b6a543585c28df106d0736c2fdae9fb6fc9) | [#6189](https://github.com/constructorfabric/gears-rust/pull/6189) | red | skip | green | green | 3/3 | green |
| [`a84872c`](https://github.com/constructorfabric/gears-rust/commit/a84872c636a29d7eac66c24930279343a630b248) | [#6412](https://github.com/constructorfabric/gears-rust/pull/6412) | red | green | green | green | 3/3 | cancelled |
| [`30295df`](https://github.com/constructorfabric/gears-rust/commit/30295df4ee0a22536754ee76a86c12961d402acb) | [#6405](https://github.com/constructorfabric/gears-rust/pull/6405) | green | green | green | green | 3/3 | green |
| [`e10559b`](https://github.com/constructorfabric/gears-rust/commit/e10559b8715afa4c4b9da62b7c3504f6df3f7363) | [#6256](https://github.com/constructorfabric/gears-rust/pull/6256) | red | green | green | green | 2/3 | green |
| [`66e7332`](https://github.com/constructorfabric/gears-rust/commit/66e7332d29188c53d00c14a839809dd184286bf3) | [#6426](https://github.com/constructorfabric/gears-rust/pull/6426) | green | skip | green | green | skip | green |
| [`7438de3`](https://github.com/constructorfabric/gears-rust/commit/7438de3512e5d6047eab99db42f851fada4b790f) | [#6421](https://github.com/constructorfabric/gears-rust/pull/6421) | skip (CHANGELOG-only) | — | — | — | — | green ³ |
| [`523a210`](https://github.com/constructorfabric/gears-rust/commit/523a210511af85f3474dc0140b29b25761b15bf1) | [#6404](https://github.com/constructorfabric/gears-rust/pull/6404) | skip (docs-only) | — | — | — | — | green |
| [`116464d`](https://github.com/constructorfabric/gears-rust/commit/116464da4f162ade95b0e19647cd2f5293d4c784) | [#6432](https://github.com/constructorfabric/gears-rust/pull/6432) | cancelled | skip | green | green | skip | green |
| [`5b9e8a7`](https://github.com/constructorfabric/gears-rust/commit/5b9e8a78319cf69c176aef1763b6aa3a3d7abaa4) | [#6423](https://github.com/constructorfabric/gears-rust/pull/6423) | cancelled | green | green | green | 3/3 | cancelled |
| [`8260be7`](https://github.com/constructorfabric/gears-rust/commit/8260be7427471d38dca6b64a2d55b69452a9794d) | [#6446](https://github.com/constructorfabric/gears-rust/pull/6446) | green | green | green | green | 3/3 | green |
| [`c24a612`](https://github.com/constructorfabric/gears-rust/commit/c24a612b8b2c92eca0bf10f2625e7f6fedaf3d99) | [#6320](https://github.com/constructorfabric/gears-rust/pull/6320) | green | green | green | green | 3/3 | green |
| [`4dbaf75`](https://github.com/constructorfabric/gears-rust/commit/4dbaf752c82c1bb3cd366231326eb945bb1125bc) | [#6172](https://github.com/constructorfabric/gears-rust/pull/6172) | red | green | green | green | 3/3 | green |
| [`f824964`](https://github.com/constructorfabric/gears-rust/commit/f824964b920af18959c547c2da4dc1f8b35c228f) | [#6322](https://github.com/constructorfabric/gears-rust/pull/6322) | green | skip | green | green | skip | green |
| [`ba5fcc2`](https://github.com/constructorfabric/gears-rust/commit/ba5fcc227488f5f507ffe180420fcedafee65c1b) | [#6465](https://github.com/constructorfabric/gears-rust/pull/6465) | red | green | green | green | 3/3 | green |
| [`b2dd47b`](https://github.com/constructorfabric/gears-rust/commit/b2dd47b2a35a31194a988e5dbcacfbf0d0a26b41) | [#6209](https://github.com/constructorfabric/gears-rust/pull/6209) | green | green | green | green | 3/3 | green |
| [`e966bb7`](https://github.com/constructorfabric/gears-rust/commit/e966bb78cec1e98b0228a49404c536cf8c3dcaa7) | [#6464](https://github.com/constructorfabric/gears-rust/pull/6464) | red | skip | green | green | skip | green |

³ Run 48773782759 skipped `Plan publish`. No image or chart build ran for this push
  ([§3.2](#32-pushes-to-main-and-release-builds)).
