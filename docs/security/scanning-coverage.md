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
so the counts are point-in-time observations, not live queries. Links to line numbers open the
files at the measured commit, [`2a0f1c776`](https://github.com/constructorfabric/gears-rust/commit/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99).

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

The matrix records scanner scope and path filters as observed on 2026-12-15.
For current applicability, check the [workflows](../../.github/workflows/) at the
revision under review and compare their triggers and job conditions with the actual
run results. Apply [§1](#1-measurement-period-and-counting-rules) even if the workflow
has changed since measurement. A skipped or missing job provides no coverage.

| Scanner | What it examines | Trigger | Path filter |
|---|---|---|---|
| [CodeQL](https://codeql.github.com/) ([codeql.yml](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/codeql.yml#L9-L15)) | Rust (non-test sources), Python, GitHub Actions workflows | PRs to `main` (opened / synchronize / reopened / ready for review), daily schedule, manual | Draft PRs are not scanned ([codeql.yml:60](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/codeql.yml#L60)); scheduled and manual runs always select the full analysis ([codeql.yml:59](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/codeql.yml#L59)); on a pull request, a full Rust analysis runs when a non-test `.rs` file changes, when this workflow file itself changes, or when the changed-file list is unavailable — the selection fails closed to a full scan ([codeql.yml:75-92](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/codeql.yml#L75-L92)); a PR changing only Python or `.github` files runs those legs with a stub Rust analysis (a one-line crate) that keeps the Rust configuration uploaded ([codeql.yml:88-89](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/codeql.yml#L88-L89), [codeql.yml:114-133](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/codeql.yml#L114-L133)); a PR with none of these changes is not scanned at all ([codeql.yml:90-91](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/codeql.yml#L90-L91), [codeql.yml:96](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/codeql.yml#L96)). Rust analysis excludes tests, benches, examples and fuzz targets ([codeql.yml:143-152](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/codeql.yml#L143-L152)) |
| [cargo-deny](https://embarkstudios.github.io/cargo-deny/) ([ci.yml:1327-1355](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L1327-L1355), `make deny` at [.gears-dna/gears.mk:750](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.gears-dna/gears.mk#L750), [deny.toml](../../deny.toml)) | RustSec advisories, license allow-list, banned crates, source restrictions over the whole Cargo workspace | Every CI run (PR and push) | Runs when `**/Cargo.toml`, `Cargo.lock`, `deny.toml` or CI files change ([ci.yml:135-140](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L135-L140)); the whole CI workflow is skipped for markdown/docs-only changes ([ci.yml:4-16](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L4-L16)) |
| FIPS dependency policy ([deny-fips.toml](../../deny-fips.toml), `make fips-policy` at [.gears-dna/gears.mk:760](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.gears-dna/gears.mk#L760)) | Bans non-FIPS-validated crypto crates from the `--features fips` graph | `make fips-policy` / `make security` | A make target; no workflow file references it at this revision |
| Clippy ([ci.yml:148-282](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L148-L282), `make clippy`; [Cargo.toml:240-255](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/Cargo.toml#L240-L255), [clippy.toml](../../clippy.toml)) | All Rust code: `unsafe_code = "forbid"`, 90+ deny-level rules including the `pedantic` group ([SECURITY.md §6](./SECURITY.md#6-compile-time-linting--clippy)), disallowed methods/types for the secure-query path | Every CI run | Rust or CI files ([ci.yml:151-156](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L151-L156)); workflow-level docs skip as above |
| Architecture lints ([ci.yml:1577-1621](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L1577-L1621), `cargo gears lint --dylint` via [cargo-gears](https://github.com/constructorfabric/cargo-gears); [dylint.toml](../../dylint.toml)) | Layer boundaries and the security lint series — direct `sqlx` (DE0706), zeroizing `Drop` (DE0707), non-FIPS hashers (DE0708), GTS correctness (DE0901/02), print macros (DE1301) ([SECURITY.md §7](./SECURITY.md#7-compile-time-linting--custom-architecture-lints)) | Every CI run, no path gate ([ci.yml:1577-1581](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L1577-L1581)) | — |
| Crypto-facade check ([ci.yml:274-277](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L274-L277)) | Application crypto stays behind the facade (`tools/scripts/check_crypto_facade.py`) | Inside the Clippy job | Same as Clippy |
| Container image pin check ([ci.yml:271-272](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L271-L272)) | Test-fixture database images are digest/version-pinned (`cargo xtask check-test-container-pins`) | Inside the Clippy job | Same as Clippy |
| [ClusterFuzzLite](https://google.github.io/clusterfuzzlite/) ([clusterfuzzlite.yml](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/clusterfuzzlite.yml#L4-L19)) | The fuzz targets in `tools/fuzz` (parsers and decoders), address sanitizer, 10 minutes per target in code-change mode | PRs to `main`/`develop`, manual | Runs only for `**/*.rs`, manifests, `.cargo/**`, `.clusterfuzzlite/**`, `tools/fuzz/**` or the workflow file; `tests/`, `testing/`, docs and `guidelines/` are excluded |
| [Dependabot](https://docs.github.com/en/code-security/dependabot) ([dependabot.yml](../../.github/dependabot.yml)) | Dependency and action updates with alerts — including [malware alerts](https://docs.github.com/en/code-security/concepts/supply-chain-security/malware-alerts) — for cargo, three docker directories, GitHub Actions and the example UI's npm ecosystem | Weekly (Monday 02:00 UTC) per ecosystem; security updates bypass grouping and cooldown ([dependabot.yml:11](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/dependabot.yml#L11)) | — |
| [OpenSSF Scorecard](https://scorecard.dev/) ([scorecard.yml](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/scorecard.yml#L11-L14)) | Repository supply-chain posture (SAST, pinned actions, branch protection, ...) | Weekly (Sunday), on branch-protection rule changes, manual; results published ([scorecard.yml:57](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/scorecard.yml#L57)) | — |
| Release artifact integrity ([publish-artifacts.yml:134-136](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/publish-artifacts.yml#L134-L136)) | Per released component: [SLSA](https://slsa.dev/) provenance (`mode=max`), [SPDX](https://spdx.dev/) SBOM attestation, keyless [cosign](https://docs.sigstore.dev/) signatures on image ([publish-artifacts.yml:144](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/publish-artifacts.yml#L144)) and chart ([publish-artifacts.yml:226](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/publish-artifacts.yml#L226)) digests | On each release with publishable artifacts ([release-plz.yml:384-429](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/release-plz.yml#L384-L429)) | — |

[Snyk](https://snyk.io/) and [Aikido](https://www.aikido.dev/) are documented in
[SECURITY.md §11](./SECURITY.md#11-security-scanners-in-ci) as configured at repository or
organization level; they have no workflow file in this repository and are outside the counts below.

## 3. Coverage report — 2026-12-07 to 2026-12-13

### 3.1 Pull requests

24 pull requests merged. "Executed" = the scanner's job ran to a conclusion on the merged head;
"skipped" = path filter, as defined in §1. Per-PR detail: [Appendix A](#appendix-a-per-pr-results).

| Scanner | Executed | Skipped by path filter | No run recorded |
|---|---|---|---|
| CodeQL | 18 — 16 with all three analysis legs green (13 of them a full Rust analysis, 3 in stub mode), 2 with a red Rust analysis leg | 5 — declined by its selection job: 2 test-only, 2 release-automation manifest-only, 1 docs-only | 1 — [#6113](https://github.com/constructorfabric/gears-rust/pull/6113) (below) |
| cargo-deny | 12 (all green) | 11 — 9 code-only PRs that touched no manifest, 1 docs-only and 1 CHANGELOG-only (workflow-level `paths-ignore`, below) | 1 — [#6113](https://github.com/constructorfabric/gears-rust/pull/6113) (below) |
| Clippy | 21 (all green) | 2 — workflow-level skip: 1 docs-only, 1 CHANGELOG-only (below) | 1 — [#6113](https://github.com/constructorfabric/gears-rust/pull/6113) |
| Architecture lints | 21 (all green) | 2 — workflow-level skip: 1 docs-only, 1 CHANGELOG-only (below) | 1 — [#6113](https://github.com/constructorfabric/gears-rust/pull/6113) |
| FIPS verification (3-OS matrix) | 13 — 11 with all three legs green, 1 with one red leg ([#6446](https://github.com/constructorfabric/gears-rust/pull/6446)), 1 with one cancelled leg ([#6256](https://github.com/constructorfabric/gears-rust/pull/6256)) | 10 — 8 path filter, 2 workflow-level (1 docs-only, 1 CHANGELOG-only, below) | 1 — [#6113](https://github.com/constructorfabric/gears-rust/pull/6113) |
| ClusterFuzzLite | 17 (all green) | 6 — PRs whose paths did not match the fuzz trigger | 1 — [#6113](https://github.com/constructorfabric/gears-rust/pull/6113) (below) |

The two workflow-level skips among the CI-hosted scanners are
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

- **Push population.** 23 pushes to `main` in the period, one row each in
  [Appendix B](#appendix-b-per-push-results). 21 of them have a completed push CI run (12 green,
  7 red, 2 cancelled) and 2 have no CI run, both workflow-level `paths-ignore` skips: the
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
- 23 release-workflow runs ([release-plz.yml](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/release-plz.yml#L33-L43)) —
  one per push, green when there is nothing to publish (21 green; 2 cancelled). One run performed
  all of the period's
  releases (run 48408614904, 2026-12-09): **94 crate releases** and **4 components × image + chart**
  (`api-contracts` 0.1.9, `api-contracts-consumer` 0.1.9, `flight-control` 0.1.10, `hello` 0.1.9 —
  8 artifact builds, all green), each attested with SLSA provenance and an SPDX SBOM and signed with
  keyless cosign ([publish-artifacts.yml:134-136](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/publish-artifacts.yml#L134-L136),
  [144](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/publish-artifacts.yml#L144)).
- **Scanners on the publishing push and the release builds.** The publishing push's CI run (run
  48408615109, red on the integration-test and coverage jobs) executed cargo-deny (green), Clippy
  (green), the architecture lints (green) and the FIPS verification (2/3 — the windows-latest leg
  red, the one red FIPS leg counted above). CodeQL and ClusterFuzzLite have no push trigger (§2),
  so no run of either workflow exists for any push — GitHub's managed "Code Quality: Push on main"
  runs (dynamic events, not the CodeQL workflow) notwithstanding. The release run itself (run
  48408614904, green) runs no code scanner: its jobs are the crates.io publish, the release
  planning and release-PR steps, and the per-component image and chart builds with their
  attestations and signatures.
- Two design facts that bound what the release build inherits from the scanners above, both stated
  in the workflow itself: the publish job runs `cargo publish` (which compiles every crate) but
  does not take a green main-CI run as a prerequisite
  ([release-plz.yml:116-119](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/release-plz.yml#L116-L119)), and an interrupted
  or skipped publish is self-healing on the next push
  ([release-plz.yml:28-32](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/release-plz.yml#L28-L32)). In this period the
  publishing push's own CI run was red (run 48408615109) while the publish succeeded;
  [#6421](https://github.com/constructorfabric/gears-rust/pull/6421)'s merge push ran the release
  workflow green but planned no publish — its `Plan publish` job was skipped, so it released
  nothing — and no CI run is recorded for it.

### 3.3 Scheduled and nightly scanners

| Scanner | Runs in the period | Outcome |
|---|---|---|
| CodeQL (daily schedule) | 7 | 7 green |
| Clippy, full feature matrix ([clippy-nightly.yml:9-10](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/clippy-nightly.yml#L9-L10)) | 7 | 4 green, 3 red |
| Unused dependencies, cargo-shear ([shear-nightly.yml:25-26](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/shear-nightly.yml#L25-L26)) | 7 | 5 red, 2 cancelled — its tracking issue [#5854](https://github.com/constructorfabric/gears-rust/issues/5854) was open at measurement time |
| OpenSSF Scorecard ([scorecard.yml:12-13](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/scorecard.yml#L12-L13)) | 1 | green |

ClusterFuzzLite has no schedule trigger at this revision — it fuzzes PRs only
([clusterfuzzlite.yml:4-19](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/clusterfuzzlite.yml#L4-L19)).

Runs from some fork PRs sit in `action_required` until a maintainer approves them
([GitHub's workflow-run approval for public forks](https://docs.github.com/en/actions/managing-workflow-runs-and-deployments/managing-workflow-runs/approving-workflow-runs-from-public-forks);
13 CI, 12 CodeQL and 13 ClusterFuzzLite runs in the period, counted with paginated queries); none
of them belonged to a merged head in this sample.

## 4. How results are reviewed

1. **On the pull request.** Every scanner result appears on the PR as a check (CodeQL legs,
   `Security (cargo-deny on Ubuntu)`, `Clippy`, `Architecture Lints`, `FIPS verification`,
   ClusterFuzzLite) and as inline annotations — CodeQL's diff-aware alerts, and clippy/lint/compiler
   diagnostics annotated by [`tools/scripts/with_rust_annotations.sh`](../../tools/scripts/with_rust_annotations.sh).
   The merge gate is review, not the checks: the active
   [`Protect main` ruleset](https://github.com/constructorfabric/gears-rust/rules/23993432) requires
   a pull request and one approving review from the maintainer team for every file
   (observed 2026-12-15 via the public [rulesets API](https://api.github.com/repos/constructorfabric/gears-rust/rulesets);
   it does not currently name required status checks), so a red security check is not mechanically
   blocking — accepting or fixing it is the approving review's decision, and the ruleset does not
   require that decision to be recorded. The period's sample, over the scanners this document
   counts (the repository's workflows, §6): 21 of the 24 merged PRs had no red leg from them;
   three merged with a red security leg and an approving review, and the PR thread records no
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
2. **After merge.** The CI-hosted scanners — cargo-deny, Clippy, the architecture lints and the
   FIPS verification — run again on every push to `main`, with the same path filters as on pull
   requests ([ci.yml:4-16](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/ci.yml#L4-L16)); a docs-only push skips the
   whole CI workflow. CodeQL and ClusterFuzzLite have no push trigger (§2): CodeQL re-covers the
   integrated tip on its daily schedule
   ([codeql.yml:13-14](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/codeql.yml#L13-L14)), and fuzzing runs on pull
   requests only ([clusterfuzzlite.yml:4-19](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/clusterfuzzlite.yml#L4-L19)).
   The per-push results of the period are in [§3.2](#32-pushes-to-main-and-release-builds).
3. **Nightlies.** The four nightly workflows (e2e, Clippy full matrix, macOS/Windows tests, unused
   dependencies) update a single kept issue, "Nightly status"
   ([#5753](https://github.com/constructorfabric/gears-rust/issues/5753)), after every scheduled run
   ([nightly-status.yml:9-15](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/nightly-status.yml#L9-L15)) — a red or
   cancelled nightly is visible there without opening Actions. A red unused-deps scan additionally
   opens or comments on its dedicated tracking issue and mentions a named maintainer
   ([shear-nightly.yml:48](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/shear-nightly.yml#L48)), and the next green run
   closes it ([shear-nightly.yml:202-221](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/shear-nightly.yml#L202-L221)).
4. **Code scanning alerts.** CodeQL and Scorecard results upload to the repository's code scanning
   dashboard (Security tab); CodeQL alerts on a PR also surface as annotations on that PR
   ([About alerts in pull requests](https://docs.github.com/en/code-security/code-scanning/managing-code-scanning-alerts/about-code-scanning-alerts#about-alerts-in-pull-requests),
   GitHub code scanning documentation).
5. **Dependency advisories.** Known RustSec advisories are a hard error in `cargo deny check`
   ([deny.toml](../../deny.toml) `[advisories]`); Dependabot security updates ignore grouping and
   cooldown and are proposed immediately ([dependabot.yml:11](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/dependabot.yml#L11)).
6. **Fuzzing.** A ClusterFuzzLite crash fails the PR run, uploads SARIF and retains the crash
   artifacts for 30 days ([clusterfuzzlite.yml:64-76](https://github.com/constructorfabric/gears-rust/blob/2a0f1c77621cabb5ccb5eb878737f61c2fb7cd99/.github/workflows/clusterfuzzlite.yml#L64-L76)).
7. **External vulnerability reports** follow [`SECURITY.md`](../../SECURITY.md): private GitHub
   security advisories or direct maintainer contact, acknowledged within 48 hours.
8. **Coverage review.** Once a quarter, the owner compares scanner and filter changes
   since the last review with §2, runs the [§7 queries](#7-methodology) for the latest
   complete UTC week and records the matrix and results in a new dated report.
   Raise an issue for any coverage regression or discrepancy between expected and actual runs.

## 5. Document control

| Field | Value |
|---|---|
| Owner of record | [@ainetx](https://github.com/ainetx) (assignee and requester of [#6563](https://github.com/constructorfabric/gears-rust/issues/6563)) |
| Re-measurement cadence | Quarterly, as described in [§4](#4-how-results-are-reviewed). Keep this edition as the record for its measurement period. |
| Acknowledgement | Recorded by the merge of the pull request that adds this document — the merge commit is the dated record. No acknowledgement is claimed before that merge; the owner of record is the assignee of [#6563](https://github.com/constructorfabric/gears-rust/issues/6563), whose timeline records the assignment. |

## 6. Scope notes

- Counts are of GitHub Actions runs; Snyk and Aikido (organization-level, per
  [SECURITY.md §11](./SECURITY.md#11-security-scanners-in-ci)) and Dependabot's alert stream are not
  Actions workflows and are not counted.
- `make fips-policy` ([deny-fips.toml](../../deny-fips.toml)) is part of the release/FIPS build
  process ([SECURITY.md §9](./SECURITY.md#9-cryptographic-stack--fips-140-3)); at this revision no
  workflow invokes it, so it appears in the matrix without a CI count.
- A skipped check is counted as skipped, not as covered — the denominator in §3 is always the full
  population (24 merged PRs; 23 pushes to `main`), never only the runs a filter happened to select.

## 7. Methodology

Reproduce the §3 counts for a period `FROM..TO` (the counts below were read 2026-12-15):

```sh
# Every run-list query carries --paginate: the Actions API returns 30 runs per page by
# default, so an unpaged listing undercounts any period or head with more runs.
# --paginate emits one JSON document per page; flatten the workflow_runs arrays before
# counting, e.g.: gh api --paginate '<url>' | jq -s 'map(.workflow_runs) | add'

# Eligible PRs (merged in the period)
gh api --paginate 'search/issues?q=repo:constructorfabric/gears-rust+is:pr+is:merged+merged:FROM..TO'

# Per scanner, per PR head: workflow runs and job conclusions
gh api --paginate 'repos/constructorfabric/gears-rust/actions/runs?head_sha=<sha>&per_page=100'
gh api --paginate 'repos/constructorfabric/gears-rust/actions/runs/<run-id>/jobs?per_page=100'

# Push-to-main CI runs and their security jobs
gh api --paginate 'repos/constructorfabric/gears-rust/actions/workflows/ci.yml/runs?event=push&created=FROM..TO&per_page=100'
gh api --paginate 'repos/constructorfabric/gears-rust/actions/runs/<run-id>/jobs?per_page=100'

# Release builds (the release workflow has no path filter, so its push runs count the pushes)
gh api --paginate 'repos/constructorfabric/gears-rust/actions/workflows/release-plz.yml/runs?created=FROM..TO&per_page=100'
gh api --paginate 'repos/constructorfabric/gears-rust/actions/runs/<run-id>/jobs?per_page=100'   # "Publish (...)" jobs

# Scheduled and nightly scanners
gh api --paginate 'repos/constructorfabric/gears-rust/actions/workflows/codeql.yml/runs?event=schedule&created=FROM..TO&per_page=100'
gh api --paginate 'repos/constructorfabric/gears-rust/actions/workflows/clippy-nightly.yml/runs?created=FROM..TO&per_page=100'
gh api --paginate 'repos/constructorfabric/gears-rust/actions/workflows/shear-nightly.yml/runs?created=FROM..TO&per_page=100'
gh api --paginate 'repos/constructorfabric/gears-rust/actions/workflows/scorecard.yml/runs?created=FROM..TO&per_page=100'

# Crate releases published in the period (§3.2)
gh api --paginate 'repos/constructorfabric/gears-rust/releases?per_page=100'   # filter .published_at

# Merge requirements (review step, §4.1)
gh api repos/constructorfabric/gears-rust/rulesets
```

## Sources

- Repository files (cited at line level throughout): [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml), [`codeql.yml`](../../.github/workflows/codeql.yml), [`clusterfuzzlite.yml`](../../.github/workflows/clusterfuzzlite.yml), [`clippy-nightly.yml`](../../.github/workflows/clippy-nightly.yml), [`shear-nightly.yml`](../../.github/workflows/shear-nightly.yml), [`nightly-status.yml`](../../.github/workflows/nightly-status.yml), [`scorecard.yml`](../../.github/workflows/scorecard.yml), [`release-plz.yml`](../../.github/workflows/release-plz.yml), [`publish-artifacts.yml`](../../.github/workflows/publish-artifacts.yml), [`.github/dependabot.yml`](../../.github/dependabot.yml), [`deny.toml`](../../deny.toml), [`deny-fips.toml`](../../deny-fips.toml), [`clippy.toml`](../../clippy.toml), [`dylint.toml`](../../dylint.toml), [`Cargo.toml`](../../Cargo.toml) (`[workspace.lints]`), the `deny`/`fips-policy` targets in [`.gears-dna/gears.mk`](../../.gears-dna/gears.mk) and the `dylint`/`lychee` targets in [`gears-rust.mk`](../../gears-rust.mk)
- Repository documents: [`SECURITY.md`](../../SECURITY.md) (reporting route and response timeline) and [`docs/security/SECURITY.md`](./SECURITY.md) §6, §7, §9, §11
- GitHub records: the [`Protect main` ruleset](https://github.com/constructorfabric/gears-rust/rules/23993432) and the [rulesets API](https://api.github.com/repos/constructorfabric/gears-rust/rulesets); the kept [Nightly status issue #5753](https://github.com/constructorfabric/gears-rust/issues/5753) and the unused-deps tracking issue [#5854](https://github.com/constructorfabric/gears-rust/issues/5854); the [Actions runs API](https://docs.github.com/en/rest/actions/workflow-runs) behind every §3 count and the §4.1 exception record, and the [releases API](https://docs.github.com/en/rest/releases/releases) behind the §3.2 release counts; [code-scanning alerts on pull requests](https://docs.github.com/en/code-security/code-scanning/managing-code-scanning-alerts/about-code-scanning-alerts#about-alerts-in-pull-requests); [workflow-run approval for public forks](https://docs.github.com/en/actions/managing-workflow-runs-and-deployments/managing-workflow-runs/approving-workflow-runs-from-public-forks)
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

Each of the period's 23 pushes to `main`, in merge order, with the push's CI run and its security
jobs, and the push's release-workflow run. CodeQL and ClusterFuzzLite have no push trigger (§2), so
no run of either workflow exists for any push — GitHub's managed "Code Quality: Push on main" runs
(dynamic events, not the CodeQL workflow) aside; the release workflow has no path filter, so every
push has exactly one release run (the release-run figures in §3.2 therefore count pushes).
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

³ The release run of this push (48773782759) skipped its `Plan publish` job — it released nothing;
  the period's releases all came from run 48408614904 ([§3.2](#32-pushes-to-main-and-release-builds)).
